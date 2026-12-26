use test_log::test;

use super::*;
use crate::common::config::{AppWorkspaceRule, VirtualWorkspaceSettings};

const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 34. },
    size: CGSize { width: 1470., height: 922. },
};

fn app(pid: pid_t) -> WindowId { WindowId::new(pid, 1) }

fn open(apps: &mut Apps, reactor: &mut Reactor, pid: pid_t) {
    let frame = CGRect::new(CGPoint::new(285., 135.), CGSize::new(900., 720.));
    let mut info = make_window_info(frame, None, "Window", None);
    info.is_resizable = pid != 3;
    apps.make_app_and_settle(reactor, pid, vec![info]);
    let id = reactor.test_window_server_id(app(pid));
    window_server::set_window_spaces_override(id, Some(vec![1]));
}

fn take_focus(apps: &mut Apps, reactor: &mut Reactor, pid: pid_t) {
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::WindowServerFocusChanged(app(pid), SpaceId::new(1), None));
    reactor.expire_focus(Instant::now() + Duration::from_secs(2));
    apps.requests();
}

/// The windows on the screen, and those that took focus with whether it was in place.
type Settled = (Vec<(WindowId, CGRect)>, Vec<(WindowId, bool)>);

fn settle(apps: &mut Apps, reactor: &mut Reactor) -> Settled {
    let mut focused = Vec::new();
    for _ in 0..4 {
        let requests = apps.requests();
        for request in &requests {
            match request {
                Request::Stack(..) => panic!("a switch must not restack"),
                Request::Focus(window, authority, mode) if authority.is_current() => {
                    focused.push((*window, matches!(mode, focus::FocusMode::NativeInPlace)));
                }
                _ => {}
            }
        }
        reactor.handle_events(apps.simulate_events_for_requests(requests));
        reactor.release_parks(Instant::now() + Duration::from_secs(1));
    }
    let windows = apps.windows.iter().map(|(&window, state)| (window, state.frame));
    (windows.filter(|(_, frame)| focus::overlaps(frame, &SCREEN)).collect(), focused)
}

/// Two windows of a workspace in the floating layout, under a third that a rule floats.
#[test]
fn a_floating_workspace_comes_back_as_it_was_left() {
    let switch = |reactor: &mut Reactor, workspace| {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
    };
    for (floating_first, focused, twice) in [
        (true, 1, false),
        (true, 3, true),
        (false, 1, true),
        (false, 3, false),
    ] {
        let mut apps = Apps::new();
        let mut reactor = test_reactor_with_workspace_settings(&VirtualWorkspaceSettings {
            app_rules: vec![AppWorkspaceRule {
                is_resizable: Some(false),
                floating: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        });
        reactor.handle_event(space_state_event(vec![SCREEN], vec![Some(SpaceId::new(1))]));
        open(&mut apps, &mut reactor, 9);
        switch(&mut reactor, 1);
        let layout = LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Floating,
        };
        for pid in [1, 2, 3] {
            if floating_first == (pid == 3) {
                reactor.handle_test_layout_command(layout.clone());
            }
            open(&mut apps, &mut reactor, pid);
        }
        reactor.handle_test_layout_command(layout);
        apps.simulate_until_quiet(&mut reactor);
        reactor.window_notify_tx = Some(actor::channel().0);
        reactor.config.settings.focus_follows_mouse = true;
        set_window_order(&reactor, &[app(3), app(2), app(1)]);
        take_focus(&mut apps, &mut reactor, 3);
        for pid in [1, 2, 3, 2, 3, 1, 3, focused] {
            if reactor.main_window() != Some(app(pid)) {
                assert!(hover_focuses(&mut apps, &mut reactor, app(pid)), "{pid}");
            }
        }

        // The app moves its window.
        let moved = &mut apps.windows.get_mut(&app(3)).unwrap().frame;
        moved.origin.x += 40.;
        let moved = *moved;
        let up = Some(MouseState::Up);
        let report = || Event::WindowFrameChanged(app(3), moved, None, Requested(false), up);
        reactor.handle_event(report());
        let (left, _) = settle(&mut apps, &mut reactor);
        assert_eq!(left.len(), 3);
        assert!(left.contains(&(app(3), moved)));

        if twice {
            // Before the frames of the first switch are confirmed.
            switch(&mut reactor, 0);
            switch(&mut reactor, 1);
        }
        switch(&mut reactor, 0);
        let away = settle(&mut apps, &mut reactor).0;
        assert_eq!(away.iter().map(|(window, _)| *window).collect::<Vec<_>>(), [app(9)]);
        // A late report of its old place must not bring a hidden window back.
        apps.windows.get_mut(&app(3)).unwrap().frame = moved;
        reactor.handle_event(report());
        assert_eq!(settle(&mut apps, &mut reactor).0, away);
        let home = reactor.test_workspace(SpaceId::new(1), 1);
        assert_eq!(reactor.windows.workspace_for_window(app(3)), Some(home));
        take_focus(&mut apps, &mut reactor, 9);

        switch(&mut reactor, 1);
        assert_eq!(settle(&mut apps, &mut reactor), (left, vec![(app(focused), true)]));
    }
    window_server::set_space_window_list_for_connection_override(None);
}
