//! When the active app goes away, macOS activates the one that was active just before, which raises
//! its window: a tile would come over the floats. So the app of the next float has to be that one.

use std::time::{Duration, Instant};

use super::{Event, Reactor};
use crate::actor::app::{Request, WindowId, pid_t};
use crate::actor::input;
use crate::common::config::LayoutMode;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::{Prime, is_active_app};

/// How long the activations of a prime can take to reach the reactor.
const PRIME_ECHO: Duration = Duration::from_millis(150);

pub(super) struct Priming {
    prime: Prime,
    pub(super) until: Instant,
    /// Whether the active app was seen coming back.
    returned: bool,
    /// Activations that may only be those of the prime.
    held: Vec<Event>,
}

/// The float with the keyboard, if any, and the app that macOS would go to after its own.
pub(super) type PrimeInputs = (Option<(WindowId, SpaceId)>, Option<pid_t>);

impl Reactor {
    /// The window with the keyboard and its space, if it is a float over tiles.
    fn float_to_prime_for(&self) -> Option<(WindowId, SpaceId)> {
        let window = self.main_window()?;
        let space = self.assigned_space_for_window_id(window)?;
        let engine = &self.layout_manager.layout_engine;
        (self.focus.pending().is_none()
            && self.focus.stacking.is_none()
            && engine.focused_window() == Some(window)
            && engine.is_window_floating(window)
            && engine.active_layout_mode_at(space) != LayoutMode::Floating
            && self.is_workspace_focus_candidate(space, window))
        .then_some((window, space))
    }

    /// What to run so that macOS goes to the next float if the active app goes away. None if it
    /// would already.
    fn prime_target(&mut self, (float, previous): PrimeInputs) -> Option<Prime> {
        let (window, space) = float?;
        let floats: Vec<_> = self.floats(space).collect();
        let tracker = &mut self.main_window_tracker;
        let next =
            floats.into_iter().find(|w| w.pid != window.pid && tracker.is_regular(w.pid))?.pid;
        (previous != Some(next)).then_some(Prime {
            next,
            current: window.pid,
            window: self.windows.window(window)?.info.sys_id?,
        })
    }

    /// Tell the input thread what to run before a key that can make the active app go.
    pub(super) fn update_prime(&mut self) {
        let Some(input) = self.channels.input_tx.clone() else { return };
        if self.is_in_drag() {
            return;
        }
        let inputs = (self.float_to_prime_for(), self.main_window_tracker.previous_app());
        if self.focus.prime_inputs.replace(inputs) == Some(inputs) {
            return;
        }
        let target = self.prime_target(inputs);
        if target != self.focus.prime {
            self.focus.prime = target;
            _ = input.send(input::Request::SetPrime(target));
        }
    }

    /// Keep the activations of a prime from being taken for a change of focus.
    pub(super) fn absorb_prime(&mut self, event: Event) -> Option<Event> {
        // These come often and change neither the order nor which windows float.
        if !matches!(
            event,
            Event::MouseMoved(_)
                | Event::MouseMovedToEmptyDisplay(..)
                | Event::DragMotion(..)
                | Event::WindowFrameChanged(..)
        ) {
            self.focus.prime_inputs = None;
        }
        if let Event::ApplicationGloballyActivated(pid) = event
            && let Some(input) = &self.channels.input_tx
        {
            _ = input.send(input::Request::AppActivated(pid));
        }
        if let Event::Priming(prime) = event {
            self.main_window_tracker.note_previous_app(prime.next);
            self.focus.self_raise_watch = None;
            self.focus.priming = Some(Priming {
                prime,
                until: Instant::now() + PRIME_ECHO,
                returned: false,
                held: Vec::new(),
            });
            return None;
        }
        let Some(priming) = &mut self.focus.priming else {
            // It comes another way than activations and can be late: the app may be back since.
            return match event {
                Event::ApplicationGloballyDeactivated(pid)
                    if self.main_window_tracker.is_globally_frontmost(pid)
                        && is_active_app(pid) == Some(true) =>
                {
                    None
                }
                event => Some(event),
            };
        };
        let Prime { next, current, .. } = priming.prime;
        match event {
            Event::ApplicationGloballyActivated(pid) if pid == current => {
                priming.returned = true;
                priming.held.clear();
                // It may have told that it was inactive.
                self.send_app_request(pid, Request::ApplicationGloballyActivated(pid));
                return None;
            }
            Event::ApplicationGloballyActivated(pid) if pid != next || priming.returned => {
                self.end_prime();
            }
            Event::ApplicationTerminated(pid) | Event::ApplicationThreadTerminated(pid)
                if pid == current =>
            {
                self.end_prime();
            }
            Event::ApplicationGloballyActivated(pid) | Event::ApplicationActivated(pid, _)
                if pid == next =>
            {
                priming.held.push(event);
                return None;
            }
            Event::ApplicationGloballyDeactivated(pid) | Event::ApplicationDeactivated(pid)
                if pid == current =>
            {
                priming.held.push(event);
                return None;
            }
            Event::WindowServerFocusChanged(window, ..) if window.pid == next => {
                priming.held.push(event);
                return None;
            }
            _ => {}
        }
        Some(event)
    }

    pub(super) fn expire_prime(&mut self) {
        let Some(priming) = &self.focus.priming else { return };
        if is_active_app(priming.prime.current).unwrap_or(priming.returned) {
            self.focus.priming = None;
        } else {
            self.end_prime();
        }
    }

    /// The active app really changed: what was held was no echo.
    fn end_prime(&mut self) {
        let held = self.focus.priming.take().map(|priming| priming.held);
        for event in held.into_iter().flatten() {
            self.handle_event(event);
        }
    }
}
