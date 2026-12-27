//! Typed-service request handlers for the pane-runtime plugin.
//!
//! Each BPDL interface is a generated async provider; its operations
//! call into the submodule that owns them.
//!
//! Handlers reach pane-runtime state through the
//! `SessionRuntimeManagerHandle` installed on the activation's host. When
//! the handle is absent (e.g. during early boot or in tests that didn't
//! install a real manager), handlers return a `handle_unavailable` error
//! response.

use bmux_pane_runtime_plugin_api::pane_runtime_focus::{
    FocusSnapshot, STATE_KIND as FOCUS_STATE_KIND, SessionFocusStateMap,
};
use std::collections::BTreeMap;

pub mod attach_commands;
pub mod attach_state;
pub(crate) mod execution;
mod execution_commands;
mod floating;
pub(crate) mod human_input;
pub(crate) mod live_presentation;
pub(crate) mod output_push;
mod owners;
pub mod padding;
pub mod pane_commands;
mod pane_layout;
mod pane_moves;
pub mod pane_state;
mod pointer_grid;
mod providers;
mod push_spacing;
mod spawn;

/// Publish the current per-session focus snapshot on the
/// `pane-runtime-focus` state channel.
///
/// Walks every live session via `list_session_ids` + `snapshot_session_runtime`
/// and builds a fresh `SessionFocusStateMap`. Called by pane-command
/// handlers after every mutation that could change focus (split,
/// focus, close, restart, zoom), and by `attach-open` so newly-
/// attached consumers observe the current state without round-trip.
/// Silently no-ops when the session-runtime manager handle isn't
/// registered (early boot, unit tests).
pub(crate) fn publish_focus_state_snapshot(host: &crate::runtime::PaneRuntimeHost) {
    let Some(handle) = host.registered_session_runtime() else {
        return;
    };
    let mut entries = BTreeMap::new();
    let mut focused_panes = BTreeMap::new();
    for session_id in handle.0.list_session_ids() {
        let Some(snapshot) = handle.0.snapshot_session_runtime(session_id) else {
            continue;
        };
        focused_panes.insert(session_id.0, snapshot.focused_pane_id);
        entries.insert(
            session_id.0,
            FocusSnapshot {
                focused_pane_id: snapshot.focused_pane_id,
                zoomed_pane_id: snapshot.zoomed_pane_id,
            },
        );
    }
    output_push::update_focused_panes(host, focused_panes);
    // Per-activation monotonic counter so subscribers can order updates.
    let revision = host.next_focus_revision();
    let payload = SessionFocusStateMap { entries, revision };
    // Ignore publish errors — the channel is registered in `activate`
    // before any mutation can run; a failure here means the plugin
    // was dropped, and there's nothing to do.
    if let Some(events) = host.events().cloned() {
        let _ = events.publish_state(&FOCUS_STATE_KIND, payload);
    }
}
