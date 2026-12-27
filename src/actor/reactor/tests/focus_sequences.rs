//! Plays random user actions against the reactor and a small simulated macOS, whose threads
//! report late and in any order, then checks what the user sees: focus, order, places.
//! `RIFT_SEQUENCES=<seeds>` plays more of them.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use test_log::test;

use super::*;
use crate::actor::window_notify;
use crate::common::config::{AppWorkspaceRule, LayoutSettings, VirtualWorkspaceSettings};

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
}

impl Sim {
    fn new() -> Sim {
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
        let previous = self.front.replace(pid);
        let main = self.main.insert(pid, window);
        self.key = Some(window);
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
        let mut requests = Vec::new();
        for (&pid, rx) in &mut self.requests {
            requests.extend(std::iter::from_fn(|| Some((pid, rx.try_recv().ok()?.1))));
        }
        for (pid, request) in requests {
            match request {
                Request::Focus(window, authority, mode) if authority.is_current() => {
                    use focus::{FocusExecution, FocusMode};
                    let result = match mode {
                        _ if !self.order.contains(&window) => FocusExecution::Missing,
                        FocusMode::AlreadyFocused => FocusExecution::AlreadyFocused,
                        _ if !authority.try_issue() => FocusExecution::Cancelled,
                        FocusMode::NativeInPlace => {
                            self.make_key(window, false);
                            FocusExecution::NativeOnly
                        }
                        FocusMode::NativeFirst => {
                            self.make_key(window, true);
                            FocusExecution::NativeOnly
                        }
                        FocusMode::Raise => {
                            self.make_key(window, true);
                            FocusExecution::Issued
                        }
                    };
                    self.send(pid, Event::FocusExecuted(window, authority.generation, result));
                }
                Request::Stack(windows, authority) => {
                    for window in windows {
                        if self.order.contains(&window) && authority.try_issue() {
                            self.raise(window);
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
                    let known_visible =
                        self.order.iter().copied().filter(|w| w.pid == pid).collect();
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
                }
            }
        }
    }

    /// Deliver everything. Events only keep their order within a thread.
    fn settle(&mut self) -> Result<(), String> {
        for _ in 0..5000 {
            self.obey();
            if !self.events.is_empty() {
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

    fn close(&mut self, window: WindowId) {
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
            }
        }
        self.sample();
    }

    fn play(&mut self, step: Step) -> Result<(), String> {
        self.rng = Rng(step.salt | 1);
        self.raised = None;
        let (before, key, settled) = (self.shown(), self.key, self.settled);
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
                self.close(window);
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
        self.pause()?;
        // Either of two actions that close can win, but Rift must agree with macOS.
        if race {
            target = None;
        }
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
        // A focused tile stays below the floats. Raising a float of its own app takes the focus,
        // and giving it back makes some apps raise the tile again: macOS allows no better there.
        if let Some(tile) = self.key.filter(|&key| settled && !self.floats(key))
            && !(tile.pid == SELF_RAISER
                && shown.iter().any(|&w| w.pid == tile.pid && self.floats(w)))
            && let Some(float) =
                shown.iter().find(|&&w| self.floats(w) && self.above(w).contains(&tile))
        {
            return Err(format!("{rule} tile {tile:?} is in front of the float {float:?}"));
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
        // A new tile, or one that an input or a command picks, puts the floats back over the tiles.
        // So does leaving the floating layout, where they were all alike.
        let new_tile = matches!(
            action,
            Open(..) | ToggleFloat | Next | Prev | Click(_) | Activate(_)
        ) && target.is_some_and(|target| !self.floats(target))
            || matches!(action, Layout(_)) && !floating_layout;
        let place = |window| expected.iter().position(|&w| w == window && chosen != Some(w));
        for &window in &shown {
            for front in self.above(window) {
                if place(front).zip(place(window)).is_some_and(|(front, back)| front > back)
                    && !(new_tile && self.floats(front) && !self.floats(window))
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
            let order: Vec<_> = sim.shown().iter().map(|window| window.idx.get()).collect();
            assert_eq!(order, [2, 1, 3]);
            assert_eq!(sim.raised, None, "focused again, the tile's app raised it");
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
                if !tiles.contains(&focused) {
                    order.retain(|&window| window != focused);
                    order.insert(0, focused);
                }
                let mut shown: Vec<_> = sim.shown().into_iter().map(id).collect();
                // Tiles side by side have no visible order.
                shown[3 - tiles.len()..].sort();
                order[3 - tiles.len()..].sort();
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
        for end in [&[Click(2)][..], &[Click(2), Switch(1), Switch(0)], &[Click(2), Hover(0)]] {
            for salt in 1..20 {
                let before = play(salt, &open).shown();
                let sim = play(salt, &[&open[..], end].concat());
                assert_eq!(sim.shown(), before, "{opened:?}, {end:?}, salt {salt}");
                let hovered = matches!(end.last(), Some(Hover(_)));
                assert_eq!(sim.key, Some(before[if hovered { 0 } else { 2 }]));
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
            for (_, at) in &mut sim.reactor.focus.tiles_opened {
                *at = at.checked_sub(Duration::from_secs(60)).unwrap();
            }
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
fn a_new_tile_stays_in_front_while_a_menu_is_open_or_once_another_window_has_focus() {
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
        window_server::set_space_window_list_for_connection_override(None);
        assert_eq!(sim.shown(), [tile, float], "{case}");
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
        let shown = sim.shown();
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
    // The pointer stops on the second window before macOS confirms the command.
    let sim = plays(&[
        (Open(false, 0), false),
        (Open(false, 1), false),
        (Prev, true),
        (Hover(1), false),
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
    sim.close(opened);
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
    assert_eq!((sim.shown(), sim.key), (vec![float, tile], Some(tile)));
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
