use test_log::test;

use super::*;
use crate::common::config::{AppWorkspaceRule, VirtualWorkspaceSettings};

const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 34. },
    size: CGSize { width: 1470., height: 922. },
};
const CLOSED: WindowInvalidationSource = WindowInvalidationSource::AxDestroyedNotification;

fn app(pid: pid_t) -> WindowId { WindowId::new(pid, 1) }

fn switch(apps: &mut Apps, reactor: &mut Reactor, workspace: usize) {
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
    apps.simulate_until_quiet(reactor);
    reactor.release_parks(Instant::now() + Duration::from_secs(1));
    apps.simulate_until_quiet(reactor);
}

fn open(apps: &mut Apps, reactor: &mut Reactor, pid: pid_t) {
    let frame = CGRect::new(CGPoint::new(285., 135.), CGSize::new(900., 720.));
    apps.make_app_and_settle(reactor, pid, vec![make_window_info(frame, None, "Window", None)]);
    let id = reactor.test_window_server_id(app(pid));
    window_server::set_window_spaces_override(id, Some(vec![1]));
    window_server::set_window_ordered_in_override(id, Some(true));
}

/// App 3 beside app 1 on the first workspace, shown, and app 2 on the second.
fn two_workspaces(rule: Option<AppWorkspaceRule>) -> (Apps, Reactor) {
    let mut apps = Apps::new();
    let mut reactor = test_reactor_with_workspace_settings(&VirtualWorkspaceSettings {
        app_rules: rule.into_iter().collect(),
        ..Default::default()
    });
    reactor.config.settings.auto_switch_workspace_on_activation = false;
    reactor.config.settings.focus_follows_mouse = true;
    reactor.handle_event(space_state_event(vec![SCREEN], vec![Some(SpaceId::new(1))]));
    switch(&mut apps, &mut reactor, 1);
    open(&mut apps, &mut reactor, 2);
    switch(&mut apps, &mut reactor, 0);
    open(&mut apps, &mut reactor, 1);
    open(&mut apps, &mut reactor, 3);
    (apps, reactor)
}

fn order_out(reactor: &mut Reactor) {
    let id = reactor.test_window_server_id(app(3));
    window_server::set_window_ordered_in_override(id, Some(false));
    reactor.handle_event(Event::WindowServerHidden(id));
}

/// The app shows its window again, in front, where it was.
fn reopen(apps: &mut Apps, reactor: &mut Reactor, info: WindowInfo, discovered: bool) {
    let (window, id) = (app(3), info.sys_id.unwrap());
    let frame = info.frame;
    apps.windows.insert(window, TestWindowState { frame, ..Default::default() });
    reactor.handle_event(Event::ApplicationGloballyActivated(3));
    reactor.handle_event(Event::ApplicationMainWindowChanged(3, None, Quiet::No));
    reactor.handle_event(Event::ApplicationActivated(3, Quiet::No));
    window_server::set_window_ordered_in_override(id, Some(true));
    if discovered {
        reactor.discover_test_windows(3, vec![(window, info)], vec![window]);
    } else {
        let native = WindowServerInfo {
            id,
            pid: 3,
            layer: 0,
            frame,
            min_frame: CGSize::ZERO,
            max_frame: CGSize::ZERO,
            attributes: Default::default(),
        };
        reactor.handle_event(Event::WindowCreated(window, info, Some(native), None));
    }
    reactor.handle_event(Event::ApplicationMainWindowChanged(3, Some(window), Quiet::No));
}

fn owner(reactor: &mut Reactor) -> Option<usize> {
    let owner = reactor.windows.workspace_for_window(app(3))?;
    reactor.test_workspace_ids(SpaceId::new(1)).iter().position(|&id| id == owner)
}

fn on_screen(apps: &Apps, pid: pid_t) -> bool {
    focus::overlaps(&apps.windows[&app(pid)].frame, &SCREEN)
}

#[test]
fn a_window_closed_on_a_hidden_workspace_reopens_on_the_active_one() {
    for (fading, floating, discovered) in [
        (false, true, false),
        (true, true, true),
        (false, false, true),
        (true, false, false),
    ] {
        let case = format!("fading: {fading}, floating: {floating}, discovered: {discovered}");
        let rule = AppWorkspaceRule {
            app_id: Some("com.testapp3".into()),
            floating: Some(true),
            ..Default::default()
        };
        let (mut apps, mut reactor) = two_workspaces(floating.then_some(rule));
        let info = reactor.windows.window(app(3)).unwrap().info.clone();
        // It leaves the screen a moment after it closes: the switch can come in between.
        if fading {
            reactor.handle_event(Event::WindowInvalidated(app(3), CLOSED));
            switch(&mut apps, &mut reactor, 1);
        } else {
            switch(&mut apps, &mut reactor, 1);
            reactor.handle_event(Event::WindowInvalidated(app(3), CLOSED));
        }
        order_out(&mut reactor);
        reactor.discover_test_windows(3, vec![], vec![]);
        apps.requests();

        reopen(&mut apps, &mut reactor, info, discovered);
        assert_eq!(owner(&mut reactor), Some(1), "{case}");
        let requests = apps.requests();
        assert!(
            !requests.iter().any(|request| match request {
                Request::Focus(window, ..) => *window != app(3),
                Request::Stack(windows, _) => windows.last() != Some(&app(3)),
                _ => false,
            }),
            "nothing may come in front of it, {case}"
        );
        for event in apps.simulate_events_for_requests(requests) {
            reactor.handle_event(event);
        }
        apps.simulate_until_quiet(&mut reactor);
        assert!(on_screen(&apps, 3), "{case}");
        let engine = &reactor.layout_manager.layout_engine;
        assert_eq!(engine.focused_window(), Some(app(3)), "{case}");
        assert_eq!(engine.is_window_floating(app(3)), floating, "{case}");

        reactor.window_notify_tx = Some(actor::channel().0);
        set_window_order(&reactor, &[app(3), app(2)]);
        reactor.handle_event(Event::WindowServerFocusChanged(app(3), SpaceId::new(1), None));
        reactor.expire_focus(Instant::now() + Duration::from_secs(2));
        apps.requests();
        for pid in [2, 3] {
            assert!(hover_focuses(&mut apps, &mut reactor, app(pid)), "{pid}, {case}");
        }
        window_server::set_space_window_list_for_connection_override(None);
        switch(&mut apps, &mut reactor, 0);
        assert_eq!([1, 2, 3].map(|pid| on_screen(&apps, pid)), [true, false, false], "{case}");
        switch(&mut apps, &mut reactor, 1);
        assert_eq!([1, 2, 3].map(|pid| on_screen(&apps, pid)), [false, true, true], "{case}");
    }
}

#[test]
fn a_hidden_window_its_app_did_not_close_keeps_its_workspace() {
    for case in ["blink", "ordered out first", "app hidden", "native tab", "rule"] {
        let rule = AppWorkspaceRule {
            app_id: Some("com.testapp3".into()),
            workspace: Some(WorkspaceSelector::Index(0)),
            ..Default::default()
        };
        let (mut apps, mut reactor) = two_workspaces((case == "rule").then_some(rule));
        let mut info = reactor.windows.window(app(3)).unwrap().info.clone();
        switch(&mut apps, &mut reactor, 1);
        let closed = Event::WindowInvalidated(app(3), CLOSED);
        match case {
            "blink" => reactor.handle_event(closed),
            // As when the session locks.
            "ordered out first" => {
                order_out(&mut reactor);
                reactor.handle_event(closed);
            }
            "app hidden" => {
                reactor.handle_event(Event::WindowMinimized(app(3)));
                order_out(&mut reactor);
                reactor.handle_event(Event::WindowServerUnhidden(info.sys_id.unwrap()));
                reactor.handle_event(Event::WindowDeminiaturized(app(3)));
            }
            _ => {
                reactor.handle_event(closed);
                order_out(&mut reactor);
                info.has_native_tabs = case == "native tab";
            }
        }
        reopen(&mut apps, &mut reactor, info, false);
        assert_eq!(owner(&mut reactor), Some(0), "{case}");
    }
}
