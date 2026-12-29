//! Hides a workspace switch behind a still image of the new workspace: apps move their own
//! windows, each in its own time. Everything works the same without the image.

use std::ptr::NonNull;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use cgs::compositor::{
    CgsWindow, CgsWindowError, G_CONNECTION, WindowSurface, with_disabled_actions,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, Type};
use objc2_core_graphics::CGImage;
use objc2_quartz_core::CALayer;
use tracing::{debug, warn};

use super::animation::is_in_place;
use super::managers::HeldParks;
use super::parking_occluders::COVER_LEVEL as STRIP_LEVEL;
use super::{Event, Reactor, WindowId};
use crate::actor;
use crate::actor::app::{AppInfo, pid_t};
use crate::common::collections::{HashMap, HashSet};
use crate::model::virtual_workspace::VirtualWorkspaceId;
use crate::sys::geometry::{CGRectExt, SameAs};
use crate::sys::screen::SpaceId;
use crate::sys::skylight::{SLSHWCaptureWindowList, SLSWindowTags};
use crate::sys::window_server::{self, OnScreen, WindowServerId, WindowServerInfo};

/// Just below the Dock and the menu bar, which stay as they are during a switch.
const LEVEL: i32 = 19;
/// A capture takes 12 to 50 ms. The parks do not wait longer for it.
const CAPTURE_LIMIT: Duration = Duration::from_millis(100);
const COVER_LIMIT: Duration = Duration::from_secs(1);
/// An app may take this long to answer while it opens its first window.
pub(super) const OPENING_LIMIT: Duration = Duration::from_secs(3);
/// How long an app that starts may take to announce a window, and how old the image kept ready
/// for it may get.
const START_LIMIT: Duration = Duration::from_secs(10);
const READY_AGE: Duration = Duration::from_millis(250);
/// How long after a click in the Dock an app may show again the window it had closed.
const REOPEN_LIMIT: Duration = Duration::from_secs(1);
/// How often to look for the window of an app that opens, most often made before it is shown.
const LOOK_AGAIN: Duration = Duration::from_millis(2);
/// How long the cover thread hides such a window by itself, until the reactor answers.
const ANSWER_LIMIT: Duration = Duration::from_millis(200);
/// Smaller ones are not what an app opens, such as the strips it keeps for its title bar.
const SMALLEST: f64 = 50.;
/// Between two images of a live cover.
const LIVE_PAUSE: Duration = Duration::from_millis(15);
/// How long a switch may wait for its capture to begin, so that keys go to the new window soon.
const BEGIN_LIMIT: Duration = Duration::from_millis(20);
/// An app draws its title bar as active up to 120 ms after its window got the keyboard.
pub(super) const ACTIVE: Duration = Duration::from_millis(150);
/// A parked window keeps a strip of 1 pt on screen.
const PARKED_STRIP: f64 = 4.;
/// A terminal only takes whole cells of its tile.
const CELL: f64 = 20.;

type Windows = Vec<(WindowServerId, CGRect)>;

pub(super) struct Still {
    pub(super) image: CFRetained<CGImage>,
    /// The windows in the image that Rift does not place, front to back.
    pub(super) others: Vec<(u32, CGRect)>,
}

// A CGImage never changes and its reference count is atomic.
unsafe impl Send for Still {}
unsafe impl Sync for Still {}

/// What a workspace looked like when it was left. In memory only.
pub(super) struct Shot {
    pub(super) still: Arc<Still>,
    pub(super) look: Look,
}

/// What has to be the same for an image of a workspace to be shown again.
pub(super) struct Look {
    pub(super) windows: Windows,
    screen: CGRect,
    pub(super) scale: f64,
}

impl Look {
    fn matches(&self, other: &Look) -> bool {
        self.screen == other.screen
            && self.scale == other.scale
            && self.windows.len() == other.windows.len()
            && self.windows.iter().zip(&other.windows).all(|((id, a), (other, b))| {
                id == other
                    && a.origin.same_as(b.origin)
                    && (a.size.width - b.size.width).abs() < CELL
                    && (a.size.height - b.size.height).abs() < CELL
            })
    }
}

/// An image being taken of the workspace that a switch left.
pub(super) struct Capture {
    id: u64,
    workspace: VirtualWorkspaceId,
    look: Look,
    pub(super) until: Instant,
}

/// The image over a space, until the switch beneath it is over.
pub(super) struct Cover {
    id: u64,
    new: Vec<WindowId>,
    old: Vec<WindowServerId>,
    /// Since when every new window is in place, and every old one parked.
    shown: Option<Instant>,
    gone: Option<Instant>,
    settle: Duration,
    since: Instant,
    limit: Instant,
    /// Hides the first window of an app bound for a hidden workspace, with a live image.
    opening: bool,
}

impl Cover {
    pub(super) fn due(&self) -> Instant {
        let over = self.shown.zip(self.gone);
        let over = over.map(|(shown, gone)| (shown + self.settle).max(gone + ACTIVE));
        over.map_or(self.limit, |over| over.min(self.limit))
    }

    fn log_end(&self, why: &str) {
        let ms = self.since.elapsed().as_millis();
        debug!(id = self.id, why, ms, "cover removed");
    }
}

pub(super) enum Job {
    Switch {
        id: u64,
        space: SpaceId,
        screen: CGRect,
        scale: f64,
        until: Instant,
        /// Or why not.
        show: Result<Arc<Still>, &'static str>,
        capture: Result<(), &'static str>,
        /// Told once the capture begins, and dropped once it is over or if there is none.
        begun: mpsc::Sender<()>,
        /// Every window that Rift places there, and whether it is on the workspace left.
        placed: HashMap<u32, bool>,
    },
    /// An app bound for a hidden workspace starts: keep an image ready for its first window.
    Ready(Live),
    /// Its window is about to come on screen: cover it.
    Open(u64, Live),
    /// The image for `Ready`, taken on another thread: showing it cannot wait for a capture.
    Taken(SpaceId, Option<Arc<Still>>),
    Hide(SpaceId),
}

/// The current workspace without the windows of the apps that are opening.
#[derive(Clone)]
pub(super) struct Live {
    pub(super) space: SpaceId,
    screen: CGRect,
    scale: f64,
    pub(super) pids: Vec<pid_t>,
    /// The windows of these apps that do belong there.
    keep: Vec<u32>,
    pub(super) until: Instant,
}

/// What became of a `Job::Switch`.
pub struct Done {
    pub(super) id: u64,
    pub(super) shown: bool,
    pub(super) still: Option<Arc<Still>>,
}

impl std::fmt::Debug for Done {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Done({}, shown: {})", self.id, self.shown)
    }
}

#[derive(Default)]
pub(super) struct Covers {
    pub(super) jobs: Option<mpsc::Sender<Job>>,
    last_id: u64,
    pub(super) shots: HashMap<(SpaceId, VirtualWorkspaceId), Shot>,
    pub(super) up: HashMap<SpaceId, Cover>,
    /// Closed once the capture that the last switch began is over.
    capturing: Option<mpsc::Receiver<()>>,
}

impl Covers {
    /// Lets the capture under way end first: nobody types on an empty workspace.
    pub(super) fn wait_for_capture(&mut self) {
        if let Some(over) = self.capturing.take() {
            let _ = over.recv_timeout(CAPTURE_LIMIT);
        }
    }

    pub(super) fn last_switch(&self) -> u64 { self.last_id }

    fn send(&self, job: Job) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(job);
        }
    }

    pub(super) fn hide(&mut self, space: SpaceId, why: &str) {
        if let Some(cover) = self.up.remove(&space) {
            cover.log_end(why);
            self.send(Job::Hide(space));
        }
    }

    /// Removes the covers, the live ones that hide a window being opened too if `live`.
    pub(super) fn hide_all(&mut self, live: bool, why: &str) {
        let over = self.up.iter().filter(|(_, cover)| live || !cover.opening);
        for space in over.map(|(&space, _)| space).collect::<Vec<_>>() {
            self.hide(space, why);
        }
    }
}

impl Reactor {
    /// The image to cover the windows that `pid` opens on `space` with, if a rule sends them to a
    /// hidden workspace. Its app shows them here first, and may even bring them in front.
    fn live(&self, space: SpaceId, pid: pid_t, info: &AppInfo, until: Instant) -> Option<Live> {
        self.workspace_switch_manager.covers.jobs.as_ref()?;
        if self.config.settings.auto_switch_workspace_on_activation
            || self.is_mission_control_active()
            || !self.is_bound_elsewhere(space, info)
        {
            return None;
        }
        let screen = self.space_state.screen_by_space(space)?;
        let keep = self.windows.window_ids_for_pid(pid).into_iter();
        // A closed one may be what opens again.
        let keep = keep.filter(|&wid| {
            !self.window_in_non_active_workspace(space, wid) && !self.is_ordered_out(wid)
        });
        Some(Live {
            space,
            screen: self.layout_manager.parking_occluders.physical_bounds(screen),
            scale: screen.backing_scale,
            pids: vec![pid],
            keep: keep.filter_map(|wid| Some(self.windows.window(wid)?.info.sys_id?.as_u32())).collect(),
            until,
        })
    }

    pub(super) fn prepare_cover(&self, pid: pid_t, info: &AppInfo) {
        let space = self.workspace_command_space();
        if let Some(live) = space.and_then(|space| self.live(space, pid, info, Instant::now() + START_LIMIT)) {
            self.workspace_switch_manager.covers.send(Job::Ready(live));
        }
    }

    /// A click in the Dock, or in another panel above the covers, may make a running app show a
    /// window, too soon after its announcement for a capture.
    pub(super) fn prepare_reopening(&self) {
        let clicked = window_server::window_under_cursor();
        let level = clicked.and_then(|id| window_server::window_level(id.as_u32()));
        if level.is_none_or(|level| level <= LEVEL as _) {
            return;
        }
        let Some(space) = self.workspace_command_space() else { return };
        let until = Instant::now() + REOPEN_LIMIT;
        let apps = self.apps.iter();
        let lives = apps.filter_map(|(&pid, app)| self.live(space, pid, &app.info, until));
        // One image for all of them.
        let live = lives.reduce(|mut all, live| {
            all.pids.extend(live.pids);
            all.keep.extend(live.keep);
            all
        });
        if let Some(live) = live {
            self.workspace_switch_manager.covers.send(Job::Ready(live));
        }
    }

    /// WindowServer announces a window about when it comes on screen, and the cover thread often
    /// sees it before, both long before its app answers and Rift can park it.
    pub(super) fn cover_opening(
        &mut self,
        space: SpaceId,
        id: WindowServerId,
        pid: pid_t,
        until: Instant,
    ) {
        let info = self.apps.get(&pid).map(|app| app.info.clone());
        let info = info.unwrap_or_else(|| crate::actor::process::app_info_for_pid(pid));
        let until = until.min(Instant::now() + OPENING_LIMIT);
        let Some(live) = self.live(space, pid, &info, until) else { return };
        let covers = &mut self.workspace_switch_manager.covers;
        if let Some(cover) = covers.up.get_mut(&space) {
            cover.old.push(id);
            if !cover.opening {
                return;
            }
            cover.gone = None;
            cover.limit = live.until.max(cover.limit);
            let job = Job::Open(cover.id, live);
            covers.send(job);
            return;
        }
        covers.last_id += 1;
        let cover = Cover {
            id: covers.last_id,
            new: Vec::new(),
            old: vec![id],
            shown: None,
            gone: None,
            settle: HeldParks::REDRAW,
            since: Instant::now(),
            limit: live.until,
            opening: true,
        };
        covers.up.insert(space, cover);
        covers.send(Job::Open(covers.last_id, live));
    }

    /// A window that was only closed comes back without `WindowServerAppeared`.
    pub(super) fn cover_reopening(&mut self, id: WindowServerId) {
        let space = match self.windows.tracked_window_id(id) {
            Some(wid) => self
                .assigned_space_for_window_id(wid)
                .filter(|&space| self.window_in_non_active_workspace(space, wid)),
            None => self.resolve_native_space(id, None),
        };
        let Some(space) = space else { return };
        if self.workspace_switch_manager.held_parks.contains_key(&space) {
            return;
        }
        let screen = self.space_state.screen_by_space(space).map(|screen| screen.frame);
        if let Some((window, screen)) = window_server::get_window(id).zip(screen)
            && window.layer == 0
            && is_seen(window.frame, screen)
        {
            self.cover_opening(space, id, window.pid, Instant::now() + OPENING_LIMIT);
        }
    }

    /// Covers the switch about to be written if the new workspace still looks as it did, and
    /// takes an image of the old one, unless it is itself still settling.
    pub(super) fn cover_switch(
        &mut self,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
    ) -> Option<Capture> {
        self.workspace_switch_manager.covers.jobs.as_ref()?;
        let workspaces = self.layout_manager.layout_engine.workspaces();
        let active = workspaces.active_workspace(space)?;
        let left = workspaces.last_workspace(space).filter(|&left| left != active);
        let screen = self.space_state.screen_by_space(space)?;
        let (usable, scale) = (screen.frame, screen.backing_scale);
        // The image is of the whole display, menu bar area included.
        let screen = self.layout_manager.parking_occluders.physical_bounds(screen);

        // Each window that Rift places: its workspace, the frame it had and the one it gets.
        let mut placed = HashMap::default();
        for &(wid, target) in layout {
            if let Some(window) = self.windows.window(wid)
                && let Some(id) = window.info.sys_id
            {
                let workspace = self.windows.workspace_for_window(wid);
                placed.insert(id, (wid, workspace, window.frame_monotonic, target));
            }
        }
        let order = window_server::space_window_list_for_connection(&[space.get()], 0, false);
        let look = |workspace, new: bool| {
            let count = placed.values().filter(|(_, on, ..)| *on == Some(workspace)).count();
            let windows: Windows = order
                .iter()
                .map(|&id| WindowServerId::new(id))
                .filter_map(|id| Some((id, placed.get(&id)?)))
                .filter(|(_, (_, on, ..))| *on == Some(workspace))
                .map(|(id, &(_, _, had, gets))| (id, if new { gets } else { had }))
                .collect();
            (windows.len() == count).then_some(Look { windows, screen, scale })
        };
        let on_screen = |frame: &CGRect| usable.contains(frame.mid());

        let manager = &mut self.workspace_switch_manager;
        let held = manager.held_parks.get(&space);
        let up = manager.covers.up.get(&space);
        let settled = held.is_none() && up.is_none();
        let mut old: Vec<_> = placed
            .iter()
            .filter(|(_, (_, on, had, _))| {
                on.is_some_and(|on| on != active) && on_screen(had)
            })
            .map(|(&id, _)| id)
            .collect();
        let new: Vec<_> = placed.values().filter(|(_, on, ..)| *on == Some(active)).collect();
        if settled && old.is_empty() && new.iter().all(|(_, _, had, _)| on_screen(had)) {
            return None;
        }
        // Those that earlier switches are still sending away.
        let parks = held.into_iter().flat_map(|held| &held.parks).flat_map(|(.., frames)| frames);
        old.extend(parks.filter_map(|&(wid, _)| self.windows.window(wid)?.info.sys_id));
        old.extend(up.into_iter().flat_map(|cover| &cover.old));
        old.retain(|id| {
            placed.get(id).is_some_and(|(_, on, ..)| on.is_some_and(|on| on != active))
        });

        let covers = &mut manager.covers;
        let now = Instant::now();
        covers.last_id += 1;
        let id = covers.last_id;
        let capture = left.filter(|_| settled).ok_or("unsettled").and_then(|workspace| {
            let look = look(workspace, false).ok_or("unknown order")?;
            let whole = look.windows.iter().all(|(id, had)| {
                on_screen(had) && self.windows.has_contents(placed[id].0, now)
            });
            let until = now + CAPTURE_LIMIT;
            whole.then_some(Capture { id, workspace, look, until }).ok_or("not drawn or off screen")
        });
        let shot = covers.shots.get(&(space, active)).ok_or("no image");
        let new_look = look(active, true);
        let show = shot.and_then(|shot| {
            let same = new_look.is_some_and(|new| shot.look.matches(&new));
            same.then(|| shot.still.clone()).ok_or("other windows or places")
        });
        let limit = now + COVER_LIMIT;
        if show.is_err() {
            covers.hide(space, "next switch");
        } else {
            let new = new.iter().map(|&&(wid, ..)| wid).collect();
            let (shown, gone, settle) = (None, None, HeldParks::REDRAW);
            let (since, opening) = (now, false);
            let cover = Cover { id, new, old, shown, gone, settle, since, limit, opening };
            if let Some(replaced) = covers.up.insert(space, cover) {
                replaced.log_end("next switch");
            }
        }
        let (begun, begins) = mpsc::channel();
        covers.send(Job::Switch {
            begun,
            id,
            space,
            screen,
            scale,
            until: limit,
            show,
            capture: capture.as_ref().map(|_| ()).map_err(|&why| why),
            placed: placed
                .iter()
                .map(|(id, (_, on, ..))| (id.as_u32(), on.is_some() && *on == left))
                .collect(),
        });
        // The old window loses the keyboard next: its app must not draw it as inactive before.
        covers.capturing = None;
        if capture.is_ok() && begins.recv_timeout(BEGIN_LIMIT).is_ok() {
            covers.capturing = Some(begins);
        }
        capture.ok()
    }

    pub(super) fn cover_done(&mut self, done: Done) {
        let manager = &mut self.workspace_switch_manager;
        if !done.shown {
            manager.covers.up.retain(|_, cover| cover.id != done.id);
        }
        for (&space, held) in &mut manager.held_parks {
            // One that ended too late may lack the windows that were parked meanwhile.
            if let Some(Capture { workspace, look, .. }) =
                held.capture.take_if(|capture| capture.id == done.id)
            {
                match done.still.clone() {
                    Some(still) => {
                        manager.covers.shots.insert((space, workspace), Shot { still, look })
                    }
                    None => manager.covers.shots.remove(&(space, workspace)),
                };
            }
        }
        self.release_parks(Instant::now());
        self.raise_over_old_windows();
    }

    /// Removes each cover whose switch is over: the new windows are in place and drawn, the old
    /// ones parked and the raises done.
    pub(super) fn lift_covers(&mut self, now: Instant) {
        let workspaces = self.layout_manager.layout_engine.workspaces();
        let shots = &mut self.workspace_switch_manager.covers.shots;
        shots.retain(|&(space, id), _| workspaces.workspace_ids(space).contains(&id));
        let mut up = std::mem::take(&mut self.workspace_switch_manager.covers.up);
        let raising = self.focus.pending().is_some() || self.focus.stacking.is_some();
        for (space, cover) in &mut up {
            let answered = |id: &WindowServerId| {
                self.window_tx_store.get(id).is_none_or(|write| write.target().is_none())
            };
            let shown = cover.new.iter().all(|&wid| {
                let Some(window) = self.windows.window(wid) else { return true };
                let Some(id) = window.info.sys_id else { return true };
                answered(&id)
                    && window_server::get_window_frame(id)
                        .is_none_or(|frame| is_in_place(frame, window.frame_monotonic))
            });
            let screen = self.space_state.screen_by_space(*space).map(|screen| screen.frame);
            let gone = !raising
                && !self.workspace_switch_manager.held_parks.contains_key(space)
                && cover.old.iter().all(|&id| {
                    if cover.opening {
                        // It may have been moved away already, and still come back on screen.
                        if window_server::window_ordered_in(id) == Some(false) {
                            return false;
                        }
                        let window = self.windows.tracked_window_id(id);
                        if window.is_some_and(|wid| {
                            self.windows.workspace_for_window(wid)
                                == workspaces.active_workspace(*space)
                        }) {
                            return true;
                        }
                    }
                    let frame = window_server::get_window_frame(id).zip(screen);
                    answered(&id) && frame.is_none_or(|(frame, screen)| !is_seen(frame, screen))
                });
            cover.shown = shown.then(|| cover.shown.unwrap_or(now));
            cover.gone = gone.then(|| cover.gone.unwrap_or(now));
            if cover.opening {
                cover.shown = cover.gone;
                continue;
            }
            cover.settle = if cover.new.iter().any(|&wid| self.windows.may_be_blank(wid)) {
                HeldParks::REDRAW
            } else {
                HeldParks::LANDING
            };
        }
        let covers = &mut self.workspace_switch_manager.covers;
        let over = up.iter().filter(|(_, cover)| cover.due() <= now);
        let over: Vec<_> = over.map(|(&space, cover)| (space, cover.limit <= now)).collect();
        covers.up = up;
        for (space, late) in over {
            covers.hide(space, if late { "limit" } else { "over" });
        }
    }

    /// Whether `event` may change what is on screen, or shows that the user is acting on it.
    pub(super) fn uncovers(&self, event: &Event) -> bool {
        use crate::actor::gesture::Lifecycle;
        match event {
            Event::SpaceStateChanged(snapshot) => snapshot.presentation_changed(&self.space_state),
            Event::WindowClosed(id) => self.windows.tracked_window_id(*id).is_some(),
            // Raising a window that is on screen orders it in too, as each switch does.
            Event::WindowServerHidden(id) | Event::WindowServerUnhidden(id) => {
                let hides = matches!(event, Event::WindowServerHidden(_));
                self.windows.tracked_window_id(*id).is_some()
                    && self.windows.is_window_visible(*id) == hides
            }
            Event::FocusInput
            | Event::ModifierMouseDown { .. }
            | Event::DragMotion(_)
            | Event::DragMotionPending(_)
            | Event::Gesture(Lifecycle::Begin { .. })
            | Event::MenuOpened(_)
            | Event::MissionControlNativeEntered
            | Event::TopologyInvalidated(_)
            | Event::SystemWoke
            | Event::SessionDidBecomeActive
            | Event::WindowCreated(..)
            | Event::WindowDestroyed(_)
            | Event::WindowMinimized(_)
            | Event::WindowDeminiaturized(_)
            | Event::ApplicationLaunched { .. }
            | Event::ApplicationTerminated(_)
            | Event::ApplicationThreadTerminated(_) => true,
            _ => false,
        }
    }
}

/// Whether a window is on `screen` with more than the strip that a parked one keeps there.
fn is_seen(window: CGRect, screen: CGRect) -> bool {
    let seen = window.intersection(&screen).size;
    seen.width.min(seen.height) > PARKED_STRIP
}

/// Whether `event` ends a live cover too: what an app does as it opens, or a click, does not.
pub(super) fn ends_live(event: &Event) -> bool {
    matches!(
        event,
        Event::SpaceStateChanged(_)
            | Event::Gesture(_)
            | Event::MissionControlNativeEntered
            | Event::TopologyInvalidated(_)
            | Event::SystemWoke
            | Event::SessionDidBecomeActive
    )
}

/// The next job, or none once `limit` has passed.
pub(super) fn next_job(
    jobs: &mpsc::Receiver<Job>,
    limit: Option<Instant>,
) -> Result<Option<Job>, mpsc::RecvError> {
    let Some(limit) = limit else { return jobs.recv().map(Some) };
    match jobs.recv_timeout(limit.saturating_duration_since(Instant::now())) {
        Ok(job) => Ok(Some(job)),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
    }
}

/// Runs on a thread of its own: a capture would hold up the reactor, and an image must go in time
/// even if the reactor is stuck.
pub(super) fn run(
    jobs: mpsc::Receiver<Job>,
    own_jobs: mpsc::Sender<Job>,
    reactor: actor::Sender<Event>,
) {
    let mut panels: HashMap<SpaceId, Panel> = HashMap::default();
    let mut view: Option<View> = None;
    loop {
        let limits = panels.values().filter_map(|panel| panel.until);
        let looks = view.as_ref().and_then(|view| view.look);
        let limit = limits.chain(view.as_ref().map(|view| view.next)).chain(looks).min();
        let Ok(job) = next_job(&jobs, limit) else { return };
        autoreleasepool(|_| {
            let now = Instant::now();
            for panel in panels.values_mut().filter(|panel| panel.until.is_some_and(|at| at <= now))
            {
                panel.hide();
            }
            match &job {
                Some(Job::Switch { space, .. }) => {
                    view.take_if(|view| view.live.space == *space);
                }
                Some(Job::Hide(space)) => {
                    view.take_if(|view| view.live.space == *space && !view.awaits_another());
                }
                _ => {}
            }
            match job {
                None => {
                    if let Some(over) = view.take_if(|view| view.live.until <= now)
                        && let Some(panel) = panels.get_mut(&over.live.space)
                    {
                        panel.hide();
                    }
                    if let Some(view) = view.as_mut().filter(|view| view.look.is_some_and(|at| at <= now)) {
                        view.look_for_window(&mut panels, &reactor);
                    }
                    if let Some(due) = view.take_if(|view| view.next <= now) {
                        view = due.renew(&mut panels, &own_jobs, &reactor);
                    }
                }
                Some(Job::Ready(live)) => {
                    let next = View::merge(view.take(), live, None);
                    view = next.renew(&mut panels, &own_jobs, &reactor);
                }
                Some(Job::Taken(space, still)) => {
                    // A cover that is up has taken newer ones.
                    if let Some(view) = &mut view
                        && view.live.space == space
                        && view.cover.is_none()
                    {
                        view.image = still.map(|still| still.image.clone());
                        view.look = view.image.as_ref().map(|_| now);
                        // Loading it takes longer than a frame: only the order is left for later.
                        let Live { screen, scale, .. } = view.live;
                        if let Some(image) = &view.image
                            && let Ok(panel) = panel(&mut panels, space, screen, scale)
                            && panel.until.is_none()
                        {
                            let _ = panel.load(image);
                        }
                    }
                }
                Some(Job::Open(id, live)) => {
                    let mut next = View::merge(view.take(), live, Some(id));
                    // At once, even if it is a little old: the window is coming. A capture now
                    // would keep it off the screen until it is over.
                    view = match next.image.take() {
                        Some(image) if next.show(&image, &mut panels) => {
                            next.next = Instant::now() + LIVE_PAUSE;
                            Some(next)
                        }
                        _ => next.refresh(&mut panels, &reactor),
                    };
                }
                Some(Job::Hide(space)) => {
                    if let Some(panel) = panels.get_mut(&space) {
                        panel.hide();
                    }
                }
                Some(Job::Switch {
                    id,
                    space,
                    screen,
                    scale,
                    until,
                    show,
                    capture,
                    begun,
                    placed,
                }) => {
                    let windows = window_server::on_screen_windows(screen, LEVEL);
                    let (own, windows): (Vec<_>, Vec<_>) =
                        windows.into_iter().partition(|window| window.pid == std::process::id() as pid_t);
                    // Such as the tab bars of a stack, which the image would lack.
                    let overlays = own.iter().any(|window| {
                        window.layer != STRIP_LEVEL
                            && panels.values().all(|panel| panel.window.id() != window.id)
                    });
                    let others = others(&windows, &placed);
                    // First, as WindowServer does nothing else during a capture.
                    let shown = show.and_then(|show| {
                        if show.others != others {
                            return Err("other windows on screen");
                        }
                        let shown = self::show(&mut panels, space, screen, scale, &show.image, until);
                        shown.map_err(|error| {
                            warn!(?error, "failed to cover a workspace switch");
                            "failed"
                        })
                    });
                    let image = capture.and_then(|()| {
                        if overlays {
                            return Err("a tab bar is on screen");
                        }
                        let ids = to_capture(&windows, &placed).ok_or("a protected window")?;
                        let _ = begun.send(());
                        self::capture(&ids, screen, scale).ok_or("failed")
                    });
                    drop(begun);
                    debug!(cover = ?shown, capture = ?image.as_ref().map(|_| ()), "switch");
                    if shown.is_err() && let Some(panel) = panels.get_mut(&space) {
                        panel.hide();
                    }
                    let still = image.ok().map(|image| Arc::new(Still { image, others }));
                    reactor.send(Event::CoverDone(Done { id, shown: shown.is_ok(), still }));
                }
            }
        });
    }
}

/// A live image, on screen once there is a cover for it.
pub(super) struct View {
    live: Live,
    cover: Option<u64>,
    /// The apps whose window the cover hides.
    opened: Vec<pid_t>,
    image: Option<CFRetained<CGImage>>,
    next: Instant,
    /// When to look for a window of these apps, once an image is ready.
    look: Option<Instant>,
    /// The windows already looked at.
    seen: HashSet<u32>,
}

impl View {
    /// Apps that open at the same time are hidden together.
    pub(super) fn merge(old: Option<View>, mut live: Live, cover: Option<u64>) -> Self {
        let mut opened = if cover.is_some() { live.pids.clone() } else { Vec::new() };
        let old = old.filter(|old| {
            old.live.space == live.space && (old.live.screen, old.live.scale) == (live.screen, live.scale)
        });
        let Some(old) = old else {
            let (look, seen) = (None, HashSet::default());
            return Self { live, cover, opened, image: None, next: Instant::now(), look, seen };
        };
        live.pids.extend(old.live.pids);
        opened.extend(old.opened);
        live.keep.extend(old.live.keep);
        live.until = live.until.max(old.live.until);
        Self {
            live,
            cover: cover.or(old.cover),
            opened,
            image: old.image,
            next: old.next,
            look: old.look.filter(|_| cover.is_none()),
            // One seen before may be of the app that opens now.
            seen: HashSet::default(),
        }
    }

    /// Tells the reactor of a window that these apps made here, before it is on screen.
    fn look_for_window(
        &mut self,
        panels: &mut HashMap<SpaceId, Panel>,
        reactor: &actor::Sender<Event>,
    ) {
        let new: Vec<_> = window_server::all_window_ids()
            .into_iter()
            .filter(|id| self.seen.insert(*id))
            .map(WindowServerId::new)
            .collect();
        self.look = Some(Instant::now() + LOOK_AGAIN);
        if new.is_empty() {
            return;
        }
        let mut windows = window_server::get_windows(&new);
        windows.retain(|window| self.live.pids.contains(&window.pid));
        if let Some(window) = windows.iter().find(|window| self.live.opens(window)) {
            // Before the reactor, which may be busy with this very app.
            if let Some(image) = &self.image {
                let Live { space, screen, scale, .. } = self.live;
                let _ = show(panels, space, screen, scale, image, Instant::now() + ANSWER_LIMIT);
            }
            reactor.send(Event::WindowMade(self.live.space, window.id, window.pid, self.live.until));
            return;
        }
        // One of theirs may still get its size.
        for window in windows {
            self.seen.remove(&window.id.as_u32());
        }
    }

    /// Without its cover, whether an image must stay ready for another app that starts.
    pub(super) fn awaits_another(&mut self) -> bool {
        self.cover = None;
        self.live.pids.retain(|pid| !self.opened.contains(pid));
        self.opened.clear();
        !self.live.pids.is_empty()
    }

    fn renew(
        mut self,
        panels: &mut HashMap<SpaceId, Panel>,
        jobs: &mpsc::Sender<Job>,
        reactor: &actor::Sender<Event>,
    ) -> Option<Self> {
        if self.cover.is_some() {
            return self.refresh(panels, reactor);
        }
        self.next = Instant::now() + READY_AGE;
        let (live, jobs) = (self.live.clone(), jobs.clone());
        let panels: Vec<_> = panels.values().map(|panel| panel.window.id()).collect();
        std::thread::spawn(move || {
            crate::sys::dispatch::set_current_thread_user_interactive();
            autoreleasepool(|_| {
                let still = live.take(&panels).map(|image| Still { image, others: Vec::new() });
                let _ = jobs.send(Job::Taken(live.space, still.map(Arc::new)));
            });
        });
        Some(self)
    }

    /// Takes the next image, and shows it if there is a cover. None if it cannot.
    fn refresh(
        mut self,
        panels: &mut HashMap<SpaceId, Panel>,
        reactor: &actor::Sender<Event>,
    ) -> Option<Self> {
        let own: Vec<_> = panels.values().map(|panel| panel.window.id()).collect();
        let image = self.live.take(&own);
        let done = image.is_some_and(|image| {
            let shown = self.cover.is_none() || self.show(&image, panels);
            self.image = Some(image);
            shown
        });
        if !done {
            debug!(cover = ?self.cover, "no live image");
            if let Some(id) = self.cover {
                if let Some(panel) = panels.get_mut(&self.live.space) {
                    panel.hide();
                }
                reactor.send(Event::CoverDone(Done { id, shown: false, still: None }));
            }
            return None;
        }
        self.next = Instant::now() + LIVE_PAUSE;
        Some(self)
    }

    fn show(&self, image: &CGImage, panels: &mut HashMap<SpaceId, Panel>) -> bool {
        let Live { space, screen, scale, until, .. } = self.live;
        let shown = show(panels, space, screen, scale, image, until);
        if let Err(error) = &shown {
            warn!(?error, "failed to cover a new window");
        }
        shown.is_ok()
    }
}

impl Live {
    pub(super) fn opens(&self, window: &WindowServerInfo) -> bool {
        let size = window.frame.size;
        window.layer == 0
            && self.pids.contains(&window.pid)
            && !self.keep.contains(&window.id.as_u32())
            && size.width.min(size.height) >= SMALLEST
            && is_seen(window.frame, self.screen)
    }

    fn take(&self, panels: &[u32]) -> Option<CFRetained<CGImage>> {
        let mut windows = window_server::on_screen_windows(self.screen, LEVEL);
        windows.retain(|window| !panels.contains(&window.id));
        capture(&self.to_capture(&windows)?, self.screen, self.scale)
    }

    /// What is on screen but the windows being opened, front to back, if all may be captured.
    pub(super) fn to_capture(&self, windows: &[OnScreen]) -> Option<Vec<u32>> {
        let opening = |window: &&OnScreen| {
            window.layer == 0 && self.pids.contains(&window.pid) && !self.keep.contains(&window.id)
        };
        let windows = windows.iter().filter(|window| !opening(window));
        windows.map(|window| (!window.protected).then_some(window.id)).collect()
    }
}

/// Shows `image` on the panel of `space`, made again if the display changed.
fn show(
    panels: &mut HashMap<SpaceId, Panel>,
    space: SpaceId,
    screen: CGRect,
    scale: f64,
    image: &CGImage,
    until: Instant,
) -> Result<(), CgsWindowError> {
    let shown = panel(panels, space, screen, scale)?.show(image, until);
    if shown.is_err() {
        panels.remove(&space);
    }
    shown
}

fn panel(
    panels: &mut HashMap<SpaceId, Panel>,
    space: SpaceId,
    screen: CGRect,
    scale: f64,
) -> Result<&mut Panel, CgsWindowError> {
    let kept = panels.remove(&space).filter(|p| (p.frame, p.scale) == (screen, scale));
    let panel = kept.map_or_else(|| Panel::new(screen, scale), Ok)?;
    Ok(panels.entry(space).or_insert(panel))
}

fn others(windows: &[OnScreen], placed: &HashMap<u32, bool>) -> Vec<(u32, CGRect)> {
    let others = windows.iter().filter(|window| !placed.contains_key(&window.id));
    others.map(|window| (window.id, window.frame)).collect()
}

/// The desktop and the windows of the workspace left, front to back, if all may be captured.
pub(super) fn to_capture(windows: &[OnScreen], placed: &HashMap<u32, bool>) -> Option<Vec<u32>> {
    let windows = windows.iter().filter(|window| placed.get(&window.id) != Some(&false));
    windows.map(|window| (!window.protected).then_some(window.id)).collect()
}

fn capture(ids: &[u32], screen: CGRect, scale: f64) -> Option<CFRetained<CGImage>> {
    // Ignores the clip shape, at the best resolution, with the edge macOS draws on windows.
    const OPTIONS: u32 = (1 << 11) | (1 << 8) | 1;
    let images = unsafe {
        let count = ids.len() as i32;
        let images = SLSHWCaptureWindowList(*G_CONNECTION, ids.as_ptr(), count, OPTIONS);
        CFRetained::from_raw(NonNull::new(images)?)
    };
    let image = images.get(0)?;
    let size = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
    if !is_whole_display(size, screen, scale) {
        debug!(?size, display = ?screen.size, scale, "the image is not of the whole display");
        return None;
    }
    Some(image)
}

/// A window that reaches past the display makes the image larger.
pub(super) fn is_whole_display(image: (usize, usize), display: CGRect, scale: f64) -> bool {
    let size = display.size;
    (image.0 as f64, image.1 as f64) == (size.width * scale, size.height * scale)
}

/// A WindowServer window, not an AppKit one: it cannot take the keyboard, and needs no main
/// thread. Kept while hidden, as a new one takes up to 14 ms.
struct Panel {
    // The surface must be detached before its window drops.
    surface: WindowSurface,
    window: CgsWindow,
    root: Retained<CALayer>,
    frame: CGRect,
    scale: f64,
    /// What it shows once on screen.
    image: Option<CFRetained<CGImage>>,
    /// When it has to go at the latest, while it is on screen.
    until: Option<Instant>,
}

impl Panel {
    fn new(frame: CGRect, scale: f64) -> Result<Self, CgsWindowError> {
        // It ignores the mouse.
        let window = CgsWindow::new_compositor(frame, 0.)?;
        window.set_resolution(scale)?;
        window.set_level(LEVEL)?;
        window.set_tags(SLSWindowTags::DISABLE_SHADOW.bits())?;
        let bounds = CGRect::new(CGPoint::ZERO, frame.size);
        let root = CALayer::layer();
        root.setFrame(bounds);
        root.setContentsScale(scale);
        let surface = WindowSurface::new_scaled(window.id(), bounds, &root, scale)?;
        Ok(Self { surface, window, root, frame, scale, image: None, until: None })
    }

    fn load(&mut self, image: &CGImage) -> Result<(), CgsWindowError> {
        if self.image.as_deref().is_some_and(|loaded| std::ptr::eq(loaded, image)) {
            return Ok(());
        }
        if let Some(space) = CGImage::color_space(Some(image)) {
            self.surface.set_color_space(&space)?;
        }
        self.set_contents(Some(image.as_ref()));
        self.image = Some(image.retain());
        Ok(())
    }

    fn show(&mut self, image: &CGImage, until: Instant) -> Result<(), CgsWindowError> {
        self.load(image)?;
        self.window.order_above(None)?;
        self.until = Some(until);
        Ok(())
    }

    fn hide(&mut self) {
        if self.until.take().is_some() {
            let _ = self.window.order_out();
        }
        if self.image.take().is_some() {
            self.set_contents(None);
        }
    }

    fn set_contents(&self, contents: Option<&AnyObject>) {
        with_disabled_actions(|| unsafe { self.root.setContents(contents) });
        self.surface.flush();
    }
}
