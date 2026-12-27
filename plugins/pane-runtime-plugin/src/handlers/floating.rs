//! Handlers for floating panes: the `pane-runtime-floating-v1` interface, and
//! what `pane-runtime-commands` offers for them.

use super::pane_commands::{
    Answer, emit_attach_view_changed_scene, emit_attach_view_changed_scene_all, failed_command,
    floating_ack, mutating, note_viewport_claim, parse_floating_layer, parse_floating_scope,
};
use super::pane_state::floating_pane_summary;
use bmux_attach_layout_protocol::{PaneLaunchCommand, PaneSelector};
use bmux_pane_runtime_plugin_api::pane_runtime_commands::{FloatingPaneAck, PaneCommandError};
use bmux_pane_runtime_plugin_api::pane_runtime_floating_state_v1::v1::PaneRuntimeFloatingStateV1;
use bmux_pane_runtime_plugin_api::pane_runtime_floating_v1::{self as api, PanesToggled};
use bmux_pane_runtime_plugin_api::pane_runtime_state::FloatingPaneSummary;
use bmux_pane_runtime_state::{
    FloatingLength, FloatingPaneChange, FloatingPaneRequest, FloatingPaneRuntimeSummary,
    FloatingPaneScope, FloatingPanesToggled, FloatingPlacement, SessionRuntimeManagerHandle,
};
use bmux_plugin_sdk::NativeServiceContext;
use bmux_plugin_sdk::author::Call;
use bmux_session_models::{ClientId, SessionId};
use std::collections::BTreeMap;
use switchy_uuid::Uuid;

use crate::runtime::PaneRuntimeHost;

fn manager(host: &PaneRuntimeHost) -> Result<SessionRuntimeManagerHandle, PaneCommandError> {
    host.registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))
}

/// A pane to create, from what a caller sent.
#[allow(clippy::too_many_arguments)] // What both `create` operations carry.
pub(super) fn requested(
    placement: FloatingPlacement,
    z: Option<i32>,
    layer: Option<&str>,
    scope: Option<&str>,
    name: Option<String>,
    program: Option<String>,
    args: Vec<String>,
    cwd: Option<String>,
) -> Result<FloatingPaneRequest, PaneCommandError> {
    Ok(FloatingPaneRequest {
        placement,
        z,
        layer: parse_floating_layer(layer)?,
        scope: parse_floating_scope(scope)?,
        name,
        command: program.map(|program| PaneLaunchCommand {
            program,
            args,
            cwd,
            env: BTreeMap::new(),
        }),
        ..FloatingPaneRequest::default()
    })
}

fn shifted(cells: u16, by: i32) -> u16 {
    u16::try_from((i32::from(cells) + by).clamp(0, i32::from(u16::MAX))).unwrap_or(0)
}

/// `placement` in the session's own cells. An attached client sends the cells
/// of its screen, on which the session may lie elsewhere (see
/// `runtime::client_scene_offset`).
fn in_session(
    host: &PaneRuntimeHost,
    ctx: &NativeServiceContext,
    session_id: SessionId,
    placement: FloatingPlacement,
) -> FloatingPlacement {
    let (dx, dy) = ctx.caller_client_id.map_or((0, 0), |client| {
        crate::runtime::client_scene_offset(host, session_id, ClientId(client))
    });
    let unshift = |offset: Option<FloatingLength>, by: i32| {
        offset.map(|offset| match offset {
            FloatingLength::Cells(cells) => FloatingLength::Cells(shifted(cells, -by)),
            percent @ FloatingLength::Percent(_) => percent,
        })
    };
    FloatingPlacement {
        x: unshift(placement.x, dx),
        y: unshift(placement.y, dy),
        ..placement
    }
}

/// Tell the clients that show `pane`.
fn publish(host: &PaneRuntimeHost, session_id: SessionId, pane: &FloatingPaneRuntimeSummary) {
    if matches!(
        pane.scope,
        FloatingPaneScope::ClientGlobal | FloatingPaneScope::ServerGlobal
    ) {
        emit_attach_view_changed_scene_all(host);
    } else {
        emit_attach_view_changed_scene(host, session_id);
    }
}

pub(super) async fn create(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    session_id: Uuid,
    request: FloatingPaneRequest,
) -> Answer<FloatingPaneAck> {
    mutating(
        plugin,
        cx,
        session_id,
        "pane.floating.create",
        move |host, ctx| {
            let session_id = SessionId(session_id);
            let request = FloatingPaneRequest {
                placement: in_session(host, ctx, session_id, request.placement),
                client_id: request
                    .client_id
                    .or_else(|| ctx.caller_client_id.map(ClientId)),
                ..request
            };
            let pane = manager(host)?
                .0
                .create_floating_pane(session_id, request)
                .map_err(|error| failed_command(error.to_string()))?;
            publish(host, session_id, &pane);
            Ok(floating_ack(session_id, pane))
        },
    )
    .await
}

pub(super) async fn change(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    session_id: Uuid,
    pane_id: Uuid,
    action: &'static str,
    change: FloatingPaneChange,
) -> Answer<FloatingPaneAck> {
    mutating(plugin, cx, session_id, action, move |host, ctx| {
        let session_id = SessionId(session_id);
        let change = match change {
            FloatingPaneChange::Place(placement) => {
                FloatingPaneChange::Place(in_session(host, ctx, session_id, placement))
            }
            FloatingPaneChange::Focus { client, raise } => FloatingPaneChange::Focus {
                client: client.or_else(|| ctx.caller_client_id.map(ClientId)),
                raise,
            },
            other => other,
        };
        let pane = manager(host)?
            .0
            .change_floating_pane(session_id, pane_id, change)
            .map_err(|error| failed_command(error.to_string()))?;
        if matches!(change, FloatingPaneChange::Focus { .. }) {
            note_viewport_claim(host, session_id, ctx);
        }
        publish(host, session_id, &pane);
        Ok(floating_ack(session_id, pane))
    })
    .await
}

const fn length(length: &api::FloatingLength) -> FloatingLength {
    match length {
        api::FloatingLength::Cells { count } => FloatingLength::Cells(*count),
        api::FloatingLength::Percent { share } => FloatingLength::Percent(*share),
    }
}

fn placement(placement: &api::FloatingPlacement) -> FloatingPlacement {
    FloatingPlacement {
        x: placement.x.as_ref().map(length),
        y: placement.y.as_ref().map(length),
        w: placement.w.as_ref().map(length),
        h: placement.h.as_ref().map(length),
    }
}

impl api::v1::PaneRuntimeFloatingV1 for crate::PaneRuntimePlugin {
    async fn create_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        options: api::FloatingPaneOptions,
    ) -> Answer<FloatingPaneAck> {
        let request = requested(
            placement(&options.placement),
            options.z,
            options.layer.as_deref(),
            options.scope.as_deref(),
            options.name,
            options.program,
            options.args,
            options.cwd,
        );
        match request {
            Ok(request) => {
                let request = FloatingPaneRequest {
                    target: options.target.map(PaneSelector::ById),
                    ..request
                };
                create(self, cx, session_id, request).await
            }
            Err(error) => Ok(Err(error)),
        }
    }

    async fn place_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        to: api::FloatingPlacement,
    ) -> Answer<FloatingPaneAck> {
        let to = FloatingPaneChange::Place(placement(&to));
        change(self, cx, session_id, pane_id, "pane.floating.resize", to).await
    }

    async fn activate_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Answer<FloatingPaneAck> {
        let focus = FloatingPaneChange::Focus {
            client: None,
            raise: true,
        };
        change(self, cx, session_id, pane_id, "pane.floating.focus", focus).await
    }

    async fn toggle_panes(&self, cx: &Call, session_id: Uuid) -> Answer<PanesToggled> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.toggle",
            move |host, ctx| {
                let session_id = SessionId(session_id);
                let toggled = manager(host)?
                    .0
                    .toggle_floating_panes(session_id)
                    .map_err(|error| failed_command(error.to_string()))?;
                let toggled = match toggled {
                    FloatingPanesToggled::Empty => return Ok(PanesToggled::Empty),
                    FloatingPanesToggled::Shown => PanesToggled::Shown,
                    FloatingPanesToggled::Hidden => PanesToggled::Hidden,
                };
                note_viewport_claim(host, session_id, ctx);
                emit_attach_view_changed_scene(host, session_id);
                Ok(toggled)
            },
        )
        .await
    }

    async fn toggle_pane_floating(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
    ) -> Answer<api::PaneFloated> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.toggle",
            move |host, ctx| {
                let manager = manager(host)?;
                let session_id = SessionId(session_id);
                let shared = ctx
                    .caller_client_id
                    .and_then(|client| manager.0.shared_focus(session_id, ClientId(client)))
                    .map(|(_, pane_id)| pane_id);
                let (pane_id, floating) = manager
                    .0
                    .toggle_pane_floating(session_id, target.or(shared).map(PaneSelector::ById))
                    .map_err(|error| failed_command(error.to_string()))?;
                note_viewport_claim(host, session_id, ctx);
                // A pane of every session leaves the others when it is tiled.
                emit_attach_view_changed_scene_all(host);
                Ok(api::PaneFloated { pane_id, floating })
            },
        )
        .await
    }
}

impl PaneRuntimeFloatingStateV1 for crate::PaneRuntimePlugin {
    async fn shown_panes(&self, cx: &Call, session_id: Uuid) -> Answer<Vec<FloatingPaneSummary>> {
        self.attach_sync(cx, move |host, ctx| {
            let session_id = SessionId(session_id);
            let client = ctx.caller_client_id.map(ClientId);
            let (dx, dy) = client.map_or((0, 0), |client| {
                crate::runtime::client_scene_offset(host, session_id, client)
            });
            let panes = manager(host)?
                .0
                .shown_floating_panes(session_id, client)
                .map_err(|error| failed_command(error.to_string()))?;
            Ok(panes
                .into_iter()
                .map(|pane| {
                    let pane = floating_pane_summary(pane);
                    FloatingPaneSummary {
                        x: shifted(pane.x, dx),
                        y: shifted(pane.y, dy),
                        ..pane
                    }
                })
                .collect())
        })
        .await
    }
}
