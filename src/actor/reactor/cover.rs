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
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::CGImage;
use objc2_quartz_core::CALayer;
use tracing::{debug, warn};

use super::animation::is_in_place;
use super::managers::HeldParks;
use super::parking_occluders::COVER_LEVEL as STRIP_LEVEL;
use super::{Event, Reactor, WindowId};
use crate::actor;
use crate::common::collections::HashMap;
use crate::model::virtual_workspace::VirtualWorkspaceId;
use crate::sys::geometry::{CGRectExt, SameAs};
use crate::sys::screen::SpaceId;
use crate::sys::skylight::{SLSHWCaptureWindowList, SLSWindowTags};
use crate::sys::window_server::{self, OnScreen, WindowServerId};

/// Just below the Dock and the menu bar, which stay as they are during a switch.
const LEVEL: i32 = 19;
/// A capture takes 12 to 50 ms. The parks do not wait longer for it.
const CAPTURE_LIMIT: Duration = Duration::from_millis(100);
const COVER_LIMIT: Duration = Duration::from_secs(1);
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
    limit: Instant,
}

impl Cover {
    pub(super) fn due(&self) -> Instant {
        let over = self.shown.zip(self.gone);
        let over = over.map(|(shown, gone)| (shown + self.settle).max(gone + HeldParks::LANDING));
        over.map_or(self.limit, |over| over.min(self.limit))
    }

    fn log_end(&self, why: &str) {
        let ms = (Instant::now() + COVER_LIMIT).saturating_duration_since(self.limit).as_millis();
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
        /// Every window that Rift places there, and whether it is on the workspace left.
        placed: HashMap<u32, bool>,
    },
    Hide(SpaceId),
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
}

impl Covers {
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

    pub(super) fn hide_all(&mut self, why: &str) {
        for space in self.up.keys().copied().collect::<Vec<_>>() {
            self.hide(space, why);
        }
    }
}

impl Reactor {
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
            let cover = Cover { id, new, old, shown, gone, settle, limit };
            if let Some(replaced) = covers.up.insert(space, cover) {
                replaced.log_end("next switch");
            }
        }
        covers.send(Job::Switch {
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
                    let frame = window_server::get_window_frame(id).zip(screen);
                    let seen = frame.map(|(frame, screen)| frame.intersection(&screen).size);
                    answered(&id)
                        && seen.is_none_or(|seen| {
                            seen.width <= PARKED_STRIP || seen.height <= PARKED_STRIP
                        })
                });
            cover.shown = shown.then(|| cover.shown.unwrap_or(now));
            cover.gone = gone.then(|| cover.gone.unwrap_or(now));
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
pub(super) fn run(jobs: mpsc::Receiver<Job>, reactor: actor::Sender<Event>) {
    let mut panels: HashMap<SpaceId, Panel> = HashMap::default();
    while let Ok(job) = next_job(&jobs, panels.values().filter_map(|panel| panel.until).min()) {
        autoreleasepool(|_| {
            let now = Instant::now();
            for panel in panels.values_mut().filter(|panel| panel.until.is_some_and(|at| at <= now))
            {
                panel.hide();
            }
            match job {
                None => {}
                Some(Job::Hide(space)) => {
                    if let Some(panel) = panels.get_mut(&space) {
                        panel.hide();
                    }
                }
                Some(Job::Switch { id, space, screen, scale, until, show, capture, placed }) => {
                    let windows = window_server::on_screen_windows(screen, LEVEL);
                    let (own, windows): (Vec<_>, Vec<_>) =
                        windows.into_iter().partition(|window| window.own);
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
                        let kept = panels.remove(&space);
                        let kept = kept.filter(|p| (p.frame, p.scale) == (screen, scale));
                        let panel = kept.map_or_else(|| Panel::new(screen, scale), Ok);
                        let shown = panel.and_then(|mut panel| {
                            panel.show(&show.image, until)?;
                            panels.insert(space, panel);
                            Ok(())
                        });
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
                        self::capture(&ids, screen, scale).ok_or("failed")
                    });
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
    // Ignores the clip shape, at the best resolution.
    const OPTIONS: u32 = (1 << 11) | (1 << 8);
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
        Ok(Self { surface, window, root, frame, scale, until: None })
    }

    fn show(&mut self, image: &CGImage, until: Instant) -> Result<(), CgsWindowError> {
        if let Some(space) = CGImage::color_space(Some(image)) {
            self.surface.set_color_space(&space)?;
        }
        self.set_contents(Some(image.as_ref()));
        self.window.order_above(None)?;
        self.until = Some(until);
        Ok(())
    }

    fn hide(&mut self) {
        if self.until.take().is_some() {
            let _ = self.window.order_out();
            self.set_contents(None);
        }
    }

    fn set_contents(&self, contents: Option<&AnyObject>) {
        with_disabled_actions(|| unsafe { self.root.setContents(contents) });
        self.surface.flush();
    }
}
