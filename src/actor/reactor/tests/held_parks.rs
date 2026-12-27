use test_log::test;

use super::super::managers::HeldParks;
use super::*;
use crate::actor::app::FrameMode;
use crate::sys::executor::Executor;
use crate::sys::timer::Timer;

const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 0. },
    size: CGSize { width: 1000., height: 1000. },
};

/// One settled window per workspace, each in its own app, with the first one shown.
fn one_window_per_workspace(count: usize) -> (Apps, Reactor) {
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

fn app(pid: pid_t) -> WindowId { WindowId::new(pid, 1) }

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
const PARKED: CGRect = CGRect {
    origin: CGPoint { x: 999., y: 999. },
    size: SCREEN.size,
};

/// Switches to app 2 and acknowledges it while WindowServer still shows it at `frame`.
fn switch_with_window_server_at(frame: CGRect) -> (Apps, Reactor, WindowServerId) {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    let id = reactor.test_window_server_id(app(2));
    window_server::set_window_frame_override(id, Some(frame));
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
    assert!(due >= before + HeldParks::REVEAL_SETTLE);
    assert!(due <= Instant::now() + HeldParks::REVEAL_SETTLE);
    reactor.release_parks(due - Duration::from_millis(1));
    assert_eq!(writes(&mut apps), []);
    reactor.release_parks(due);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn the_reactor_parks_after_the_settle_without_another_event() {
    let (mut apps, reactor, id) = switch_with_window_server_at(SCREEN);
    assert_eq!(writes(&mut apps), []);
    let (events_tx, events) = actor::channel();
    Executor::run(async move {
        let wait = async {
            Timer::sleep(HeldParks::REVEAL_SETTLE * 4).await;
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
    assert_eq!(due(&reactor), late + HeldParks::REVEAL_SETTLE);
    reactor.release_parks(first);
    assert_eq!(writes(&mut apps), []);

    // The deadline still wins.
    let held = &mut reactor.workspace_switch_manager.held_parks;
    held.get_mut(&SpaceId::new(1)).unwrap().deadline = Some(first);
    assert_eq!(due(&reactor), first);
    reactor.release_parks(first);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn a_switch_during_the_settle_replaces_the_parks() {
    let (mut apps, mut reactor, id) = switch_with_window_server_at(SCREEN);
    switch(&mut reactor, 0);
    assert_eq!(writes(&mut apps), [(app(1), true)]);
    // WindowServer knows no frame of this one, so it has nothing to settle.
    ack(&mut reactor, app(1));
    assert_eq!(writes(&mut apps), [(app(2), false)]);
    window_server::set_window_frame_override(id, None);
}

#[test]
fn a_window_clamped_to_another_size_has_landed() {
    for side in [300., 2500.] {
        let clamped = CGRect::new(SCREEN.origin, CGSize::new(side, side));
        let (mut apps, mut reactor, id) = switch_with_window_server_at(clamped);
        let due = due(&reactor);
        reactor.release_parks(due);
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
