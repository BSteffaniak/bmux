//! The generated async provider of `pane-runtime-layout-v1`: rearranging the
//! tiled panes of a session. Any of it changes what sizes the panes have, so
//! it takes the right to resize them.

use bmux_attach_layout_protocol::PaneFocusDirection;
use bmux_error::Result;
use bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneCommandError;
use bmux_pane_runtime_plugin_api::pane_runtime_layout_v1::{
    PaneArrangement, PaneSide, PaneStep, PanesArranged, v1::PaneRuntimeLayoutV1,
};
use bmux_pane_runtime_state::NamedPaneLayout;
use bmux_plugin_sdk::author::Call;
use bmux_session_models::SessionId;
use switchy_uuid::Uuid;

use super::pane_commands::{
    Answer, addressed_by, emit_attach_view_changed_scene, failed_command, mutating,
};
use crate::runtime::pane_moves::{self, Arrangement};

/// Show every client the new places, if there are any, and answer what `arranged` says.
fn answer(
    host: &crate::runtime::PaneRuntimeHost,
    session_id: Uuid,
    arranged: Result<(Uuid, bool)>,
) -> std::result::Result<PanesArranged, PaneCommandError> {
    let (pane_id, changed) = arranged.map_err(|error| failed_command(error.to_string()))?;
    if changed {
        emit_attach_view_changed_scene(host, SessionId(session_id));
    }
    Ok(PanesArranged {
        session_id,
        pane_id,
        changed,
    })
}

impl PaneRuntimeLayoutV1 for crate::PaneRuntimePlugin {
    async fn swap_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
        side: PaneSide,
    ) -> Answer<PanesArranged> {
        let side = match side {
            PaneSide::Left => PaneFocusDirection::Left,
            PaneSide::Right => PaneFocusDirection::Right,
            PaneSide::Up => PaneFocusDirection::Up,
            PaneSide::Down => PaneFocusDirection::Down,
            PaneSide::Next => PaneFocusDirection::Next,
            PaneSide::Previous => PaneFocusDirection::Prev,
        };
        mutating(self, cx, session_id, "pane.resize", move |host, ctx| {
            // Not the tiled pane behind a floating one that lies in another session.
            let (owner, pane_id) = match host.registered_session_runtime() {
                Some(handle) => {
                    addressed_by(&handle, ctx.caller_client_id, SessionId(session_id), pane_id)
                }
                None => (SessionId(session_id), pane_id),
            };
            if owner.0 != session_id {
                return Err(failed_command(pane_moves::FLOATING_HAS_NO_PLACE));
            }
            let swapped = pane_moves::swap_pane(host, SessionId(session_id), pane_id, side);
            answer(host, session_id, swapped)
        })
        .await
    }

    async fn rotate_panes(
        &self,
        cx: &Call,
        session_id: Uuid,
        step: PaneStep,
    ) -> Answer<PanesArranged> {
        mutating(self, cx, session_id, "pane.resize", move |host, _| {
            let forward = step == PaneStep::Next;
            let rotated = pane_moves::rotate_panes(host, SessionId(session_id), forward);
            answer(host, session_id, rotated)
        })
        .await
    }

    async fn arrange_panes(
        &self,
        cx: &Call,
        session_id: Uuid,
        arrangement: PaneArrangement,
    ) -> Answer<PanesArranged> {
        let arrangement = match arrangement {
            PaneArrangement::Equal => Arrangement::Equal,
            PaneArrangement::Columns => Arrangement::Named(NamedPaneLayout::Columns),
            PaneArrangement::Rows => Arrangement::Named(NamedPaneLayout::Rows),
            PaneArrangement::MainLeft => Arrangement::Named(NamedPaneLayout::MainLeft),
            PaneArrangement::MainTop => Arrangement::Named(NamedPaneLayout::MainTop),
            PaneArrangement::Grid => Arrangement::Named(NamedPaneLayout::Grid),
            PaneArrangement::Next => Arrangement::Cycle { forward: true },
            PaneArrangement::Previous => Arrangement::Cycle { forward: false },
        };
        mutating(self, cx, session_id, "pane.resize", move |host, _| {
            let arranged = pane_moves::arrange_panes(host, SessionId(session_id), arrangement);
            answer(host, session_id, arranged)
        })
        .await
    }
}
