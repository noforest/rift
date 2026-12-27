use objc2_core_foundation::{CGPoint, CGSize};
use rift_protocol::ToggleWindowFloatingOptions;
use test_log::test;

use super::*;
use crate::common::config::{AppWorkspaceRule, VirtualWorkspaceSettings};

const APP: &str = "com.test.floats";

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

fn screen() -> CGRect { rect(0., 0., 1000., 800.) }

fn space() -> SpaceId { SpaceId::new(1) }

fn windows(frames: &[CGRect]) -> Vec<WindowInfo> {
    frames.iter().map(|&frame| make_window_info(frame, None, "Window", Some(APP))).collect()
}

/// `pid` opens one window per frame, which an app rule floats when `floating`.
fn context(floating: bool, pid: pid_t, frames: &[CGRect]) -> (Apps, Reactor) {
    let rule = AppWorkspaceRule {
        title_substring: Some("Window".into()),
        floating: Some(true),
        ..Default::default()
    };
    let mut reactor = test_reactor_with_workspace_settings(&VirtualWorkspaceSettings {
        app_rules: floating.then_some(rule).into_iter().collect(),
        ..Default::default()
    });
    let mut apps = Apps::new();
    reactor.handle_event(space_state_event(vec![screen()], vec![Some(space())]));
    reactor.handle_events(apps.make_app(pid, windows(frames)));
    (apps, reactor)
}

fn toggle(apps: &mut Apps, reactor: &mut Reactor, wid: WindowId) {
    toggle_with(apps, reactor, wid, ToggleWindowFloatingOptions::default());
}

fn toggle_with(
    apps: &mut Apps,
    reactor: &mut Reactor,
    wid: WindowId,
    options: ToggleWindowFloatingOptions,
) {
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space(), wid));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloatingWithOptions(options));
    apps.simulate_until_quiet(reactor);
}

fn user_moves(apps: &mut Apps, reactor: &mut Reactor, wid: WindowId, frame: CGRect) {
    apps.windows.get_mut(&wid).unwrap().frame = frame;
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        frame,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));
    apps.simulate_until_quiet(reactor);
}

#[test]
fn a_floating_window_opens_where_macos_put_it() {
    let frame = rect(120., 90., 400., 300.);
    let (mut apps, mut reactor) = context(true, 1, &[frame]);
    let wid = WindowId::new(1, 1);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(wid));
    assert_eq!(frame_writes(&mut apps), []);
    assert_eq!(reactor.windows.window(wid).unwrap().frame_monotonic, frame);
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&wid].frame, frame);
}

#[test]
fn a_tile_first_floats_centered_at_its_opening_size() {
    // (opening size, size once floating)
    for (opened, expected) in [((400., 300.), (400., 300.)), ((500., 790.), (700., 560.))] {
        let (mut apps, mut reactor) =
            context(false, 1, &[rect(30., 5., opened.0, opened.1), rect(0., 0., 50., 50.)]);
        apps.simulate_until_quiet(&mut reactor);
        let wid = WindowId::new(1, 1);
        assert_eq!(apps.windows[&wid].frame.size.height, 800., "it starts as a tile");

        toggle(&mut apps, &mut reactor, wid);
        let frame = apps.windows[&wid].frame;
        assert_eq!(frame.size, CGSize::new(expected.0, expected.1));
        assert_eq!(frame.mid(), screen().mid());
    }
}

fn remembered(reactor: &Reactor, wid: WindowId) -> Option<CGRect> {
    reactor.windows.remembered_floating_frame(wid, screen())
}

#[test]
fn a_moved_window_floats_again_where_it_was_left() {
    let (mut apps, mut reactor) =
        context(false, 1, &[rect(30., 5., 400., 300.), rect(0., 0., 50., 50.)]);
    apps.simulate_until_quiet(&mut reactor);
    let wid = WindowId::new(1, 1);
    toggle(&mut apps, &mut reactor, wid);
    assert_eq!(remembered(&reactor, wid), None, "Rift chose that place");
    let left = rect(60., 70., 420., 310.);
    user_moves(&mut apps, &mut reactor, wid, left);

    toggle(&mut apps, &mut reactor, wid);
    assert_ne!(apps.windows[&wid].frame, left);
    toggle(&mut apps, &mut reactor, wid);
    assert_eq!(apps.windows[&wid].frame, left);

    // Another window of the app gets its frame, next to it.
    let sibling = WindowId::new(1, 2);
    toggle(&mut apps, &mut reactor, sibling);
    assert_eq!(apps.windows[&sibling].frame, rect(84., 94., 420., 310.));

    // Asking for the center still keeps the size that the tile has.
    toggle(&mut apps, &mut reactor, wid);
    let tile = apps.windows[&wid].frame;
    toggle_with(&mut apps, &mut reactor, wid, ToggleWindowFloatingOptions {
        center: true,
        size: None,
    });
    let frame = apps.windows[&wid].frame;
    assert_eq!((frame.size, frame.mid()), (tile.size, screen().mid()));
}

#[test]
fn a_relaunched_app_gets_its_frame_back() {
    let left = rect(60., 70., 420., 310.);
    // (floated by a rule and opened off the screen, or tiled and then toggled)
    for ruled in [true, false] {
        let (mut apps, mut reactor) = context(ruled, 1, &[rect(120., 90., 400., 300.)]);
        apps.simulate_until_quiet(&mut reactor);
        let old = WindowId::new(1, 1);
        if !ruled {
            toggle(&mut apps, &mut reactor, old);
        }
        user_moves(&mut apps, &mut reactor, old, left);
        reactor.handle_event(Event::ApplicationThreadTerminated(1));
        apps.windows.clear();

        let opened = if ruled { rect(999., 799., 400., 300.) } else { rect(0., 0., 50., 50.) };
        reactor.handle_events(apps.make_app(2, windows(&[opened])));
        apps.simulate_until_quiet(&mut reactor);
        let new = WindowId::new(2, 1);
        if !ruled {
            toggle(&mut apps, &mut reactor, new);
        }
        assert_eq!(apps.windows[&new].frame, left, "ruled: {ruled}");
    }
}

#[test]
fn only_a_frame_the_user_chose_is_remembered() {
    use crate::actor::drag::{DragMotion, DragSource, MouseButton};
    let (mut apps, mut reactor) = context(true, 1, &[rect(120., 90., 400., 300.)]);
    apps.simulate_until_quiet(&mut reactor);
    let wid = WindowId::new(1, 1);
    assert_eq!(remembered(&reactor, wid), None);

    let origin_frame = apps.windows[&wid].frame;
    reactor.take_drag_authority(wid, origin_frame);
    reactor.drag_manager.actor.begin_modifier(
        DragSource {
            window: wid,
            origin_frame,
            last_frame: origin_frame,
            origin_space: Some(space()),
            current_space: Some(space()),
            tiled: false,
        },
        MouseButton::Left,
        origin_frame.mid(),
        ModifierDrag::Move(Default::default()),
    );
    let mid = origin_frame.mid();
    reactor.handle_event(Event::DragMotion(DragMotion {
        point: CGPoint::new(mid.x + 40., mid.y + 30.),
    }));
    reactor.handle_event(Event::MouseUp(MouseButton::Left));
    apps.simulate_until_quiet(&mut reactor);
    let left = rect(160., 120., 400., 300.);
    assert_eq!(remembered(&reactor, wid), Some(left));

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space(), wid));
    for command in [LayoutCommand::ToggleFullscreen, LayoutCommand::ToggleFullscreen] {
        reactor.handle_test_layout_command(command);
        apps.simulate_until_quiet(&mut reactor);
        if apps.windows[&wid].frame == screen() {
            user_moves(&mut apps, &mut reactor, wid, rect(0., 0., 990., 790.));
        }
        assert_eq!(remembered(&reactor, wid), Some(left));
    }

    // Parked, then nudged by its app.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    let mut parked = apps.windows[&wid].frame;
    assert!(parked.origin.x > 990., "{parked:?}");
    parked.origin.y -= 40.;
    user_moves(&mut apps, &mut reactor, wid, parked);
    user_moves(&mut apps, &mut reactor, wid, rect(10., 10., 400., 300.));
    assert_eq!(remembered(&reactor, wid), Some(left));
}

#[test]
fn a_window_nobody_moved_floats_again_where_it_was() {
    let (opened, of_app) = (rect(120., 90., 400., 300.), rect(500., 400., 250., 200.));
    let (mut apps, mut reactor) = context(true, 1, &[opened]);
    apps.simulate_until_quiet(&mut reactor);
    reactor.windows.app_frames.record(APP, of_app);
    let wid = WindowId::new(1, 1);
    for center in [false, true] {
        assert_eq!(apps.windows[&wid].frame, opened);
        toggle_with(&mut apps, &mut reactor, wid, ToggleWindowFloatingOptions {
            center,
            size: None,
        });
        assert_eq!(apps.windows[&wid].frame, screen(), "tiled");
        toggle(&mut apps, &mut reactor, wid);
    }
    assert_eq!(apps.windows[&wid].frame, opened);
    assert_eq!(reactor.windows.app_frames.get(APP), Some(of_app));
}

#[test]
fn a_frame_seen_while_ordered_out_is_not_remembered() {
    let (mut apps, mut reactor) = context(true, 1, &[rect(120., 90., 400., 300.)]);
    apps.simulate_until_quiet(&mut reactor);
    let wid = WindowId::new(1, 1);
    let id = reactor.test_window_server_id(wid);
    reactor.windows.mark_window_visible(id);
    reactor.windows.mark_window_hidden(id);
    user_moves(&mut apps, &mut reactor, wid, rect(0., 0., 990., 790.));
    assert_eq!(remembered(&reactor, wid), None);

    reactor.windows.mark_window_visible(id);
    let left = rect(60., 70., 420., 310.);
    user_moves(&mut apps, &mut reactor, wid, left);
    assert_eq!(remembered(&reactor, wid), Some(left));
}

#[test]
fn a_fullscreen_frame_of_the_floating_layout_is_not_remembered() {
    let (mut apps, mut reactor) = context(false, 1, &[rect(120., 90., 400., 300.); 2]);
    set_layout_mode(&mut reactor, LayoutMode::Floating);
    apps.simulate_until_quiet(&mut reactor);
    let (wid, other) = (WindowId::new(1, 1), WindowId::new(1, 2));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space(), wid));
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&wid].frame, screen());

    user_moves(&mut apps, &mut reactor, wid, rect(0., 0., 990., 790.));
    assert_eq!(remembered(&reactor, wid), None);
    let left = rect(60., 70., 420., 310.);
    user_moves(&mut apps, &mut reactor, other, left);
    assert_eq!(remembered(&reactor, other), Some(left));
}

/// The windows whose frame was written at once, and those handed to the presenter.
fn arranged(
    apps: &mut Apps,
    receiver: &animation::AnimationReceiver,
) -> (Vec<WindowId>, Vec<WindowId>) {
    let mut direct: Vec<_> = frame_writes(apps).into_iter().map(|(window, _)| window).collect();
    direct.sort_unstable();
    let mut presenter = animation::AnimationManager::new();
    for message in receiver.commands.try_iter() {
        presenter.handle_message(message);
    }
    let mut animated: Vec<_> = apps
        .requests()
        .iter()
        .filter_map(|request| match request {
            Request::BeginWindowAnimation(window, ..) => Some(*window),
            _ => None,
        })
        .collect();
    animated.sort_unstable();
    (direct, animated)
}

#[test]
fn only_the_window_toggled_without_options_skips_the_animation() {
    let small = rect(30., 5., 400., 300.);
    let (mut apps, mut reactor) = context(false, 1, &[small, small]);
    apps.simulate_until_quiet(&mut reactor);
    let (wid, other) = (WindowId::new(1, 1), WindowId::new(1, 2));
    let (sender, receiver) = animation::AnimationSender::channel();
    reactor.animation_tx = Some(sender);
    reactor.config.settings.animate = true;
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space(), wid));
    arranged(&mut apps, &receiver);

    let toggle = |center| {
        LayoutCommand::ToggleWindowFloatingWithOptions(ToggleWindowFloatingOptions {
            center,
            size: None,
        })
    };
    for (command, direct, animated) in [
        (toggle(false), vec![wid], vec![other]),
        (toggle(false), vec![wid], vec![other]),
        (LayoutCommand::MoveNode(Direction::Left), vec![], vec![wid, other]),
        (toggle(true), vec![], vec![wid, other]),
    ] {
        reactor.handle_test_layout_command(command.clone());
        assert_eq!(arranged(&mut apps, &receiver), (direct, animated), "{command:?}");
    }
}
