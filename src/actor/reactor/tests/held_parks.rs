use test_log::test;

use super::super::managers::HeldParks;
use super::*;
use crate::actor::app::FrameMode;
use crate::sys::executor::Executor;
use crate::sys::timer::Timer;

pub(super) const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 0. },
    size: CGSize { width: 1000., height: 1000. },
};

/// One settled window per workspace, each in its own app, with the first one shown.
pub(super) fn one_window_per_workspace(count: usize) -> (Apps, Reactor) {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(vec![SCREEN], vec![Some(SpaceId::new(1))]));
    for idx in 0..count {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(idx));
        apps.simulate_until_quiet(&mut reactor);
        apps.make_app_and_settle(&mut reactor, idx as i32 + 1, make_windows(1));
    }
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    let _ = apps.requests();
    (apps, reactor)
}

pub(super) fn app(pid: pid_t) -> WindowId { WindowId::new(pid, 1) }

/// Switches, then moves the deadline out of reach of a slow machine.
fn switch(reactor: &mut Reactor, workspace: usize) {
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
    for held in reactor.workspace_switch_manager.held_parks.values_mut() {
        held.deadline = Some(Instant::now() + Duration::from_secs(3600));
    }
}

fn ack(reactor: &mut Reactor, wid: WindowId) {
    let write = reactor.window_tx_store.get(&reactor.test_window_server_id(wid)).unwrap();
    let frame = write.target().expect("pending write");
    let event = Event::WindowFrameChanged(wid, frame, Some(write.txid), Requested(true), None);
    reactor.handle_event(event);
}

/// Has `wid`, hidden, last shown for `time` and until `ago`.
fn last_shown(reactor: &mut Reactor, wid: WindowId, time: Duration, ago: Duration) {
    let until = Instant::now() - ago;
    reactor.windows.note_shown(wid, true, until - time);
    reactor.windows.note_shown(wid, false, until);
}

/// When the parks are due once every reveal has landed.
fn due(reactor: &Reactor) -> Instant {
    reactor.workspace_switch_manager.held_parks[&SpaceId::new(1)].due().unwrap()
}

/// The windows written since the last call, and whether each write shows its window.
fn writes(apps: &mut Apps) -> Vec<(WindowId, bool)> {
    let mut writes: Vec<_> = frame_writes(apps)
        .into_iter()
        .map(|(wid, frame)| (wid, SCREEN.contains(frame.mid())))
        .collect();
    writes.sort_unstable();
    writes
}

#[test]
fn the_old_window_is_parked_once_the_new_one_has_landed() {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    assert_eq!(writes(&mut apps), [(app(2), true)]);
    reactor.arrange_test(false, Some(SpaceId::new(1)));
    assert_eq!(writes(&mut apps), [], "a later layout does not send the park");

    ack(&mut reactor, app(2));
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    assert!(reactor.workspace_switch_manager.held_parks.is_empty());
}

#[test]
fn a_silent_app_delays_the_parks_only_until_the_deadline() {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    let _ = writes(&mut apps);
    let deadline = reactor.workspace_switch_manager.held_parks[&SpaceId::new(1)].deadline.unwrap();
    reactor.release_parks(deadline - Duration::from_millis(1));
    assert_eq!(writes(&mut apps), []);
    reactor.release_parks(deadline);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
}

#[test]
fn a_new_switch_replaces_the_parks_and_reveals_it_supersedes() {
    let (mut apps, mut reactor) = one_window_per_workspace(3);
    switch(&mut reactor, 1);
    switch(&mut reactor, 0);
    assert_eq!(writes(&mut apps), [(app(1), true), (app(2), true)]);
    ack(&mut reactor, app(1));
    assert_eq!(writes(&mut apps), [(app(2), false)]);
    ack(&mut reactor, app(2));

    switch(&mut reactor, 1);
    switch(&mut reactor, 2);
    assert_eq!(writes(&mut apps), [(app(2), true), (app(3), true)]);
    ack(&mut reactor, app(3));
    assert_eq!(writes(&mut apps), [(app(1), false), (app(2), false)]);
}

#[test]
fn an_old_window_that_moves_during_the_hold_stays_held() {
    for animate in [false, true] {
        let (mut apps, mut reactor) = one_window_per_workspace(2);
        let (animation_tx, _animation_rx) = animation::AnimationSender::channel();
        reactor.animation_tx = animate.then_some(animation_tx);
        reactor.config.settings.animate = animate;
        switch(&mut reactor, 1);
        let _ = writes(&mut apps);

        // Its own late reveal landing, then a resize while it loads.
        let id = reactor.test_window_server_id(app(1));
        for height in [1000., 900.] {
            let frame = CGRect::new(SCREEN.origin, CGSize::new(1000., height));
            let txid = reactor.window_tx_store.get(&id).unwrap().txid;
            let up = Some(MouseState::Up);
            let event = Event::WindowFrameChanged(app(1), frame, Some(txid), Requested(false), up);
            reactor.handle_event(event);
            assert_eq!(writes(&mut apps), [], "animate: {animate}");
        }
        ack(&mut reactor, app(2));
        assert_eq!(writes(&mut apps), [(app(1), false)], "animate: {animate}");
    }
}

#[test]
fn a_new_window_bound_for_a_hidden_workspace_is_parked_before_it_resizes() {
    use crate::common::config::{AppWorkspaceRule, VirtualWorkspaceSettings};
    for animate in [false, true] {
        let mut apps = Apps::new();
        let mut reactor = test_reactor_with_workspace_settings(&VirtualWorkspaceSettings {
            app_rules: vec![AppWorkspaceRule {
                app_id: Some("com.testapp2".into()),
                workspace: Some(WorkspaceSelector::Index(1)),
                ..Default::default()
            }],
            ..Default::default()
        });
        let (animation_tx, _animation_rx) = animation::AnimationSender::channel();
        reactor.animation_tx = animate.then_some(animation_tx);
        reactor.config.settings.animate = animate;
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(&mut reactor, SCREEN, space, 1, make_windows(1));
        reactor.handle_events(apps.make_app(2, make_windows(1)));
        let modes: Vec<_> = apps
            .requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::SetWindowFrames(frames, _, mode, ..) if frames[0].0 == app(2) => {
                    Some(mode)
                }
                _ => None,
            })
            .collect();
        assert_eq!(modes, [FrameMode::Park], "animate: {animate}");
    }
}

/// Where WindowServer shows a parked window.
pub(super) const PARKED: CGRect = CGRect {
    origin: CGPoint { x: 999., y: 999. },
    size: SCREEN.size,
};

/// Switches to app 2 and acknowledges it while WindowServer still shows it at `frame`.
fn switch_with_window_server_at(frame: CGRect) -> (Apps, Reactor, WindowServerId) {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    let id = reactor.test_window_server_id(app(2));
    window_server::set_window_frame_override(id, Some(frame));
    // Its app may have to draw it again.
    let old = reactor.test_window_server_id(app(1));
    window_server::set_window_frame_override(old, Some(SCREEN));
    switch(&mut reactor, 1);
    assert_eq!(writes(&mut apps), [(app(2), true)]);
    ack(&mut reactor, app(2));
    (apps, reactor, id)
}

#[test]
fn parks_wait_until_window_server_shows_the_new_window() {
    let (mut apps, mut reactor, id) = switch_with_window_server_at(PARKED);
    reactor.handle_loop_event(Event::WindowServerMoved);
    assert_eq!(writes(&mut apps), []);

    let before = Instant::now();
    window_server::set_window_frame_override(id, Some(SCREEN));
    reactor.handle_loop_event(Event::WindowServerMoved);
    assert_eq!(writes(&mut apps), [], "its contents are not on screen yet");
    let due = due(&reactor);
    assert!(due >= before + HeldParks::REDRAW);
    assert!(due <= Instant::now() + HeldParks::REDRAW);
    reactor.release_parks(due - Duration::from_millis(1));
    assert_eq!(writes(&mut apps), []);
    reactor.release_parks(due);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn the_new_window_is_not_raised_under_a_menu_or_while_another_one_has_the_keyboard() {
    let (_apps, mut reactor, id) = switch_with_window_server_at(PARKED);
    set_window_order(&reactor, &[app(1), app(2)]);
    reactor.cancel_focus();
    let (plans, mut raises) = actor::channel();
    reactor.focus_plans = Some(plans);
    window_server::set_window_frame_override(id, Some(SCREEN));
    let mut raised = |reactor: &mut Reactor, keyboard: WindowId, menu| {
        let focused = Event::WindowServerFocusChanged(keyboard, SpaceId::new(1), None);
        for event in [Event::ApplicationGloballyActivated(keyboard.pid), focused] {
            let _ = reactor.main_window_tracker.handle_event(&event);
        }
        reactor.menu_state = menu;
        reactor.handle_loop_event(Event::WindowServerMoved);
        raises.try_recv().is_ok()
    };
    assert!(!raised(&mut reactor, app(1), MenuState::Closed));
    assert!(!raised(&mut reactor, app(2), MenuState::Open(2)));
    assert!(raised(&mut reactor, app(2), MenuState::Closed));
    window_server::set_window_frame_override(id, None);
    window_server::set_space_window_list_for_connection_override(None);
}

#[test]
fn the_reactor_parks_after_the_redraw_without_another_event() {
    let (mut apps, reactor, id) = switch_with_window_server_at(SCREEN);
    assert_eq!(writes(&mut apps), []);
    let (events_tx, events) = actor::channel();
    Executor::run(async move {
        let wait = async {
            Timer::sleep(HeldParks::REDRAW * 3).await;
            drop(events_tx);
        };
        tokio::join!(Reactor::run_reactor_loop(Rc::new(RefCell::new(reactor)), events), wait);
    });
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn a_window_that_leaves_its_place_settles_again() {
    let (mut apps, mut reactor, id) = switch_with_window_server_at(SCREEN);
    let first = due(&reactor);
    let late = first - Duration::from_millis(1);
    window_server::set_window_frame_override(id, Some(PARKED));
    reactor.release_parks(late);
    window_server::set_window_frame_override(id, Some(SCREEN));
    reactor.release_parks(late);
    assert_eq!(due(&reactor), late + HeldParks::REDRAW);
    reactor.release_parks(first);
    assert_eq!(writes(&mut apps), []);

    // The deadline is only for a window that is not there yet.
    let held = &mut reactor.workspace_switch_manager.held_parks;
    held.get_mut(&SpaceId::new(1)).unwrap().deadline = Some(first);
    let settled = due(&reactor);
    assert_eq!(settled, late + HeldParks::REDRAW);
    reactor.release_parks(settled);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn a_switch_during_the_settle_replaces_the_parks() {
    let (mut apps, mut reactor, id) = switch_with_window_server_at(SCREEN);
    switch(&mut reactor, 0);
    assert_eq!(writes(&mut apps), [(app(1), true)]);
    ack(&mut reactor, app(1));
    // The one that never left is still in front, so nobody sees the other one stay.
    reactor.release_parks(Instant::now() + HeldParks::REDRAW);
    assert_eq!(writes(&mut apps), [(app(2), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn a_window_clamped_to_another_size_has_landed() {
    for side in [300., 2500.] {
        let clamped = CGRect::new(SCREEN.origin, CGSize::new(side, side));
        let (mut apps, mut reactor, id) = switch_with_window_server_at(PARKED);
        window_server::set_window_frame_override(id, Some(clamped));
        reactor.handle_loop_event(Event::WindowServerMoved);
        // The small one leaves the wallpaper to see anyway: there is nothing to wait for.
        if side == 2500. {
            assert_eq!(writes(&mut apps), []);
            reactor.release_parks(Instant::now() + HeldParks::REDRAW);
        }
        assert_eq!(writes(&mut apps), [(app(1), false)], "side: {side}");
        window_server::set_window_frame_override(id, None);
    }
}

#[test]
fn a_quick_return_does_not_take_a_window_yet_to_be_parked_for_a_landed_one() {
    let (mut apps, mut reactor, shown) = switch_with_window_server_at(SCREEN);
    let settled = due(&reactor);
    reactor.release_parks(settled);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    // The app has answered, but WindowServer still shows its window at the old place.
    let returning = reactor.test_window_server_id(app(1));
    window_server::set_window_frame_override(returning, Some(SCREEN));
    ack(&mut reactor, app(1));
    last_shown(&mut reactor, app(1), Duration::from_secs(5), Duration::ZERO);
    switch(&mut reactor, 0);
    assert_eq!(writes(&mut apps), [(app(1), true)]);
    ack(&mut reactor, app(1));
    let old = due(&reactor);

    // The park lands after all, then the reveal.
    window_server::set_window_frame_override(returning, Some(PARKED));
    reactor.handle_loop_event(Event::WindowServerMoved);
    reactor.release_parks(old);
    assert_eq!(writes(&mut apps), []);
    window_server::set_window_frame_override(returning, Some(SCREEN));
    reactor.handle_loop_event(Event::WindowServerMoved);
    assert_eq!(writes(&mut apps), []);
    let settled = due(&reactor);
    reactor.release_parks(settled);
    assert_eq!(writes(&mut apps), [(app(2), false)]);
    for id in [shown, returning] {
        window_server::set_window_frame_override(id, None);
    }
}

#[test]
fn parks_only_wait_for_a_window_that_may_be_blank_and_has_the_area_of_the_old_one() {
    let half = CGRect::new(SCREEN.origin, CGSize::new(1000., 500.));
    let secs = Duration::from_secs;
    let (long, brief) = (secs(5), Duration::from_millis(200));
    let cases = [
        // Shown for how long and until when, before how long ago, if ever.
        (SCREEN, SCREEN, Some((long, secs(3))), false),
        (SCREEN, SCREEN, Some((long, secs(14))), true),
        (SCREEN, SCREEN, None, true),
        // A terminal that only takes whole cells.
        (SCREEN, CGRect::new(SCREEN.origin, CGSize::new(993., 989.)), Some((long, secs(14))), true),
        // It had no time to draw since.
        (SCREEN, SCREEN, Some((brief, secs(3))), true),
        // From a float, then to a float.
        (half, SCREEN, Some((long, secs(14))), false),
        (SCREEN, half, Some((long, secs(14))), false),
    ];
    for (old, new, shown, waits) in cases {
        let (mut apps, mut reactor) = one_window_per_workspace(2);
        let case = format!("{old:?} before {new:?}, shown {shown:?}");
        if let Some((time, ago)) = shown {
            last_shown(&mut reactor, app(2), time, ago);
        }
        let ids = [app(1), app(2)].map(|wid| reactor.test_window_server_id(wid));
        window_server::set_window_frame_override(ids[0], Some(old));
        window_server::set_window_frame_override(ids[1], Some(PARKED));
        // The old window stays in front.
        set_window_order(&reactor, &[app(1), app(2)]);
        switch(&mut reactor, 1);
        ack(&mut reactor, app(2));
        assert_eq!(writes(&mut apps), [(app(2), true)], "{case}");

        let before = Instant::now();
        window_server::set_window_frame_override(ids[1], Some(new));
        reactor.handle_loop_event(Event::WindowServerMoved);
        if waits {
            let due = due(&reactor);
            assert!(due >= before + HeldParks::REDRAW, "{case}");
            assert!(due <= Instant::now() + HeldParks::REDRAW, "{case}");
            assert_eq!(writes(&mut apps), [], "{case}");
            reactor.release_parks(due);
        }
        // Else on the event that put it in place.
        assert_eq!(writes(&mut apps), [(app(1), false)], "{case}");
        window_server::set_space_window_list_for_connection_override(None);
        ids.iter().for_each(|&id| window_server::set_window_frame_override(id, None));
    }
}

#[test]
fn a_wait_that_ran_to_its_end_is_not_paid_again_while_the_contents_last() {
    for cut in [false, true] {
        let (mut apps, mut reactor, id) = switch_with_window_server_at(SCREEN);
        let end = due(&reactor);
        if !cut {
            reactor.release_parks(end);
            assert_eq!(writes(&mut apps), [(app(1), false)]);
        }
        // Back before the window was shown for long, then to it again.
        switch(&mut reactor, 0);
        ack(&mut reactor, app(1));
        reactor.release_parks(Instant::now() + HeldParks::REDRAW);
        assert_eq!(writes(&mut apps), [(app(1), true), (app(2), false)], "cut: {cut}");
        ack(&mut reactor, app(2));
        window_server::set_window_frame_override(id, Some(PARKED));
        switch(&mut reactor, 1);
        ack(&mut reactor, app(2));
        assert_eq!(writes(&mut apps), [(app(2), true)], "cut: {cut}");
        window_server::set_window_frame_override(id, Some(SCREEN));
        reactor.handle_loop_event(Event::WindowServerMoved);
        let parked = if cut { vec![] } else { vec![(app(1), false)] };
        assert_eq!(writes(&mut apps), parked, "cut: {cut}");

        for (secs, lost) in [(5, cut), (6, true)] {
            reactor.windows.note_shown(app(2), false, end);
            reactor.windows.note_shown(app(2), true, end + Duration::from_secs(secs));
            assert_eq!(reactor.windows.may_be_blank(app(2)), lost, "cut: {cut}, {secs} s");
            reactor.windows.note_shown(app(2), false, end + Duration::from_secs(secs));
        }
        window_server::set_window_frame_override(id, None);
    }
}

#[test]
fn a_wait_cut_by_the_deadline_does_not_count_as_drawn() {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    apps.simulate_until_quiet(&mut reactor);
    apps.make_app_and_settle(&mut reactor, 3, make_windows(1));
    switch(&mut reactor, 0);
    apps.simulate_until_quiet(&mut reactor);
    let _ = writes(&mut apps);
    let ids = [app(1), app(2), app(3)].map(|wid| reactor.test_window_server_id(wid));
    for (id, frame) in ids.into_iter().zip([SCREEN, SCREEN, PARKED]) {
        window_server::set_window_frame_override(id, Some(frame));
    }
    switch(&mut reactor, 1);
    ack(&mut reactor, app(2));
    ack(&mut reactor, app(3));
    let _ = writes(&mut apps);
    // One never gets to its place.
    let held = &reactor.workspace_switch_manager.held_parks[&SpaceId::new(1)];
    assert_eq!(held.settle, HeldParks::REDRAW);
    let deadline = held.deadline.unwrap();
    reactor.release_parks(deadline);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    assert!(reactor.windows.may_be_blank(app(2)));
    ids.iter().for_each(|&id| window_server::set_window_frame_override(id, None));
}

#[test]
fn a_window_that_stayed_on_screen_keeps_its_contents_but_not_through_sleep() {
    let (_, mut reactor) = one_window_per_workspace(1);
    let now = Instant::now();
    let mut blank = |shown, secs| {
        reactor.windows.note_shown(app(1), shown, now + Duration::from_secs(secs));
        reactor.windows.may_be_blank(app(1))
    };
    // As when a switch takes the window along: it is shown before and after.
    assert!(!blank(true, 100));
    blank(false, 200);
    assert!(!blank(true, 205));
    blank(false, 300);
    assert!(blank(true, 306));
    // Its contents are there again, then lost while asleep.
    blank(false, 370);
    assert!(!blank(true, 375));
    reactor.handle_event(Event::SystemWoke);
    assert!(reactor.windows.may_be_blank(app(1)));
}

#[test]
fn windows_cover_another_together_unless_they_leave_a_gap() {
    let rect = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
    let old = rect(100., 100., 800., 800.);
    let (left, top, bottom) =
        (rect(0., 0., 499.5, 1000.), rect(500., 0., 500., 500.), rect(500., 500., 500., 500.));
    let covered = |tiles: &[CGRect]| animation::is_covered(old, tiles);
    assert!(covered(&[left, left, bottom, top]));
    assert!(covered(&[left, top, rect(500., 510., 500., 490.)]));
    assert!(!covered(&[left, left, bottom]));
    assert!(!covered(&[left, top, rect(500., 530., 500., 470.)]));
    assert!(!covered(&[]));
}

#[test]
fn a_wait_that_slept_starts_again() {
    let (mut apps, mut reactor, id) = switch_with_window_server_at(SCREEN);
    let end = due(&reactor);
    std::thread::sleep(Duration::from_millis(20));
    reactor.handle_event(Event::SystemWoke);
    reactor.release_parks(end);
    assert!(writes(&mut apps).is_empty());
    assert!(reactor.windows.may_be_blank(app(2)));
    window_server::set_window_frame_override(id, None);
}
