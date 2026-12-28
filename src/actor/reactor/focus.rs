//! Focus policy lives on the reactor. App actors hold revocable permission to
//! make native calls, and never wait for WindowServer to report their effects.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect};
use tracing::{info, trace};

use super::prime::{PrimeInputs, Priming};
use super::{Changes, Event, FULLSCREEN_ENTRY, LayoutEvent, MenuState, Reactor, RefocusState};
use crate::actor::app::{Quiet, Request, WindowId};
use crate::actor::window_notify;
use crate::actor::wm_controller::WmEvent;
use crate::common::collections::{HashMap, HashSet};
use crate::sys::app::pid_t;
use crate::sys::event::{MouseState, double_click_interval, get_mouse_state};
use crate::sys::geometry::CGRectExt;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::{self, Prime, WindowServerId};

const QUEUED: u8 = 0;
const ISSUED: u8 = 1;
const REVOKED: u8 = 2;
const FINISHED: u8 = 3;
const FOCUS_LIFETIME: Duration = Duration::from_secs(1);
const STACK_BUDGET: Duration = Duration::from_millis(250);
const SELF_RAISE_WINDOW: Duration = Duration::from_millis(300);
/// How long a click or an app switch can still raise a window.
const INPUT_RAISE_HOLD: Duration = Duration::from_millis(500);
/// How long after a key press the next one can come: a repair would take it from its window.
const TYPING_PAUSE: Duration = Duration::from_millis(300);
/// How long after its last repair a tile that comes over the floats again counts as looping.
const REPAIR_MEMORY: Duration = Duration::from_secs(3);
/// How long the window list can still show the order from before a raise.
const ORDER_LAG: Duration = Duration::from_millis(100);
/// How soon to look at the order again: macOS shows a raise 8 to 18 ms after the call.
const ORDER_POLL: Duration = Duration::from_millis(10);
/// When to raise again windows that went behind the previous window with the keyboard, as the
/// front float was not fully activated.
const RAISE_RETRY: Duration = Duration::from_millis(50);
/// How far, in points, a hand resting on the mouse can move the pointer.
const RESTING_DISTANCE: f64 = 8.;

#[derive(Clone, Debug)]
pub struct FocusAuthority {
    pub(crate) generation: u64,
    deadline: Instant,
    state: Arc<AtomicU8>,
}

impl FocusAuthority {
    fn new(generation: u64, deadline: Instant) -> Self {
        Self {
            generation,
            deadline,
            state: Arc::new(AtomicU8::new(QUEUED)),
        }
    }

    pub(crate) fn is_current(&self) -> bool {
        self.state.load(Ordering::Acquire) < REVOKED && Instant::now() < self.deadline
    }

    // Claim the first native write against revocation. A claimed synchronous
    // call can still finish late. Every subsequent write rechecks authority.
    pub(crate) fn try_issue(&self) -> bool {
        Instant::now() < self.deadline
            && self
                .state
                .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                    (state < REVOKED).then_some(ISSUED)
                })
                .is_ok()
    }

    pub(crate) fn focus_age(&self) -> Duration { (self.deadline - FOCUS_LIFETIME).elapsed() }

    pub(crate) fn allows_warp(&self) -> bool {
        self.state.load(Ordering::Acquire) != REVOKED && Instant::now() < self.deadline
    }

    fn finish(&self) { self.state.store(FINISHED, Ordering::Release); }

    fn issued(&self) -> bool { self.state.load(Ordering::Acquire) == ISSUED }

    fn revoke(&self) -> bool { self.state.swap(REVOKED, Ordering::AcqRel) == ISSUED }
}

#[derive(Clone, Copy, Debug)]
pub enum FocusMode {
    AlreadyFocused,
    NativeFirst,
    /// Leaves the window order alone.
    NativeInPlace,
    Raise,
}

#[derive(Clone, Copy, Debug)]
pub enum FocusExecution {
    Issued,
    NativeOnly,
    AlreadyFocused,
    AxFallback(Option<WindowId>),
    Cancelled,
    Failed,
    Missing,
}

#[derive(Clone, Debug, Default)]
pub(super) struct FocusPlan {
    pub raise_windows: Vec<Vec<WindowId>>,
    pub focus_window: Option<(WindowId, Option<CGPoint>)>,
    pub focus_quiet: Quiet,
    pub pointer: bool,
    /// Leave the window order alone.
    pub in_place: bool,
    /// The top float, activated first: macOS keeps what other apps raise below the key window.
    pub front: Option<WindowId>,
    /// Only move the keyboard, even if a tile is over a float.
    pub keyboard_only: bool,
}

pub(super) struct FocusIntent {
    pub window: WindowId,
    pub pointer: bool,
    quiet: Quiet,
    authority: FocusAuthority,
    sample_after: Instant,
    observed: Option<(Instant, Option<WindowId>)>,
    execution: Option<FocusExecution>,
    verification_pending: bool,
    awaiting_activation: bool,
    pub(super) space: Option<SpaceId>,
    corrected: bool,
    force_raise: bool,
    native_first: bool,
    in_place: bool,
    warp: Option<CGPoint>,
    pub overview: Option<Instant>,
}

pub(super) struct Stacking {
    authority: FocusAuthority,
    /// The float activated first, which stays in front. Each step then waits for the real order.
    pub(super) front: Option<WindowId>,
    /// What was asked for so far, bottom to top.
    raised: Vec<WindowId>,
    /// Windows that never moved: their place no longer counts.
    given_up: Vec<WindowId>,
    /// Once the app has done its part of the step: when to look at the order again.
    check_at: Option<Instant>,
    /// When to raise the current windows a second time.
    retry_at: Option<Instant>,
    /// When to give up on the windows left. Each app has its own shorter deadline.
    until: Instant,
    batches: std::vec::IntoIter<Vec<WindowId>>,
    current: Vec<WindowId>,
}

/// A window the pointer focused in place, and the windows that covered it.
pub(super) struct SelfRaiseWatch {
    window: WindowServerId,
    pid: pid_t,
    space: SpaceId,
    covers: Vec<(pid_t, WindowServerId)>,
    bundle_id: String,
    pub(super) deadline: Instant,
}

#[derive(Default)]
pub(super) struct FocusState {
    latest: Option<FocusIntent>,
    generation: u64,
    pub(super) stacking: Option<Stacking>,
    warp: Option<FocusAuthority>,
    // Only issued operations can have late native effects. Keep a bounded
    // history while another intent is pending. Native events have no request ID.
    superseded: VecDeque<(WindowId, Instant)>,
    /// The floats, bottom to top, as they will be once the latest explicit focus lands.
    pub(super) restack: Vec<WindowId>,
    /// Whether a tile may have come over a float since the last check.
    pub(super) check_order: bool,
    /// When to check again after an input or a raise whose effects may be yet to come.
    pub(super) recheck_at: Option<Instant>,
    /// When to check anyway, if no event ends what a check waits for.
    pub(super) unsettled_at: Option<Instant>,
    /// When a focused window that left its Space must be known to be in full screen.
    pub(super) leaves_by: Option<Instant>,
    /// The last raise that Rift asked for, once done or cut short.
    pub(super) raised_at: Option<Instant>,
    /// The tiles put back below the floats since the last input, for which window with the
    /// keyboard, how often and when last: an app that raises itself could loop.
    pub(super) repairs: HashMap<(WindowId, WindowId), (u8, Instant)>,
    /// The float activated to bring the others back, and the window that gets the keyboard next.
    pub(super) borrowed: Option<(WindowId, WindowId)>,
    pub(super) priming: Option<Priming>,
    /// What the input thread was told to run before a key that can make the active app go.
    pub(super) prime: Option<Prime>,
    /// What the prime was last computed for, None if the order may have changed since.
    pub(super) prime_inputs: Option<PrimeInputs>,
    double_click: Duration,
    /// Whether the left button was released since the last press, which macOS can tell late.
    pub(super) released: bool,
    pub(super) self_raise_watch: Option<SelfRaiseWatch>,
    /// The window whose covers are coming back. Until then hover would see it uncovered.
    pub(super) recovering: Option<(WindowId, Instant)>,
    pub(super) input_at: Option<Instant>,
    /// The last key press, which can open or activate an app.
    typed_at: Option<Instant>,
    /// The last key press without Command, which another can follow.
    typing_at: Option<Instant>,
    /// Where the pointer was at the last command or new window, until it really moves.
    pub(super) resting_at: Option<CGPoint>,
    /// Whether the pointer really moved while an explicit focus was landing.
    pub(super) missed_hover: bool,
    /// Apps that order their window front once it is key, which macOS cannot prevent.
    /// By bundle id, to survive a relaunch.
    self_raisers: HashSet<String>,
}

impl FocusState {
    // shortcut: read once, on the main thread; a new system setting needs a restart.
    pub(super) fn new() -> Self {
        Self {
            double_click: double_click_interval(),
            ..Default::default()
        }
    }

    fn remember(&mut self, window: WindowId, deadline: Instant) {
        if self.superseded.len() == 8 {
            self.superseded.pop_front();
        }
        self.superseded.push_back((window, deadline));
    }

    fn cancel(&mut self) {
        if let Some(intent) = self.latest.take()
            && intent.authority.revoke()
        {
            if !intent.pointer {
                self.raised_at = Some(Instant::now());
            }
            self.remember(intent.window, intent.authority.deadline);
        }
        if let Some(warp) = self.warp.take() {
            warp.revoke();
        }
        if let Some(stack) = self.stacking.take()
            && stack.authority.revoke()
        {
            self.raised_at = Some(Instant::now());
            for window in stack.current {
                self.remember(window, stack.authority.deadline);
            }
        }
    }

    /// When the last click, typing or raise is over, if it is not yet.
    pub(super) fn busy_until(&self, now: Instant) -> Option<Instant> {
        let busy = [
            (self.input_at, self.double_click),
            (self.typing_at, TYPING_PAUSE),
            (self.raised_at, ORDER_LAG),
        ];
        let until = busy.into_iter().filter_map(|(at, hold)| Some(at? + hold)).max();
        until.filter(|&until| now < until)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.latest
            .iter()
            .map(|intent| intent.authority.deadline)
            .chain(self.stacking.iter().map(|stack| stack.authority.deadline))
            .chain(self.stack_check())
            .chain(self.recheck_at)
            .chain(self.unsettled_at)
            .chain(self.leaves_by)
            .chain(self.priming.iter().map(|priming| priming.until))
            .min()
    }

    /// When to look again whether the order shows the current step of a restacking.
    pub(super) fn stack_check(&self) -> Option<Instant> { self.stacking.as_ref()?.check_at }

    pub fn covers(&self, space: SpaceId) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|intent| intent.overview.is_some() && intent.space == Some(space))
    }

    /// The window about to take focus, and whether a native call already focused it in place.
    pub fn target(&self) -> Option<(WindowId, bool)> {
        let intent = self.latest.as_ref()?;
        Some((
            intent.window,
            intent.in_place && matches!(intent.execution, Some(FocusExecution::NativeOnly)),
        ))
    }

    pub fn pending(&self) -> Option<&FocusIntent> { self.latest.as_ref() }

    pub fn warp_authority(&mut self) -> Option<FocusAuthority> {
        let authority = self.latest.as_ref()?.authority.clone();
        self.warp = Some(authority.clone());
        Some(authority)
    }
}

/// Windows moved off the screen keep one point on it, which does not count.
pub(super) fn overlaps(a: &CGRect, b: &CGRect) -> bool {
    let overlap = a.intersection(b).size;
    overlap.width > 1. && overlap.height > 1.
}

impl FocusPlan {
    /// Raise `order`, bottom to top.
    fn bring_back(&mut self, mut order: Vec<WindowId>) {
        self.front = order.pop();
        self.raise_windows = order.chunk_by(|a, b| a.pid == b.pid).map(<[_]>::to_vec).collect();
        // Only the windows of the active app come over it: raise it again after them.
        for batch in &mut self.raise_windows {
            batch.extend(self.front.filter(|front| front.pid == batch[0].pid));
        }
    }
}

impl Reactor {
    pub(super) fn submit_focus(
        &mut self,
        mut plan: FocusPlan,
        overview: Option<(SpaceId, Instant)>,
    ) {
        #[cfg(test)]
        if let Some(tx) = &self.focus_plans {
            let _ = tx.send(plan.clone());
        }

        if plan
            .focus_window
            .is_some_and(|(window, _)| !self.apps.contains_key(&window.pid))
        {
            return;
        }
        if plan.focus_window.is_none() && self.focus.pending().is_some() {
            return;
        }
        self.cancel_focus();
        self.focus.generation += 1;
        let generation = self.focus.generation;
        let now = Instant::now();
        if plan.pointer {
            plan.raise_windows.clear();
        } else {
            self.focus.self_raise_watch = None;
        }
        if let Some((window, warp)) = plan.focus_window {
            self.focus.borrowed = None;
            // A window focused in place has focus but may be covered.
            let behind = self.main_window_tracker.in_place;
            let mut force_raise = behind.is_some_and(|(focused, _)| focused == window)
                || plan
                    .raise_windows
                    .iter()
                    .any(|batch| batch.contains(&window) && batch.len() > 1);
            for batch in plan.raise_windows.iter_mut().filter(|_| !plan.in_place) {
                let contained = batch.contains(&window);
                batch.retain(|wid| *wid != window);
                // Raise the focused window last in its own batch, so no sibling is
                // left on top until the focus request runs.
                if contained && !batch.is_empty() {
                    batch.push(window);
                }
            }
            let space = overview.map(|(space, _)| space).or_else(|| self.focus_space(window));
            if plan.pointer
                && let Some(space) = space
            {
                self.watch_self_raise(window, space, now);
            }
            // The focused window must end above any other windows being raised.
            let mut in_place = plan.pointer
                || plan.in_place
                || plan.raise_windows.iter().all(Vec::is_empty)
                    && space.is_some_and(|space| self.focus_keeps_floats_above(window, space));
            if !plan.pointer
                && plan.raise_windows.iter().all(Vec::is_empty)
                && let Some(space) = space
                && plan.front.is_none()
                && !plan.keyboard_only
                && let Some(order) = self.restack(window, space, in_place)
            {
                plan.bring_back(order);
            }
            if let Some(front) = plan.front {
                if front == window && plan.raise_windows.is_empty() {
                    plan.front = None;
                    in_place = false;
                } else {
                    in_place = true;
                    self.focus.borrowed = Some((front, window)).filter(|_| front != window);
                }
                force_raise = true;
            }
            let native_first = space.is_some()
                && self.workspace_switch_manager.active_workspace_switch == space
                && self.workspace_switch_manager.pending_workspace_switch_origin.is_some()
                && self.window_notify_tx.is_some();
            // A window can have focus behind another one, as after a hover.
            force_raise |= !in_place
                && !native_first
                && space.is_some_and(|space| self.is_behind_another(window, space));
            self.focus.latest = Some(FocusIntent {
                window,
                pointer: plan.pointer,
                quiet: overview.map_or(plan.focus_quiet, |_| Quiet::Yes),
                authority: FocusAuthority::new(generation, now + FOCUS_LIFETIME),
                sample_after: now,
                observed: None,
                execution: None,
                verification_pending: false,
                awaiting_activation: !self.main_window_tracker.is_globally_frontmost(window.pid),
                space,
                corrected: false,
                force_raise,
                native_first,
                in_place,
                warp,
                overview: overview.map(|(_, stamp)| stamp),
            });
        } else if let [batch] = plan.raise_windows.as_slice()
            && let &[window] = batch.as_slice()
            && self.is_already_on_top(window, now)
        {
            // Raising it again can block a Chromium AX thread for over 100 ms.
            plan.raise_windows.clear();
        }

        if plan.front.is_some() || plan.raise_windows.iter().any(|batch| !batch.is_empty()) {
            let authority = FocusAuthority::new(generation, now + STACK_BUDGET);
            let front = plan.front.filter(|front| {
                let request = Request::Focus(*front, authority.clone(), FocusMode::Raise);
                self.apps.get(&front.pid).is_some_and(|app| app.handle.send(request).is_ok())
            });
            // The keyboard is not where it was: keep time to give it back.
            let budget = front.map_or(STACK_BUDGET, |_| FOCUS_LIFETIME - STACK_BUDGET);
            self.focus.stacking = Some(Stacking {
                authority,
                front,
                raised: front.into_iter().collect(),
                given_up: Vec::new(),
                check_at: None,
                retry_at: None,
                until: now + budget,
                batches: plan.raise_windows.into_iter(),
                current: front.into_iter().collect(),
            });
            if front.is_none() {
                self.advance_stacking(generation, false);
            }
        } else {
            self.dispatch_focus();
        }
    }

    /// The windows over part of `window`, with their app. Asks macOS for them, as Rift may not
    /// know a window that just opened.
    fn covers(&self, window: WindowId, space: SpaceId) -> Vec<(pid_t, WindowServerId)> {
        let Some(target) = self.windows.window(window) else { return Vec::new() };
        let mut above = window_server::space_window_list_for_connection(&[space.get()], 0, false);
        let index =
            above.iter().position(|&id| Some(WindowServerId::new(id)) == target.info.sys_id);
        above.truncate(index.unwrap_or(0));
        let above: Vec<_> = above.into_iter().map(WindowServerId::new).collect();
        window_server::get_windows(&above)
            .into_iter()
            .filter_map(|info| {
                let known = self.windows.tracked_window_id(info.id);
                // Parked windows can keep a few points on the screen.
                if known.is_some_and(|wid| self.window_in_non_active_workspace(space, wid)) {
                    return None;
                }
                let known = known.and_then(|wid| Some((wid.pid, self.windows.window(wid)?)));
                let (pid, frame) =
                    known.map_or((info.pid, info.frame), |(pid, w)| (pid, w.frame_monotonic));
                (info.layer == 0
                    && !info.attributes.ignores_events()
                    && pid != std::process::id() as pid_t
                    && overlaps(&frame, &target.frame_monotonic))
                .then_some((pid, info.id))
            })
            .collect()
    }

    /// Whether focusing `window` in place would let its app put it above the windows covering it.
    pub(super) fn would_raise_itself(&self, window: WindowId, space: SpaceId) -> bool {
        let recovering =
            self.focus.recovering.is_some_and(|(w, until)| w == window && Instant::now() < until);
        self.is_self_raiser(window)
            && (recovering
                || self.covers(window, space).iter().any(|&(pid, _)| pid != window.pid))
    }

    fn watch_self_raise(&mut self, window: WindowId, space: SpaceId, now: Instant) {
        // A raise that the user or Rift asked for can land late.
        if [self.focus.input_at, self.focus.typed_at, self.focus.raised_at]
            .iter()
            .flatten()
            .all(|&at| now >= at + INPUT_RAISE_HOLD)
            && let Some(app) = self.apps.get(&window.pid)
            && let Some(bundle_id) = app.info.bundle_id.clone()
            && !self.focus.self_raisers.contains(&bundle_id)
            && let Some(id) = self.windows.window(window).and_then(|state| state.info.sys_id)
        {
            let covers = self.covers(window, space);
            // The app hovered before can still raise its window: keep its watch.
            if covers.iter().any(|&(pid, _)| pid != window.pid) {
                self.focus.self_raise_watch = Some(SelfRaiseWatch {
                    window: id,
                    pid: window.pid,
                    space,
                    covers,
                    bundle_id,
                    deadline: now + SELF_RAISE_WINDOW,
                });
            }
        }
    }

    pub(super) fn watches_self_raise(&self, window: WindowServerId) -> bool {
        self.focus.self_raise_watch.as_ref().is_some_and(|watch| watch.window == window)
    }

    /// Have the order checked if `window` is a tile that is shown.
    pub(super) fn note_reordered(&mut self, window: WindowServerId) {
        self.focus.prime_inputs = None;
        self.focus.check_order |= self.windows.tracked_window_id(window).is_some_and(|window| {
            !self.layout_manager.layout_engine.is_window_floating(window)
                && self
                    .assigned_space_for_window_id(window)
                    .is_some_and(|space| !self.window_in_non_active_workspace(space, window))
        });
    }

    pub(super) fn learn_self_raise(&mut self, changes: &mut Changes, window: WindowServerId) {
        let raised = |watch: &mut SelfRaiseWatch| {
            // Not above a cover yet: the order can lag the event, so the watch stays.
            watch.window == window
                && Instant::now() < watch.deadline
                && window_server::space_window_list_for_connection(&[watch.space.get()], 0, false)
                    .into_iter()
                    .map(WindowServerId::new)
                    .skip_while(|&id| id != window)
                    .any(|id| watch.covers.iter().any(|&(pid, c)| c == id && pid != watch.pid))
        };
        if let Some(watch) = self.focus.self_raise_watch.take_if(raised) {
            info!(
                bundle_id = %watch.bundle_id,
                "App raises its window on hover: not focusing it while covered"
            );
            self.focus.self_raisers.insert(watch.bundle_id);
            if let Some(window) = self.windows.tracked_window_id(window) {
                self.restore_covers(changes, window, watch.space, &watch.covers);
            }
        }
    }

    /// Bring back `covers`, front to back, over `window`, whose app just raised it, along with
    /// the windows that were above them.
    fn restore_covers(
        &mut self,
        changes: &mut Changes,
        window: WindowId,
        space: SpaceId,
        covers: &[(pid_t, WindowServerId)],
    ) {
        if !matches!(self.menu_state, MenuState::Closed)
            || self.is_mission_control_active()
            || self.is_in_drag()
            || self.transient_blocks_mouse_focus()
        {
            return;
        }
        let engine = &self.layout_manager.layout_engine;
        let floating = engine.is_window_floating(window);
        let covers: Vec<_> =
            covers.iter().filter_map(|&(_, id)| self.windows.tracked_window_id(id)).collect();
        let mut order: Vec<_> = self
            .stacked_windows(space)
            // A tile does not belong over a float.
            .filter(|&wid| wid != window && (!floating || engine.is_window_floating(wid)))
            .collect();
        let Some(front) = order.iter().copied().find(|wid| covers.contains(wid)) else { return };
        order.truncate(order.iter().rposition(|wid| covers.contains(wid)).unwrap() + 1);
        order.reverse();
        // The pointer may have given focus to yet another window: let it keep it.
        let focused = self.focus.pending().map(|intent| intent.window).or(self.main_window());
        if focused != Some(window) && focused != Some(front) {
            return;
        }
        let until = Instant::now() + FOCUS_LIFETIME;
        self.focus.recovering = Some((window, until));
        // The raise is a late effect of the hover, so the front cover needs one too, even if it
        // already has focus.
        self.focus.remember(window, until);
        self.reconcile_layout_event(changes, LayoutEvent::WindowFocused(space, front));
        changes.focus_warp = None;
        let plan = changes.focus.insert(FocusPlan {
            focus_window: Some((front, None)),
            focus_quiet: Quiet::Yes,
            in_place: true,
            ..Default::default()
        });
        plan.bring_back(order);
    }

    /// The tile in front of a float that it overlaps, if any.
    fn tile_over_float(&self, stack: &[WindowId]) -> Option<WindowId> {
        let engine = &self.layout_manager.layout_engine;
        let frame = |wid| self.windows.window(wid).map(|state| state.frame_monotonic);
        stack.iter().enumerate().find_map(|(index, &tile)| {
            let target = frame(tile).filter(|_| !engine.is_window_floating(tile))?;
            stack[index..]
                .iter()
                .any(|&wid| {
                    engine.is_window_floating(wid)
                        && frame(wid).is_some_and(|frame| overlaps(&frame, &target))
                })
                .then_some(tile)
        })
    }

    /// The windows to raise, bottom to top, so that the floats end above a tile and in order.
    fn restack(
        &mut self,
        window: WindowId,
        space: SpaceId,
        in_place: bool,
    ) -> Option<Vec<WindowId>> {
        let engine = &self.layout_manager.layout_engine;
        let floating = engine.is_window_floating(window);
        let mut order: Vec<_> = self.stacked_windows(space).collect();
        let needed = !in_place && !floating || self.tile_over_float(&order).is_some();
        order.retain(|&wid| engine.is_window_floating(wid));
        order.reverse();
        self.sort_as_before(&mut order);
        self.focus.restack.clear();
        if floating && !in_place {
            order.retain(|&wid| wid != window);
            order.push(window);
        }
        if needed || floating {
            self.focus.restack = order.clone();
        }
        if !needed || order.is_empty() {
            return None;
        }
        // In place, no other tile covers it: its raise could only land late, over the floats.
        if !floating && !in_place {
            order.insert(0, window);
        }
        Some(order)
    }

    fn focus_space(&self, window: WindowId) -> Option<SpaceId> {
        self.assigned_space_for_window_id(window)
            .or_else(|| self.windows.native_space(window))
            .or_else(|| {
                self.windows
                    .window(window)
                    .and_then(|state| self.best_space_for_frame(&state.frame_monotonic))
            })
    }

    /// Whether the tile `window` can take focus without a raise, to keep floating
    /// windows above it. Overlapping tiles and unverifiable focus still need the raise.
    pub(super) fn focus_keeps_floats_above(&self, window: WindowId, space: SpaceId) -> bool {
        let engine = &self.layout_manager.layout_engine;
        self.window_notify_tx.is_some()
            && !engine.is_window_floating(window)
            && (engine.has_other_active_floating_window(&self.windows, space, window)
                || self.transient_focus.windows.values().any(|t| t.visible && t.space == space))
            && self.windows.window(window).is_some_and(|target| {
                !engine
                    .workspaces()
                    .windows_in_active_workspace(&self.windows, space)
                    .into_iter()
                    .any(|other| {
                        other != window
                            && !engine.is_window_floating(other)
                            && !self.windows.is_temporarily_unavailable(other)
                            && self.windows.window(other).is_some_and(|other| {
                                overlaps(&target.frame_monotonic, &other.frame_monotonic)
                            })
                    })
            })
    }

    /// Whether `window` has native focus and nothing else could be above it: not focused
    /// in place, no floating window on its space and no earlier focus effect still landing.
    fn is_already_on_top(&self, window: WindowId, now: Instant) -> bool {
        self.focus_space(window).is_some_and(|space| {
            self.main_window_tracker.is_globally_frontmost(window.pid)
                && self.main_window_tracker.native_focus_at(window, Some(space))
                && self.main_window_tracker.in_place.is_none_or(|(focused, _)| focused != window)
                && self.focus.superseded.iter().all(|(_, until)| *until <= now)
                && !self.layout_manager.layout_engine.has_other_active_floating_window(
                    &self.windows,
                    space,
                    window,
                )
        })
    }

    /// Cover a new window of the background app `pid` that a rule sends to a hidden workspace.
    /// Its app is too busy opening it to move it at once, so raise the focused window instead,
    /// unless that would change the order of the other windows.
    pub(super) fn cover_new_window(&mut self, pid: pid_t, space: SpaceId) {
        let Some(window) = self.main_window().filter(|window| window.pid != pid) else {
            return;
        };
        if self.blocks_stacking(space)
            || !self.is_workspace_focus_candidate(space, window)
            || !self.apps.get(&pid).is_some_and(|app| self.is_bound_elsewhere(space, &app.info))
            || self.is_behind_another(window, space)
        {
            return;
        }
        self.focus.self_raise_watch = None;
        self.focus.generation += 1;
        let generation = self.focus.generation;
        self.focus.stacking = Some(Stacking {
            authority: FocusAuthority::new(generation, Instant::now() + STACK_BUDGET),
            front: None,
            raised: Vec::new(),
            given_up: Vec::new(),
            check_at: None,
            retry_at: None,
            until: Instant::now() + STACK_BUDGET,
            batches: vec![vec![window]].into_iter(),
            current: Vec::new(),
        });
        self.advance_stacking(generation, false);
    }

    /// Bring the windows that a switch shows in front of the old ones still held there while they
    /// may be drawn again: the user need not wait for the old ones to leave.
    pub(super) fn raise_over_old_windows(&mut self) {
        let held = self.workspace_switch_manager.held_parks.iter();
        let covers = &self.workspace_switch_manager.covers.up;
        let waiting = held.filter(|(space, held)| {
            held.redraws() && !held.raised && !covers.contains_key(*space)
        });
        // Once the switch has given the keyboard to its window, which keeps it.
        let Some((space, target, mut order)) = waiting.map(|(&space, _)| space).find_map(|space| {
            let target = self.main_window().filter(|_| !self.blocks_stacking(space))?;
            let order: Vec<_> = self.stacked_windows(space).collect();
            order.contains(&target).then_some((space, target, order))
        }) else {
            return;
        };
        let held = self.workspace_switch_manager.held_parks.get_mut(&space).unwrap();
        held.raised = true;
        let last = order.last().copied();
        let mut above = self.stacked_with_old(space).take_while(|&wid| Some(wid) != last);
        let covered = above.any(|wid| self.window_in_non_active_workspace(space, wid));
        drop(above);
        // Raised first, the target keeps the keyboard. A window that covers it would need to go
        // first, and one of its own app takes the keyboard for a moment when raised.
        order.retain(|&wid| wid != target);
        if !covered
            || self.is_behind_another(target, space)
            || order.iter().any(|wid| wid.pid == target.pid)
        {
            return;
        }
        order.reverse();
        order.push(target);
        let mut plan = FocusPlan {
            focus_window: Some((target, None)),
            focus_quiet: Quiet::Yes,
            ..Default::default()
        };
        plan.bring_back(order);
        self.submit_focus(plan, None);
    }

    /// The windows of the active workspace, front to back, with the old ones they come in front of.
    fn stacked_with_old(&self, space: SpaceId) -> impl Iterator<Item = WindowId> {
        let held = self.workspace_switch_manager.held_parks.get(&space).filter(|held| held.raised);
        let parks = held.into_iter().flat_map(|held| &held.parks);
        let old: HashSet<_> =
            parks.flat_map(|(.., frames)| frames).map(|&(wid, _)| wid).collect();
        window_server::space_window_list_for_connection(&[space.get()], 0, false)
            .into_iter()
            .filter_map(|id| self.windows.tracked_window_id(WindowServerId::new(id)))
            .filter(move |&wid| {
                old.contains(&wid)
                    || self.windows.can_place_window(wid)
                        && self.is_workspace_focus_candidate(space, wid)
            })
    }

    pub(super) fn blocks_stacking(&self, space: SpaceId) -> bool {
        self.focus.pending().is_some()
            || self.focus.stacking.is_some()
            || !matches!(self.menu_state, MenuState::Closed)
            || self.is_mission_control_active()
            || self.is_in_drag()
            || self
                .transient_focus
                .windows
                .iter()
                .any(|(&id, t)| t.visible && t.space == space && self.is_unmanaged_transient(id))
    }

    pub(super) fn keep_tiles_below_floats(&mut self, now: Instant) {
        self.put_tiles_below_floats(now);
        self.update_prime();
    }

    /// Put any tile that came over a float back below the floats, whatever brought it there.
    fn put_tiles_below_floats(&mut self, now: Instant) {
        self.step_stacking(now);
        // Each repair moves the keyboard, which would disturb a click or a text selection.
        if !self.focus.check_order
            || !self.focus.released && get_mouse_state() == Some(MouseState::Down)
        {
            return;
        }
        if self.focus.pending().is_some() || self.focus.stacking.is_some() {
            return;
        }
        let Some(target) = self.main_window() else { return };
        if let Some((float, owner)) = self.focus.borrowed {
            // The input that cut the repair short may be about to focus another window. Giving the
            // keyboard back at once would take it from there. Keys do not make this wait longer.
            if let Some(until) = self.focus.input_at.map(|at| at + INPUT_RAISE_HOLD)
                && now < until
                && (target == float || target == owner)
            {
                self.focus.recheck_at = Some(until);
                return;
            }
            if self.is_borrowed(target)
                && let Some(space) = self.assigned_space_for_window_id(owner)
            {
                if !self.blocks_stacking(space) {
                    self.give_keyboard_back(space, owner);
                }
                return;
            }
            // The float can still take the keyboard late.
            let late = self.focus.superseded.iter().any(|&(w, until)| w == float && now < until);
            if target != owner || !late {
                self.focus.borrowed = None;
            }
        }
        if self.focus.recheck_at.is_some_and(|at| now < at) {
            return;
        }
        if self.layout_manager.layout_engine.focused_window() != Some(target) {
            // Either is about to follow the other. If not, `expire_focus` sees to it.
            if self.lost_focus().is_some() {
                self.focus.unsettled_at.get_or_insert(now + INPUT_RAISE_HOLD);
            }
            return;
        }
        let engine = &self.layout_manager.layout_engine;
        let (blocked, spaces): (Vec<_>, Vec<_>) =
            self.iter_active_spaces().partition(|&space| self.blocks_stacking(space));
        self.focus.repairs.retain(|_, &mut (_, at)| now < at + REPAIR_MEMORY);
        let found = spaces.into_iter().find_map(|space| {
            let stack: Vec<_> = self.stacked_windows(space).collect();
            let tile = self.tile_over_float(&stack)?;
            // Focused again, a tile that raises itself would only come back in front.
            let hopeless = tile == target && self.is_self_raiser(tile)
                || self.focus.repairs.get(&(tile, target)).is_some_and(|&(count, _)| count >= 2);
            (!hopeless).then_some((tile, stack))
        });
        self.focus.check_order = !blocked.is_empty() || found.is_some();
        let Some((tile, mut order)) = found else {
            self.focus.restack.clear();
            if !self.focus.check_order {
                self.focus.unsettled_at = None;
            }
            return;
        };
        // Rift may have yet to hear of a new focus, which must not be taken back.
        if let Some(space) = self.focus_space(target)
            && let Some(native) = self.native_focus(space)
            && native != target
            && self.main_window_tracker.in_place.is_none_or(|(_, front)| front != Some(native))
        {
            self.focus.unsettled_at.get_or_insert(now + INPUT_RAISE_HOLD);
            return;
        }
        // Moving the keyboard would break a double click or take a key from its window.
        if let Some(until) = self.focus.busy_until(now) {
            self.focus.recheck_at = Some(until);
            return;
        }
        let repair = self.focus.repairs.entry((tile, target)).or_insert((0, now));
        *repair = (repair.0 + 1, now);
        order.retain(|&wid| engine.is_window_floating(wid));
        order.reverse();
        self.sort_as_before(&mut order);
        self.focus.restack = order.clone();
        let mut plan = FocusPlan {
            focus_window: Some((target, None)),
            focus_quiet: Quiet::Yes,
            in_place: true,
            ..Default::default()
        };
        plan.bring_back(order);
        self.submit_focus(plan, None);
    }

    /// The window with the keyboard, if it could be the focused one of its layout but is not.
    fn lost_focus(&self) -> Option<(SpaceId, WindowId)> {
        let window = self.main_window()?;
        let space = self.assigned_space_for_window_id(window)?;
        (self.layout_manager.layout_engine.focused_window() != Some(window)
            && matches!(self.refocus_state, RefocusState::None)
            && self.is_workspace_focus_candidate(space, window))
        .then_some((space, window))
    }

    /// Whether `window` only has the keyboard because a repair was cut short.
    pub(super) fn is_borrowed(&self, window: WindowId) -> bool {
        self.focus.borrowed.is_some_and(|(float, owner)| {
            float == window
                && self
                    .assigned_space_for_window_id(owner)
                    .is_some_and(|space| self.is_workspace_focus_candidate(space, owner))
        })
    }

    fn give_keyboard_back(&mut self, space: SpaceId, owner: WindowId) {
        self.layout_manager.layout_engine.commit_workspace_focus(
            &mut self.windows,
            space,
            Some(owner),
        );
        let plan = FocusPlan {
            focus_window: Some((owner, None)),
            focus_quiet: Quiet::Yes,
            in_place: true,
            keyboard_only: true,
            ..Default::default()
        };
        self.submit_focus(plan, None);
    }

    /// Floats still waiting to come back over a tile keep their previous order.
    fn sort_as_before(&self, order: &mut [WindowId]) {
        let before = &self.focus.restack;
        order.sort_by_key(|wid| before.iter().position(|old| old == wid).unwrap_or(usize::MAX));
    }

    fn is_self_raiser(&self, window: WindowId) -> bool {
        let app = self.apps.get(&window.pid);
        app.and_then(|app| app.info.bundle_id.as_ref())
            .is_some_and(|id| self.focus.self_raisers.contains(id))
    }

    /// Whether raising `window` would cover another window, or put a tile above a float.
    fn is_behind_another(&self, window: WindowId, space: SpaceId) -> bool {
        let engine = &self.layout_manager.layout_engine;
        let frame = |wid| self.windows.window(wid).map(|state| state.frame_monotonic);
        let Some(target) = frame(window) else { return true };
        self.stacked_windows(space).take_while(|&wid| wid != window).any(|front| {
            frame(front).is_some_and(|front| overlaps(&front, &target))
                || engine.is_window_floating(front) && !engine.is_window_floating(window)
        })
    }

    pub(super) fn stack_finished(&mut self, generation: u64) {
        if let Some(stack) = &mut self.focus.stacking
            && stack.authority.generation == generation
        {
            stack.check_at = Some(Instant::now());
            self.step_stacking(Instant::now());
        }
    }

    /// Go on with the restacking once the order shows what was asked for: calls return before.
    fn step_stacking(&mut self, now: Instant) {
        // Without its front float, the others would go behind the tile: leave them to a new check.
        if let Some(stack) = &self.focus.stacking
            && let Some(front) = stack.front
            && !self
                .assigned_space_for_window_id(front)
                .is_some_and(|space| self.is_workspace_focus_candidate(space, front))
        {
            let generation = stack.authority.generation;
            self.focus.check_order = true;
            self.focus.stacking.as_mut().unwrap().batches = Vec::new().into_iter();
            self.advance_stacking(generation, false);
            return;
        }
        if let Some(stack) = &self.focus.stacking
            && stack.check_at.is_some()
        {
            if self.has_landed(stack) {
                self.advance_stacking(stack.authority.generation, false);
            } else if let Some(stack) = &mut self.focus.stacking {
                stack.check_at = Some(now + ORDER_POLL);
                if stack.retry_at.take_if(|at| now >= *at).is_some()
                    && let Some(app) = stack.current.first().and_then(|w| self.apps.get(&w.pid))
                {
                    let request = Request::Stack(stack.current.clone(), stack.authority.clone());
                    _ = app.handle.send(request);
                }
            }
        }
    }

    /// Whether the raised windows are right behind the front float: that they were already in order
    /// would not tell that no raise is still to come.
    fn has_landed(&self, stack: &Stacking) -> bool {
        let Some(front) = stack.front else { return true };
        // If its app loses the keyboard before it is in front, it never gets there.
        if stack.raised == [front] && !self.main_window_tracker.is_globally_frontmost(front.pid) {
            return false;
        }
        let Some(space) = self.assigned_space_for_window_id(front) else { return true };
        let order: Vec<_> =
            self.stacked_with_old(space).filter(|wid| !stack.given_up.contains(wid)).collect();
        let mut expected = vec![front];
        expected.extend(stack.raised.iter().rev().filter(|&&window| window != front));
        expected.retain(|window| order.contains(window));
        order.starts_with(&expected)
    }

    fn advance_stacking(&mut self, generation: u64, expired: bool) {
        let Some(stack) = &mut self.focus.stacking else { return };
        if stack.authority.generation != generation {
            return;
        }
        let target = self.focus.latest.as_ref().map(|intent| intent.window);
        if stack.current.first().is_some_and(|&w| Some(w) == stack.front && Some(w) == target) {
            stack.current.clear();
        }
        stack.check_at = None;
        if expired {
            let front = stack.front;
            stack.given_up.extend(stack.current.iter().filter(|&&wid| Some(wid) != front));
        }
        // Retain possible late AX z-order effects from the previous batch.
        if stack.authority.issued() {
            let deadline = stack.authority.deadline + FOCUS_LIFETIME;
            for window in std::mem::take(&mut stack.current) {
                self.focus.remember(window, deadline);
            }
        }
        let stack = self.focus.stacking.as_mut().unwrap();
        if stack.authority.deadline < stack.until || !expired && stack.authority.is_current() {
            // A slow app does not take the time of the next ones.
            stack.authority.revoke();
            self.focus.generation += 1;
            let deadline = stack.until.min(Instant::now() + STACK_BUDGET);
            stack.authority = FocusAuthority::new(self.focus.generation, deadline);
            while let Some(batch) = self.focus.stacking.as_mut().and_then(|s| s.batches.next()) {
                let Some(app) = batch.first().and_then(|window| self.apps.get(&window.pid)) else {
                    continue;
                };
                let stack = self.focus.stacking.as_mut().unwrap();
                let before = stack.raised.len();
                stack.raised.extend(&batch);
                // A raise that changes nothing could still land once the keyboard is back, behind
                // the tile.
                let stack = self.focus.stacking.as_ref().unwrap();
                if stack.front.is_some() && self.has_landed(stack) {
                    continue;
                }
                let request = Request::Stack(batch.clone(), stack.authority.clone());
                let sent = app.handle.send(request).is_ok();
                let stack = self.focus.stacking.as_mut().unwrap();
                if sent {
                    stack.retry_at = Some(Instant::now() + RAISE_RETRY);
                    stack.current = batch;
                    return;
                }
                stack.raised.truncate(before);
            }
        }
        self.focus.stacking.take().unwrap().authority.revoke();
        self.dispatch_focus();
    }

    fn dispatch_focus(&mut self) {
        let Some(intent) = &mut self.focus.latest else {
            self.focus.restack.clear();
            return;
        };
        // The windows just stacked can still be reported as focused.
        intent.sample_after = Instant::now();
        let window = intent.window;
        intent.awaiting_activation |= !self.main_window_tracker.is_globally_frontmost(window.pid);
        let retry = intent.force_raise && !intent.in_place || intent.corrected;
        let mode = if !retry
            && !intent.awaiting_activation
            && self.focus.superseded.iter().all(|(_, until)| *until <= Instant::now())
            && self.main_window_tracker.native_focus_at(window, intent.space)
        {
            FocusMode::AlreadyFocused
        } else if intent.in_place {
            FocusMode::NativeInPlace
        } else if intent.native_first && !retry {
            FocusMode::NativeFirst
        } else {
            FocusMode::Raise
        };
        if !intent.authority.is_current()
            || self.apps.get(&window.pid).is_none_or(|app| {
                app.handle.send(Request::Focus(window, intent.authority.clone(), mode)).is_err()
            })
        {
            self.cancel_focus();
        } else if let Some(point) = intent.warp.take()
            && let Some(input) = &self.channels.input_tx
        {
            let authority = intent.authority.clone();
            self.focus.warp = Some(authority.clone());
            _ = input.send(crate::actor::input::Request::Warp(point, Some(authority)));
        }
    }

    pub(super) fn cancel_focus(&mut self) {
        if let Some(stamp) = self.focus.latest.as_ref().and_then(|intent| intent.overview) {
            self.overview_focus_outcome(stamp, false);
        }
        self.focus.cancel();
        self.focus.check_order |= self.focus.borrowed.is_some();
    }

    pub(super) fn focus_input(&mut self) {
        let repairing = self.focus.pending().is_some() || self.focus.stacking.is_some();
        self.cancel_focus();
        self.focus.superseded.clear();
        self.focus.restack.clear();
        self.focus.repairs.clear();
        // A click on the float keeps the keyboard there. An old repair no longer counts.
        if let Some((float, _)) = self.focus.borrowed
            && (self.window_id_under_cursor() == Some(float)
                || !repairing && self.main_window() != Some(float))
        {
            self.focus.borrowed = None;
        }
        self.focus.released = false;
        self.focus.missed_hover = false;
        self.main_window_tracker.desktop_since = None;
        self.expect_input_raise();
    }

    /// A raise from here on can come from the input, not from a hover.
    pub(super) fn expect_input_raise(&mut self) {
        self.focus.self_raise_watch = None;
        self.focus.input_at = Some(Instant::now());
    }

    pub(super) fn note_key_press(&mut self, typing: bool) {
        self.focus.self_raise_watch = None;
        self.focus.typed_at = Some(Instant::now());
        if typing {
            self.focus.typing_at = self.focus.typed_at;
        }
    }

    pub(super) fn expire_focus(&mut self, now: Instant) {
        if self.focus.priming.as_ref().is_some_and(|priming| now >= priming.until) {
            self.expire_prime();
        }
        if self
            .focus
            .latest
            .as_ref()
            .is_some_and(|intent| now >= intent.authority.deadline)
        {
            self.cancel_focus();
            if self.focus.check_order {
                self.focus.unsettled_at.get_or_insert(now + INPUT_RAISE_HOLD);
            }
            // macOS refused: the next command must start from the window that has focus.
            if self.main_window().is_some_and(|window| self.is_borrowed(window)) {
                self.focus.recheck_at = Some(now);
            } else if let Some(window) = self.main_window()
                && self.layout_manager.layout_engine.focused_window() != Some(window)
                && let Some(space) = self.focus_space(window)
            {
                self.handle_event(Event::WindowServerFocusChanged(window, space, None));
            }
        }
        if let Some(stack) = &self.focus.stacking
            && now >= stack.authority.deadline
        {
            self.advance_stacking(stack.authority.generation, true);
        } else if self.focus.stack_check().is_some_and(|at| now >= at) {
            self.step_stacking(now);
        }
        if self.focus.leaves_by.take_if(|at| now >= *at).is_some()
            && let Some(space) = self.workspace_command_space().filter(|&s| self.may_be_leaving(s))
            && self.main_window_tracker.global_frontmost()
                == self.layout_manager.layout_engine.focused_window().map(|wid| wid.pid)
        {
            if self.focus.pending().is_some() || self.opening_window_has_focus(space) {
                // Either can still come to nothing.
                self.focus.leaves_by = Some(now + FULLSCREEN_ENTRY);
            } else {
                self.focus_desktop_if_active_workspace_empty(space);
            }
        }
        let unsettled = self.focus.unsettled_at.take_if(|at| now >= *at).is_some();
        if self.focus.recheck_at.take_if(|at| now >= *at).is_some() || unsettled {
            if unsettled
                && self.focus.check_order
                && self.focus.pending().is_none()
                && self.focus.stacking.is_none()
                && let Some((space, window)) = self.lost_focus()
                && !self.is_borrowed(window)
            {
                self.focus.check_order = false;
                self.handle_event(Event::WindowServerFocusChanged(window, space, None));
                self.focus.check_order |= self.lost_focus().is_none();
            }
            self.keep_tiles_below_floats(now);
        }
        self.replay_missed_hover();
    }

    /// The pointer may have stopped since, so no other move would focus the window.
    pub(super) fn replay_missed_hover(&mut self) {
        if self.focus.pending().is_none()
            && std::mem::take(&mut self.focus.missed_hover)
            && let Some(window) = window_server::window_under_cursor()
        {
            self.handle_loop_event(Event::MouseMoved(window));
        }
    }

    /// Whether the pointer has not really moved since a command or a new window set the focus.
    pub(super) fn pointer_rests(&mut self) -> bool {
        let Some(from) = self.focus.resting_at else { return false };
        let rests = window_server::current_cursor_location()
            .is_ok_and(|at| (at.x - from.x).hypot(at.y - from.y) <= RESTING_DISTANCE);
        if !rests {
            self.focus.resting_at = None;
        }
        rests
    }

    pub(super) fn overview_focus_outcome(&self, stamp: Instant, focused: bool) {
        if let Some(wm) = &self.channels.wm_sender {
            wm.send(WmEvent::OverviewFocusOutcome(stamp, focused));
        }
    }

    pub(super) fn observe_focus(
        &mut self,
        window: WindowId,
        space: SpaceId,
        sampled_at: Option<Instant>,
    ) -> Option<Quiet> {
        let Some(intent) = &self.focus.latest else {
            let stacking = self.focus.stacking.as_ref();
            let intermediate = stacking.is_some_and(|stack| stack.current.contains(&window))
                || self.is_borrowed(window);
            return (!intermediate).then_some(Quiet::No);
        };
        let matching = window == intent.window
            && intent.space.is_none_or(|dest| dest == space)
            && sampled_at.is_none_or(|at| at >= intent.sample_after);
        let selection = matching.then_some(intent.quiet);
        if self.focus.stacking.is_none() {
            let at = sampled_at.unwrap_or_else(Instant::now);
            if intent.space.is_none_or(|dest| dest == space) {
                self.record_focus_sample(Some(window), at);
            } else if window != intent.window
                && intent
                    .observed
                    .is_some_and(|(last, wid)| at >= last && wid == Some(intent.window))
            {
                // A different Space cannot identify the destination key
                // window, but can invalidate an older matching sample.
                self.focus.latest.as_mut().unwrap().observed = Some((at, None));
                self.reconcile_focus(true);
            }
        }
        selection.map(|quiet| {
            if self.focus.pending().is_some() {
                Quiet::Yes
            } else {
                quiet
            }
        })
    }

    /// A window that opened after the pending focus was asked for keeps the focus it just got.
    pub(super) fn yield_focus_to_new(&mut self, window: WindowId) -> bool {
        let Some(intent) = &self.focus.latest else { return false };
        let asked_at = intent.authority.deadline - FOCUS_LIFETIME;
        let new = window != intent.window
            && self.hidden_assigned_space_for_window_id(window).is_none()
            && self.windows.opened_at(window).is_some_and(|at| at > asked_at);
        if new {
            self.cancel_focus();
            self.focus.missed_hover = false;
        }
        new
    }

    fn record_focus_sample(&mut self, window: Option<WindowId>, at: Instant) {
        let Some(intent) = &mut self.focus.latest else { return };
        if at >= intent.sample_after && intent.observed.is_none_or(|(last, _)| at >= last) {
            intent.observed = Some((at, window));
            self.reconcile_focus(false);
        }
    }

    pub(super) fn accept_resolved_activation(
        &mut self,
        pid: i32,
        window: Option<WindowId>,
    ) -> bool {
        let Some(intent) = &mut self.focus.latest else {
            return true;
        };
        if intent.window.pid == pid && intent.awaiting_activation {
            intent.awaiting_activation = false;
            // The app can restore its old main window after an early native
            // sample. Recheck the destination if resolved activation disagrees.
            if window != Some(intent.window)
                && intent.observed.is_some_and(|(_, observed)| observed == Some(intent.window))
            {
                intent.sample_after = Instant::now();
                intent.observed = None;
            }
            if matches!(intent.execution, Some(FocusExecution::AxFallback(_))) {
                intent.execution = Some(FocusExecution::AxFallback(window));
            }
            // Samples cannot tell a window focused in place from its sibling in front.
            if intent.in_place
                && !intent.corrected
                && intent.execution.is_some()
                && window.is_some_and(|window| window != intent.window)
            {
                self.retry_focus();
            } else {
                self.reconcile_focus(true);
            }
        }
        false
    }

    pub(super) fn focus_app_deactivated(&mut self, pid: i32) {
        if let Some(intent) = &mut self.focus.latest
            && intent.window.pid == pid
        {
            intent.awaiting_activation = true;
            intent.sample_after = Instant::now();
            intent.observed = None;
        }
    }

    pub(super) fn observe_ax_focus(&mut self, pid: i32, window: Option<WindowId>) {
        if let Some(intent) = &mut self.focus.latest
            && intent.window.pid == pid
            && self.main_window_tracker.is_globally_frontmost(pid)
            && matches!(intent.execution, Some(FocusExecution::AxFallback(_)))
        {
            intent.execution = Some(FocusExecution::AxFallback(window));
            self.reconcile_focus(false);
        }
    }

    pub(super) fn focus_verified(
        &mut self,
        generation: u64,
        space: SpaceId,
        window: Option<WindowId>,
        at: Instant,
    ) {
        let Some(intent) = &mut self.focus.latest else { return };
        if intent.authority.generation != generation
            || intent.space != Some(space)
            || at < intent.sample_after
            || intent.observed.is_some_and(|(last, _)| at < last)
        {
            return;
        }
        intent.verification_pending = false;
        if let Some(window) = window {
            let _ = self.main_window_tracker.handle_event(&Event::WindowServerFocusChanged(
                window,
                space,
                Some(at),
            ));
        }
        self.record_focus_sample(window, at);
    }

    pub(super) fn focus_result(
        &mut self,
        window: WindowId,
        generation: u64,
        result: FocusExecution,
    ) {
        if let Some(stack) = &mut self.focus.stacking
            && (stack.front, stack.authority.generation) == (Some(window), generation)
        {
            stack.check_at = Some(Instant::now());
            return;
        }
        let Some(intent) = &mut self.focus.latest else { return };
        if intent.window != window || intent.authority.generation != generation {
            return;
        }
        match result {
            FocusExecution::Failed | FocusExecution::Cancelled | FocusExecution::Missing => {
                self.cancel_focus();
                if matches!(result, FocusExecution::Missing) {
                    self.request_window_inventory(window.pid);
                }
            }
            _ => {
                intent.execution = Some(result);
                self.reconcile_focus(true);
            }
        }
    }

    fn reconcile_focus(&mut self, verify: bool) {
        let Some(intent) = &mut self.focus.latest else { return };
        let Some(execution) = intent.execution else { return };
        if intent.awaiting_activation {
            return;
        }
        let observed = match execution {
            FocusExecution::AxFallback(window) => window,
            _ => intent.observed.and_then(|(_, window)| window),
        };
        if observed == Some(intent.window) {
            let intent = self.focus.latest.take().unwrap();
            trace!(window = ?intent.window, age = ?intent.authority.focus_age(), "Native focus converged");
            intent.authority.finish();
            self.focus.borrowed = None;
            self.focus.check_order = true;
            if intent.force_raise || !intent.in_place {
                self.focus.raised_at = Some(Instant::now());
            }
            if let Some(stamp) = intent.overview {
                self.overview_focus_outcome(stamp, true);
            }
            return;
        }
        if verify
            && !matches!(execution, FocusExecution::AxFallback(_))
            && let Some(space) = intent.space
            && let Some(tx) = &self.window_notify_tx
            && tx
                .try_send(window_notify::Request::VerifyFocus(
                    space,
                    intent.authority.clone(),
                ))
                .is_ok()
        {
            intent.verification_pending = true;
            return;
        }
        // A notification sampled during the native calls can reach the reactor
        // after execution completes. Wait for the requested verification before
        // using a mismatch to issue another raise.
        if intent.verification_pending {
            return;
        }
        if !intent.corrected
            && (matches!(
                execution,
                FocusExecution::AlreadyFocused | FocusExecution::NativeOnly
            ) && intent.observed.is_some()
                || observed.is_some_and(|window| {
                    window.pid == intent.window.pid
                        || self
                            .focus
                            .superseded
                            .iter()
                            .any(|(old, until)| *old == window && Instant::now() < *until)
                }))
        {
            trace!(target = ?intent.window, ?observed, "Correcting native focus underneath the current presentation");
            self.retry_focus();
        }
    }

    fn retry_focus(&mut self) {
        let Some(intent) = &mut self.focus.latest else { return };
        self.focus.generation += 1;
        intent.authority.revoke();
        intent.authority = FocusAuthority::new(self.focus.generation, intent.authority.deadline);
        intent.corrected = true;
        intent.sample_after = Instant::now();
        intent.observed = None;
        intent.execution = None;
        self.dispatch_focus();
    }
}
