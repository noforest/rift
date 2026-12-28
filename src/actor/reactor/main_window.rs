use std::time::Instant;

use super::Event;
use crate::actor::app::{Quiet, WindowId, pid_t};
use crate::common::collections::HashMap;
use crate::sys::screen::SpaceId;

#[derive(Default)]
pub(crate) struct MainWindowTracker {
    apps: HashMap<pid_t, AppState>,
    global_frontmost: Option<pid_t>,
    /// The apps that macOS can activate once the active one is gone, latest first.
    recent: Vec<pid_t>,
    /// Whether each app has a Dock icon: macOS passes over the others.
    regular: HashMap<pid_t, bool>,
    pub(super) frontmost_since: Option<Instant>,
    window_server_focus: Option<WindowId>,
    window_server_focus_authoritative: bool,
    native_space: Option<SpaceId>,
    sampled_at: Option<Instant>,
    /// When Rift gave the focus to the desktop, until a click or a window takes it.
    pub(super) desktop_since: Option<Instant>,
    /// The window last focused without a raise, and the front window of its app, which
    /// WindowServer reports as focused instead. `None` once it closed: the next one is in front.
    pub(super) in_place: Option<(WindowId, Option<WindowId>)>,
}

struct AppState {
    is_frontmost: bool,
    frontmost_is_quiet: Quiet,
    main_window: Option<WindowId>,
    previous_main_window: Option<WindowId>,
}

#[cfg(not(test))]
fn has_dock_icon(pid: pid_t) -> bool {
    use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .is_none_or(|app| app.activationPolicy() == NSApplicationActivationPolicy::Regular)
}

#[cfg(test)]
fn has_dock_icon(pid: pid_t) -> bool {
    TEST_DOCK_ICON_QUERIES.set(TEST_DOCK_ICON_QUERIES.get() + 1);
    TEST_NO_DOCK_ICON.get() != Some(pid)
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_NO_DOCK_ICON: std::cell::Cell<Option<pid_t>> = const { std::cell::Cell::new(None) };
    pub(super) static TEST_DOCK_ICON_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl MainWindowTracker {
    #[must_use]
    pub fn handle_event(&mut self, event: &Event) -> Option<WindowId> {
        let (event_pid, quiet_edge) = match event {
            &Event::ApplicationLaunched {
                pid, is_frontmost, main_window, ..
            } => {
                self.apps.insert(pid, AppState {
                    is_frontmost,
                    frontmost_is_quiet: Quiet::No,
                    main_window,
                    previous_main_window: None,
                });
                (pid, Quiet::No)
            }
            &Event::ApplicationThreadTerminated(pid) => {
                self.apps.remove(&pid);
                self.forget_app(pid);
                if self.window_server_focus.is_some_and(|wid| wid.pid == pid) {
                    self.window_server_focus = None;
                }
                return None;
            }
            // Also comes for apps that Rift does not follow.
            &Event::ApplicationTerminated(pid) => {
                self.forget_app(pid);
                return None;
            }
            &Event::ApplicationActivated(pid, quiet) => {
                let app = self.apps.get_mut(&pid)?;
                app.is_frontmost = true;
                app.frontmost_is_quiet = quiet;
                (pid, quiet)
            }
            &Event::ApplicationDeactivated(pid) => {
                let app = self.apps.get_mut(&pid)?;
                app.is_frontmost = false;
                return None;
            }
            &Event::ApplicationGloballyActivated(pid) => {
                if self.global_frontmost != Some(pid) {
                    self.frontmost_since = Some(Instant::now());
                }
                self.global_frontmost = Some(pid);
                if self.is_regular(pid) {
                    self.recent.retain(|&other| other != pid);
                    self.recent.insert(0, pid);
                }
                let Some(app) = self.apps.get_mut(&pid) else {
                    return None;
                };
                app.is_frontmost = true;
                (pid, app.frontmost_is_quiet)
            }
            &Event::ApplicationGloballyDeactivated(pid) => {
                if self.global_frontmost == Some(pid) {
                    self.global_frontmost = None;
                }
                if let Some(app) = self.apps.get_mut(&pid) {
                    app.is_frontmost = false;
                }
                return None;
            }
            &Event::ApplicationMainWindowChanged(pid, wid, quiet) => {
                let app = self.apps.get_mut(&pid)?;
                if app.main_window != wid {
                    app.previous_main_window = std::mem::replace(&mut app.main_window, wid);
                }
                (pid, quiet)
            }
            &Event::WindowServerFocusChanged(wid, space, at) => {
                if at.is_some_and(|at| self.native_sample_is_stale(at)) {
                    return None;
                }
                self.native_space = Some(space);
                self.sampled_at = at;
                self.desktop_since = None;
                self.window_server_focus_authoritative = true;
                self.window_server_focus = Some(wid);
                return None;
            }
            _ => return None,
        };
        // Once WindowServer focus has produced a result, AX activation/main-window
        // events remain useful as metadata and cold-start fallback only. Letting
        // them emit focus here can replay the previous native focus while the new
        // 808/815 resolution is still in flight.
        if self.window_server_focus_authoritative {
            return None;
        }
        if Some(event_pid) == self.global_frontmost && quiet_edge == Quiet::No {
            if let Some(wid) = self.main_window() {
                return Some(wid);
            }
        }
        None
    }

    /// Correct the window that `event` reports as focused when `in_place` has focus behind it.
    /// `target` is the window about to take focus, and whether it was just focused in place.
    pub(super) fn resolve_in_place(
        &mut self,
        event: &mut Event,
        target: Option<(WindowId, bool)>,
    ) {
        match event {
            Event::WindowServerFocusChanged(window, ..)
            | Event::FocusVerified(_, _, Some(window), _) => {
                match target {
                    Some((target, true)) if target.pid == window.pid => {
                        self.in_place = Some((target, Some(*window)));
                    }
                    Some((target, false)) if target == *window => self.in_place = None,
                    _ => {}
                }
                // Any other window came to the front by itself.
                self.in_place = self.in_place.filter(|(focused, front)| {
                    front.map_or(focused.pid == window.pid, |front| front == *window)
                });
                if let Some((focused, front)) = &mut self.in_place {
                    *front = Some(*window);
                    *window = *focused;
                }
            }
            &mut Event::ApplicationActivated(pid, _) => {
                // Its app knows which window has focus, behind the one WindowServer reports.
                if target.is_none()
                    && self.global_frontmost == Some(pid)
                    && let Some(front) = self.window_server_focus.filter(|front| front.pid == pid)
                    && let Some(main) = self.app_main_window(pid).filter(|&main| main != front)
                {
                    self.in_place = Some((main, Some(front)));
                    self.window_server_focus = Some(main);
                }
            }
            &mut Event::ApplicationMainWindowChanged(pid, Some(main), _) => {
                if let Some((target, false)) = target
                    && self.in_place == Some((target, Some(main)))
                {
                    // A click can have given focus to the front window: have the next sample tell.
                    self.in_place = None;
                }
                if target.is_none()
                    && let Some(space) = self.native_space
                    && let Some((focused, front)) = self.in_place
                    && focused.pid == pid
                    && focused != main
                {
                    // The app moved focus, possibly to its front window: no sample would tell.
                    // A late event can come first, so follow the next one too.
                    self.in_place = Some((main, front));
                    let _ = self.handle_event(event);
                    *event = Event::WindowServerFocusChanged(main, space, None);
                }
            }
            _ => {}
        }
    }

    pub(super) fn replace_window(&mut self, wid: WindowId, replacement: Option<WindowId>) {
        self.in_place = self
            .in_place
            .filter(|&(focused, _)| wid != focused)
            .map(|(focused, front)| (focused, front.filter(|&front| wid != front)));
        if self.window_server_focus == Some(wid) {
            self.window_server_focus = None;
        }
        if let Some(app) = self.apps.get_mut(&wid.pid)
            && app.main_window == Some(wid)
        {
            app.main_window = replacement;
        }
    }

    /// The desktop just took focus, which macOS reports late, or never if Finder was active.
    pub(super) fn focus_desktop(&mut self) {
        self.window_server_focus = None;
        self.sampled_at = Some(Instant::now());
        self.desktop_since = self.sampled_at;
        if let Some(app) = self.global_frontmost.and_then(|pid| self.apps.get_mut(&pid)) {
            app.is_frontmost = false;
        }
    }

    pub fn main_window(&self) -> Option<WindowId> {
        let Some(pid) = self.global_frontmost else {
            return None;
        };
        if let Some(window) = self.window_server_focus.filter(|window| window.pid == pid) {
            return Some(window);
        }
        match self.apps.get(&pid) {
            Some(&AppState {
                is_frontmost: true,
                main_window: Some(window),
                ..
            }) => Some(window),
            _ => None,
        }
    }

    pub fn native_sample_is_stale(&self, at: Instant) -> bool {
        self.sampled_at.is_some_and(|last| at < last)
    }

    pub fn native_focus_at(&self, window: WindowId, space: Option<SpaceId>) -> bool {
        self.window_server_focus == Some(window) && self.native_space == space
    }

    pub fn window_server_focus(&self) -> Option<WindowId> { self.window_server_focus }

    pub fn is_globally_frontmost(&self, pid: pid_t) -> bool { self.global_frontmost == Some(pid) }

    pub fn global_frontmost(&self) -> Option<pid_t> { self.global_frontmost }

    pub(super) fn is_regular(&mut self, pid: pid_t) -> bool {
        // shortcut: read once, when an app that gets its Dock icon later matters, read it again.
        *self.regular.entry(pid).or_insert_with(|| has_dock_icon(pid))
    }

    fn forget_app(&mut self, pid: pid_t) {
        self.recent.retain(|&other| other != pid);
        self.regular.remove(&pid);
    }

    /// The app that macOS would activate if the active one went away.
    pub(super) fn previous_app(&self) -> Option<pid_t> {
        self.recent.iter().copied().find(|&pid| Some(pid) != self.global_frontmost)
    }

    pub(super) fn note_previous_app(&mut self, pid: pid_t) {
        self.recent.retain(|&other| other != pid);
        let at = self.recent.iter().position(|&other| Some(other) != self.global_frontmost);
        self.recent.insert(at.unwrap_or(self.recent.len()), pid);
    }

    pub fn app_main_window(&self, pid: pid_t) -> Option<WindowId> {
        self.apps.get(&pid)?.main_window
    }

    pub fn app_previous_main_window(&self, pid: pid_t) -> Option<WindowId> {
        self.apps.get(&pid)?.previous_main_window
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use test_log::test;

    use super::super::testing::{Apps, make_windows, space_state_event};
    use super::super::{Event, Quiet, Reactor, SpaceId, WindowId};
    use super::{AppState, MainWindowTracker};
    use crate::layout_engine::LayoutEngine;

    #[test]
    fn window_server_focus_supersedes_ax_focus_events() {
        let ax_window = WindowId::new(7, 1);
        let server_window = WindowId::new(7, 2);
        let stale_window = WindowId::new(7, 3);
        let mut tracker = MainWindowTracker::default();
        tracker.global_frontmost = Some(7);
        tracker.apps.insert(7, AppState {
            is_frontmost: true,
            frontmost_is_quiet: Quiet::No,
            main_window: Some(ax_window),
            previous_main_window: None,
        });

        assert_eq!(tracker.main_window(), Some(ax_window));
        assert_eq!(
            tracker.handle_event(&Event::WindowServerFocusChanged(
                server_window,
                SpaceId::new(1),
                None
            )),
            None
        );
        assert_eq!(tracker.main_window(), Some(server_window));

        assert_eq!(
            tracker.handle_event(&Event::ApplicationMainWindowChanged(
                7,
                Some(stale_window),
                Quiet::No,
            )),
            None,
            "AX must not drive focus after native authority is initialized"
        );
        assert_eq!(tracker.main_window(), Some(server_window));

        let _ = tracker.handle_event(&Event::ApplicationMainWindowChanged(
            7,
            Some(ax_window),
            Quiet::No,
        ));

        tracker.replace_window(server_window, None);
        assert_eq!(tracker.main_window(), Some(ax_window));
    }

    #[test]
    fn a_resolved_activation_tells_which_window_has_focus_behind_the_front_one() {
        let (front, behind) = (WindowId::new(7, 1), WindowId::new(7, 2));
        let mut tracker = MainWindowTracker::default();
        tracker.global_frontmost = Some(7);
        tracker.apps.insert(7, AppState {
            is_frontmost: true,
            frontmost_is_quiet: Quiet::No,
            main_window: Some(behind),
            previous_main_window: None,
        });
        let sample = Event::WindowServerFocusChanged(front, SpaceId::new(1), None);
        let _ = tracker.handle_event(&sample);
        assert_eq!(tracker.main_window(), Some(front));

        tracker.resolve_in_place(&mut Event::ApplicationActivated(7, Quiet::No), None);
        assert_eq!(tracker.main_window(), Some(behind));
    }

    #[test]
    fn it_tracks_frontmost_app_and_main_window_correctly() {
        use Event::*;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutEngine::new(
            &crate::common::config::VirtualWorkspaceSettings::default(),
            &crate::common::config::LayoutSettings::default(),
        ));
        let space = SpaceId::new(1);
        let screen_frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1920., 1080.));
        reactor.handle_event(space_state_event(vec![screen_frame], vec![Some(space)]));
        assert_eq!(None, reactor.main_window());

        reactor.handle_event(ApplicationGloballyActivated(1));
        reactor.handle_events(apps.make_app_with_opts(
            1,
            make_windows(2),
            Some(WindowId::new(1, 1)),
            true,
            true,
        ));
        reactor.handle_events(apps.make_app_with_opts(2, make_windows(2), None, false, true));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(1, 1))
        );

        reactor.handle_event(ApplicationGloballyDeactivated(1));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationActivated(2, Quiet::No));
        reactor.handle_event(ApplicationGloballyActivated(2));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationMainWindowChanged(
            2,
            Some(WindowId::new(2, 2)),
            Quiet::No,
        ));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(2, 2))
        );
        reactor.handle_event(ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 2)),
            Quiet::No,
        ));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        reactor.handle_event(ApplicationDeactivated(1));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        reactor.handle_event(ApplicationDeactivated(2));
        assert_eq!(None, reactor.main_window());

        reactor.handle_event(ApplicationGloballyActivated(3));
        assert_eq!(None, reactor.main_window());

        reactor.handle_events(apps.make_app_with_opts(
            3,
            make_windows(2),
            Some(WindowId::new(3, 1)),
            true,
            true,
        ));
        assert_eq!(Some(WindowId::new(3, 1)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(3, 1))
        );
    }

    #[test]
    fn it_does_not_update_layout_for_quiet_raises() {
        use Event::*;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutEngine::new(
            &crate::common::config::VirtualWorkspaceSettings::default(),
            &crate::common::config::LayoutSettings::default(),
        ));
        let space = SpaceId::new(1);
        let screen_frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1920., 1080.));
        reactor.handle_event(space_state_event(vec![screen_frame], vec![Some(space)]));

        reactor.handle_event(ApplicationGloballyActivated(1));
        reactor.handle_events(apps.make_app_with_opts(
            1,
            make_windows(2),
            Some(WindowId::new(1, 1)),
            true,
            true,
        ));
        reactor.handle_events(apps.make_app_with_opts(2, make_windows(2), None, false, true));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(1, 1))
        );

        reactor.handle_event(ApplicationGloballyDeactivated(1));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationGloballyActivated(2));
        reactor.handle_event(ApplicationActivated(2, Quiet::Yes));
        assert_eq!(None, reactor.main_window());
        reactor.handle_event(ApplicationMainWindowChanged(
            2,
            Some(WindowId::new(2, 2)),
            Quiet::Yes,
        ));
        assert_eq!(Some(WindowId::new(2, 2)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(1, 1))
        );

        reactor.handle_event(ApplicationActivated(2, Quiet::No));
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(2, 2))
        );

        reactor.handle_event(ApplicationMainWindowChanged(
            2,
            Some(WindowId::new(2, 1)),
            Quiet::Yes,
        ));
        assert_eq!(Some(WindowId::new(2, 1)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(2, 2))
        );

        reactor.handle_event(ApplicationActivated(1, Quiet::Yes));
        reactor.handle_event(ApplicationGloballyActivated(1));
        assert_eq!(Some(WindowId::new(1, 1)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(2, 2))
        );

        reactor.handle_event(ApplicationMainWindowChanged(
            1,
            Some(WindowId::new(1, 2)),
            Quiet::No,
        ));
        assert_eq!(Some(WindowId::new(1, 2)), reactor.main_window());
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(1, 2))
        );
    }

    #[test]
    fn it_selects_main_window_when_space_is_enabled() {
        use Event::*;
        let mut apps = Apps::new();
        let mut reactor = Reactor::new_for_test(LayoutEngine::new(
            &crate::common::config::VirtualWorkspaceSettings::default(),
            &crate::common::config::LayoutSettings::default(),
        ));
        let pid = 3;
        let windows = make_windows(2);
        let space = SpaceId::new(1);
        let screen_frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1920., 1080.));
        reactor.handle_event(space_state_event(vec![screen_frame], vec![Some(space)]));

        reactor.handle_events(apps.make_app_with_opts(
            pid,
            windows,
            Some(WindowId::new(3, 1)),
            false,
            true,
        ));

        reactor.handle_event(space_state_event(vec![screen_frame], vec![None]));
        reactor.handle_event(ApplicationActivated(3, Quiet::No));
        reactor.handle_event(ApplicationGloballyActivated(3));
        reactor.discover_test_windows(pid, vec![], vec![WindowId::new(3, 1), WindowId::new(3, 2)]);
        assert_eq!(Some(WindowId::new(3, 1)), reactor.main_window());

        reactor.handle_event(space_state_event(vec![screen_frame], vec![Some(space)]));
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(WindowId::new(3, 1))
        );
    }
}
