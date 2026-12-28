use objc2_core_foundation::CGRect;
use tracing::debug;

use super::{Changes, Reactor, WindowId, WindowInfo, WindowState};
use crate::actor::app::pid_t;
use crate::sys::window_server;
#[cfg(not(test))]
use crate::sys::window_server::WindowServerId;

fn same_tab_frame(a: CGRect, b: CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() <= 1.0
        && (a.origin.y - b.origin.y).abs() <= 1.0
        && (a.size.width - b.size.width).abs() <= 1.0
        && (a.size.height - b.size.height).abs() <= 1.0
}

impl Reactor {
    /// Native tabs have distinct WindowServer IDs but occupy the same frame.
    /// Require AX tab evidence and one outgoing predecessor; same PID alone
    /// would incorrectly combine independent windows or separate tab groups.
    /// The group may be on a hidden workspace: a file opened elsewhere joins it there.
    pub(super) fn replace_native_tab(&mut self, incoming: WindowId, info: &mut WindowInfo) {
        let Some(incoming_wsid) = info.sys_id else { return };
        if !info.is_standard || info.is_minimized {
            return;
        }
        if self.assigned_space_for_window_id(incoming).is_some() {
            return;
        }
        let native_frame = std::cell::OnceCell::<Option<CGRect>>::new();
        let candidates: Vec<_> = self
            .windows
            .window_ids_for_pid(incoming.pid)
            .filter(|old| *old != incoming)
            .filter_map(|old| {
                let window = self.windows.window(old)?;
                let wsid = window.info.sys_id?;
                let space = self.assigned_space_for_window_id(old)?;
                if Some(wsid) == info.sys_id
                    || !self.is_space_active(space)
                    // Minimized: ordered out too, but not by a tab.
                    || window.info.is_minimized
                    || !(info.has_native_tabs || window.info.has_native_tabs)
                    || !(same_tab_frame(window.frame_monotonic, info.frame)
                        // macOS can clamp the frame of a window parked on a hidden workspace.
                        || window_server::get_window_frame(wsid)
                            .is_some_and(|frame| same_tab_frame(frame, info.frame))
                        || native_frame
                            .get_or_init(|| {
                                #[cfg(not(test))]
                                {
                                    info.sys_id
                                        .and_then(window_server::get_window)
                                        .map(|window| window.frame)
                                }
                                #[cfg(test)]
                                {
                                    None
                                }
                            })
                            .is_some_and(|frame| same_tab_frame(window.frame_monotonic, frame)))
                    || !(window_server::window_ordered_in(wsid) == Some(false)
                        // AppKit can announce the incoming tab before ordering
                        // out the focused tab. Do not tile it provisionally.
                        || (info.has_native_tabs
                            && self.layout_manager.layout_engine.focused_window() == Some(old)))
                {
                    return None;
                }
                Some((old, window.frame_monotonic, window.manage_override, wsid))
            })
            .collect();
        let [(old, frame, manage_override, old_wsid)] = candidates.as_slice() else {
            return;
        };
        let (old, frame, manage_override, old_wsid) = (*old, *frame, *manage_override, *old_wsid);
        info.frame = frame;
        let mut replacement = WindowState::from(info.clone());
        replacement.manage_override = manage_override;
        self.windows.insert_window(incoming, replacement);
        self.windows.replace_window_identity(old, incoming);
        // The outgoing tab may be ordered out; its visibility is not persistent
        // group metadata. The newly discovered representative is visible.
        self.windows.mark_window_visible(incoming_wsid);
        self.replace_window_identity(old, incoming, Some(old_wsid));
        debug!(?old, ?incoming, "Replaced native tab in existing layout slot");
    }

    /// A window merged into another one as a tab is ordered out and omitted by AX, but not
    /// closed. Only its group keeps a slot. `visible` are the windows AX just listed.
    pub(super) fn retire_background_tabs(
        &mut self,
        changes: &mut Changes,
        pid: pid_t,
        visible: &[WindowId],
    ) {
        let groups: Vec<_> = visible
            .iter()
            .filter(|wid| {
                self.windows.window(**wid).is_some_and(|window| window.info.has_native_tabs)
            })
            .filter_map(|wid| self.assigned_space_for_window_id(*wid))
            .filter(|space| self.is_space_active(*space))
            .collect();
        let background: Vec<_> = self
            .windows
            .window_ids_for_pid(pid)
            .filter(|wid| !visible.contains(wid))
            .filter(|wid| {
                self.windows.window(*wid).is_some_and(|window| {
                    !window.info.is_minimized
                        && window
                            .info
                            .sys_id
                            .is_some_and(|id| window_server::window_ordered_in(id) == Some(false))
                }) && self.windows.native_fullscreen_record_for_window(*wid).is_none()
                    && self
                        .assigned_space_for_window_id(*wid)
                        .is_some_and(|space| groups.contains(&space))
            })
            .collect();
        for wid in background {
            debug!(?wid, "Retiring a window that became a background tab");
            if self.urgent_windows.contains(&wid) {
                let workspace = self.windows.workspace_for_window(wid);
                let group = visible.iter().copied().find(|&other| {
                    self.windows.workspace_for_window(other) == workspace
                        && self.windows.window(other).is_some_and(|w| w.info.has_native_tabs)
                });
                self.urgent_windows.extend(group);
            }
            self.retire_window(changes, wid);
        }
    }

    /// Keep the old slot until the coalesced AX inventory can identify the new
    /// tab. A failed/empty native match takes the normal window-close path, and
    /// a successful inventory without a matching tab retires the old slot normally.
    pub(super) fn retain_native_tab_slot_on_departure(&mut self, old: WindowId) -> bool {
        let Some(window) = self.windows.window(old) else {
            return false;
        };
        let Some(space) = self.layout_manager.layout_engine.space_with_window(old) else {
            return false;
        };
        if self.windows.is_claimed(old)
            || !self.is_space_active(space)
            || self.window_in_non_active_workspace(space, old)
        {
            return false;
        }
        #[cfg(not(test))]
        let successor = window_server::key_focused_window(space).and_then(|native| {
            let frame = window_server::get_window(WindowServerId::new(native.idx.get()))?.frame;
            Some((native, frame))
        });
        #[cfg(test)]
        let successor = self.native_tab_successor;
        let Some((native, frame)) = successor else { return false };
        if native.pid != old.pid || native == old || !same_tab_frame(window.frame_monotonic, frame)
        {
            return false;
        }
        let wsid = window.info.sys_id;
        if let Some(wsid) = wsid {
            if wsid.as_u32() == native.idx.get() {
                return false;
            }
            self.windows.mark_window_hidden(wsid);
        }
        self.request_window_inventory(old.pid);
        debug!(?old, ?native, "Retaining native tab slot until AX inventory");
        true
    }
}
