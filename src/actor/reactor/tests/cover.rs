use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGImageAlphaInfo,
};
use test_log::test;

use super::super::cover::{
    ACTIVE, Done, Job, Look, Still, View, is_whole_display, next_job, to_capture,
};
use super::super::managers::HeldParks;
use super::held_parks::{PARKED, SCREEN, app, one_window_per_workspace};
use super::*;
use crate::sys::window_server::OnScreen;

fn space() -> SpaceId { SpaceId::new(1) }

fn still() -> Arc<Still> {
    let space = CGColorSpace::new_device_rgb().unwrap();
    let alpha = CGImageAlphaInfo::PremultipliedLast.0;
    let context =
        unsafe { CGBitmapContextCreate(std::ptr::null_mut(), 1, 1, 8, 0, Some(&space), alpha) };
    let image = CGBitmapContextCreateImage(context.as_deref()).unwrap();
    Arc::new(Still { image, others: Vec::new() })
}

fn place(reactor: &Reactor, shown: &[i32], count: i32) {
    for pid in 1..=count {
        let frame = if shown.contains(&pid) { SCREEN } else { PARKED };
        let id = reactor.test_window_server_id(app(pid));
        window_server::set_window_frame_override(id, Some(frame));
    }
}

/// One drawn window per workspace, with the first one shown, and the jobs sent to the covers.
fn covered(count: usize) -> (Apps, Reactor, Receiver<Job>) {
    window_server::set_space_window_list_for_connection_override(None);
    window_server::clear_window_frame_overrides();
    let (apps, mut reactor) = one_window_per_workspace(count);
    let order: Vec<_> = (1..=count as i32).map(app).collect();
    set_window_order(&reactor, &order);
    place(&reactor, &[1], count as i32);
    draw(&mut reactor, count);
    let (jobs_tx, jobs) = channel();
    reactor.workspace_switch_manager.covers.jobs = Some(jobs_tx);
    (apps, reactor, jobs)
}

fn draw(reactor: &mut Reactor, count: usize) {
    for pid in 1..=count as i32 {
        reactor.windows.note_drawn(app(pid), Instant::now());
    }
}

/// Switches, and gives the id of the job, whether it shows an image and whether it takes one.
fn switch(reactor: &mut Reactor, jobs: &Receiver<Job>, workspace: usize) -> (u64, bool, bool) {
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
    let switches = jobs.try_iter().filter_map(|job| match job {
        Job::Switch { id, show, capture, .. } => Some((id, show.is_ok(), capture.is_ok())),
        _ => None,
    });
    switches.last().expect("a switch to cover")
}

fn done(reactor: &mut Reactor, id: u64, still: Option<Arc<Still>>) {
    reactor.handle_loop_event(Event::CoverDone(Done { id, shown: true, still }));
}

/// Has the switch to `pid` end, with every window in place.
fn finish(apps: &mut Apps, reactor: &mut Reactor, pid: i32, count: i32) {
    place(reactor, &[pid], count);
    apps.simulate_until_quiet(reactor);
    reactor.release_parks(Instant::now() + HeldParks::REDRAW);
    apps.simulate_until_quiet(reactor);
    reactor.release_parks(Instant::now() + HeldParks::REDRAW * 2);
    assert!(reactor.focus.pending().is_none() && reactor.focus.stacking.is_none());
    assert!(!is_up(reactor));
    draw(reactor, count as usize);
}

fn is_up(reactor: &Reactor) -> bool {
    reactor.workspace_switch_manager.covers.up.contains_key(&space())
}

fn has_shot(reactor: &Reactor, workspace: usize) -> bool {
    let ids = reactor.layout_manager.layout_engine.workspaces().workspace_ids(space());
    reactor
        .workspace_switch_manager
        .covers
        .shots
        .contains_key(&(space(), ids[workspace]))
}

/// On workspace 1 of `count`, with an image of workspace 0.
fn left_once(count: i32) -> (Apps, Reactor, Receiver<Job>) {
    let (mut apps, mut reactor, jobs) = covered(count as usize);
    let (id, show, capture) = switch(&mut reactor, &jobs, 1);
    assert!(!show && capture, "the first visit has no image");
    done(&mut reactor, id, Some(still()));
    finish(&mut apps, &mut reactor, 2, count);
    assert!(has_shot(&reactor, 0));
    (apps, reactor, jobs)
}

#[test]
fn an_image_only_shows_again_for_the_same_windows_at_the_same_places() {
    let cases: [(&str, bool, fn(&mut Look)); 6] = [
        ("same", true, |_| {}),
        ("a terminal takes whole cells", true, |look| look.windows[0].1.size.width -= 9.),
        ("moved", false, |look| look.windows[0].1.origin.x += 2.),
        ("resized", false, |look| look.windows[0].1.size.width -= 30.),
        ("another window", false, |look| look.windows.push((WindowServerId::new(99), SCREEN))),
        ("scale", false, |look| look.scale += 1.),
    ];
    for (case, shows, change) in cases {
        let (_apps, mut reactor, jobs) = left_once(2);
        let shots = &mut reactor.workspace_switch_manager.covers.shots;
        change(&mut shots.values_mut().next().unwrap().look);
        assert_eq!(switch(&mut reactor, &jobs, 0).1, shows, "{case}");
        assert_eq!(is_up(&reactor), shows, "{case}");
    }
}

#[test]
fn an_image_does_not_show_once_the_order_of_its_windows_changed() {
    for swapped in [false, true] {
        let (mut apps, mut reactor) = test_context();
        reactor.handle_event(space_state_event(vec![SCREEN], vec![Some(space())]));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        apps.simulate_until_quiet(&mut reactor);
        apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
        apps.simulate_until_quiet(&mut reactor);
        let [a, b] = [1, 2].map(|idx| WindowId::new(1, idx));
        set_window_order(&reactor, &[a, b, app(2)]);
        for wid in [a, b, app(2)] {
            reactor.windows.note_drawn(wid, Instant::now());
        }
        let (jobs_tx, jobs) = channel();
        reactor.workspace_switch_manager.covers.jobs = Some(jobs_tx);

        let (id, _, capture) = switch(&mut reactor, &jobs, 1);
        assert!(capture);
        done(&mut reactor, id, Some(still()));
        apps.simulate_until_quiet(&mut reactor);
        reactor.release_parks(Instant::now() + HeldParks::REDRAW);
        apps.simulate_until_quiet(&mut reactor);
        if swapped {
            set_window_order(&reactor, &[b, a, app(2)]);
        }
        assert_eq!(switch(&mut reactor, &jobs, 0).1, !swapped);
    }
}

#[test]
fn a_workspace_that_is_still_settling_keeps_its_earlier_image() {
    let (_apps, mut reactor, jobs) = left_once(2);
    let (id, show, capture) = switch(&mut reactor, &jobs, 0);
    assert!(show && capture);
    done(&mut reactor, id, Some(still()));
    let (_, show, capture) = switch(&mut reactor, &jobs, 1);
    assert!(show && !capture, "a cover is up");
    assert!(has_shot(&reactor, 0) && has_shot(&reactor, 1));
}

#[test]
fn a_window_that_may_not_be_drawn_yet_is_not_captured() {
    let (_apps, mut reactor, jobs) = left_once(2);
    let long_ago = Instant::now() - Duration::from_secs(60);
    reactor.windows.note_shown(app(2), false, long_ago);
    reactor.windows.note_drawn(app(2), long_ago);
    assert!(!switch(&mut reactor, &jobs, 0).2);
}

#[test]
fn the_parks_wait_for_the_capture_but_not_for_long_and_the_focus_not_at_all() {
    for answers in [true, false] {
        let (mut apps, mut reactor, jobs) = covered(2);
        let (id, ..) = switch(&mut reactor, &jobs, 1);
        place(&reactor, &[1, 2], 2);
        let until = reactor.workspace_switch_manager.held_parks[&space()].due().unwrap();
        assert!(until <= Instant::now() + Duration::from_millis(100));
        let requests = apps.requests();
        let focused = |r: &Request| matches!(r, Request::Focus(wid, ..) if *wid == app(2));
        assert!(requests.iter().any(focused));
        for event in apps.simulate_events_for_requests(requests) {
            reactor.handle_event(event);
        }
        reactor.release_parks(until - Duration::from_millis(1));
        assert!(frame_writes(&mut apps).is_empty(), "the old window is still being captured");

        if answers {
            done(&mut reactor, id, Some(still()));
        }
        reactor.release_parks(until + HeldParks::REDRAW);
        let parked = frame_writes(&mut apps).into_iter().map(|(wid, _)| wid);
        assert_eq!(parked.collect::<Vec<_>>(), [app(1)], "answers: {answers}");
        // Too late: the window may be parked in it.
        done(&mut reactor, id, Some(still()));
        assert_eq!(has_shot(&reactor, 0), answers);
    }
}

#[test]
fn the_reactor_gives_up_on_a_capture_without_another_event() {
    use crate::sys::executor::Executor;
    use crate::sys::timer::Timer;
    let (mut apps, mut reactor, jobs) = covered(1);
    let _ = switch(&mut reactor, &jobs, 1);
    let _ = apps.requests();
    let (events_tx, events) = actor::channel();
    Executor::run(async move {
        let wait = async {
            Timer::sleep(Duration::from_millis(300)).await;
            drop(events_tx);
        };
        tokio::join!(Reactor::run_reactor_loop(Rc::new(RefCell::new(reactor)), events), wait);
    });
    assert_eq!(frame_writes(&mut apps).len(), 1, "the old window is parked");
}

#[test]
fn an_image_is_of_the_whole_display_and_not_only_of_its_usable_area() {
    let display = CGRect::new(CGPoint::ZERO, CGSize::new(1470., 956.));
    let usable = CGRect::new(CGPoint::new(0., 33.), CGSize::new(1470., 923.));
    assert!(is_whole_display((2940, 1912), display, 2.));
    assert!(!is_whole_display((2940, 1912), usable, 2.));

    let (_apps, mut reactor, jobs) = covered(2);
    let id = reactor.space_state.screens[0].id;
    let occluders = &mut reactor.layout_manager.parking_occluders;
    occluders.set_physical_bounds(id, display);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    let screens = jobs.try_iter().filter_map(|job| match job {
        Job::Switch { screen, .. } => Some(screen),
        _ => None,
    });
    assert_eq!(screens.collect::<Vec<_>>(), [display]);
}

#[test]
fn the_image_of_a_workspace_goes_with_it() {
    let (_apps, mut reactor, _jobs) = left_once(2);
    let shots = &mut reactor.workspace_switch_manager.covers.shots;
    let shot = shots.drain().next().unwrap().1;
    shots.insert((SpaceId::new(9), Default::default()), shot);
    reactor.handle_event(Event::WindowTitleChanged(app(1), "a".into()));
    assert!(reactor.workspace_switch_manager.covers.shots.is_empty());
}

#[test]
fn a_cover_stays_until_the_last_old_window_has_left() {
    for lands in [true, false] {
        let (mut apps, mut reactor, jobs) = left_once(2);
        let start = Instant::now();
        let (id, show, _) = switch(&mut reactor, &jobs, 0);
        assert!(show);
        done(&mut reactor, id, Some(still()));
        place(&reactor, &[1, 2], 2);
        apps.simulate_until_quiet(&mut reactor);
        reactor.release_parks(Instant::now() + HeldParks::REDRAW);
        apps.simulate_until_quiet(&mut reactor);
        assert!(reactor.workspace_switch_manager.held_parks.is_empty());
        // Its app has answered, but WindowServer still shows it.
        reactor.release_parks(start + Duration::from_millis(990));
        assert!(is_up(&reactor));
        if lands {
            place(&reactor, &[1], 2);
            let landed = start + Duration::from_millis(400);
            reactor.release_parks(landed);
            assert!(is_up(&reactor));
            reactor.release_parks(landed + HeldParks::REDRAW);
        } else {
            reactor.release_parks(Instant::now() + Duration::from_secs(1));
        }
        assert!(!is_up(&reactor), "lands: {lands}");
        assert!(matches!(jobs.try_iter().last(), Some(Job::Hide(_))));
    }
}

#[test]
fn a_window_that_was_ordered_out_removes_the_cover_when_it_comes_back() {
    let (_apps, mut reactor, jobs) = left_once(2);
    let id = reactor.test_window_server_id(app(1));
    let _ = switch(&mut reactor, &jobs, 0);
    reactor.windows.mark_window_hidden(id);
    reactor.handle_loop_event(Event::WindowServerUnhidden(id));
    assert!(!is_up(&reactor));
}

#[test]
fn a_cover_stays_until_the_new_window_has_the_keyboard() {
    let (mut apps, mut reactor, jobs) = left_once(2);
    let (id, ..) = switch(&mut reactor, &jobs, 0);
    done(&mut reactor, id, Some(still()));
    place(&reactor, &[1], 2);
    // The apps answer the moves, but not yet the focus.
    for _ in 0..3 {
        let requests = apps.requests().into_iter();
        let moves = requests.filter(|request| matches!(request, Request::SetWindowFrames(..)));
        for event in apps.simulate_events_for_requests(moves.collect()) {
            reactor.handle_event(event);
        }
        reactor.release_parks(Instant::now() + HeldParks::REDRAW);
    }
    assert!(reactor.workspace_switch_manager.held_parks.is_empty());
    assert!(reactor.focus.pending().is_some());
    reactor.release_parks(Instant::now() + HeldParks::REDRAW * 2);
    assert!(is_up(&reactor));

    reactor.cancel_focus();
    let confirmed = Instant::now() + HeldParks::REDRAW * 2;
    reactor.release_parks(confirmed);
    assert!(is_up(&reactor), "its app still has to draw it active");
    reactor.release_parks(confirmed + ACTIVE);
    assert!(!is_up(&reactor));
}

#[test]
fn rapid_switches_end_without_a_cover() {
    let (mut apps, mut reactor, jobs) = left_once(3);
    for (workspace, shows) in [(0, true), (1, false), (0, true), (2, false)] {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
        assert_eq!(is_up(&reactor), shows, "workspace {workspace}");
    }
    let last = jobs.try_iter().last();
    assert!(matches!(last, Some(Job::Switch { show: Err(_), .. })), "which hides any image");
    finish(&mut apps, &mut reactor, 3, 3);
}

#[test]
fn a_protected_window_leaves_no_image() {
    let window =
        |id, protected| OnScreen { id, frame: SCREEN, layer: 0, pid: 1, protected };
    let placed = [(1, true), (2, false)].into_iter().collect();
    let windows = [window(1, false), window(2, true), window(3, false)];
    assert_eq!(to_capture(&windows, &placed), Some(vec![1, 3]));
    assert_eq!(to_capture(&[window(1, true), window(3, false)], &placed), None);

    let (_apps, mut reactor, jobs) = left_once(2);
    let (id, ..) = switch(&mut reactor, &jobs, 0);
    done(&mut reactor, id, Some(still()));
    assert!(has_shot(&reactor, 0) && has_shot(&reactor, 1));
    let (mut apps, mut reactor, jobs) = left_once(2);
    let (id, ..) = switch(&mut reactor, &jobs, 0);
    done(&mut reactor, id, None);
    finish(&mut apps, &mut reactor, 1, 2);
    let (id, ..) = switch(&mut reactor, &jobs, 1);
    done(&mut reactor, id, None);
    assert!(!has_shot(&reactor, 0));
}

#[test]
fn a_cover_that_could_not_be_shown_is_forgotten() {
    let (_apps, mut reactor, jobs) = left_once(2);
    let (id, ..) = switch(&mut reactor, &jobs, 0);
    reactor.handle_loop_event(Event::CoverDone(Done { id, shown: false, still: None }));
    assert!(!is_up(&reactor));
}

#[test]
fn the_new_windows_are_not_raised_under_a_cover() {
    let (_apps, mut reactor, jobs) = left_once(2);
    let (id, ..) = switch(&mut reactor, &jobs, 0);
    done(&mut reactor, id, Some(still()));
    reactor.cancel_focus();
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_event(Event::ApplicationActivated(1, Quiet::Yes));
    reactor.handle_event(Event::ApplicationMainWindowChanged(1, Some(app(1)), Quiet::Yes));
    reactor.cancel_focus();
    for covered in [true, false] {
        if !covered {
            reactor.workspace_switch_manager.covers.hide_all(true, "test");
        }
        let held = reactor.workspace_switch_manager.held_parks.get_mut(&space()).unwrap();
        held.settle = HeldParks::REDRAW;
        held.reveals.iter_mut().for_each(|(.., landed)| *landed = Some(Instant::now()));
        reactor.raise_over_old_windows();
        assert_eq!(reactor.workspace_switch_manager.held_parks[&space()].raised, !covered);
    }
}

#[test]
fn an_empty_workspace_has_an_image_too() {
    let (mut apps, mut reactor, jobs) = covered(1);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    finish(&mut apps, &mut reactor, 0, 1);
    let (id, _, capture) = switch(&mut reactor, &jobs, 0);
    assert!(capture);
    place(&reactor, &[1], 1);
    apps.simulate_until_quiet(&mut reactor);
    done(&mut reactor, id, Some(still()));
    assert!(has_shot(&reactor, 1));
}

#[test]
fn whatever_the_user_or_the_system_does_removes_the_cover_at_once() {
    let id = |reactor: &Reactor| reactor.test_window_server_id(app(1));
    let cases: [(&str, bool, &dyn Fn(&Reactor) -> Event); 16] = [
        ("click", true, &|_| Event::FocusInput),
        ("menu", true, &|_| Event::MenuOpened(1)),
        ("mission control", true, &|_| Event::MissionControlNativeEntered),
        ("topology", true, &|_| Event::TopologyInvalidated(1)),
        ("wake", true, &|_| Event::SystemWoke),
        ("unlock", true, &|_| Event::SessionDidBecomeActive),
        ("closed", true, &|_| Event::WindowDestroyed(app(1))),
        ("minimized", true, &|_| Event::WindowMinimized(app(1))),
        ("hidden", true, &|r| Event::WindowServerHidden(id(r))),
        ("raised by the switch", false, &|r| Event::WindowServerUnhidden(id(r))),
        ("app gone", true, &|_| Event::ApplicationTerminated(1)),
        ("full screen", true, &|_| {
            space_state_event_with(vec![SCREEN], vec![Some(space())], |state| {
                state.fullscreen_spaces = [SpaceId::new(9)].into_iter().collect();
            })
        }),
        ("other command", true, &|_| {
            let command = LayoutCommand::ToggleFocusFloating;
            Event::Command(crate::model::reactor::Command::Layout(command))
        }),
        // The user types right after a switch.
        ("key", false, &|_| Event::KeyboardInput),
        ("title", false, &|_| Event::WindowTitleChanged(app(1), "a".into())),
        ("unknown window", false, &|_| Event::WindowServerHidden(WindowServerId::new(999))),
    ];
    for (case, removes, event) in cases {
        let (_apps, mut reactor, jobs) = left_once(2);
        let _ = switch(&mut reactor, &jobs, 0);
        assert!(is_up(&reactor));
        let shown = id(&reactor);
        reactor.windows.mark_window_visible(shown);
        let event = event(&reactor);
        reactor.handle_loop_event(event);
        assert_eq!(is_up(&reactor), !removes, "{case}");
        let hidden = jobs.try_iter().any(|job| matches!(job, Job::Hide(_)));
        assert_eq!(hidden, removes, "{case}");
    }
}

#[test]
fn the_cover_thread_wakes_at_the_limit_without_the_reactor() {
    let (jobs_tx, jobs) = channel();
    let limit = Instant::now() + Duration::from_millis(30);
    assert!(matches!(next_job(&jobs, Some(limit)), Ok(None)));
    assert!(Instant::now() >= limit);
    jobs_tx.send(Job::Hide(space())).unwrap();
    assert!(matches!(next_job(&jobs, Some(limit)), Ok(Some(Job::Hide(_)))));
    drop(jobs_tx);
    assert!(next_job(&jobs, Some(limit)).is_err() && next_job(&jobs, None).is_err());
}

/// An app on screen, and app 1234, which a rule sends to the second workspace, without a window.
fn opening(workspace: usize) -> (Apps, Reactor, Receiver<Job>) {
    use crate::common::config::{AppWorkspaceRule, VirtualWorkspaceSettings};
    window_server::clear_window_frame_overrides();
    let mut apps = Apps::new();
    let mut reactor = test_reactor_with_workspace_settings(&VirtualWorkspaceSettings {
        app_rules: vec![AppWorkspaceRule {
            app_id: Some("com.testapp1234".into()),
            workspace: Some(WorkspaceSelector::Index(workspace)),
            ..Default::default()
        }],
        ..Default::default()
    });
    reactor.config.settings.auto_switch_workspace_on_activation = false;
    apps.make_app_and_settle_on_screen(&mut reactor, SCREEN, space(), 1, make_windows(1));
    reactor.handle_events(apps.make_app(1234, vec![]));
    apps.simulate_until_quiet(&mut reactor);
    let (jobs_tx, jobs) = channel();
    reactor.workspace_switch_manager.covers.jobs = Some(jobs_tx);
    (apps, reactor, jobs)
}

fn new_window() -> WindowServerId { WindowServerId::new(12_340_001) }

#[test]
fn a_window_bound_for_a_hidden_workspace_is_covered_until_it_is_parked() {
    let (_apps, mut reactor, jobs) = opening(1);
    let info = reactor.apps[&1234].info.clone();
    reactor.handle_loop_event(Event::ApplicationStarting(1234, info));
    assert!(matches!(jobs.try_recv(), Ok(Job::Ready(live)) if live.pids == [1234]));
    assert!(!is_up(&reactor));

    reactor.handle_loop_event(Event::WindowServerAppeared(new_window(), space(), SpaceEventKind::User));
    assert!(jobs.try_iter().any(|job| matches!(job, Job::Open(..))));
    // Moved away before it is on screen, where its app then puts it back.
    let lift = |reactor: &mut Reactor, frame, ordered_in| {
        window_server::set_window_frame_override(new_window(), Some(frame));
        window_server::set_window_ordered_in_override(new_window(), Some(ordered_in));
        reactor.focus.stacking = None;
        reactor.lift_covers(Instant::now());
        reactor.lift_covers(Instant::now() + HeldParks::REDRAW);
        is_up(reactor)
    };
    assert!(lift(&mut reactor, PARKED, false));
    assert!(lift(&mut reactor, SCREEN, true));
    reactor.handle_loop_event(Event::FocusInput);
    reactor.handle_loop_event(Event::WindowDestroyed(app(1234)));
    assert!(is_up(&reactor));
    assert!(!lift(&mut reactor, PARKED, true));
    assert!(jobs.try_iter().any(|job| matches!(job, Job::Hide(_))));
    window_server::set_window_ordered_in_override(new_window(), None);
}

#[test]
fn a_click_in_the_dock_keeps_an_image_ready_for_an_app_without_a_window() {
    let click = |reactor: &mut Reactor, on| {
        window_server::set_cursor_location_override(Some(CGPoint::new(500., 900.)));
        window_server::TEST_WINDOW_AT_POINT.set(Some(on));
        reactor.handle_loop_event(Event::FocusInput);
        window_server::TEST_WINDOW_AT_POINT.set(None);
        window_server::set_cursor_location_override(None);
    };
    let (_apps, mut reactor, jobs) = opening(1);
    click(&mut reactor, WindowServerId::new(1));
    assert!(jobs.try_recv().is_err());
    click(&mut reactor, window_server::TEST_DOCK);
    assert!(matches!(jobs.try_recv(), Ok(Job::Ready(live)) if live.pids == [1234]));
    assert!(jobs.try_recv().is_err() && !is_up(&reactor));

    let (_apps, mut reactor, jobs) = opening(0);
    click(&mut reactor, window_server::TEST_DOCK);
    assert!(jobs.try_recv().is_err());
}

#[test]
fn a_window_is_covered_as_soon_as_it_is_made_or_comes_back() {
    let made = |until| Event::WindowMade(space(), new_window(), 1234, until);
    let (_apps, mut reactor, jobs) = opening(1);
    let until = Instant::now() + Duration::from_millis(500);
    reactor.handle_loop_event(made(until));
    assert!(matches!(jobs.try_recv(), Ok(Job::Open(_, live)) if live.until == until));
    assert!(is_up(&reactor));

    // One that was only closed is not announced again.
    let (_apps, mut reactor, jobs) = opening(1);
    reactor.windows.set_window_server_space(new_window(), Some(space()));
    reactor.handle_loop_event(Event::WindowServerUnhidden(new_window()));
    assert!(matches!(jobs.try_recv(), Ok(Job::Open(..))));

    let (_apps, mut reactor, jobs) = opening(0);
    reactor.handle_loop_event(made(until));
    assert!(jobs.try_recv().is_err() && !is_up(&reactor));
}

#[test]
fn only_a_window_worth_covering_is_looked_for() {
    let (_apps, mut reactor, jobs) = opening(1);
    let info = reactor.apps[&1234].info.clone();
    reactor.handle_loop_event(Event::ApplicationStarting(1234, info));
    let Ok(Job::Ready(live)) = jobs.try_recv() else { panic!("no image ready") };
    let window = |pid, layer, frame| {
        let mut window = window_server::get_windows(&[new_window()]).remove(0);
        (window.pid, window.layer, window.frame) = (pid, layer, frame);
        live.opens(&window)
    };
    let strip = CGRect::new(CGPoint::ZERO, CGSize::new(1470., 33.));
    assert!(window(1234, 0, SCREEN));
    assert!(!window(1, 0, SCREEN) && !window(1234, 25, SCREEN));
    assert!(!window(1234, 0, PARKED) && !window(1234, 0, strip));
}

#[test]
fn a_window_that_opens_here_is_not_covered() {
    let (_apps, mut reactor, jobs) = opening(0);
    let info = reactor.apps[&1234].info.clone();
    reactor.handle_loop_event(Event::ApplicationStarting(1234, info));
    reactor.handle_loop_event(Event::WindowServerAppeared(new_window(), space(), SpaceEventKind::User));
    assert!(!is_up(&reactor) && jobs.try_iter().next().is_none());
}

#[test]
fn a_live_image_lacks_only_the_windows_being_opened() {
    let (_apps, mut reactor, jobs) = opening(1);
    let info = reactor.apps[&1234].info.clone();
    reactor.handle_loop_event(Event::ApplicationStarting(1234, info));
    let Ok(Job::Ready(live)) = jobs.try_recv() else { panic!("no image ready") };
    let window = |id, pid, layer| OnScreen { id, frame: SCREEN, layer, pid, protected: false };
    let windows = [window(1, 1234, 0), window(2, 1, 0), window(3, 1234, 3)];
    assert_eq!(live.to_capture(&windows), Some(vec![2, 3]));
    let hidden = OnScreen { protected: true, ..window(4, 1, 0) };
    assert_eq!(live.to_capture(&[hidden]), None);
}

#[test]
fn an_image_stays_ready_for_the_next_app_once_a_window_is_hidden() {
    let (_apps, mut reactor, jobs) = opening(1);
    let info = reactor.apps[&1234].info.clone();
    reactor.handle_loop_event(Event::ApplicationStarting(1234, info));
    let Ok(Job::Ready(first)) = jobs.try_recv() else { panic!("no image ready") };
    let mut second = first.clone();
    second.pids = vec![5678];
    let ready = |live| View::merge(None, live, None);

    let mut alone = View::merge(Some(ready(first.clone())), first.clone(), Some(1));
    assert!(!alone.awaits_another(), "its only app has its window");

    let both = View::merge(Some(ready(first.clone())), second.clone(), None);
    let mut both = View::merge(Some(both), first, Some(1));
    assert!(both.awaits_another(), "the second app has no window yet");
    let mut last = View::merge(Some(both), second, Some(2));
    assert!(!last.awaits_another());
}

#[test]
fn an_app_that_opens_something_in_the_background_marks_its_workspace() {
    let mark = || {
        let app_id = "com.testapp1234".into();
        let command = crate::model::reactor::ReactorCommand::MarkUrgent { app_id };
        Event::Command(crate::model::reactor::Command::Reactor(command))
    };
    for (workspace, first) in [(1, false), (1, true), (0, false), (0, true)] {
        let (mut apps, mut reactor, _jobs) = opening(workspace);
        let window = WindowId::new(1234, 1);
        let mut open = |reactor: &mut Reactor| {
            let mut info = make_window(1);
            info.sys_id = Some(new_window());
            reactor.handle_event(Event::WindowCreated(window, info, None, None));
            apps.simulate_until_quiet(reactor);
        };
        if first {
            open(&mut reactor);
            assert!(reactor.urgent_windows.is_empty());
        }
        let stack = first.then(|| vec![1, new_window().as_u32()]);
        window_server::set_space_window_list_for_connection_override(stack);
        reactor.handle_event(mark());
        window_server::set_space_window_list_for_connection_override(None);
        if !first {
            open(&mut reactor);
        }
        assert_eq!(reactor.urgent_windows.contains(&window), workspace == 1, "{workspace} {first}");
        // On the workspace that is shown, it comes in front instead.
        let focused = reactor.layout_manager.layout_engine.focused_window();
        assert_eq!(focused == Some(window), workspace == 0, "{workspace} {first}");
    }
}
