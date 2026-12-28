//! Plays random user actions against the reactor and a small simulated macOS, whose threads
//! report late and in any order, then checks what the user sees: focus, order, places.
//! `RIFT_SEQUENCES=<seeds>` plays more of them.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use test_log::test;

use super::super::managers::HeldParks;
use super::*;
use crate::actor::{input, window_notify};
use crate::common::config::{AppWorkspaceRule, LayoutSettings, VirtualWorkspaceSettings};
use crate::sys::window_server::Prime;

const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 0. },
    size: CGSize { width: 1000., height: 1000. },
};
const WORKSPACES: usize = 3;
// Above any real process id. The second app raises its window once it is key, as Electron can.
const FIRST_PID: pid_t = 200_001;
const SELF_RAISER: pid_t = FIRST_PID + 1;
// Threads that send events, besides the one of each app.
const WM: pid_t = -1;
const NOTIFY: pid_t = -2;

/// Numbers pick among what exists when the action is played, so that dropping others works.
#[derive(Clone, Copy, Debug)]
enum Action {
    Hover(usize),
    Click(usize),
    /// Focus a window outside Rift, as with Cmd+Tab, wherever the pointer is.
    Activate(usize),
    Next,
    Prev,
    Switch(usize),
    Move(usize),
    ToggleFloat,
    Layout(LayoutMode),
    /// A window that floats or not, of a new app (0) or of one that runs.
    Open(bool, usize),
    Close(usize),
}
use Action::*;

#[derive(Clone, Copy, Debug)]
struct Step {
    action: Action,
    /// The next action comes before macOS reports the effects of this one.
    late: bool,
    salt: u32,
}

struct Rng(u32);

impl Rng {
    fn below(&mut self, count: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize % count
    }

    fn step(&mut self) -> Step {
        let action = match self.below(21) {
            0..=5 => Hover(self.below(8)),
            6 => Click(self.below(8)),
            7..=8 => Next,
            9 => Prev,
            10..=12 => Switch(self.below(WORKSPACES)),
            13 => Move(self.below(WORKSPACES)),
            14 => ToggleFloat,
            15 if self.below(2) == 0 => Layout(LayoutMode::Floating),
            15 => Layout(LayoutMode::MasterStack),
            16..=18 => Open(self.below(2) == 0, self.below(4)),
            19 => Activate(self.below(8)),
            _ => Close(self.below(8)),
        };
        Step { action, late: self.below(4) == 0, salt: self.0 }
    }
}

/// What the user left on a workspace: focused window, windows front to back, their frames.
type Left = (WindowId, Vec<WindowId>, Vec<CGRect>);

struct Sim {
    reactor: Reactor,
    frames: Apps,
    requests: BTreeMap<pid_t, actor::Receiver<Request>>,
    notify: actor::Receiver<window_notify::Request>,
    verify: Option<(SpaceId, focus::FocusAuthority)>,
    /// Not delivered yet, with their thread.
    events: Vec<(pid_t, Event)>,
    /// Front to back, windows of hidden workspaces included.
    order: Vec<WindowId>,
    front: Option<pid_t>,
    key: Option<WindowId>,
    main: BTreeMap<pid_t, WindowId>,
    raising: Option<WindowId>,
    raised: Option<WindowId>,
    /// What Rift raised or, if true, activated, and how long until the order shows it.
    landings: Vec<(usize, WindowId, bool)>,
    /// The key window as the order shows it: other apps raise their windows right behind.
    placed_key: Option<WindowId>,
    /// The apps as they were active, latest first.
    recent: Vec<pid_t>,
    input: actor::Receiver<input::Request>,
    /// What the input thread runs before a key such as Cmd+Q.
    prime: Option<Prime>,
    primes: usize,
    /// Whether a tile was seen over a float, even for a moment.
    exposed: bool,
    /// Its app acknowledges a raise but does nothing.
    stuck: Option<WindowId>,
    /// It has yet to look at what Rift asks.
    asleep: Option<pid_t>,
    /// Gone to another Space. Its app may no longer list it, but Rift must not take it for closed.
    away: Option<WindowId>,
    /// How often Rift found nothing new after 10 ms.
    waits: usize,
    workspace: BTreeMap<WindowId, usize>,
    /// Whether each window floats when its workspace tiles the others.
    floating: BTreeMap<WindowId, bool>,
    /// Windows a rule floats: made tiled by hand, they can float again when it is applied again.
    ruled: BTreeSet<WindowId>,
    active: usize,
    left: BTreeMap<usize, Left>,
    settled: bool,
    /// macOS moved the focus by itself while Rift had yet to hear of it.
    race: bool,
    opened: u32,
    rng: Rng,
    covers_lost: usize,
    /// How many windows Rift asked to focus or raise during the current action.
    asked: usize,
    /// Every window that got the keyboard, even for a moment.
    keys: Vec<WindowId>,
}

impl Sim {
    /// A reactor that has yet to hear of any display or app.
    fn reactor() -> (Reactor, actor::Receiver<window_notify::Request>) {
        let mode = LayoutMode::MasterStack;
        let rule = AppWorkspaceRule {
            is_resizable: Some(false),
            floating: Some(true),
            ..Default::default()
        };
        let mut reactor = Reactor::new_for_test(LayoutEngine::new(
            &VirtualWorkspaceSettings {
                default_workspace_count: WORKSPACES,
                app_rules: vec![rule],
                ..Default::default()
            },
            &LayoutSettings { mode, ..Default::default() },
        ));
        reactor.config.settings.focus_follows_mouse = true;
        reactor.config.settings.auto_switch_workspace_on_activation = false;
        window_server::TEST_DESKTOP_FOCUS_SUCCEEDS.set(true);
        window_server::TEST_WINDOW_AT_POINT.set(None);
        let (tx, notify) = actor::channel();
        reactor.window_notify_tx = Some(tx);
        (reactor, notify)
    }

    fn new() -> Sim {
        let (mut reactor, notify) = Sim::reactor();
        let (tx, input) = actor::channel();
        reactor.channels.input_tx = Some(tx);
        reactor.handle_event(space_state_event(vec![SCREEN], vec![Some(SpaceId::new(1))]));
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.take();
        Sim {
            reactor,
            frames: Apps::new(),
            requests: BTreeMap::new(),
            notify,
            verify: None,
            events: Vec::new(),
            order: Vec::new(),
            front: None,
            key: None,
            main: BTreeMap::new(),
            raising: None,
            raised: None,
            landings: Vec::new(),
            placed_key: None,
            recent: Vec::new(),
            input,
            prime: None,
            primes: 0,
            exposed: false,
            stuck: None,
            asleep: None,
            away: None,
            waits: 0,
            workspace: BTreeMap::new(),
            floating: BTreeMap::new(),
            ruled: BTreeSet::new(),
            active: 0,
            left: BTreeMap::new(),
            settled: true,
            race: false,
            opened: 0,
            rng: Rng(1),
            covers_lost: 0,
            asked: 0,
            keys: Vec::new(),
        }
    }

    fn frame(&self, window: WindowId) -> CGRect { self.frames.windows[&window].frame }

    fn floats(&self, window: WindowId) -> bool {
        self.reactor.layout_manager.layout_engine.is_window_floating(window)
    }

    /// The windows of the active workspace, front to back.
    fn shown(&self) -> Vec<WindowId> {
        self.order.iter().copied().filter(|w| self.workspace[w] == self.active).collect()
    }

    /// The windows in front of part of `window`.
    fn above(&self, window: WindowId) -> Vec<WindowId> {
        let frame = self.frame(window);
        let front = self.shown().into_iter().take_while(|&w| w != window);
        front.filter(|&w| focus::overlaps(&self.frame(w), &frame)).collect()
    }

    fn covered_by_other_app(&self, window: WindowId) -> bool {
        self.above(window).iter().any(|w| w.pid != window.pid)
    }

    /// No tile is in front of a float, except one with the keyboard whose app raises it again
    /// each time it gets it: macOS allows no better.
    fn may_stay_in_front(&self, tile: WindowId) -> bool {
        self.key == Some(tile) && tile.pid == SELF_RAISER
    }

    fn key_tile_over(&self, float: WindowId) -> bool {
        self.above(float).into_iter().any(|w| !self.floats(w) && self.may_stay_in_front(w))
    }

    /// The windows shown, as if the tile that may stay in front was below the floats.
    fn ruled_order(&self) -> Vec<WindowId> {
        let mut shown = self.shown();
        if let Some(front) = shown.first().copied().filter(|&w| !self.floats(w))
            && self.may_stay_in_front(front)
        {
            let floats = shown.iter().filter(|&&w| self.floats(w)).count();
            shown[..=floats].rotate_left(1);
        }
        shown
    }

    /// Whether the pointer can reach `window`.
    fn reachable(&self, window: WindowId) -> bool {
        let (frame, above) = (self.frame(window), self.above(window));
        let inside = |step: i32| (f64::from(step) + 0.5) / 20.;
        (0..400).any(|i| {
            let x = frame.origin.x + frame.size.width * inside(i % 20);
            let y = frame.origin.y + frame.size.height * inside(i / 20);
            let point = CGPoint::new(x, y);
            SCREEN.contains(point) && above.iter().all(|&w| !self.frame(w).contains(point))
        })
    }

    fn send(&mut self, thread: pid_t, event: Event) { self.events.push((thread, event)); }

    /// As the focus resolver of `window_notify`, which only sees the front window of an app.
    fn sample(&mut self) {
        let (space, now) = (SpaceId::new(1), Instant::now());
        let window = self.order.iter().copied().find(|w| Some(w.pid) == self.front);
        self.verify = self.verify.take().filter(|(_, authority)| authority.is_current());
        if let Some((space, authority)) = &self.verify {
            let event = Event::FocusVerified(authority.generation, *space, window, now);
            self.send(NOTIFY, event);
        } else if let Some(window) = window {
            self.send(NOTIFY, Event::WindowServerFocusChanged(window, space, Some(now)));
        }
    }

    fn reorder(&mut self) {
        let ids = self.order.iter().map(|w| w.idx.get()).collect();
        window_server::set_space_window_list_for_connection_override(Some(ids));
        window_server::TEST_ACTIVE_APP.set(self.front);
        let shown = self.shown();
        self.exposed |= shown.iter().any(|&float| {
            self.floating[&float] && self.above(float).iter().any(|w| !self.floating[w])
        });
        self.reactor.native_focus_for_removal =
            self.order.iter().copied().find(|w| Some(w.pid) == self.front);
    }

    fn raise(&mut self, window: WindowId) {
        self.order.retain(|&w| w != window);
        self.order.insert(0, window);
        self.reorder();
        self.send(NOTIFY, Event::WindowServerReordered(WindowServerId::new(window.idx.get())));
        self.sample();
    }

    fn make_key(&mut self, window: WindowId, raise: bool) {
        let pid = window.pid;
        if raise {
            // An app does what it was asked in order.
            let earlier: Vec<_> = self.landings.extract_if(.., |l| l.1.pid == pid).collect();
            earlier.into_iter().for_each(|landing| self.land(landing));
        }
        let previous = self.front.replace(pid);
        self.recent.retain(|&other| other != pid);
        self.recent.insert(0, pid);
        let main = self.main.insert(pid, window);
        self.key = Some(window);
        self.keys.push(window);
        self.placed_key = Some(window);
        if raise {
            self.raise(window);
        } else if pid == SELF_RAISER && self.covered_by_other_app(window) {
            self.raising = Some(window);
        }
        self.reorder();
        if previous != Some(pid) {
            self.send(WM, Event::ApplicationGloballyActivated(pid));
            if let Some(previous) = previous {
                self.send(WM, Event::ApplicationGloballyDeactivated(previous));
                self.send(previous, Event::ApplicationDeactivated(previous));
            }
            self.sample();
        }
        if main != Some(window) {
            self.send(pid, Event::ApplicationMainWindowChanged(pid, Some(window), Quiet::No));
        }
    }

    /// The order only shows a raise some time after the call returned, never sooner than an
    /// earlier one of the same app.
    fn land_later(&mut self, window: WindowId, activated: bool) {
        let same_app = self.landings.iter().filter(|l| l.1.pid == window.pid).map(|l| l.0);
        let wait = same_app.max().unwrap_or(0).max(1 + self.rng.below(12));
        self.landings.push((wait, window, activated));
    }

    fn land(&mut self, (_, window, activated): (usize, WindowId, bool)) {
        let active = self.front == Some(window.pid);
        // An app that is no longer active by then does not come in front at all.
        if !self.order.contains(&window) || activated && !active {
            return;
        }
        self.raise(window);
        if activated {
            self.placed_key = Some(window);
        }
        let key = self.placed_key.filter(|_| !active);
        if let Some(at) = self.order.iter().position(|&w| Some(w) == key) {
            self.order[..=at].rotate_left(1);
            self.reorder();
        }
        // macOS does not always tell.
        if self.rng.below(4) == 0 {
            let id = WindowServerId::new(window.idx.get());
            self.events
                .retain(|(_, e)| !matches!(e, Event::WindowServerReordered(w) if *w == id));
        }
    }

    /// Focus `window` for Rift, which puts it in front later.
    fn activate(&mut self, window: WindowId) {
        let (raising, placed_key) = (self.raising, self.placed_key);
        self.make_key(window, false);
        (self.raising, self.placed_key) = (raising, placed_key);
        self.land_later(window, true);
    }

    /// Do what Rift asked for. The events that follow wait.
    fn obey(&mut self) {
        if !window_server::TEST_DESKTOP_FOCUS_DISPLAYS.take().is_empty() {
            // Finder, which Rift does not know here.
            self.key = None;
            if let Some(previous) = self.front.replace(FIRST_PID - 1) {
                self.send(WM, Event::ApplicationGloballyActivated(FIRST_PID - 1));
                self.send(WM, Event::ApplicationGloballyDeactivated(previous));
                self.send(previous, Event::ApplicationDeactivated(previous));
            }
            self.reorder();
        }
        while let Ok((_, request)) = self.notify.try_recv() {
            if let VerifyFocus(space, authority) = request {
                self.verify = Some((space, authority));
                self.sample();
            }
        }
        while let Ok((_, request)) = self.input.try_recv() {
            if let input::Request::SetPrime(prime) = request {
                self.prime = prime;
            }
        }
        let mut requests = Vec::new();
        let asleep = self.asleep;
        for (&pid, rx) in self.requests.iter_mut().filter(|(pid, _)| Some(**pid) != asleep) {
            requests.extend(std::iter::from_fn(|| Some((pid, rx.try_recv().ok()?.1))));
        }
        for (pid, request) in requests {
            self.asked += match &request {
                Request::Focus(..) => 1,
                Request::Stack(windows, _) => windows.len(),
                _ => 0,
            };
            match request {
                Request::Focus(window, authority, mode) if authority.is_current() => {
                    use focus::{FocusExecution, FocusMode};
                    let result = match mode {
                        _ if !self.order.contains(&window) => FocusExecution::Missing,
                        FocusMode::AlreadyFocused => FocusExecution::AlreadyFocused,
                        _ if !authority.try_issue() => FocusExecution::Cancelled,
                        // Neither changes the order, as measured on macOS 27.
                        FocusMode::NativeInPlace | FocusMode::NativeFirst => {
                            self.make_key(window, false);
                            FocusExecution::NativeOnly
                        }
                        FocusMode::Raise => {
                            self.activate(window);
                            FocusExecution::Issued
                        }
                    };
                    self.send(pid, Event::FocusExecuted(window, authority.generation, result));
                }
                Request::Stack(windows, authority) => {
                    for window in windows {
                        if self.order.contains(&window)
                            && authority.try_issue()
                            && self.stuck != Some(window)
                        {
                            self.land_later(window, false);
                        }
                    }
                    if authority.is_current() {
                        self.send(pid, Event::StackFinished(authority.generation));
                    }
                }
                Request::ApplicationGloballyActivated(pid) => {
                    self.send(pid, Event::ApplicationActivated(pid, Quiet::No));
                }
                Request::RefreshWindowInventory(token) => {
                    let windows = self.order.iter().chain(&self.away).copied();
                    let known_visible = windows.filter(|w| w.pid == pid).collect();
                    self.send(pid, Event::WindowsDiscovered {
                        pid,
                        token,
                        successful: true,
                        new: vec![],
                        known_visible,
                    });
                }
                Request::Focus(..) | Request::Terminate => {}
                request => {
                    for event in self.frames.simulate_events_for_requests(vec![request]) {
                        self.send(pid, event);
                    }
                    self.show_frames();
                }
            }
        }
    }

    /// Have WindowServer report the frames that the apps applied.
    fn show_frames(&self) {
        for (window, state) in &self.frames.windows {
            let id = WindowServerId::new(window.idx.get());
            window_server::set_window_frame_override(id, Some(state.frame));
        }
    }

    /// Deliver everything, then again each time Rift waits for.
    fn settle(&mut self) -> Result<(), String> {
        for _ in 0..100 {
            self.deliver()?;
            let focus = &self.reactor.focus;
            let Some(at) = focus.recheck_at.or(focus.unsettled_at) else { return Ok(()) };
            self.reactor.expire_focus(at);
        }
        Err("R0 Rift never stops waiting".into())
    }

    /// Deliver everything at once. Events only keep their order within a thread.
    fn deliver(&mut self) -> Result<(), String> {
        for _ in 0..5000 {
            self.obey();
            for landing in &mut self.landings {
                landing.0 -= usize::from(landing.0 > 0);
            }
            let next = (0..self.landings.len()).min_by_key(|&at| self.landings[at].0);
            if let Some(at) =
                next.filter(|&at| self.landings[at].0 == 0 || self.events.is_empty())
            {
                let landing = self.landings.remove(at);
                self.land(landing);
            } else if !self.events.is_empty() {
                let picked = self.rng.below(self.events.len());
                let thread = self.events[picked].0;
                let first = self.events.iter().position(|e| e.0 == thread).unwrap();
                let (_, event) = self.events.remove(first);
                self.reactor.handle_loop_event(event);
            } else if let Some(window) = self.raising.take() {
                // Another app that came forward meanwhile stays in front.
                if self.order.contains(&window) && self.front == Some(window.pid) {
                    self.raised = Some(window);
                    self.raise(window);
                }
            } else if let Some(at) = self.reactor.focus.stack_check() {
                self.waits += 1;
                self.reactor.expire_focus(at);
            } else {
                return Ok(());
            }
        }
        Err("R0 Rift and macOS never settle".into())
    }

    /// Run into every deadline and hold, as when the user pauses.
    fn pause(&mut self) -> Result<(), String> {
        self.reactor.release_parks(Instant::now() + Duration::from_secs(2));
        self.settle()?;
        self.reactor.expire_focus(Instant::now() + Duration::from_secs(2));
        self.settle()?;
        // Stands for time passing, not for a click.
        let resting_at = self.reactor.focus.resting_at;
        self.reactor.handle_event(Event::FocusInput);
        self.reactor.focus.resting_at = resting_at;
        self.reactor.focus.input_at = None;
        self.reactor.focus.raised_at = None;
        let long_ago = Instant::now().checked_sub(Duration::from_secs(60));
        self.reactor.main_window_tracker.frontmost_since = long_ago;
        for &window in &self.order {
            self.reactor.windows.note_opened(window, long_ago.unwrap());
        }
        Ok(())
    }

    /// The pointer moves by `distance` and is over `window`.
    fn nudge(&mut self, window: WindowId, distance: f64) {
        let mut point = window_server::current_cursor_location().unwrap();
        point.x += distance;
        let id = WindowServerId::new(window.idx.get());
        window_server::set_cursor_location_override(Some(point));
        window_server::TEST_WINDOW_AT_POINT.set(Some(id));
        self.reactor.handle_loop_event(Event::MouseMoved(id));
    }

    fn hover(&mut self, window: WindowId) {
        let id = WindowServerId::new(window.idx.get());
        let mut point = self.frame(window).mid();
        // Always a real move, even inside the same window.
        if window_server::current_cursor_location().is_ok_and(|at| (at.x - point.x).abs() < 20.) {
            point.x += 40.;
        }
        window_server::set_cursor_location_override(Some(point));
        window_server::TEST_WINDOW_AT_POINT.set(Some(id));
        self.reactor.handle_loop_event(Event::MouseMoved(id));
        self.reactor.handle_loop_event(Event::MouseMoved(id));
    }

    fn command(&mut self, command: LayoutCommand) {
        self.reactor.handle_loop_event(Event::Command(Command::Layout(command)));
    }

    fn open(&mut self, floating: bool, app: usize) -> WindowId {
        let running: Vec<_> = self.requests.keys().copied().collect();
        let new = app == 0 || running.is_empty();
        let pid = if new {
            FIRST_PID + running.len() as pid_t
        } else {
            running[app % running.len()]
        };
        self.opened += 1;
        let window = WindowId::new(pid, self.opened);
        let id = WindowServerId::new(self.opened);
        let offset = f64::from(self.opened % 6) * 70.;
        let size = if floating { 350. } else { 600. };
        let frame =
            CGRect::new(CGPoint::new(100. + offset, 150. + offset), CGSize::new(size, size));
        let mut info = make_window_info(frame, Some(id), "Window", None);
        info.is_resizable = !floating;
        let server = WindowServerInfo {
            id,
            pid,
            layer: 0,
            frame,
            min_frame: CGSize::ZERO,
            max_frame: CGSize::ZERO,
            attributes: Default::default(),
        };
        window_server::set_window_spaces_override(id, Some(vec![1]));
        window_server::set_window_ordered_in_override(id, Some(true));
        self.frames.windows.insert(window, TestWindowState { frame, ..Default::default() });
        self.show_frames();
        self.workspace.insert(window, self.active);
        self.floating.insert(window, floating);
        if floating {
            self.ruled.insert(window);
        }
        // Before the app reports it, or the made-up owner in tests would refuse the window.
        window_server_appeared(&mut self.reactor, id, SpaceId::new(1), SpaceEventKind::User);
        if new {
            let (tx, rx) = actor::channel();
            self.requests.insert(pid, rx);
            self.main.insert(pid, window);
            self.send(pid, Event::ApplicationLaunched {
                pid,
                info: AppInfo {
                    bundle_id: Some(format!("com.testapp{pid}")),
                    localized_name: Some(format!("TestApp{pid}")),
                },
                handle: AppThreadHandle::new_for_test(tx),
                is_frontmost: true,
                main_window: Some(window),
                visible_windows: vec![(window, info)],
                window_server_info: vec![server],
            });
        } else {
            self.send(pid, Event::WindowCreated(window, info, Some(server), None));
        }
        self.make_key(window, true);
        window
    }

    /// Rift starts again and hears of the display, the apps and the focus in any order.
    fn restart(&mut self) {
        self.events.clear();
        (self.reactor, self.notify) = Sim::reactor();
        self.reorder();
        const SPACES: pid_t = -3;
        self.send(SPACES, space_state_event(vec![SCREEN], vec![Some(SpaceId::new(1))]));
        for pid in self.requests.keys().copied().collect::<Vec<_>>() {
            let (tx, rx) = actor::channel();
            self.requests.insert(pid, rx);
            let windows = self.order.iter().copied().filter(|w| w.pid == pid);
            let (visible_windows, window_server_info) = windows
                .map(|window| {
                    let (id, frame) = (WindowServerId::new(window.idx.get()), self.frame(window));
                    let mut info = make_window_info(frame, Some(id), "Window", None);
                    info.is_resizable = !self.floating[&window];
                    let zero = CGSize::ZERO;
                    ((window, info), WindowServerInfo {
                        id,
                        pid,
                        layer: 0,
                        frame,
                        min_frame: zero,
                        max_frame: zero,
                        attributes: Default::default(),
                    })
                })
                .unzip();
            self.send(pid, Event::ApplicationLaunched {
                pid,
                info: AppInfo {
                    bundle_id: Some(format!("com.testapp{pid}")),
                    localized_name: Some(format!("TestApp{pid}")),
                },
                handle: AppThreadHandle::new_for_test(tx),
                is_frontmost: self.front == Some(pid),
                main_window: self.main.get(&pid).copied(),
                visible_windows,
                window_server_info,
            });
        }
        self.send(WM, Event::ApplicationGloballyActivated(self.front.unwrap()));
        self.sample();
    }

    /// Make `next` active without its windows, then `current` again.
    fn run_prime(&mut self, prime: Prime) {
        let Prime { next, current, .. } = prime;
        if self.front != Some(current) {
            return;
        }
        self.primes += 1;
        self.reactor.handle_loop_event(Event::Priming(prime));
        let window = self.order.iter().copied().find(|w| w.pid == next).unwrap();
        self.send(WM, Event::ApplicationGloballyActivated(next));
        self.send(WM, Event::ApplicationGloballyDeactivated(current));
        if self.rng.below(2) == 0 {
            let (space, now) = (SpaceId::new(1), Some(Instant::now()));
            self.send(NOTIFY, Event::WindowServerFocusChanged(window, space, now));
            self.send(current, Event::ApplicationDeactivated(current));
        }
        self.send(WM, Event::ApplicationGloballyActivated(current));
        self.send(WM, Event::ApplicationGloballyDeactivated(next));
        self.sample();
        self.recent.retain(|&pid| pid != next);
        self.recent.insert(1, next);
    }

    /// Cmd+Q, or what closes the only window: the input thread acts before the app.
    fn shortcut(&mut self) {
        self.obey();
        if let Some(prime) = self.prime.take() {
            self.run_prime(prime);
        }
        self.reactor.handle_loop_event(Event::ShortcutInput);
    }

    /// The active app is gone: macOS activates the previous one, which raises its window.
    fn quit(&mut self) {
        let pid = self.front.unwrap();
        self.recent.retain(|&other| other != pid);
        let next = self.recent.first().and_then(|previous| self.main.get(previous)).copied();
        let windows: Vec<_> = self.order.iter().copied().filter(|w| w.pid == pid).collect();
        for &window in &windows {
            self.close(window, next.filter(|_| Some(&window) == windows.last()));
        }
        // The last to close is not always the one with the keyboard.
        if let Some(next) = next.filter(|_| self.front == Some(pid)) {
            self.make_key(next, true);
        }
        self.send(pid, Event::ApplicationThreadTerminated(pid));
    }

    /// `activated` is the window of another app that macOS brings forward if its app has no other.
    fn close(&mut self, window: WindowId, activated: Option<WindowId>) {
        let id = WindowServerId::new(window.idx.get());
        window_server::set_window_ordered_in_override(id, Some(false));
        self.order.retain(|&w| w != window);
        self.reorder();
        let source = super::super::WindowInvalidationSource::AxDestroyedNotification;
        self.send(window.pid, Event::WindowInvalidated(window, source));
        self.send(NOTIFY, Event::WindowClosed(id));
        let next = self.order.iter().copied().find(|w| w.pid == window.pid);
        if self.main.get(&window.pid) == Some(&window) {
            self.main.remove(&window.pid);
            if next.is_none() {
                let event = Event::ApplicationMainWindowChanged(window.pid, None, Quiet::No);
                self.send(window.pid, event);
            }
        }
        if self.key == Some(window) {
            self.key = None;
            // macOS stays in the app, even for a window on a hidden workspace.
            if let Some(next) = next {
                self.make_key(next, false);
            } else if let Some(next) = activated {
                self.make_key(next, true);
            }
        }
        self.sample();
    }

    fn play(&mut self, step: Step) -> Result<(), String> {
        self.rng = Rng(step.salt | 1);
        self.raised = None;
        self.asked = 0;
        let (before, key, settled) = (self.shown(), self.key, self.settled);
        let in_front = before.iter().any(|&w| self.floats(w) && self.key_tile_over(w));
        let pick = |n: usize| (!before.is_empty()).then(|| before[n % before.len()]);
        let focused = self.reactor.layout_manager.layout_engine.focused_window();
        let focused = focused.filter(|w| before.contains(w));
        // The window that must end with the focus, unless any on the workspace will do.
        let mut target = None;
        let mut refused = false;
        let mut covers = Vec::new();
        match step.action {
            Hover(n) | Click(n) => {
                let Some(window) = pick(n).filter(|&w| self.reachable(w)) else { return Ok(()) };
                refused = matches!(step.action, Hover(_))
                    && window.pid == SELF_RAISER
                    && self.reactor.would_raise_itself(window, SpaceId::new(1));
                target = if refused { key } else { Some(window) };
                covers = self.above(window);
                self.hover(window);
                if matches!(step.action, Click(_)) {
                    self.reactor.handle_loop_event(Event::FocusInput);
                    self.make_key(window, true);
                    let up = Event::MouseUp(crate::actor::drag::MouseButton::Left);
                    self.reactor.handle_loop_event(up);
                }
            }
            Activate(n) => {
                let Some(window) = pick(n).filter(|&w| Some(w) != key) else { return Ok(()) };
                target = Some(window);
                self.reactor.handle_loop_event(Event::FocusInput);
                self.make_key(window, true);
            }
            Next | Prev | ToggleFloat | Move(_) if focused.is_none() => return Ok(()),
            Next | Prev => {
                self.command(if matches!(step.action, Next) {
                    LayoutCommand::NextWindow
                } else {
                    LayoutCommand::PrevWindow
                });
                target = self.reactor.layout_manager.layout_engine.focused_window();
            }
            ToggleFloat => {
                let engine = &self.reactor.layout_manager.layout_engine;
                if engine.active_layout_mode_at(SpaceId::new(1)) != LayoutMode::Floating {
                    let window = focused.unwrap();
                    self.floating.insert(window, !self.floats(window));
                }
                self.command(LayoutCommand::ToggleWindowFloating);
                target = focused;
            }
            Switch(to) | Move(to) if to == self.active => return Ok(()),
            Switch(to) => {
                if step.salt % 2 == 0 {
                    keep_contents(self);
                }
                self.left.remove(&self.active);
                if let Some(key) = key.filter(|key| settled && before.contains(key)) {
                    let frames = before.iter().map(|&w| self.frame(w)).collect();
                    self.left.insert(self.active, (key, before.clone(), frames));
                }
                self.active = to;
                self.command(LayoutCommand::SwitchToWorkspace(to));
                target = self.left.get(&to).map(|left| left.0);
            }
            Move(to) => {
                self.workspace.insert(focused.unwrap(), to);
                self.left.remove(&to);
                self.command(LayoutCommand::MoveWindowToWorkspace {
                    workspace: WorkspaceSelector::Index(to),
                    follow: false,
                    window_id: None,
                });
            }
            Layout(mode) => {
                let coming = self.reactor.focus.pending().map(|intent| intent.window);
                self.command(LayoutCommand::SetWorkspaceLayout { workspace: None, mode });
                target = coming.or(key).filter(|key| before.contains(key));
            }
            Open(floating, app) => target = Some(self.open(floating, app)),
            Close(n) => {
                let Some(window) = pick(n) else { return Ok(()) };
                let others: Vec<_> = before.iter().filter(|w| w.pid != window.pid).collect();
                let activated = others.get(self.rng.below(before.len() + 1)).map(|&&w| w);
                self.close(window, activated);
            }
        }
        self.settled = !step.late;
        let race = std::mem::replace(
            &mut self.race,
            step.late && matches!(step.action, Click(_) | Activate(_) | Open(..) | Close(_)),
        );
        if step.late {
            self.obey();
            return Ok(());
        }
        self.settle()?;
        // The action itself, then two repairs at most.
        let most = 3 * (self.shown().len() + 3);
        if settled && self.asked > most {
            return Err(format!("R0 {} raises and focuses, more than {most}", self.asked));
        }
        self.pause()?;
        // Either of two actions that close can win, but Rift must agree with macOS.
        if race {
            target = None;
        }
        // Rift was also putting back a tile that was allowed in front until then.
        let settled = settled && !(self.raised.is_some() && in_front);
        // An app raised its window on its first covered hover. Rift only learns it then: it puts
        // the covers back, and the front one gets the focus as on later hovers.
        if let (Hover(_), Some(window)) = (step.action, self.raised) {
            target = covers.iter().copied().find(|&w| !self.floats(window) || self.floats(w));
            // What covers it is still changing if the previous action has yet to land.
            target = target.or(Some(window)).filter(|_| settled);
        }
        let checked = self.check(step.action, &before, target, settled);
        if let (Err(error), Hover(_), Some(window), false) =
            (&checked, step.action, target.filter(|_| !refused), settled)
        {
            self.hover(window);
            self.settle()?;
            if self.check(step.action, &before, target, settled).is_ok() {
                return Err(format!("R1 lost move: only the next one focuses, before {error}"));
            }
        }
        if settled || !refused {
            checked?;
        }
        if let Some(window) = self.raised {
            self.covers_lost += usize::from(!self.covered_by_other_app(window));
        }
        Ok(())
    }

    fn check(
        &self,
        action: Action,
        before: &[WindowId],
        target: Option<WindowId>,
        settled: bool,
    ) -> Result<(), String> {
        let engine = &self.reactor.layout_manager.layout_engine;
        let shown = self.shown();
        let rule = match action {
            Hover(_) => "R1",
            Switch(_) => "R4",
            Open(..) => "R6",
            _ => "R3",
        };
        let space = SpaceId::new(1);
        let active = engine.workspaces().active_workspace_idx(space);
        if active != Some(self.active as u64) {
            return Err(format!("R5 on workspace {active:?}, not {}", self.active));
        }
        for &window in &self.order {
            let workspace = self.reactor.test_workspace_for_window(space, window);
            let index = workspace
                .and_then(|id| engine.workspaces().workspace_ids(space).iter().position(|&w| w == id));
            if index != Some(self.workspace[&window]) {
                return Err(format!(
                    "R5 {window:?} on workspace {index:?}, not {}",
                    self.workspace[&window]
                ));
            }
            let part = self.frame(window).intersection(&SCREEN).size;
            let visible = part.width > 4. && part.height > 4.;
            if visible != shown.contains(&window) {
                return Err(format!("R4 {window:?} visible: {visible}, {:?}", self.frame(window)));
            }
        }
        let floating_layout = engine.active_layout_mode_at(space) == LayoutMode::Floating;
        for &window in &shown {
            let floats = self.floats(window);
            let expected = floating_layout || self.floating[&window];
            if floats != expected && !(floats && self.ruled.contains(&window)) {
                return Err(format!("R7 {window:?} floats: {floats}"));
            }
        }
        if !shown.is_empty() {
            let (rift, main) = (engine.focused_window(), self.reactor.main_window());
            let right = target.map_or_else(
                || self.key.is_some_and(|key| shown.contains(&key)),
                |target| self.key == Some(target),
            );
            if !right || rift != self.key || main != self.key {
                return Err(format!(
                    "{rule} focus expected on {target:?}: macOS {:?}, layout {rift:?}, main {main:?}",
                    self.key
                ));
            }
        }
        for &float in shown.iter().filter(|&&w| self.floats(w)) {
            let mut above = self.above(float).into_iter();
            if let Some(tile) = above.find(|&w| !self.floats(w) && !self.may_stay_in_front(w)) {
                return Err(format!("{rule} tile {tile:?} is in front of the float {float:?}"));
            }
        }
        // macOS allows no better when an app raises itself after the rest.
        if self.raised.is_some() && !(settled && matches!(action, Hover(_))) {
            return Ok(());
        }
        let chosen = match action {
            // Every window floats there already: the command does nothing.
            ToggleFloat if floating_layout => None,
            Click(_) | Activate(_) | Next | Prev | ToggleFloat | Open(..) => target,
            _ => None,
        };
        if let Some(chosen) = chosen {
            let tile = !self.floats(chosen);
            let above = self.above(chosen);
            if above.iter().any(|&w| !tile || !self.floats(w)) {
                return Err(format!("{rule} {chosen:?} is behind {above:?}"));
            }
        }
        let expected = match action {
            Close(_) => return Ok(()),
            Switch(to) => match self.left.get(&to) {
                Some((_, order, frames)) => {
                    for (&window, frame) in order.iter().zip(frames) {
                        if !self.frame(window).same_as(*frame) {
                            let now = self.frame(window);
                            return Err(format!("R4 {window:?} moved: {frame:?}, now {now:?}"));
                        }
                    }
                    &order[..]
                }
                None => return Ok(()),
            },
            _ if !settled => return Ok(()),
            _ => before,
        };
        let place = |window| expected.iter().position(|&w| w == window && chosen != Some(w));
        for &window in &shown {
            for front in self.above(window) {
                if place(front).zip(place(window)).is_some_and(|(front, back)| front > back)
                    // Whatever happened, the floats come back over the tiles.
                    && !(self.floats(front) && !self.floats(window))
                {
                    let rule = if rule == "R1" { "R2" } else { rule };
                    return Err(format!("{rule} order changed: {front:?} came over {window:?}"));
                }
            }
        }
        Ok(())
    }
}

/// The step that fails, and why. Also how often a hovered app stayed over what covered it.
fn run(steps: &[Step]) -> (Option<(usize, String)>, usize) {
    let mut sim = Sim::new();
    for (index, &step) in steps.iter().enumerate() {
        let result = catch_unwind(AssertUnwindSafe(|| sim.play(step)));
        let result = result.unwrap_or_else(|_| Err("R0 panicked".into()));
        if let Err(error) = result {
            return (Some((index, error)), sim.covers_lost);
        }
    }
    (None, sim.covers_lost)
}

/// Drop the steps, then the delays, that the same broken rule does not need.
fn shrink(mut steps: Vec<Step>, mut error: String) -> (Vec<Step>, String) {
    loop {
        let mut smaller = Vec::new();
        for index in 0..steps.len() {
            let mut without = steps.clone();
            without.remove(index);
            smaller.push(without);
            if steps[index].late {
                let mut on_time = steps.clone();
                on_time[index].late = false;
                smaller.push(on_time);
            }
        }
        let found = smaller.into_iter().find_map(|mut steps| {
            let (last, new) = run(&steps).0?;
            steps.truncate(last + 1);
            // The first words name the rule and what broke it.
            let same = new.split(' ').take(2).eq(error.split(' ').take(2));
            same.then_some((steps, new))
        });
        let Some(found) = found else { return (steps, error) };
        (steps, error) = found;
    }
}

/// Play `actions`, each once macOS has reported the effects of the previous one.
fn play(salt: u32, actions: &[Action]) -> Sim {
    let mut sim = Sim::new();
    for (index, &action) in actions.iter().enumerate() {
        let result = sim.play(Step { action, late: false, salt });
        assert_eq!(result, Ok(()), "salt {salt}, step {index} of {actions:?}");
    }
    window_server::set_space_window_list_for_connection_override(None);
    sim
}

#[test]
fn a_new_tile_opens_below_the_floats_and_keeps_the_focus() {
    // Two floats of the first app, then a tile of a new app or of the same one.
    for app in [0, 1] {
        for salt in 1..20 {
            let sim = play(salt, &[Open(true, 0), Open(true, 1), Open(false, app)]);
            let order: Vec<_> = sim.ruled_order().iter().map(|window| window.idx.get()).collect();
            assert_eq!(order, [2, 1, 3]);
            assert_eq!(sim.key.unwrap().idx.get(), 3);
        }
    }
}

#[test]
fn next_and_prev_reach_every_window_and_only_reorder_the_floats() {
    let mut failures = Vec::new();
    // Windows are numbered as they open. The second app raises its window once it is key.
    let cases: [(&[Action], &[u32]); 5] = [
        (&[Open(false, 0), Open(true, 0), Open(true, 0)], &[1]),
        (&[Open(true, 0), Open(false, 0), Open(true, 0)], &[2]),
        // The tile's app has a float too, the front one or not.
        (&[Open(false, 0), Open(true, 0), Open(true, 2)], &[1]),
        (&[Open(false, 0), Open(true, 1), Open(true, 0)], &[1]),
        (&[Open(false, 0), Open(false, 0), Open(true, 0)], &[1, 2]),
    ];
    let id = |window: WindowId| window.idx.get();
    for (actions, tiles) in cases {
        for (salt, hurried) in (1..20).flat_map(|salt| [(salt, false), (salt, true)]) {
            let mut sim = play(salt, actions);
            sim.reorder();
            // The floats take turns in any order, as long as it stays the same.
            let mut cycle = Vec::new();
            let mut order: Vec<_> = sim.shown().into_iter().map(id).collect();
            // The same if the float of the last command, left too soon, never came in front.
            let mut without = order.clone();
            for step in 0..14 {
                let action = if step < 7 { Next } else { Prev };
                // In a hurry, every other command comes before macOS reports the previous one.
                let late = hurried && step % 2 == 0;
                let result = sim.play(Step { action, late, salt: salt + step });
                let engine = &sim.reactor.layout_manager.layout_engine;
                let focused = id(engine.focused_window().unwrap());
                let turn = if step < 7 { step } else { 15 - step } as usize % 3;
                let again = step < 3 && cycle.contains(&focused);
                if step < 3 {
                    cycle.push(focused);
                }
                if late {
                    without.clone_from(&order);
                }
                let raised = !tiles.contains(&focused);
                for order in [Some(&mut order), Some(&mut without).filter(|_| !late)] {
                    if let Some(order) = order.filter(|_| raised) {
                        order.retain(|&window| window != focused);
                        order.insert(0, focused);
                    }
                }
                let mut shown: Vec<_> = sim.ruled_order().into_iter().map(id).collect();
                // Tiles side by side have no visible order.
                shown[3 - tiles.len()..].sort();
                order[3 - tiles.len()..].sort();
                without[3 - tiles.len()..].sort();
                if !late && shown == without {
                    order.clone_from(&without);
                }
                let key = sim.key.map(id);
                if result.is_err()
                    || again
                    || focused != cycle[turn]
                    || !late && (key != Some(focused) || shown != order)
                {
                    failures.push(format!(
                        "{actions:?}, hurried {hurried}, salt {salt}, step {step}: {result:?}, \
                         {shown:?} with key {key:?}, expected {order:?} with {focused}, {cycle:?}"
                    ));
                    break;
                }
            }
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_tile_stays_below_the_floats_when_clicked_or_back_on_screen() {
    // In the second case, the tile's app raises it once it is key.
    for opened in [[false, true, true], [true, false, true]] {
        let open = opened.map(|floating| Open(floating, 0));
        // The front float, which the pointer cannot reach behind a tile allowed in front.
        let back = if opened[1] { Hover(0) } else { Activate(1) };
        for end in [&[Click(2)][..], &[Click(2), Switch(1), Switch(0)], &[Click(2), back]] {
            for salt in 1..20 {
                let before = play(salt, &open).ruled_order();
                let sim = play(salt, &[&open[..], end].concat());
                let left = matches!(end.last(), Some(Hover(_) | Activate(_)));
                assert_eq!(sim.ruled_order(), before, "{opened:?}, {end:?}, salt {salt}");
                // Only while it has the keyboard.
                assert!(!left || sim.shown() == before, "{opened:?}, salt {salt}");
                assert_eq!(sim.key, Some(before[if left { 0 } else { 2 }]));
            }
        }
    }
}

#[test]
fn a_tile_focused_outside_rift_stays_below_the_floats() {
    // The float has its own app, or the tile's.
    for app in [0, 1] {
        for salt in 1..20 {
            // The pointer stays on the float.
            let actions = [Open(false, 0), Open(true, app), Hover(0), Activate(1)];
            let mut sim = play(salt, &actions);
            let [float, tile] = sim.shown()[..] else { panic!() };
            assert_eq!(sim.key, Some(tile), "app {app}, salt {salt}");
            assert!(sim.floats(float), "app {app}, salt {salt}");
            sim.reorder();
            for window in [float, tile] {
                sim.hover(window);
                sim.settle().unwrap();
                assert_eq!((sim.shown(), sim.key), (vec![float, tile], Some(window)));
            }
            window_server::set_space_window_list_for_connection_override(None);
        }
    }
}

#[test]
fn a_float_of_the_clicked_tile_s_app_comes_back_on_release() {
    use crate::sys::event::{MouseState, TEST_MOUSE_STATE};

    // Raising it takes the keyboard from the tile, even for a moment, so not during the press.
    // The state that macOS tells can still be the one before the release.
    for (salt, long_press, state) in (1..20).flat_map(|salt| {
        [
            (salt, false, MouseState::Up),
            (salt, true, MouseState::Up),
            (salt, false, MouseState::Down),
        ]
    }) {
        let mut sim = play(salt, &[Open(false, 0), Open(true, 1)]);
        let [float, tile] = sim.shown()[..] else { panic!() };
        sim.reorder();
        sim.hover(tile);
        sim.settle().unwrap();
        let (plans, mut submitted) = actor::channel();
        sim.reactor.focus_plans = Some(plans);

        TEST_MOUSE_STATE.set(Some(MouseState::Down));
        sim.reactor.handle_loop_event(Event::FocusInput);
        sim.make_key(tile, true);
        sim.settle().unwrap();
        assert!(submitted.try_recv().is_err(), "salt {salt}: focus moved during the press");
        assert_eq!((sim.shown(), sim.key), (vec![tile, float], Some(tile)));
        if long_press {
            sim.reactor.focus.input_at = Instant::now().checked_sub(Duration::from_secs(60));
        }

        TEST_MOUSE_STATE.set(Some(state));
        let up = Event::MouseUp(crate::actor::drag::MouseButton::Left);
        sim.reactor.handle_loop_event(up);
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert_eq!(
            (sim.shown(), sim.key),
            (vec![float, tile], Some(tile)),
            "salt {salt}, long press: {long_press}, {state:?}"
        );
    }
}

#[test]
fn a_new_tile_goes_below_the_floats_once_a_menu_closes_or_another_window_has_focus() {
    for case in ["menu", "moved on"] {
        // Whether Rift raises the float depends on the order of the events, thus on the salt.
        let mut sim = play(6, &[Open(true, 0)]);
        let float = sim.shown()[0];
        if case == "menu" {
            sim.reactor.menu_state = MenuState::Open(FIRST_PID + 1);
        }
        let tile = sim.open(false, 0);
        if case == "moved on" {
            sim.make_key(float, false);
        }
        sim.settle().unwrap();
        if case == "menu" {
            assert_eq!((sim.shown(), sim.key), (vec![tile, float], Some(tile)));
            sim.reactor.handle_loop_event(Event::MenuClosed(FIRST_PID + 1));
            sim.settle().unwrap();
        }
        window_server::set_space_window_list_for_connection_override(None);
        assert_eq!(if case == "menu" { sim.ruled_order() } else { sim.shown() }, [float, tile]);
        assert_eq!(sim.key, Some(if case == "menu" { tile } else { float }), "{case}");
    }
}

#[test]
fn a_float_opened_with_two_tiles_on_an_empty_workspace_stays_above_them() {
    // Its app loses the focus before it reports its window, so Rift knows of no focus yet.
    for salt in 1..40 {
        // Other windows are on another workspace. The second app would raise its own.
        let mut sim = play(1, &[Open(false, 0), Open(false, 0), Switch(1)]);
        sim.rng = Rng(salt);
        let float = sim.open(true, 0);
        let tiles = [sim.open(false, 0), sim.open(false, 0)];
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert_eq!(sim.shown(), [float, tiles[1], tiles[0]], "salt {salt}");
        assert_eq!(sim.key, Some(tiles[1]), "salt {salt}");
    }
}

#[test]
fn floats_stay_floats_and_in_front_after_the_floating_layout() {
    let (float, tile) = (Open(true, 0), Open(false, 0));
    let (floating, tiled) = (Layout(LayoutMode::Floating), Layout(LayoutMode::MasterStack));
    for actions in [
        // By a rule, then by hand.
        &[float, tile, floating, tiled][..],
        &[tile, tile, ToggleFloat, floating, tiled],
        // Opened there, or made floating again by hand after that.
        &[floating, float, tile, tiled],
        &[float, floating, tiled, ToggleFloat, floating, tiled],
        // Moved to a workspace that tiles, and to one that does not.
        &[tile, floating, float, Move(1), Switch(1)],
        &[Switch(1), floating, Switch(0), tile, float, Move(1), Switch(1), tiled],
        // A tile was clicked over the float.
        &[float, tile, floating, Click(1), Click(1), tiled],
    ] {
        let sim = play(1, actions);
        let shown = sim.ruled_order();
        let first_tile = shown.iter().position(|w| !sim.floating[w]).unwrap_or(shown.len());
        assert!(shown[first_tile..].iter().all(|w| !sim.floating[w]), "{actions:?}: {shown:?}");
    }
}

#[test]
fn a_hovered_tile_made_floating_comes_in_front() {
    // The salt sets the order in which the threads report.
    for salt in 1..20 {
        play(salt, &[Open(false, 0), Open(false, 0), Hover(1), ToggleFloat]);
    }
}

#[test]
fn moving_a_window_away_focuses_the_front_float_without_reordering() {
    // The last one is a float, or the only tile.
    for floating in [true, false] {
        let sim = play(1, &[Open(true, 0), Open(true, 0), Open(floating, 0), Move(1)]);
        assert_eq!(sim.key, Some(sim.shown()[0]));
    }
}

fn plays(actions: &[(Action, bool)]) -> Sim {
    let mut sim = Sim::new();
    for &(action, late) in actions {
        if let Err(error) = sim.play(Step { action, late, salt: 1 }) {
            panic!("{action:?}: {error}");
        }
    }
    sim
}

#[test]
fn a_hover_during_a_command_focuses_once_the_command_is_done() {
    // The pointer stops on the second window, still in front, before macOS confirms the command.
    let sim = plays(&[
        (Open(false, 0), false),
        (Open(false, 1), false),
        (Prev, true),
        (Hover(0), false),
    ]);
    assert_eq!(sim.key, Some(WindowId::new(FIRST_PID, 2)));
}

#[test]
fn a_hand_resting_on_the_mouse_does_not_undo_a_command() {
    let open = [(Open(false, 0), false), (Open(false, 1), false), (Open(false, 1), false)];
    let hover = (Hover(0), false);
    let ends: [&[(Action, bool)]; 3] = [
        &[hover, (Next, false)],
        // Another tile can slide under the pointer.
        &[hover, (Layout(LayoutMode::Floating), false)],
        // The pointer moves on the other workspace.
        &[
            hover,
            (Next, false),
            (Switch(1), false),
            (Open(false, 1), false),
            hover,
            (Switch(0), false),
        ],
    ];
    for (end, late) in ends.into_iter().flat_map(|end| [(end, true), (end, false)]) {
        for (distance, other) in [(1., 0), (9., 0), (9., 1)] {
            let mut actions = [&open[..], end].concat();
            actions.last_mut().unwrap().1 = late;
            let mut sim = plays(&actions);
            let kept = sim.reactor.layout_manager.layout_engine.focused_window();
            let others: Vec<_> =
                sim.shown().into_iter().filter(|&window| Some(window) != kept).collect();
            for _ in 0..2 {
                sim.nudge(others[0], 1.);
            }
            sim.settle().unwrap();
            assert_eq!(sim.key, kept, "{actions:?}");
            // Its first event counts, even if the pointer stops there.
            sim.nudge(others[other], distance);
            sim.settle().unwrap();
            let expected = if distance > 8. { Some(others[other]) } else { kept };
            assert_eq!(sim.key, expected, "{actions:?} {distance}");
        }
    }
}

#[test]
fn moving_a_window_away_tells_the_layout_which_one_has_focus() {
    plays(&[(Open(false, 0), false), (Open(false, 1), false), (Move(1), false), (Next, false)]);
}

#[test]
fn a_quick_return_from_an_empty_workspace_takes_focus_back_from_the_desktop() {
    plays(&[(Open(false, 0), false), (Switch(1), true), (Switch(0), false)]);
}

#[test]
fn closing_the_last_window_leaves_the_focus_to_one_opening() {
    for app in [0, 1] {
        plays(&[(Open(false, 0), false), (Close(0), true), (Open(false, app), false)]);
    }
}

#[test]
fn a_window_opening_right_after_a_command_keeps_focus() {
    for app in [0, 1] {
        plays(&[
            (Open(true, 0), false),
            (Open(true, 1), false),
            (Prev, true),
            (Open(true, app), false),
        ]);
    }
}

#[test]
fn a_new_layout_only_brings_up_what_it_must() {
    let floats = [Open(true, 0), Open(false, 0), Open(false, 0), Open(true, 1)];
    let layouts = [Hover(2), Layout(LayoutMode::Floating), Layout(LayoutMode::MasterStack)];
    play(1, &[&floats[..], &layouts].concat());

    // A stack shows its focused tile, which a hover left behind the other, below the floats.
    let mut sim = play(1, &[Open(false, 0), Open(false, 0), Open(true, 0), Hover(2)]);
    let [float, front, behind] = sim.shown()[..] else { panic!() };
    sim.reorder();
    sim.command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Stack,
    });
    sim.settle().unwrap();
    window_server::set_space_window_list_for_connection_override(None);
    assert_eq!((sim.shown(), sim.key), (vec![float, behind, front], Some(behind)));
}

#[test]
fn focus_and_order_survive_what_the_random_sequences_found() {
    let floating = Layout(LayoutMode::Floating);
    let cases: [&[(Action, bool)]; 5] = [
        // A float of the hovered app covers its tile, besides one of another app.
        &[
            (Open(true, 0), false),
            (Open(false, 0), false),
            (Open(true, 1), false),
            (Hover(2), false),
        ],
        // Only the front window can take over without covering another one.
        &[
            (Open(false, 0), false),
            (Open(false, 0), false),
            (floating, false),
            (Open(true, 0), false),
            (Move(2), false),
        ],
        // The front window of the app closes, not the one behind it that has focus.
        &[
            (Open(false, 0), false),
            (Open(false, 1), false),
            (Open(true, 1), false),
            (Hover(2), false),
            (Close(0), false),
        ],
        // A window opens while the layout changes.
        &[(Open(false, 0), false), (Open(true, 1), true), (floating, false)],
        // A click on the front window, then a command from the one behind it.
        &[
            (Open(true, 0), false),
            (Open(false, 1), false),
            (Open(false, 1), false),
            (Click(0), true),
            (Next, false),
        ],
    ];
    let mut failures = Vec::new();
    for actions in cases {
        for salt in 1..30 {
            let steps: Vec<_> =
                actions.iter().map(|&(action, late)| Step { action, late, salt }).collect();
            if let (Some((step, error)), _) = run(&steps) {
                failures.push(format!("{actions:?}, salt {salt}, step {step}: {error}"));
            }
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_window_that_closes_as_it_opens_gives_focus_back() {
    let mut sim = play(1, &[Open(false, 0)]);
    let first = sim.key;
    let opened = sim.open(false, 0);
    sim.settle().unwrap();
    // Its focus never reaches the layout.
    let kept = LayoutEvent::WindowFocused(SpaceId::new(1), first.unwrap());
    sim.reactor.handle_test_layout_event(kept);
    sim.close(opened, None);
    sim.settle().unwrap();
    window_server::set_space_window_list_for_connection_override(None);
    assert_eq!((sim.key, sim.reactor.main_window()), (first, first));
}

#[test]
fn a_tile_whose_app_reports_it_late_opens_below_the_floats() {
    let mut sim = play(1, &[Open(true, 0)]);
    let float = sim.shown()[0];
    let tile = sim.open(false, 0);
    let long_ago = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
    let launch = sim.events.iter().position(|event| event.0 == tile.pid).unwrap();
    let launch = sim.events.remove(launch).1;
    sim.reactor.handle_loop_event(launch);
    // It opened long before that.
    sim.reactor.windows.note_opened(tile, long_ago);
    sim.settle().unwrap();
    window_server::set_space_window_list_for_connection_override(None);
    assert_eq!((sim.ruled_order(), sim.key), (vec![float, tile], Some(tile)));
}

#[test]
fn a_hand_resting_on_the_mouse_does_not_take_focus_from_a_new_window() {
    for (floating, app) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
        let mut sim =
            plays(&[(Open(false, 0), false), (Open(false, 1), false), (Hover(1), false)]);
        let under = sim.key.unwrap();
        let opened = sim.open(floating, app);
        sim.settle().unwrap();
        sim.nudge(under, 1.);
        sim.settle().unwrap();
        assert_eq!(sim.key, Some(opened), "{floating}, {app}");
        sim.nudge(under, 9.);
        sim.settle().unwrap();
        assert_eq!(sim.key, Some(under), "{floating}, {app}");
    }
}

/// Open a window on a workspace, leave for an empty one and come back before its app reports it.
fn returns_to_an_opening_window(salt: u32, floating: bool, end: fn(&mut Sim)) -> Sim {
    let mut sim = plays(&[(Open(false, 0), false), (Switch(2), false)]);
    for action in [Open(floating, 0), Switch(1), Switch(2)] {
        sim.play(Step { action, late: true, salt }).unwrap();
    }
    end(&mut sim);
    sim.settle().unwrap();
    sim
}

#[test]
fn a_window_reported_after_a_quick_return_takes_focus_from_the_desktop() {
    for (salt, floating) in (1..40).flat_map(|salt| [(salt, false), (salt, true)]) {
        let sim = returns_to_an_opening_window(salt, floating, |_| {});
        let opened = Some(WindowId::new(SELF_RAISER, 2));
        assert_eq!(sim.key, opened, "{salt}");
        assert_eq!(sim.reactor.main_window(), opened, "{salt}");

        let clicked = |sim: &mut Sim| sim.reactor.handle_event(Event::FocusInput);
        let other_app = |sim: &mut Sim| {
            sim.reactor.handle_event(Event::ApplicationGloballyActivated(FIRST_PID));
            sim.events.retain(|(thread, _)| *thread != WM);
        };
        for taken in [clicked, other_app] {
            assert_eq!(returns_to_an_opening_window(salt, floating, taken).key, None, "{salt}");
        }
    }
}

#[test]
fn random_actions_keep_focus_order_and_places() {
    let seeds = std::env::var("RIFT_SEQUENCES").ok().and_then(|n| n.parse().ok()).unwrap_or(60);
    let mut failures = BTreeMap::<String, (usize, u32, Vec<Step>)>::new();
    let mut covers_lost = 0;
    for seed in 1..=seeds {
        let mut rng = Rng(seed * 7919);
        let mut steps: Vec<_> = (0..30).map(|_| rng.step()).collect();
        if seed % 2 == 0 {
            // A calm user: what breaks here breaks every time.
            steps.iter_mut().for_each(|step| step.late = false);
        }
        let (failure, lost) = run(&steps);
        covers_lost += lost;
        if let Some((last, error)) = failure {
            let (steps, error) = shrink(steps[..=last].to_vec(), error);
            let known = failures.entry(error).or_insert((0, seed, steps.clone()));
            known.0 += 1;
            if steps.len() < known.2.len() {
                (known.1, known.2) = (seed, steps);
            }
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
    println!("{covers_lost} first hovers left an app over the window that covered it");
    let report: Vec<_> = failures
        .iter()
        .map(|(error, (count, seed, steps))| {
            let steps: Vec<_> = steps.iter().map(|step| format!("    {step:?}")).collect();
            format!("{error}\n  {count} seeds, as seed {seed}:\n{}", steps.join("\n"))
        })
        .collect();
    assert!(report.is_empty(), "{} broken:\n{}", report.len(), report.join("\n"));
}

/// Play `actions`, keeping the order that macOS tells Rift.
fn reach(salt: u32, actions: &[Action]) -> Sim {
    let mut sim = play(salt, actions);
    sim.rng = Rng(salt);
    sim.reorder();
    sim
}

fn floats_are_in_front(sim: &Sim) -> bool {
    let shown = sim.shown();
    let tile = shown.iter().position(|&w| !sim.floats(w)).unwrap_or(shown.len());
    shown[tile..].iter().all(|&w| !sim.floats(w))
}

/// Tiles 1 and 4, floats 2 and 3, each of its own app.
const TWO_AND_TWO: [Action; 4] = [Open(false, 0), Open(true, 0), Open(true, 0), Open(false, 0)];

fn failures(mut case: impl FnMut(u32) -> Sim) -> Vec<String> {
    let mut failures = Vec::new();
    for salt in 1..20 {
        let sim = case(salt);
        if !floats_are_in_front(&sim) {
            let ids: Vec<_> = sim.shown().iter().map(|w| (w.idx.get(), sim.floats(*w))).collect();
            failures.push(format!("salt {salt}: (window, floats) {ids:?}, key {:?}", sim.key));
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
    failures
}

#[test]
fn a_tile_that_macos_activates_when_a_float_quits_goes_below_the_floats() {
    // The last app used before the float was a tile: macOS activates it, which raises its window.
    let result = failures(|salt| {
        let mut sim = reach(salt, &[&TWO_AND_TWO[..], &[Open(true, 0)]].concat());
        let shown = sim.shown();
        let tile = *shown.iter().find(|w| w.idx.get() == 4).unwrap();
        sim.close(shown[0], Some(tile));
        sim.settle().unwrap();
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn a_tile_in_front_when_rift_starts_goes_below_the_floats() {
    for salt in 1..60 {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let tile = *sim.shown().iter().find(|w| w.idx.get() == 4).unwrap();
        // Rift stopped before it could put it back.
        sim.make_key(tile, true);
        sim.restart();
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        let focused = sim.reactor.layout_manager.layout_engine.focused_window();
        assert_eq!(focused, sim.key, "salt {salt}");
        for float in sim.shown().into_iter().filter(|&w| sim.floats(w)) {
            assert!(sim.above(float).into_iter().all(|w| sim.floats(w)), "salt {salt}");
        }
    }
}

/// Tile 1, floats 2 and 3, tile 4 with the keyboard, then float 5: each of its own app.
fn float_opened_from_a_tile(salt: u32) -> Sim {
    let mut sim = reach(salt, &TWO_AND_TWO);
    sim.open(true, 0);
    sim
}

fn focused(sim: &Sim) -> [Option<WindowId>; 4] {
    let engine = &sim.reactor.layout_manager.layout_engine;
    let float = sim.reactor.focused_float();
    [sim.key, engine.focused_window(), sim.reactor.main_window(), float]
}

#[test]
fn quitting_a_float_never_shows_a_tile_over_the_others() {
    for salt in 1..40 {
        let mut sim = float_opened_from_a_tile(salt);
        sim.settle().unwrap();
        // Opening it left the Cmd+Tab order alone.
        assert_eq!(sim.primes, 0, "salt {salt}");
        sim.shortcut();
        let next = sim.shown()[1];
        assert_eq!(sim.primes, 1, "salt {salt}");
        sim.exposed = false;
        // At any time after the key.
        for _ in 0..sim.rng.below(8) {
            if !sim.events.is_empty() {
                let (_, event) = sim.events.remove(0);
                sim.reactor.handle_loop_event(event);
            }
        }
        sim.quit();
        sim.settle().unwrap();
        assert!(!sim.exposed, "salt {salt}");
        assert_eq!(focused(&sim), [Some(next); 4], "salt {salt}: {:?}", sim.shown());
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn quitting_an_app_with_several_floats_goes_to_the_next_app() {
    for salt in 1..20 {
        let mut sim = float_opened_from_a_tile(salt);
        sim.settle().unwrap();
        // A second float of the same app, the last of the five.
        let app = sim.requests.len() - 1;
        sim.open(true, app);
        sim.settle().unwrap();
        let [new, sibling, next, ..] = sim.shown()[..] else { panic!() };
        assert_eq!(new.pid, sibling.pid);
        sim.exposed = false;
        sim.shortcut();
        sim.quit();
        sim.settle().unwrap();
        assert!(!sim.exposed, "salt {salt}");
        assert_eq!(focused(&sim), [Some(next); 4], "salt {salt}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_prime_is_not_a_change_of_focus() {
    for salt in 1..40 {
        let mut sim = float_opened_from_a_tile(salt);
        sim.reactor.handle_loop_event(Event::KeyboardInput);
        sim.deliver().unwrap();
        let before = (focused(&sim), sim.shown());
        assert_eq!(before.0, [sim.key; 4]);
        sim.asked = 0;
        // The app asks whether to save, and stays.
        sim.shortcut();
        assert_eq!(sim.primes, 1);
        while !sim.events.is_empty() {
            let picked = sim.rng.below(sim.events.len());
            let thread = sim.events[picked].0;
            let first = sim.events.iter().position(|e| e.0 == thread).unwrap();
            let (_, event) = sim.events.remove(first);
            sim.reactor.handle_loop_event(event);
            sim.obey();
            assert_eq!((focused(&sim), sim.shown()), before, "salt {salt}");
        }
        sim.settle().unwrap();
        sim.reactor.expire_focus(Instant::now() + Duration::from_millis(200));
        sim.settle().unwrap();
        assert_eq!((focused(&sim), sim.shown(), sim.asked), (before.0, before.1, 0));
        // The right app comes next from now on.
        assert_eq!((sim.primes, sim.prime), (1, None), "salt {salt}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_prime_only_runs_when_a_tile_would_come_forward() {
    let floating = Layout(LayoutMode::Floating);
    let (tile, float) = (Open(false, 0), Open(true, 0));
    let cases: [(&str, &[Action], bool); 5] = [
        ("float over a float", &[tile, float, float], false),
        ("only float", &[tile, float], false),
        ("tile", &[tile, float, float, tile], false),
        ("floating layout", &[tile, float, floating, tile, float], false),
        ("float after a tile", &[tile, float, tile, float], true),
    ];
    for (name, actions, needed) in cases {
        let mut sim = reach(1, actions);
        sim.obey();
        assert_eq!(sim.prime.is_some(), needed, "{name}");
        // Neither opening a window nor going from one to another runs any.
        for _ in 0..4 {
            sim.command(LayoutCommand::NextWindow);
            sim.settle().unwrap();
            let window = *sim.shown().last().unwrap();
            sim.hover(window);
            sim.settle().unwrap();
        }
        assert_eq!(sim.primes, 0, "{name}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

/// Prime for the front float, deliver the activations, and return what tells that its app was
/// inactive, which comes another way.
fn primed_without_deactivation(sim: &mut Sim) -> Event {
    sim.settle().unwrap();
    let current = sim.key.unwrap().pid;
    sim.shortcut();
    let deactivated = |event: &Event| {
        matches!(event, Event::ApplicationGloballyDeactivated(pid) if *pid == current)
    };
    let at = sim.events.iter().position(|(_, event)| deactivated(event)).unwrap();
    let (_, late) = sim.events.remove(at);
    sim.deliver().unwrap();
    late
}

#[test]
fn a_late_deactivation_does_not_leave_the_active_app_without_focus() {
    let mut sim = float_opened_from_a_tile(1);
    let late = primed_without_deactivation(&mut sim);
    let current = sim.key.unwrap().pid;
    let before = focused(&sim);
    sim.reactor.expire_focus(Instant::now() + Duration::from_millis(200));
    sim.reactor.handle_loop_event(late);
    sim.settle().unwrap();
    assert_eq!(focused(&sim), before);
    // A real one still counts.
    window_server::TEST_ACTIVE_APP.set(Some(FIRST_PID - 1));
    sim.reactor.handle_loop_event(Event::ApplicationGloballyDeactivated(current));
    assert_eq!(sim.reactor.main_window(), None);
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn what_a_prime_held_counts_once_another_app_is_active() {
    for active in [true, false] {
        let mut sim = float_opened_from_a_tile(1);
        let event = primed_without_deactivation(&mut sim);
        let before = sim.reactor.main_window();
        if !active {
            window_server::TEST_ACTIVE_APP.set(Some(FIRST_PID - 1));
        }
        sim.reactor.handle_loop_event(event);
        assert_eq!(sim.reactor.main_window(), before);
        sim.reactor.expire_focus(Instant::now() + Duration::from_millis(200));
        assert_eq!(sim.reactor.main_window(), before.filter(|_| active));
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_prime_passes_over_apps_without_a_dock_icon_and_asks_once_for_each() {
    use super::super::main_window::{TEST_DOCK_ICON_QUERIES, TEST_NO_DOCK_ICON};
    let mut sim = float_opened_from_a_tile(1);
    sim.settle().unwrap();
    let [_, next, other, ..] = sim.shown()[..] else { panic!() };
    assert_eq!(sim.prime.unwrap().next, next.pid);
    assert!(TEST_DOCK_ICON_QUERIES.get() <= sim.requests.len());
    // Nothing changed: no need to read the order again.
    let queries = window_server::window_order_query_count();
    sim.reactor.update_prime();
    assert_eq!(window_server::window_order_query_count(), queries);

    TEST_NO_DOCK_ICON.set(Some(next.pid));
    let mut sim = float_opened_from_a_tile(1);
    sim.settle().unwrap();
    TEST_NO_DOCK_ICON.set(None);
    assert_eq!(sim.prime.unwrap().next, other.pid);
    window_server::set_space_window_list_for_connection_override(None);
}

/// Bring tile 4, or a float, to the front of the floating layout, then tile the workspace again.
fn leaves_floating_layout(salt: u32, tile: bool) -> Sim {
    let mut sim = reach(salt, &TWO_AND_TWO);
    let layout = |mode| LayoutCommand::SetWorkspaceLayout { workspace: None, mode };
    sim.command(layout(LayoutMode::Floating));
    sim.settle().unwrap();
    sim.pause().unwrap();
    // A whole turn first, so that every window was in front once.
    for step in 0..12 {
        if step >= 4 && (sim.key.unwrap().idx.get() == if tile { 4 } else { 3 }) {
            break;
        }
        sim.command(LayoutCommand::NextWindow);
        sim.settle().unwrap();
        sim.pause().unwrap();
    }
    assert_eq!(sim.shown()[0].idx.get(), if tile { 4 } else { 3 });
    sim.command(layout(LayoutMode::MasterStack));
    sim
}

#[test]
fn a_tile_goes_below_the_floats_in_one_pass_after_the_floating_layout() {
    // Tile 1 and three floats, each of its own app.
    let actions = [Open(false, 0), Open(true, 0), Open(true, 0), Open(true, 0)];
    let result = failures(|salt| {
        let mut sim = reach(salt, &actions);
        let layout = |mode| LayoutCommand::SetWorkspaceLayout { workspace: None, mode };
        sim.command(layout(LayoutMode::Floating));
        sim.settle().unwrap();
        sim.pause().unwrap();
        let tile = *sim.shown().iter().find(|w| w.idx.get() == 1).unwrap();
        sim.make_key(tile, true);
        sim.settle().unwrap();
        sim.pause().unwrap();
        sim.asked = 0;
        sim.command(layout(LayoutMode::MasterStack));
        sim.deliver().unwrap();
        // The top float to activate, the others to raise, then the tile to focus.
        assert_eq!((sim.key, sim.asked), (Some(tile), 4), "salt {salt}: {:?}", sim.shown());
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn a_repair_waits_for_its_front_float_before_it_moves_the_keyboard_again() {
    let result = failures(|salt| {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let tile = *sim.shown().iter().find(|w| w.idx.get() == 4).unwrap();
        sim.make_key(tile, true);
        sim.asked = 0;
        sim.settle().unwrap();
        assert_eq!((sim.key, sim.asked), (Some(tile), 3), "salt {salt}: {:?}", sim.shown());
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn a_float_whose_app_ignores_the_raise_only_costs_its_own_step() {
    for salt in 1..20 {
        // Tile 1, then floats: the lowest one ignores Rift.
        let actions = [Open(false, 0), Open(true, 0), Open(true, 0), Open(true, 0)];
        let mut sim = reach(salt, &actions);
        let [top, middle, low, tile] = sim.shown()[..] else { panic!() };
        sim.stuck = Some(low);
        sim.make_key(tile, true);
        sim.deliver().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert_eq!((sim.shown(), sim.key), (vec![top, middle, tile, low], Some(tile)));
        // One step of 250 ms.
        assert!(sim.waits <= 30, "salt {salt}: {}", sim.waits);
    }
}

#[test]
fn a_front_float_that_closes_as_it_is_activated_does_not_hold_the_repair() {
    let result = failures(|salt| {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let [top, _, tile, _] = sim.shown()[..] else { panic!() };
        sim.make_key(tile, true);
        while sim.reactor.focus.stacking.is_none() {
            sim.obey();
            let (_, event) = sim.events.remove(0);
            sim.reactor.handle_loop_event(event);
        }
        // Its app has yet to get the request.
        sim.close(top, None);
        sim.waits = 0;
        sim.settle().unwrap();
        assert!(sim.waits < 5, "salt {salt}: {}", sim.waits);
        assert_eq!(sim.key, Some(tile), "salt {salt}");
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn a_tile_in_front_of_the_floating_layout_goes_below_the_floats_of_background_apps() {
    for tile in [false, true] {
        let result = failures(|salt| {
            let mut sim = leaves_floating_layout(salt, tile);
            sim.settle().unwrap();
            sim
        });
        assert!(result.is_empty(), "tile in front: {tile}\n{}", result.join("\n"));
    }
}

#[test]
fn a_new_tile_opens_below_the_floats_of_background_apps() {
    let result = failures(|salt| {
        let mut sim = reach(salt, &TWO_AND_TWO[..3]);
        sim.open(false, 0);
        sim.settle().unwrap();
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn floats_of_a_slow_app_still_come_back_over_the_tiles() {
    let result = failures(|salt| {
        let mut sim = leaves_floating_layout(salt, true);
        // The first app answers after the 250 ms that all the raises share.
        sim.reactor.expire_focus(Instant::now() + Duration::from_millis(300));
        sim.settle().unwrap();
        sim.pause().unwrap();
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn a_new_tile_that_its_app_raises_again_goes_back_below_the_floats() {
    let result = failures(|salt| {
        let mut sim = reach(salt, &TWO_AND_TWO[..3]);
        let tile = sim.open(false, 0);
        sim.settle().unwrap();
        sim.raise(tile);
        sim.settle().unwrap();
        sim
    });
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn a_hover_while_a_tile_opens_does_not_leave_it_over_the_floats() {
    let mut hovers = 0;
    let mut result = Vec::new();
    for delivered in 0..20 {
        result.extend(failures(|salt| {
            let mut sim = reach(salt, &TWO_AND_TWO[..3]);
            let other = *sim.shown().last().unwrap();
            sim.open(false, 0);
            for _ in 0..delivered {
                sim.obey();
                if !sim.events.is_empty() {
                    let (_, event) = sim.events.remove(0);
                    sim.reactor.handle_loop_event(event);
                }
            }
            if sim.reachable(other) {
                hovers += 1;
                sim.hover(other);
            }
            sim.settle().unwrap();
            sim.pause().unwrap();
            sim
        }).into_iter().take(1).map(|error| format!("after {delivered} events, {error}")));
    }
    assert!(hovers > 0);
    assert!(result.is_empty(), "{}", result.join("\n"));
}

#[test]
fn actions_that_find_the_right_order_ask_for_nothing_more() {
    // Every tile and float overlap.
    let mut sim = reach(1, &[&TWO_AND_TWO[..], &[Open(false, 0), Switch(1), Switch(0)]].concat());
    assert!(floats_are_in_front(&sim));
    let (plans, mut submitted) = actor::channel();
    sim.reactor.focus_plans = Some(plans);
    let hover = |sim: &mut Sim| {
        let others = sim.shown().into_iter().rev().filter(|&w| Some(w) != sim.key);
        let window = others.into_iter().find(|&w| sim.reachable(w)).unwrap();
        sim.hover(window);
    };
    let next = |sim: &mut Sim| sim.command(LayoutCommand::NextWindow);
    let switch = |sim: &mut Sim| {
        sim.active = 1 - sim.active;
        sim.command(LayoutCommand::SwitchToWorkspace(sim.active));
    };
    let actions: [(&str, &dyn Fn(&mut Sim), usize); 6] = [
        ("hover", &hover, 1),
        ("next", &next, 1),
        ("next", &next, 1),
        ("next", &next, 1),
        // An empty workspace gives the keyboard to the desktop.
        ("leave", &switch, 0),
        ("return", &switch, 1),
    ];
    for (name, action, expected) in actions {
        action(&mut sim);
        sim.settle().unwrap();
        let plans: Vec<_> = std::iter::from_fn(|| submitted.try_recv().ok()).collect();
        assert_eq!(plans.len(), expected, "{name}: {plans:?}");
        assert!(plans.iter().all(|(_, plan)| plan.raise_windows.is_empty()), "{name}: {plans:?}");
        assert!(floats_are_in_front(&sim), "{name}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn an_input_during_a_repair_wins_or_gives_the_keyboard_back() {
    for (salt, moves_on) in (1..20).flat_map(|salt| [(salt, false), (salt, true)]) {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let [top, .., tile, other] = sim.shown()[..] else { panic!() };
        sim.reactor.handle_loop_event(Event::FocusInput);
        sim.reactor.focus.input_at = None;
        sim.raise(tile);
        // Until the top float has the keyboard.
        while sim.key != Some(top) {
            sim.obey();
            if !sim.events.is_empty() {
                let (_, event) = sim.events.remove(0);
                sim.reactor.handle_loop_event(event);
            } else {
                sim.reactor.expire_focus(sim.reactor.focus.recheck_at.unwrap());
            }
        }
        window_server::TEST_WINDOW_AT_POINT.set(None);
        sim.reactor.handle_loop_event(Event::FocusInput);
        if moves_on {
            // It comes after what is left of the repair.
            while !sim.events.is_empty() {
                let (_, event) = sim.events.remove(0);
                sim.reactor.handle_loop_event(event);
                sim.obey();
            }
            assert_eq!(sim.key, Some(top), "salt {salt}: the input may focus another window");
            sim.make_key(other, true);
        }
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert!(floats_are_in_front(&sim), "salt {salt}, {moves_on}: {:?}", sim.shown());
        assert_eq!(sim.key, Some(if moves_on { other } else { tile }), "salt {salt}");
    }
}

#[test]
fn a_tile_that_its_app_raises_only_stays_in_front_while_it_has_the_keyboard() {
    for salt in 1..20 {
        // The second app raises its window once it is key.
        let mut sim = play(salt, &[Open(true, 0), Open(false, 0), Open(true, 0)]);
        sim.reorder();
        let [high, low, tile] = sim.shown()[..] else { panic!() };
        sim.asked = 0;
        sim.reactor.handle_loop_event(Event::FocusInput);
        sim.make_key(tile, true);
        sim.settle().unwrap();
        assert_eq!((sim.shown(), sim.key), (vec![tile, high, low], Some(tile)), "salt {salt}");
        // Two repairs, of a float to activate, another to raise and the tile to focus.
        assert_eq!(sim.asked, 6, "salt {salt}");
        // Typing or the app itself does not start them again.
        sim.reactor.handle_loop_event(Event::KeyboardInput);
        sim.raise(tile);
        sim.settle().unwrap();
        assert_eq!(sim.asked, 6, "salt {salt}");
        assert!(sim.reactor.focus.self_raise_watch.is_none());
        // Nor does time alone, but the app raising it again later does, twice at most.
        age_repairs(&mut sim);
        sim.reactor.expire_focus(Instant::now());
        sim.settle().unwrap();
        assert_eq!(sim.asked, 6, "salt {salt}");
        sim.raise(tile);
        sim.settle().unwrap();
        assert_eq!(sim.asked, 12, "salt {salt}");

        sim.make_key(low, false);
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert_eq!((sim.shown(), sim.key), (vec![high, low, tile], Some(low)), "salt {salt}");
    }
}

/// As if the last repairs were more than 3 s ago.
fn age_repairs(sim: &mut Sim) {
    for (_, at) in sim.reactor.focus.repairs.values_mut() {
        *at -= Duration::from_secs(4);
    }
}

#[test]
fn a_tile_activated_outside_rift_goes_below_the_floats_every_time() {
    for salt in 1..20 {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let [.., tile, other] = sim.shown()[..] else { panic!() };
        for round in 1..=4 {
            sim.hover(other);
            sim.settle().unwrap();
            assert_eq!(sim.key, Some(other), "salt {salt}, round {round}");
            age_repairs(&mut sim);
            sim.make_key(tile, true);
            sim.settle().unwrap();
            assert!(floats_are_in_front(&sim), "salt {salt}, round {round}: {:?}", sim.shown());
            assert_eq!(sim.key, Some(tile), "salt {salt}, round {round}");
        }
        window_server::set_space_window_list_for_connection_override(None);
    }
}

/// Press or release the left button on `window`, which macOS raises.
fn press(sim: &mut Sim, window: WindowId) {
    window_server::TEST_WINDOW_AT_POINT.set(Some(WindowServerId::new(window.idx.get())));
    sim.reactor.handle_loop_event(Event::FocusInput);
    sim.make_key(window, true);
    sim.deliver().unwrap();
}

fn release(sim: &mut Sim) {
    let up = Event::MouseUp(crate::actor::drag::MouseButton::Left);
    sim.reactor.handle_loop_event(up);
    sim.deliver().unwrap();
}

#[test]
fn a_clicked_tile_only_goes_below_the_floats_once_no_double_click_can_follow() {
    for (salt, double) in (1..20).flat_map(|salt| [(salt, false), (salt, true)]) {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let tile = *sim.shown().iter().find(|w| w.idx.get() == 4).unwrap();
        sim.asked = 0;
        press(&mut sim, tile);
        release(&mut sim);
        let first = sim.reactor.focus.recheck_at.expect("the repair must wait for the timer");
        assert!(first > Instant::now() + Duration::from_millis(400));
        sim.reactor.expire_focus(first - Duration::from_millis(1));
        sim.deliver().unwrap();
        if double {
            press(&mut sim, tile);
            // The time that the first click asked for.
            sim.reactor.expire_focus(first);
            sim.deliver().unwrap();
            release(&mut sim);
            assert!(sim.reactor.focus.recheck_at.unwrap() > first);
        }
        assert_eq!((sim.asked, sim.key), (0, Some(tile)), "salt {salt}, double: {double}");
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert!(floats_are_in_front(&sim), "salt {salt}, double: {double}");
        assert_eq!(sim.key, Some(tile), "salt {salt}, double: {double}");
    }
}

#[test]
fn a_new_tile_waits_for_the_end_of_the_typing_to_go_below_the_floats() {
    for salt in 1..20 {
        let mut sim = reach(salt, &TWO_AND_TWO[..3]);
        sim.asked = 0;
        sim.reactor.handle_loop_event(Event::KeyboardInput);
        let tile = sim.open(false, 0);
        sim.deliver().unwrap();
        let first = sim.reactor.focus.recheck_at.unwrap();
        std::thread::sleep(Duration::from_millis(5));
        sim.reactor.handle_loop_event(Event::KeyboardInput);
        let typed = Instant::now();
        sim.reactor.expire_focus(first);
        sim.deliver().unwrap();
        let next = sim.reactor.focus.recheck_at.unwrap();
        assert!(next > first && next <= typed + Duration::from_millis(300));
        assert_eq!((sim.asked, sim.key), (0, Some(tile)), "salt {salt}");
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert!(floats_are_in_front(&sim), "salt {salt}");
        assert_eq!(sim.key, Some(tile), "salt {salt}");
    }
}

#[test]
fn a_float_that_a_repair_leaves_with_the_keyboard_never_becomes_the_focused_one() {
    for (salt, case) in
        (1..20).flat_map(|salt| [(salt, "input"), (salt, "expired"), (salt, "hovered")])
    {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let [top, .., tile, _] = sim.shown()[..] else { panic!() };
        // The tile has the keyboard, then comes over the floats.
        sim.make_key(tile, true);
        while sim.key != Some(top) {
            sim.obey();
            if !sim.events.is_empty() {
                let (_, event) = sim.events.remove(0);
                sim.reactor.handle_loop_event(event);
            } else {
                sim.reactor.expire_focus(sim.reactor.focus.recheck_at.unwrap());
            }
        }
        window_server::TEST_WINDOW_AT_POINT.set(None);
        let focused = |sim: &Sim| {
            let engine = &sim.reactor.layout_manager.layout_engine;
            (engine.focused_window(), sim.reactor.focused_float())
        };
        if case == "expired" {
            sim.reactor.expire_focus(Instant::now() + Duration::from_secs(2));
        } else {
            sim.reactor.handle_loop_event(Event::FocusInput);
            // Keys must not make the return wait longer.
            sim.reactor.handle_loop_event(Event::KeyboardInput);
            sim.deliver().unwrap();
            assert_eq!(sim.key, Some(top), "salt {salt}: the input may focus another window");
            assert_eq!(focused(&sim), (Some(tile), None), "salt {salt}, {case}");
        }
        if case == "hovered" {
            sim.hover(top);
        } else if case == "input" {
            let back = sim.reactor.focus.recheck_at.unwrap();
            let input = sim.reactor.focus.input_at.unwrap();
            assert_eq!(back, input + Duration::from_millis(500));
            // Still typing: only the keyboard goes back.
            sim.reactor.handle_loop_event(Event::KeyboardInput);
            sim.reactor.expire_focus(back);
        }
        sim.deliver().unwrap();
        let expected = if case == "hovered" { top } else { tile };
        assert_eq!(sim.key, Some(expected), "salt {salt}, {case}");
        let float = (case == "hovered").then_some(top);
        assert_eq!(focused(&sim), (Some(expected), float), "salt {salt}, {case}");
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert!(floats_are_in_front(&sim), "salt {salt}, {case}");
        assert_eq!((sim.key, focused(&sim)), (Some(expected), (Some(expected), float)));
    }
}

#[test]
fn a_tile_raised_after_a_float_quits_by_shortcut_does_not_wait_for_the_typing() {
    for salt in 1..20 {
        let mut sim = reach(salt, &[&TWO_AND_TWO[..], &[Open(true, 0)]].concat());
        sim.pause().unwrap();
        let tile = *sim.shown().iter().find(|w| w.idx.get() == 4).unwrap();
        sim.reactor.handle_loop_event(Event::ShortcutInput);
        sim.close(sim.key.unwrap(), None);
        sim.deliver().unwrap();
        // macOS only brings it forward once Rift has chosen the next window.
        sim.make_key(tile, true);
        sim.deliver().unwrap();
        if let Some(at) = sim.reactor.focus.recheck_at {
            let raised = sim.reactor.focus.raised_at.expect("only a raise may delay the repair");
            assert!(at <= raised + Duration::from_millis(100), "salt {salt}");
        }
        sim.settle().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert!(floats_are_in_front(&sim), "salt {salt}: {:?}", sim.shown());
    }
}

#[test]
fn a_key_press_does_not_delay_what_a_command_or_a_close_asks_for() {
    for (salt, case) in
        (1..20).flat_map(|salt| [(salt, "layout"), (salt, "next"), (salt, "close")])
    {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let layout = |mode| LayoutCommand::SetWorkspaceLayout { workspace: None, mode };
        let shown = sim.shown();
        let tile = *shown.iter().find(|w| w.idx.get() == 4).unwrap();
        if case == "layout" {
            sim.command(layout(LayoutMode::Floating));
            sim.settle().unwrap();
        }
        sim.pause().unwrap();
        if case == "layout" {
            sim.make_key(tile, true);
            sim.settle().unwrap();
        } else {
            // Rift has yet to put it back.
            sim.reactor.menu_state = MenuState::Open(FIRST_PID);
            sim.raise(tile);
            sim.settle().unwrap();
            sim.reactor.menu_state = MenuState::Closed;
        }
        assert_eq!(sim.shown()[0], tile);
        sim.reactor.handle_loop_event(Event::KeyboardInput);
        match case {
            "layout" => sim.command(layout(LayoutMode::MasterStack)),
            "next" => sim.command(LayoutCommand::NextWindow),
            _ => sim.close(sim.key.unwrap(), None),
        }
        sim.deliver().unwrap();
        window_server::set_space_window_list_for_connection_override(None);
        assert!(floats_are_in_front(&sim), "salt {salt}, {case}: {:?}", sim.shown());
    }
}

/// Every hidden window was shown long enough, and so recently that it kept its contents.
fn keep_contents(sim: &mut Sim) {
    let now = Instant::now();
    for (&window, &workspace) in &sim.workspace {
        if workspace != sim.active {
            let windows = &mut sim.reactor.windows;
            windows.note_shown(window, true, now - Duration::from_secs(5));
            windows.note_shown(window, false, now);
        }
    }
}

/// Switch workspaces and let everything but the settle time of the hold go by.
fn switch(sim: &mut Sim, to: usize) {
    sim.active = to;
    sim.asked = 0;
    sim.command(LayoutCommand::SwitchToWorkspace(to));
    sim.settle().unwrap();
    // macOS tells once it has moved them.
    sim.reactor.handle_loop_event(Event::WindowServerMoved);
    sim.settle().unwrap();
}

fn held(sim: &Sim) -> Option<&HeldParks> {
    sim.reactor.workspace_switch_manager.held_parks.get(&SpaceId::new(1))
}

/// Whether the user could see part of `window` if nothing was over it.
fn on_screen(sim: &Sim, window: WindowId) -> bool {
    let part = sim.frame(window).intersection(&SCREEN).size;
    part.width > 4. && part.height > 4.
}

#[test]
fn the_old_windows_leave_at_once_unless_the_wallpaper_could_show_behind_them() {
    let (tile, float) = (Open(false, 0), Open(true, 0));
    // What each workspace has, and whether they hide each other entirely.
    let cases: [(&[Action], &[Action], bool); 6] = [
        (&[tile], &[tile], true),
        (&[tile], &[tile, tile], true),
        (&[tile, tile], &[tile], true),
        (&[tile], &[tile, float, float], true),
        (&[float], &[tile], false),
        (&[tile], &[float], false),
    ];
    for (left, shown, same_area) in cases {
        for (salt, kept) in (1..20).flat_map(|salt| [(salt, true), (salt, false)]) {
            let actions = [shown, &[Switch(1)], left, &[Switch(0), Switch(1)]].concat();
            let mut sim = reach(salt, &actions);
            let old = sim.shown();
            let case = format!("{left:?} to {shown:?}, salt {salt}, kept: {kept}");
            if kept {
                keep_contents(&mut sim);
            } else {
                sim.reactor.windows.note_woke(Instant::now());
            }
            let (order, (key, new, _)) = (sim.order.clone(), sim.left[&0].clone());
            let (plans, mut raises) = actor::channel();
            sim.reactor.focus_plans = Some(plans);
            switch(&mut sim, 0);
            let holds = same_area && !kept;
            assert_eq!(raises_over_old(&mut raises), usize::from(holds), "{case}");
            assert_eq!(sim.key, Some(key), "{case}");
            if new.iter().any(|&w| sim.floats(w)) {
                assert_eq!(sim.shown(), new, "{case}: they keep their own order");
            }
            assert_eq!(held(&sim).is_some(), holds, "{case}");
            assert!(old.iter().all(|&w| on_screen(&sim, w) == holds), "{case}");
            if holds {
                assert!(sim.order[..new.len()].iter().all(|w| new.contains(w)), "{case}");
                switch(&mut sim, 0);
                assert_eq!(raises_over_old(&mut raises), 0, "{case}: once");
            } else if shown.len() == 1 {
                assert_eq!(sim.order, order, "{case}");
            }

            // Quick return, with the old windows still there or not.
            switch(&mut sim, 1);
            // A real app answers even when its window is there already.
            for &window in &old {
                let id = WindowServerId::new(window.idx.get());
                let write = sim.reactor.window_tx_store.get(&id).unwrap();
                if let Some(frame) = write.target() {
                    let (txid, asked) = (Some(write.txid), Requested(true));
                    let event = Event::WindowFrameChanged(window, frame, txid, asked, None);
                    sim.reactor.handle_loop_event(event);
                }
            }
            sim.settle().unwrap();
            assert_eq!(raises_over_old(&mut raises), usize::from(holds), "{case}: back");
            sim.pause().unwrap();
            assert!(sim.order.iter().all(|&w| on_screen(&sim, w) == (sim.workspace[&w] == 1)));
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
}

/// How many times Rift asked to bring new windows in front of the old ones since the last call.
fn raises_over_old(plans: &mut actor::Receiver<FocusPlan>) -> usize {
    let plans = std::iter::from_fn(|| Some(plans.try_recv().ok()?.1));
    plans.filter(|plan| plan.front.is_some()).count()
}

#[test]
fn a_raise_over_the_old_windows_waits_for_a_slow_app_and_does_not_outlive_the_switch() {
    for (salt, cut) in (1..20).flat_map(|salt| [(salt, true), (salt, false)]) {
        let tile = Open(false, 0);
        let mut sim = reach(salt, &[tile, Switch(1), tile, Switch(0), Switch(1)]);
        let (old, new) = (sim.key.unwrap(), sim.left[&0].0);
        sim.reactor.windows.note_woke(Instant::now());
        let (plans, mut raises) = actor::channel();
        sim.reactor.focus_plans = Some(plans);
        sim.asleep = Some(new.pid);
        switch(&mut sim, 0);
        assert_eq!(raises_over_old(&mut raises), 0, "not in place, salt {salt}");
        if !cut {
            // It moves its window and takes the keyboard, then does not look at the raise in time.
            let asked = (0..5).any(|_| {
                sim.asleep = None;
                sim.obey();
                sim.asleep = Some(new.pid);
                sim.settle().unwrap();
                raises_over_old(&mut raises) == 1
            });
            assert!(asked && on_screen(&sim, new), "in place, salt {salt}");
        }
        switch(&mut sim, 1);
        sim.asleep = None;
        sim.settle().unwrap();
        sim.pause().unwrap();
        assert_eq!((sim.key, sim.order[0]), (Some(old), old), "cut: {cut}, salt {salt}");
        assert!(!on_screen(&sim, new), "cut: {cut}, salt {salt}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_raise_over_the_old_windows_never_moves_the_keyboard() {
    let (tile, float, sibling) = (Open(false, 0), Open(true, 0), Open(false, 1));
    // What the workspace shows, which of its windows has the keyboard, and whether they are raised.
    let cases: [(&[Action], bool, bool); 6] = [
        (&[tile, tile], true, true),
        (&[tile, tile], false, true),
        (&[tile, float], true, true),
        (&[tile, float], false, false),
        (&[tile, sibling], true, false),
        (&[tile, sibling], false, false),
    ];
    for (shown, last, raised) in cases {
        for (salt, reversed) in (1..20).flat_map(|salt| [(salt, false), (salt, true)]) {
            let mut sim = reach(salt, shown);
            let mut windows = sim.shown();
            windows.sort_unstable_by_key(|w| w.idx);
            let target = windows[usize::from(last)];
            sim.hover(target);
            sim.settle().unwrap();
            for action in [Switch(1), tile] {
                sim.play(Step { action, late: false, salt }).unwrap();
            }
            sim.pause().unwrap();
            sim.reactor.windows.note_woke(Instant::now());
            // Side by side, either tile can be in front.
            if reversed && !windows.iter().any(|&w| sim.floats(w)) {
                let at = |w| sim.order.iter().position(|&other| other == w).unwrap();
                let (a, b) = (at(windows[0]), at(windows[1]));
                sim.order.swap(a, b);
                sim.reorder();
            }
            let (plans, mut raises) = actor::channel();
            sim.reactor.focus_plans = Some(plans);
            sim.keys.clear();
            switch(&mut sim, 0);
            let case = format!("{shown:?}, last: {last}, salt {salt}, reversed: {reversed}");
            assert!(held(&sim).is_some_and(|held| held.redraws()), "{case}");
            assert_eq!(raises_over_old(&mut raises), usize::from(raised), "{case}");
            sim.keys.dedup();
            assert_eq!(sim.keys, [target], "{case}");
            if raised {
                assert!(sim.order[..2].iter().all(|w| windows.contains(w)), "{case}");
            }
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_new_window_already_in_front_of_the_old_ones_is_not_raised() {
    let tile = Open(false, 0);
    let mut sim = reach(1, &[tile, Switch(1), tile, Switch(0), Switch(1)]);
    sim.reactor.windows.note_woke(Instant::now());
    sim.order.rotate_right(1);
    sim.reorder();
    let (plans, mut raises) = actor::channel();
    sim.reactor.focus_plans = Some(plans);
    switch(&mut sim, 0);
    assert!(held(&sim).is_some_and(|held| held.redraws()));
    assert_eq!(raises_over_old(&mut raises), 0);
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_switch_keeps_the_order_and_the_keyboard_whichever_window_had_it() {
    // The windows come in front of a tile that covers them all.
    let away = [Switch(1), Open(false, 0), Switch(0)];
    for (focus, salt) in (0..4).flat_map(|focus| (1..20).map(move |salt| (focus, salt))) {
        let mut sim = reach(salt, &TWO_AND_TWO);
        let window = sim.shown()[focus];
        sim.hover(window);
        sim.settle().unwrap();
        sim.pause().unwrap();
        let before = (sim.shown(), sim.key);
        for action in away {
            sim.play(Step { action, late: false, salt }).unwrap();
        }
        // Tiles side by side have no visible order.
        let floats = |windows: Vec<WindowId>, sim: &Sim| {
            windows.into_iter().filter(|&w| sim.floats(w)).collect::<Vec<_>>()
        };
        assert_eq!(floats(sim.shown(), &sim), floats(before.0, &sim), "{focus}, salt {salt}");
        assert_eq!(sim.key, before.1, "{focus}, salt {salt}");
        assert!(floats_are_in_front(&sim), "{focus}, salt {salt}: {:?}", sim.shown());
    }
    window_server::set_space_window_list_for_connection_override(None);
}

/// Let `delay` go by in real time, with each timer that Rift sets.
fn wait(sim: &mut Sim, delay: Duration) {
    let until = Instant::now() + delay;
    while Instant::now() < until {
        sim.settle().unwrap();
        std::thread::sleep(Duration::from_millis(2));
        sim.reactor.expire_focus(Instant::now());
        sim.reactor.release_parks(Instant::now());
    }
    sim.settle().unwrap();
}

#[test]
fn the_old_windows_stay_until_a_slow_app_has_answered_but_not_for_ever() {
    // Alone, or with another tile whose app answers at once.
    let (tile, millis) = (Open(false, 0), Duration::from_millis);
    for (shown, wakes) in
        [&[tile][..], &[tile, tile]].into_iter().flat_map(|shown| [(shown, true), (shown, false)])
    {
        let actions = [shown, &[Switch(1), tile, Switch(0), Switch(1)]].concat();
        let mut sim = reach(1, &actions);
        let old = sim.shown()[0];
        let slow = sim.left[&0].0;
        keep_contents(&mut sim);
        sim.asleep = Some(slow.pid);
        let start = Instant::now();
        switch(&mut sim, 0);
        wait(&mut sim, millis(400));
        assert!(on_screen(&sim, old) && !on_screen(&sim, slow), "{shown:?}");
        if wakes {
            sim.asleep = None;
            sim.settle().unwrap();
            assert!(on_screen(&sim, slow), "{shown:?}");
        } else {
            wait(&mut sim, millis(700).saturating_sub(start.elapsed()));
            assert!(on_screen(&sim, old), "{shown:?}");
            wait(&mut sim, millis(1500).saturating_sub(start.elapsed()));
        }
        assert!(!on_screen(&sim, old), "{shown:?}, wakes: {wakes}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

const FULLSCREEN: u64 = 0x400000001;

/// What macOS reports when the display shows `space`, with `window` in full screen or not.
fn show_space(sim: &mut Sim, space: Option<u64>, window: Option<WindowId>) {
    let windows: Vec<_> = sim.order.iter().map(|w| WindowServerId::new(w.idx.get())).collect();
    let user = SpaceId::new(1);
    let event = space_state_event_with(vec![SCREEN], vec![space.map(SpaceId::new)], |state| {
        if window.is_some() {
            state.fullscreen_spaces.insert(SpaceId::new(FULLSCREEN));
        }
        if space.is_some() {
            state.active_window_spaces = windows.into_iter().map(|id| (id, user)).collect();
        }
    });
    sim.reactor.handle_loop_event(event);
    sim.settle().unwrap();
}

/// `window`, which has the keyboard, goes full screen. Its appearance there, the new list of
/// Spaces and the inventory of its app can each be the first to tell.
fn enter_fullscreen(sim: &mut Sim, window: WindowId, first: usize) {
    let id = WindowServerId::new(window.idx.get());
    let fullscreen = SpaceId::new(FULLSCREEN);
    window_server::set_window_spaces_override(id, Some(vec![FULLSCREEN]));
    // Still key, but no longer on this Space.
    sim.order.retain(|&w| w != window);
    sim.reorder();
    let info = sim.reactor.windows.window(window).unwrap().info.clone();
    let inventory = |sim: &mut Sim| {
        sim.reactor.space_state.fullscreen_spaces.insert(fullscreen);
        let known = sim.workspace.keys().copied().filter(|w| w.pid == window.pid).collect();
        sim.reactor.discover_test_windows(window.pid, vec![(window, info.clone())], known);
        sim.settle().unwrap();
    };
    for step in (0..3).map(|step| (first + step) % 3) {
        match step {
            0 => {
                let kind = SpaceEventKind::Fullscreen;
                window_server_appeared(&mut sim.reactor, id, fullscreen, kind);
            }
            1 => show_space(sim, Some(1), Some(window)),
            _ => inventory(sim),
        }
        sim.settle().unwrap();
    }
    // Its app can replace the AX window meanwhile.
    sim.reactor.handle_loop_event(Event::WindowDestroyed(window));
    show_space(sim, Some(1), Some(window));
    inventory(sim);
    sim.reactor.handle_loop_event(Event::WindowServerReordered(id));
    show_space(sim, None, Some(window));
}

/// `window` is back from full screen, still with the keyboard.
fn leave_fullscreen(sim: &mut Sim, window: WindowId) {
    let id = WindowServerId::new(window.idx.get());
    window_server::set_window_spaces_override(id, Some(vec![1]));
    sim.order.insert(0, window);
    sim.reorder();
    show_space(sim, Some(1), None);
    window_server_appeared(&mut sim.reactor, id, SpaceId::new(1), SpaceEventKind::User);
    sim.settle().unwrap();
}

#[test]
fn a_window_that_goes_full_screen_keeps_the_keyboard_there_and_back() {
    use LayoutMode::*;
    let (tile, float) = (Open(false, 0), Open(true, 0));
    // The last one opened goes full screen: alone, beside a tile of another app or of its own,
    // or with a float.
    let cases: [&[Action]; 6] = [
        &[tile],
        &[tile, tile],
        &[tile, Open(false, 1)],
        &[float, tile],
        &[tile, float],
        &[float, float],
    ];
    const FINDER: pid_t = FIRST_PID - 1;
    for mode in [MasterStack, Bsp, Traditional, Stack, Scrolling, Floating] {
        for (actions, first) in cases.iter().flat_map(|case| (0..3).map(move |first| (case, first)))
        {
            let case = format!("{mode:?}, {actions:?}, first: {first}");
            let enter = || {
                let mut sim = reach(1, &[&[Layout(mode)][..], actions].concat());
                sim.pause().unwrap();
                let window = sim.key.unwrap();
                sim.asked = 0;
                enter_fullscreen(&mut sim, window, first);
                assert_eq!((sim.key, sim.asked), (Some(window), 0), "{case}");
                (sim, window)
            };
            let (mut sim, window) = enter();
            leave_fullscreen(&mut sim, window);
            let focused = sim.reactor.layout_manager.layout_engine.focused_window();
            assert_eq!((sim.key, focused), (Some(window), Some(window)), "{case}, back");

            // Closed there, with the display back on the desktop.
            let (mut sim, window) = enter();
            let next = sim.order.iter().copied().find(|w| w.pid == window.pid);
            sim.close(window, None);
            sim.settle().unwrap();
            show_space(&mut sim, Some(1), None);
            assert_eq!(sim.key, next, "{case}, closed");
            assert_eq!(sim.front == Some(FINDER), actions.len() == 1, "{case}, closed");

            // The user goes to the desktop while the window stays in full screen.
            let (mut sim, window) = enter();
            show_space(&mut sim, Some(1), Some(window));
            assert_eq!(sim.front == Some(FINDER), actions.len() == 1, "{case}, desktop");
        }
    }
    // Without one, an empty desktop gets the focus even if it was already shown.
    let mut sim = reach(1, &[]);
    sim.front = None;
    show_space(&mut sim, Some(1), None);
    assert_eq!(sim.front, Some(FINDER));
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_full_screen_window_keeps_the_keyboard_beside_an_empty_display() {
    let mut sim = reach(1, &[Open(false, 0)]);
    let window = sim.key.unwrap();
    let id = WindowServerId::new(window.idx.get());
    let second = CGRect::new(CGPoint::new(SCREEN.size.width, 0.), SCREEN.size);
    let show = |sim: &mut Sim, first: Option<u64>, windows: &[WindowServerId]| {
        let spaces = vec![first.map(SpaceId::new), Some(SpaceId::new(9))];
        let event = space_state_event_with(vec![SCREEN, second], spaces, |state| {
            state.fullscreen_spaces.insert(SpaceId::new(FULLSCREEN));
            state.active_window_spaces =
                windows.iter().map(|&id| (id, SpaceId::new(1))).collect();
        });
        sim.reactor.handle_loop_event(event);
        sim.settle().unwrap();
    };
    show(&mut sim, Some(1), &[id]);
    sim.make_key(window, true);
    sim.settle().unwrap();
    window_server::set_window_spaces_override(id, Some(vec![FULLSCREEN]));
    sim.order.clear();
    sim.reorder();
    let space = SpaceId::new(FULLSCREEN);
    window_server_appeared(&mut sim.reactor, id, space, SpaceEventKind::Fullscreen);
    show(&mut sim, None, &[]);
    assert_eq!(sim.key, Some(window));
    // Closed there, it leaves the focus to that display.
    sim.close(window, None);
    sim.settle().unwrap();
    assert_eq!(sim.front, Some(FIRST_PID - 1));
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_click_during_the_return_from_full_screen_wins() {
    for salt in 1..20 {
        let mut sim = reach(salt, &[Open(false, 0), Open(false, 0), Open(false, 0)]);
        let window = sim.key.unwrap();
        enter_fullscreen(&mut sim, window, 0);
        let clicked = sim.order[0];
        sim.reactor.handle_loop_event(Event::FocusInput);
        sim.make_key(clicked, true);
        // Rift hears of the click after the return.
        let click = std::mem::take(&mut sim.events);
        let id = WindowServerId::new(window.idx.get());
        window_server::set_window_spaces_override(id, Some(vec![1]));
        sim.order.push(window);
        sim.reorder();
        show_space(&mut sim, Some(1), None);
        window_server_appeared(&mut sim.reactor, id, SpaceId::new(1), SpaceEventKind::User);
        sim.settle().unwrap();
        sim.events.extend(click);
        sim.settle().unwrap();
        assert_eq!(focused(&sim)[..3], [Some(clicked); 3], "salt {salt}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

/// As macOS 27.3: `window` leaves its Space, whose list then changes, before anything tells that
/// it is in full screen, and another window of its app stands for it on the way.
fn enter_fullscreen_by_departure(sim: &mut Sim, window: WindowId, live: &[u64], stages: [bool; 4]) {
    let [hidden, departs, listed, stand_in] = stages;
    let (user, fullscreen) = (SpaceId::new(1), SpaceId::new(FULLSCREEN));
    let id = WindowServerId::new(window.idx.get());
    // For Rift to see that the list changes once the window left.
    show_space(sim, Some(1), None);
    window_server::set_window_spaces_override(id, Some(live.to_vec()));
    let resized = Event::WindowFrameChanged(window, SCREEN, None, Requested(false), None);
    sim.reactor.handle_loop_event(resized);
    sim.order.retain(|&w| w != window);
    sim.away = Some(window);
    sim.reorder();
    if hidden {
        window_server::set_window_ordered_in_override(id, Some(false));
        sim.reactor.handle_loop_event(Event::WindowServerHidden(id));
    }
    let other = WindowId::new(window.pid, 9_360);
    let other_id = WindowServerId::new(other.idx.get());
    if stand_in {
        let focused = Event::WindowServerFocusChanged(other, fullscreen, None);
        sim.reactor.handle_loop_event(focused);
    }
    if departs && live == [FULLSCREEN] {
        window_server_destroyed(&mut sim.reactor, id, user, SpaceEventKind::User);
    } else if departs {
        // Not through the event: in tests, any window ordered out passes for a closed one.
        let observations = topology_workflow::WindowServerDestroyedObservations {
            resolved_space: Some(user),
            ordered_in: Some(!hidden),
            suitable: Some(true),
        };
        sim.reactor.commit_test(|reactor, changes| {
            let kind = SpaceEventKind::User;
            reactor.reconcile_native_departure(changes, id, user, kind, observations);
        });
    }
    sim.settle().unwrap();
    show_space(sim, Some(1), listed.then_some(window));
    window_server::set_window_spaces_override(id, Some(vec![FULLSCREEN]));
    window_server_appeared(&mut sim.reactor, id, fullscreen, SpaceEventKind::Fullscreen);
    sim.settle().unwrap();
    show_space(sim, Some(1), Some(window));
    if stand_in {
        let mut info = make_window_info(SCREEN, Some(other_id), "Stand-in", None);
        info.is_standard = false;
        window_server::set_window_spaces_override(other_id, Some(vec![FULLSCREEN]));
        let known = vec![window, other];
        sim.reactor.discover_test_windows(window.pid, vec![(other, info)], known);
        let source = super::super::WindowInvalidationSource::AxDestroyedNotification;
        sim.reactor.handle_loop_event(Event::WindowInvalidated(other, source));
        sim.reactor.handle_loop_event(Event::WindowClosed(other_id));
        sim.settle().unwrap();
    }
    show_space(sim, None, Some(window));
}

#[test]
fn a_window_that_leaves_before_it_is_known_to_be_in_full_screen_keeps_the_keyboard() {
    let (tile, float) = (Open(false, 0), Open(true, 0));
    let cases: [&[Action]; 4] = [&[tile], &[tile, tile], &[tile, float], &[float, tile]];
    // Where macOS says the window is when it leaves.
    let lives: [&[u64]; 3] = [&[FULLSCREEN], &[], &[1]];
    for (actions, live) in cases.iter().flat_map(|case| lives.map(|live| (case, live))) {
        for bits in 0..16 {
            let stages = [1, 2, 4, 8].map(|bit| bits & bit != 0);
            let mut sim = reach(1, actions);
            sim.pause().unwrap();
            let window = sim.key.unwrap();
            sim.asked = 0;
            enter_fullscreen_by_departure(&mut sim, window, live, stages);
            let case = format!("{actions:?}, live: {live:?}, {stages:?}");
            assert_eq!((sim.key, sim.asked), (Some(window), 0), "{case}");
            assert!(sim.reactor.windows.is_window_native_fullscreen_suspended(window), "{case}");
        }
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_window_moved_to_another_desktop_leaves_the_focus_to_an_empty_one() {
    let mut sim = reach(1, &[Open(false, 0)]);
    let window = sim.key.unwrap();
    let id = WindowServerId::new(window.idx.get());
    show_space(&mut sim, Some(1), None);
    window_server::set_window_spaces_override(id, Some(vec![2]));
    sim.order.clear();
    sim.away = Some(window);
    sim.reorder();
    window_server_destroyed(&mut sim.reactor, id, SpaceId::new(1), SpaceEventKind::User);
    show_space(&mut sim, Some(1), None);
    assert_eq!(sim.front, Some(FIRST_PID - 1));
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_window_that_its_app_hides_leaves_the_focus_to_the_desktop() {
    for departs in [false, true] {
        let mut sim = reach(1, &[Open(false, 0)]);
        sim.pause().unwrap();
        let window = sim.key.take().unwrap();
        let id = WindowServerId::new(window.idx.get());
        show_space(&mut sim, Some(1), None);
        // Closed to the background, as Electron apps do: the window lives on, ordered out.
        window_server::set_window_ordered_in_override(id, Some(false));
        sim.order.clear();
        sim.away = Some(window);
        sim.reorder();
        sim.reactor.handle_loop_event(Event::WindowServerHidden(id));
        if departs {
            let observations = topology_workflow::WindowServerDestroyedObservations {
                resolved_space: Some(SpaceId::new(1)),
                ordered_in: Some(false),
                suitable: Some(true),
            };
            sim.reactor.commit_test(|reactor, changes| {
                let (space, kind) = (SpaceId::new(1), SpaceEventKind::User);
                reactor.reconcile_native_departure(changes, id, space, kind, observations);
            });
        }
        show_space(&mut sim, Some(1), None);
        sim.pause().unwrap();
        assert_eq!(sim.front, Some(FIRST_PID - 1), "departs: {departs}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn the_desktop_does_not_take_the_focus_from_a_window_that_opens_but_does_if_it_is_gone() {
    // Another window opens, or gets the focus, just before Rift stops waiting for full screen.
    for (opens, gone) in [(true, false), (true, true), (false, true)] {
        let mut sim = reach(1, &[Switch(1), Open(false, 0), Switch(0), Open(false, 0)]);
        sim.pause().unwrap();
        let window = sim.key.take().unwrap();
        let other = sim.left[&1].0;
        let id = WindowServerId::new(window.idx.get());
        show_space(&mut sim, Some(1), None);
        window_server::set_window_ordered_in_override(id, Some(false));
        sim.order.retain(|&w| w != window);
        sim.away = Some(window);
        sim.reorder();
        sim.reactor.handle_loop_event(Event::WindowServerHidden(id));
        show_space(&mut sim, Some(1), None);
        let limit = sim.reactor.focus.leaves_by.unwrap();
        let app = sim.requests.keys().position(|&pid| pid == window.pid).unwrap();
        let new = opens.then(|| sim.open(false, app + sim.requests.len()));
        if !opens {
            let focus_window = Some((other, None));
            sim.reactor.submit_focus(FocusPlan { focus_window, ..Default::default() }, None);
        }
        let case = format!("opens: {opens}, gone: {gone}");
        sim.reactor.expire_focus(limit);
        assert!(window_server::TEST_DESKTOP_FOCUS_DISPLAYS.take().is_empty(), "{case}");
        if gone {
            sim.reactor.cancel_focus();
            sim.obey();
            if let Some(new) = new {
                sim.close(new, None);
            }
        }
        sim.settle().unwrap();
        sim.pause().unwrap();
        let expected = if gone { FIRST_PID - 1 } else { window.pid };
        assert_eq!((sim.front, sim.key), (Some(expected), new.filter(|_| !gone)), "{case}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}

/// The first window of an app is in full screen, and the display shows the desktop.
fn with_sibling_in_fullscreen(salt: u32) -> (Sim, WindowId) {
    let mut sim = reach(salt, &[Open(false, 0)]);
    sim.pause().unwrap();
    let window = sim.key.unwrap();
    enter_fullscreen(&mut sim, window, 0);
    show_space(&mut sim, Some(1), Some(window));
    (sim, window)
}

#[test]
fn a_moved_window_leaves_the_focus_to_the_desktop_beside_a_full_screen_sibling() {
    let (mut sim, fullscreen) = with_sibling_in_fullscreen(1);
    let window = sim.open(false, 1);
    assert_eq!(window.pid, fullscreen.pid);
    sim.settle().unwrap();
    show_space(&mut sim, Some(1), Some(fullscreen));
    let id = WindowServerId::new(window.idx.get());
    window_server::set_window_spaces_override(id, Some(vec![2]));
    sim.order.clear();
    sim.reorder();
    window_server_destroyed(&mut sim.reactor, id, SpaceId::new(1), SpaceEventKind::User);
    show_space(&mut sim, Some(1), Some(fullscreen));
    assert_eq!(sim.front, Some(FIRST_PID - 1));
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn a_window_closed_at_once_leaves_the_focus_to_the_next_beside_a_full_screen_sibling() {
    // At any time after it opened.
    for (heard, salt) in (0..6).flat_map(|heard| (1..10).map(move |salt| (heard, salt))) {
        let (mut sim, fullscreen) = with_sibling_in_fullscreen(salt);
        let next = sim.open(false, 0);
        sim.pause().unwrap();
        let window = sim.open(false, 2);
        assert_eq!(window.pid, fullscreen.pid);
        for _ in 0..heard.min(sim.events.len()) {
            let (_, event) = sim.events.remove(0);
            sim.reactor.handle_loop_event(event);
        }
        sim.close(window, None);
        sim.pause().unwrap();
        assert_eq!(sim.key, Some(next), "heard: {heard}, salt {salt}");
    }
    window_server::set_space_window_list_for_connection_override(None);
}
