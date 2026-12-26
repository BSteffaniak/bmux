//! Typed handlers for the `pane-runtime-commands` interface.
//!
//! Each handler decodes its `...Args` wire struct, dispatches through
//! the registered `SessionRuntimeManagerHandle`, and serializes the
//! BPDL result type. When the manager handle is not registered
//! (`host.registered_session_runtime()` returns `None`), the handler reports a
//! `PaneCommandError::Failed { reason }` / `SessionRuntimeCommandError::Failed`.

use bmux_attach_layout_protocol::{
    PaneFocusDirection, PaneLaunchCommand, PaneSelector, PaneSplitDirection,
};
use bmux_pane_runtime_plugin_api::pane_runtime_commands::{
    self as api, FloatingPaneAck, PaneAck, PaneCommandError, SessionAck, SessionRuntimeCommandError,
};
use bmux_pane_runtime_plugin_api::pane_runtime_events::{AttachViewComponent, PaneEvent};
use bmux_pane_runtime_plugin_api::pane_runtime_partial_input_v1 as partial_api;
use bmux_pane_runtime_state::{
    FloatingPaneLayer, FloatingPaneScope, LayoutRect, PaneResizeDirection,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_session_models::{ClientId, SessionId};
use bmux_sessions_plugin_api::sessions_events::{self, SessionEvent};
use serde::{Deserialize, Serialize};

use crate::runtime::input_authority::{self, PartialInput};
use switchy_log::warn;
use switchy_thread::sync::Arc;
use switchy_uuid::Uuid;

// ── Wire-format argument structs ─────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplitPaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
    pub direction: String,
    pub ratio_percent: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchPaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
    pub direction: String,
    pub ratio_percent: u8,
    #[serde(default)]
    pub name: Option<String>,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusPaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
    pub direction: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResizePaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
    pub direction: String,
    #[serde(default = "default_resize_cells")]
    pub cells: u16,
}

const fn default_resize_cells() -> u16 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClosePaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPaneInputArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    #[serde(with = "bmux_plugin_sdk::codec::serde_bytes_vec")]
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPaneTargetArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnsureExecutionPaneArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Vec<bmux_pane_runtime_plugin_api::pane_runtime_commands::EnvironmentEntry>,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneSetPtySizeArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneSignalArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub signal: bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneProcessSignal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestartPaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoomPaneArgs {
    pub session_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateFloatingPaneArgs {
    pub session_id: Uuid,
    #[serde(default)]
    pub target: Option<Uuid>,
    #[serde(default)]
    pub anchor_pane_id: Option<Uuid>,
    #[serde(default)]
    pub context_id: Option<Uuid>,
    #[serde(default)]
    pub client_id: Option<Uuid>,
    #[serde(default)]
    pub x: Option<u16>,
    #[serde(default)]
    pub y: Option<u16>,
    #[serde(default)]
    pub w: Option<u16>,
    #[serde(default)]
    pub h: Option<u16>,
    #[serde(default)]
    pub z: Option<i32>,
    #[serde(default)]
    pub layer: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloatingPaneTargetArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveFloatingPaneArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResizeFloatingPaneArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetFloatingPaneZArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub z: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetFloatingPaneLayerArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    pub layer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneDirectInputArgs {
    pub session_id: Uuid,
    pub pane_id: Uuid,
    #[serde(with = "bmux_plugin_sdk::codec::serde_bytes_vec")]
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetClientWritePermissionArgs {
    pub session_id: Uuid,
    pub client_id: Uuid,
    pub allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KillSessionArgs {
    pub session_id: Uuid,
    pub force_local: bool,
}

// ── Handler bodies ───────────────────────────────────────────────

fn failed_command(reason: impl Into<String>) -> PaneCommandError {
    PaneCommandError::Failed {
        reason: reason.into(),
    }
}

fn failed_session(reason: impl Into<String>) -> SessionRuntimeCommandError {
    SessionRuntimeCommandError::Failed {
        reason: reason.into(),
    }
}

/// Enforce the operation-specific policy at the execution owner. Only an
/// absent permissions plugin enables the local single-user fallback.
async fn ensure_session_mutation_allowed(
    ctx: &bmux_plugin_sdk::NativeServiceContext,
    session_id: SessionId,
    action: &str,
) -> Result<(), PaneCommandError> {
    super::spawn::authorize_session(ctx, session_id.0, action)
        .await
        .map_err(|error| {
            let reason = match error {
                bmux_pane_runtime_plugin_api::pane_runtime_spawn_v1::SpawnError::Denied {
                    reason,
                } => reason,
                other => format!("session policy check failed: {other:?}"),
            };
            PaneCommandError::Denied { reason }
        })
}

fn parse_split_direction(raw: &str) -> Result<PaneSplitDirection, PaneCommandError> {
    match raw {
        "horizontal" => Ok(PaneSplitDirection::Horizontal),
        "vertical" => Ok(PaneSplitDirection::Vertical),
        other => Err(failed_command(format!(
            "invalid split direction: '{other}' (expected horizontal|vertical)"
        ))),
    }
}

fn parse_focus_direction(raw: &str) -> Result<Option<PaneFocusDirection>, PaneCommandError> {
    match raw {
        "next" => Ok(Some(PaneFocusDirection::Next)),
        "prev" | "previous" => Ok(Some(PaneFocusDirection::Prev)),
        "left" => Ok(Some(PaneFocusDirection::Left)),
        "right" => Ok(Some(PaneFocusDirection::Right)),
        "up" => Ok(Some(PaneFocusDirection::Up)),
        "down" => Ok(Some(PaneFocusDirection::Down)),
        "" => Ok(None),
        other => Err(failed_command(format!(
            "invalid focus direction: '{other}' (expected next|prev|left|right|up|down)"
        ))),
    }
}

fn parse_resize_direction(raw: &str) -> Result<PaneResizeDirection, PaneCommandError> {
    match raw {
        "increase" => Ok(PaneResizeDirection::Increase),
        "decrease" => Ok(PaneResizeDirection::Decrease),
        "left" => Ok(PaneResizeDirection::Left),
        "right" => Ok(PaneResizeDirection::Right),
        "up" => Ok(PaneResizeDirection::Up),
        "down" => Ok(PaneResizeDirection::Down),
        other => Err(failed_command(format!(
            "invalid resize direction: '{other}' (expected increase|decrease|left|right|up|down)"
        ))),
    }
}

fn parse_floating_scope(raw: Option<&str>) -> Result<FloatingPaneScope, PaneCommandError> {
    match raw.unwrap_or("per_window") {
        "per_pane" | "pane" => Ok(FloatingPaneScope::PerPane),
        "per_window" | "per_tab" | "window" | "tab" => Ok(FloatingPaneScope::PerWindow),
        "per_session" | "session" => Ok(FloatingPaneScope::PerSession),
        "client_global" | "client" => Ok(FloatingPaneScope::ClientGlobal),
        "server_global" | "global" | "server" => Ok(FloatingPaneScope::ServerGlobal),
        other => Err(failed_command(format!(
            "invalid floating pane scope: '{other}'"
        ))),
    }
}

fn parse_floating_layer(raw: Option<&str>) -> Result<FloatingPaneLayer, PaneCommandError> {
    match raw.unwrap_or("floating_pane") {
        "pane" => Ok(FloatingPaneLayer::Pane),
        "overlay" => Ok(FloatingPaneLayer::Overlay),
        "floating" | "floating_pane" => Ok(FloatingPaneLayer::FloatingPane),
        "tooltip" | "top" => Ok(FloatingPaneLayer::Tooltip),
        other => Err(failed_command(format!(
            "invalid floating pane layer: '{other}'"
        ))),
    }
}

fn floating_ack(
    session_id: SessionId,
    summary: bmux_pane_runtime_state::FloatingPaneRuntimeSummary,
) -> FloatingPaneAck {
    FloatingPaneAck {
        session_id: session_id.0,
        pane_id: summary.pane_id,
        surface_id: summary.id,
    }
}

fn target_selector(target: Option<Uuid>) -> Option<PaneSelector> {
    target.map(PaneSelector::ById)
}

fn publish_session_removed_event(host: &crate::runtime::PaneRuntimeHost, session_id: SessionId) {
    let Some(events) = host.events().cloned() else {
        return;
    };
    let _ = events.emit(
        &sessions_events::EVENT_KIND,
        SessionEvent::Removed {
            session_id: session_id.0,
        },
    );
}

/// Bump a session's attach-view revision and publish the scene
/// component update. Mirrors the server's
/// `emit_attach_view_changed_for_layout` helper so plugin-side
/// handlers keep parity with the old IPC-handler behavior.
///
/// Also republishes the pane-runtime-focus state channel so
/// subscribers (decoration plugin, future status bars) see the
/// current focused pane without polling.
fn emit_attach_view_changed_scene(host: &crate::runtime::PaneRuntimeHost, session_id: SessionId) {
    let Some(handle) = host.registered_session_runtime() else {
        return;
    };
    let Some(revision) = handle.0.bump_attach_view_revision(session_id) else {
        return;
    };
    // Attach clients bound to a context accept only events naming it, so a
    // context-less event would reach the client that made the change (which
    // refreshes on its own command's reply) and no other attachment.
    host.publish_pane_event(PaneEvent::AttachViewChanged {
        context_id: host.current_context_id_for_session(session_id),
        session_id: session_id.0,
        revision,
        components: vec![AttachViewComponent::Scene],
    });
    super::publish_focus_state_snapshot(host);
}

fn emit_attach_view_changed_scene_all(host: &crate::runtime::PaneRuntimeHost) {
    let Some(handle) = host.registered_session_runtime() else {
        return;
    };
    for session_id in handle.0.active_session_ids() {
        emit_attach_view_changed_scene(host, session_id);
    }
}

pub async fn split_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &SplitPaneArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let direction = parse_split_direction(&req.direction)?;
    let session_id = SessionId(req.session_id);
    ensure_session_mutation_allowed(ctx, session_id, "pane.split").await?;
    let pane_id = handle
        .0
        .split_pane(
            session_id,
            target_selector(req.target),
            direction,
            req.ratio_percent,
        )
        .await
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene(host, session_id);
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id,
    })
}

pub fn launch_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: LaunchPaneArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let direction = parse_split_direction(&req.direction)?;
    let command = PaneLaunchCommand {
        program: req.program,
        args: req.args,
        cwd: req.cwd,
        env: std::collections::BTreeMap::new(),
    };
    let session_id = SessionId(req.session_id);
    let pane_id = handle
        .0
        .launch_pane(
            session_id,
            target_selector(req.target),
            direction,
            req.name,
            command,
        )
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene(host, session_id);
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id,
    })
}

pub fn focus_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &FocusPaneArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let pane_id = match (req.target, parse_focus_direction(&req.direction)?) {
        (Some(t), None) => handle
            .0
            .focus_pane_target(session_id, &PaneSelector::ById(t)),
        (None, Some(dir)) => handle.0.focus_pane(session_id, dir),
        (None, None) => handle
            .0
            .focus_pane_target(session_id, &PaneSelector::Active),
        (Some(_), Some(_)) => {
            return Err(failed_command(
                "focus-pane cannot use target and direction together",
            ));
        }
    }
    .map_err(|e| failed_command(e.to_string()))?;
    note_viewport_claim(host, session_id, ctx);
    emit_attach_view_changed_scene(host, session_id);
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id,
    })
}

/// Focusing or zooming a pane is using the session: the calling attached
/// client takes the session's size (see `runtime::viewport_owner`).
fn note_viewport_claim(
    host: &crate::runtime::PaneRuntimeHost,
    session_id: SessionId,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) {
    if let Some(client_id) = ctx.caller_client_id {
        crate::runtime::note_viewport_claim(host, session_id, ClientId(client_id));
    }
}

pub fn resize_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ResizePaneArgs,
) -> Result<SessionAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let direction = parse_resize_direction(&req.direction)?;
    handle
        .0
        .resize_pane(
            session_id,
            target_selector(req.target),
            direction,
            req.cells.max(1),
        )
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene(host, session_id);
    Ok(SessionAck {
        session_id: req.session_id,
    })
}

/// Close a pane. Its ack, and the session when closing it ended the session
/// (whose records [`forget_ended_session`] then forgets).
pub async fn close_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ClosePaneArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<(PaneAck, Option<SessionId>), PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    ensure_session_mutation_allowed(ctx, session_id, "pane.close").await?;
    if handle
        .0
        .list_panes(session_id)
        .map_err(|e| failed_command(e.to_string()))?
        .len()
        <= 1
    {
        return Err(PaneCommandError::Denied {
            reason: "cannot close the final pane without choosing a new target or quitting"
                .to_string(),
        });
    }
    let (pane_id, removed_runtime) = handle
        .0
        .close_pane(session_id, target_selector(req.target))
        .map_err(|e| failed_command(e.to_string()))?;

    // When closing the last pane removes the whole session, tear down its
    // runtime and attach tokens here; the caller forgets its records
    // (session, contexts, client selections) and announces its end.
    let session_closed = removed_runtime.is_some();
    if let Some(removed) = removed_runtime {
        let had_attached_clients = !removed.attached_clients.is_empty();
        handle.0.shutdown_removed_runtime(removed).await;
        if let Some(attach_tokens) = host.attach_tokens() {
            attach_tokens.remove_for_session(session_id);
        }
        if had_attached_clients {
            host.publish_pane_event(PaneEvent::ClientDetached {
                session_id: session_id.0,
            });
        }
    } else {
        emit_attach_view_changed_scene(host, session_id);
    }

    Ok((
        PaneAck {
            session_id: req.session_id,
            pane_id,
        },
        session_closed.then_some(session_id),
    ))
}

/// Forget a session whose last pane closed (its record, contexts and client
/// selections), then announce that it ended.
async fn forget_ended_session(host: &crate::runtime::PaneRuntimeHost, session_id: SessionId) {
    if let Err(error) = host.session_records().forget(session_id).await {
        warn!(session_id = %session_id.0, %error, "ended session's records not forgotten");
    }
    publish_session_removed_event(host, session_id);
}

pub fn restart_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &RestartPaneArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let pane_id = handle
        .0
        .restart_pane(session_id, target_selector(req.target))
        .map_err(|e| failed_command(e.to_string()))?;
    host.publish_pane_event(PaneEvent::Restarted {
        session_id: session_id.0,
        pane_id,
    });
    emit_attach_view_changed_scene(host, session_id);
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id,
    })
}

pub fn zoom_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ZoomPaneArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let (pane_id, _zoomed) = handle
        .0
        .toggle_zoom(session_id)
        .map_err(|e| failed_command(e.to_string()))?;
    note_viewport_claim(host, session_id, ctx);
    emit_attach_view_changed_scene(host, session_id);
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id,
    })
}

pub fn create_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: CreateFloatingPaneArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let command = req.program.map(|program| PaneLaunchCommand {
        program,
        args: req.args,
        cwd: req.cwd,
        env: std::collections::BTreeMap::new(),
    });
    let summary = handle
        .0
        .create_floating_pane(
            session_id,
            target_selector(req.target),
            LayoutRect {
                x: req.x.unwrap_or(2),
                y: req.y.unwrap_or(2),
                w: req.w.unwrap_or(80).max(1),
                h: req.h.unwrap_or(24).max(1),
            },
            parse_floating_scope(req.scope.as_deref())?,
            parse_floating_layer(req.layer.as_deref())?,
            req.z.unwrap_or(0),
            req.name,
            command,
            req.anchor_pane_id,
            req.context_id,
            req.client_id.or(ctx.caller_client_id).map(ClientId),
        )
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene_all(host);
    Ok(floating_ack(session_id, summary))
}

pub fn move_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &MoveFloatingPaneArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    // An attached client places the pane in its own screen coordinates, which
    // may sit offset from the session's (see `runtime::client_scene_offset`).
    let (dx, dy) = ctx.caller_client_id.map_or((0, 0), |client| {
        crate::runtime::client_scene_offset(host, session_id, ClientId(client))
    });
    let unshift = |value: u16, by: i32| {
        u16::try_from((i32::from(value) - by).clamp(0, i32::from(u16::MAX))).unwrap_or(0)
    };
    let summary = handle
        .0
        .move_floating_pane(
            session_id,
            req.pane_id,
            unshift(req.x, dx),
            unshift(req.y, dy),
        )
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene_all(host);
    Ok(floating_ack(session_id, summary))
}

pub fn resize_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ResizeFloatingPaneArgs,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let summary = handle
        .0
        .resize_floating_pane(session_id, req.pane_id, req.w.max(1), req.h.max(1))
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene_all(host);
    Ok(floating_ack(session_id, summary))
}

fn mutate_floating_target(
    host: &crate::runtime::PaneRuntimeHost,
    req: &FloatingPaneTargetArgs,
    mutate: impl FnOnce(
        &bmux_pane_runtime_state::SessionRuntimeManagerHandle,
        SessionId,
        Uuid,
    ) -> bmux_error::Result<bmux_pane_runtime_state::FloatingPaneRuntimeSummary>,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let summary =
        mutate(&handle, session_id, req.pane_id).map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene_all(host);
    Ok(floating_ack(session_id, summary))
}

pub fn focus_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &FloatingPaneTargetArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let ack = mutate_floating_target(host, req, |handle, session_id, pane_id| {
        handle.0.focus_floating_pane(session_id, pane_id)
    })?;
    note_viewport_claim(host, SessionId(req.session_id), ctx);
    Ok(ack)
}

pub fn raise_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &FloatingPaneTargetArgs,
) -> Result<FloatingPaneAck, PaneCommandError> {
    mutate_floating_target(host, req, |handle, session_id, pane_id| {
        handle.0.raise_floating_pane(session_id, pane_id)
    })
}

pub fn lower_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &FloatingPaneTargetArgs,
) -> Result<FloatingPaneAck, PaneCommandError> {
    mutate_floating_target(host, req, |handle, session_id, pane_id| {
        handle.0.lower_floating_pane(session_id, pane_id)
    })
}

pub fn set_floating_pane_z(
    host: &crate::runtime::PaneRuntimeHost,
    req: &SetFloatingPaneZArgs,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let summary = handle
        .0
        .set_floating_pane_z(session_id, req.pane_id, req.z)
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene_all(host);
    Ok(floating_ack(session_id, summary))
}

pub fn set_floating_pane_layer(
    host: &crate::runtime::PaneRuntimeHost,
    req: &SetFloatingPaneLayerArgs,
) -> Result<FloatingPaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let summary = handle
        .0
        .set_floating_pane_layer(
            session_id,
            req.pane_id,
            parse_floating_layer(Some(&req.layer))?,
        )
        .map_err(|e| failed_command(e.to_string()))?;
    emit_attach_view_changed_scene_all(host);
    Ok(floating_ack(session_id, summary))
}

pub async fn close_floating_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &FloatingPaneTargetArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
) -> Result<(FloatingPaneAck, Option<SessionId>), PaneCommandError> {
    let (ack, ended) = close_pane(
        host,
        &ClosePaneArgs {
            session_id: req.session_id,
            target: Some(req.pane_id),
        },
        ctx,
    )
    .await?;
    emit_attach_view_changed_scene_all(host);
    Ok((
        FloatingPaneAck {
            session_id: ack.session_id,
            pane_id: ack.pane_id,
            surface_id: Uuid::nil(),
        },
        ended,
    ))
}

pub fn pane_direct_input(
    host: &crate::runtime::PaneRuntimeHost,
    req: PaneDirectInputArgs,
    ctx: &bmux_plugin_sdk::NativeServiceContext,
    input_target_cleared: bool,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    let client_id = ctx
        .caller_client_id
        .map(bmux_session_models::ClientId)
        .ok_or_else(|| {
            warn!(session_id = %req.session_id, pane_id = %req.pane_id, "pane direct input rejected: missing caller client id");
            failed_command("pane direct input requires a caller client id")
        })?;
    // A client whose selection was cleared on purpose has no input target
    // until something selects one for it, even while its attach stream
    // stays bound to the last session.
    if input_target_cleared {
        // Debug, not warn: a stale client may keep typing while suspended.
        switchy_log::debug!(session_id = %req.session_id, pane_id = %req.pane_id, client_id = %client_id.0, "pane direct input rejected: client has no input target");
        return Err(PaneCommandError::Denied {
            reason: crate::runtime::NO_INPUT_TARGET.to_string(),
        });
    }
    if !handle.0.client_can_write(session_id, client_id) {
        warn!(session_id = %req.session_id, pane_id = %req.pane_id, client_id = %client_id.0, "pane direct input rejected: client lacks write permission");
        return Err(PaneCommandError::Denied {
            reason: "client does not have write permission for this attach stream".to_string(),
        });
    }
    match handle
        .0
        .write_input_to_pane(session_id, client_id, req.pane_id, req.data)
    {
        Ok(_) => {}
        Err(error) => {
            let reason = handle
                .0
                .pane_state_reason(session_id, req.pane_id)
                .unwrap_or_else(|| error.to_string());
            warn!(session_id = %req.session_id, pane_id = %req.pane_id, client_id = %client_id.0, %error, %reason, "pane direct input failed");
            return Err(failed_command(reason));
        }
    }
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id: req.pane_id,
    })
}

pub fn execution_pane_input(
    host: &crate::runtime::PaneRuntimeHost,
    req: ExecutionPaneInputArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    handle
        .0
        .write_input_to_pane(
            SessionId(req.session_id),
            ClientId(Uuid::nil()),
            req.pane_id,
            req.data,
        )
        .map_err(|error| failed_command(error.to_string()))?;
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id: req.pane_id,
    })
}

pub async fn destroy_execution_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: &ExecutionPaneTargetArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let session_id = SessionId(req.session_id);
    if handle
        .0
        .pane_process_identity(session_id, req.pane_id)
        .is_none()
    {
        return Err(failed_command("execution pane is missing"));
    }
    let removed = handle
        .0
        .remove_runtime(session_id)
        .ok_or_else(|| failed_command("execution runtime is missing"))?;
    handle.0.shutdown_removed_runtime(removed).await;
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id: req.pane_id,
    })
}

pub fn ensure_execution_pane(
    host: &crate::runtime::PaneRuntimeHost,
    req: EnsureExecutionPaneArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    if req.rows == 0 || req.cols == 0 {
        return Err(failed_command(
            "execution pane requires positive dimensions",
        ));
    }
    let program = req
        .program
        .as_deref()
        .map(str::trim)
        .filter(|program| !program.is_empty())
        .map(ToOwned::to_owned);
    if program.is_none() && !req.args.is_empty() {
        return Err(failed_command("execution pane arguments require a program"));
    }
    let session_id = SessionId(req.session_id);
    if handle.0.session_exists(session_id) {
        return handle
            .0
            .pane_process_identity(session_id, req.pane_id)
            .map(|_| PaneAck {
                session_id: req.session_id,
                pane_id: req.pane_id,
            })
            .ok_or_else(|| {
                failed_command("execution session exists without its deterministic pane")
            });
    }
    // Without a launch spec the runtime resolves the configured shell when it
    // spawns the pane.
    let pane = bmux_pane_runtime_state::PaneRuntimeMeta {
        id: req.pane_id,
        name: req.name,
        shell: program.clone().unwrap_or_default(),
        launch: program.map(|program| bmux_pane_runtime_state::PaneLaunchSpec {
            program,
            args: req.args,
            cwd: req.cwd,
            env: req
                .env
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect(),
        }),
        resurrection: bmux_pane_runtime_state::PaneResurrectionSnapshot::default(),
    };
    handle
        .0
        .restore_runtime(
            session_id,
            &[pane],
            bmux_pane_runtime_state::RestoreRuntimeRequest::with_focus(req.pane_id).layout_root(
                Some(bmux_pane_runtime_state::PaneLayoutNode::Leaf {
                    pane_id: req.pane_id,
                }),
            ),
        )
        .map_err(|error| failed_command(error.to_string()))?;
    handle
        .0
        .set_pane_pty_size(session_id, req.pane_id, req.rows, req.cols)
        .map_err(|error| failed_command(error.to_string()))?;
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id: req.pane_id,
    })
}

pub fn pane_set_pty_size(
    host: &crate::runtime::PaneRuntimeHost,
    req: &PaneSetPtySizeArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    handle
        .0
        .set_pane_pty_size(SessionId(req.session_id), req.pane_id, req.rows, req.cols)
        .map_err(|error| failed_command(error.to_string()))?;
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id: req.pane_id,
    })
}

pub fn pane_signal(
    host: &crate::runtime::PaneRuntimeHost,
    req: &PaneSignalArgs,
) -> Result<PaneAck, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    let signal = match req.signal {
        bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneProcessSignal::Interrupt => {
            bmux_pane_runtime_state::PaneProcessSignal::Interrupt
        }
        bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneProcessSignal::Terminate => {
            bmux_pane_runtime_state::PaneProcessSignal::Terminate
        }
        bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneProcessSignal::Kill => {
            bmux_pane_runtime_state::PaneProcessSignal::Kill
        }
        bmux_pane_runtime_plugin_api::pane_runtime_commands::PaneProcessSignal::Hangup => {
            bmux_pane_runtime_state::PaneProcessSignal::Hangup
        }
    };
    handle
        .0
        .signal_pane_process(SessionId(req.session_id), req.pane_id, signal)
        .map_err(|error| failed_command(error.to_string()))?;
    Ok(PaneAck {
        session_id: req.session_id,
        pane_id: req.pane_id,
    })
}

pub fn set_client_write_permission(
    host: &crate::runtime::PaneRuntimeHost,
    req: &SetClientWritePermissionArgs,
) -> Result<u8, PaneCommandError> {
    let handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_command("pane-runtime manager handle not registered"))?;
    handle.0.set_client_write_permission(
        SessionId(req.session_id),
        bmux_session_models::ClientId(req.client_id),
        req.allowed,
    );
    Ok(u8::from(req.allowed))
}

/// Record a fresh session, then start its runtime; a runtime that does not
/// start leaves no record behind.
async fn new_session_with_runtime(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    name: Option<String>,
) -> author::Result<Result<SessionAck, SessionRuntimeCommandError>> {
    let (host, _) = plugin.admitted(cx).await?;
    if host.registered_session_runtime().is_none() {
        return Ok(Err(failed_session(
            "pane-runtime manager handle not registered",
        )));
    }
    let records = host.session_records();

    // Sessions are identified by UUID. Names are display hints that
    // may be duplicated deliberately by the caller — the handler
    // does not reject a session just because another session shares
    // its name. The `name-already-exists` error variant was removed
    // from the BPDL wire type for this reason.
    let session_id = SessionId(crate::ids::new_uuid());
    let starting = match host.record_session(session_id, name).await {
        Ok(starting) => starting,
        Err(error) => {
            return Ok(Err(failed_session(format!(
                "failed creating session: {error:#}"
            ))));
        }
    };

    let started = match host.registered_session_runtime() {
        Some(runtime) => runtime.0.start_runtime_within(session_id, None).await,
        None => Err(bmux_error::err!(
            "pane-runtime manager handle not registered"
        )),
    };
    if let Err(error) = started {
        let rollback = records.forget(session_id).await.map(|_| ());
        return Ok(Err(runtime_creation_failure(session_id, &error, rollback)));
    }
    drop(starting);

    // NOTE: this handler deliberately does NOT create a context for the
    // new session. Context lifecycle is owned by `bmux.contexts`
    // plugin's `create_context_local`, which is the caller that drives
    // this function via `sessions-commands::new-session` ->
    // `pane-runtime-commands::new-session-with-runtime`. Creating a
    // second context here (with a nil caller client id) produced a
    // "shadow tab" duplicated per keystroke (see the bmux
    // `context_state.create` trace). Keep this function focused on
    // session + runtime allocation; let the caller own context
    // creation.

    Ok(Ok(SessionAck {
        session_id: session_id.0,
    }))
}

fn runtime_creation_failure(
    session_id: SessionId,
    startup_error: &bmux_error::Error,
    rollback: Result<(), impl std::fmt::Display>,
) -> SessionRuntimeCommandError {
    let reason = match rollback {
        Ok(()) => format!("failed creating session runtime: {startup_error:#}"),
        Err(cleanup_error) => format!(
            "failed creating session runtime: {startup_error:#}; \
             failed rolling back newly created session {}: {cleanup_error}",
            session_id.0
        ),
    };
    failed_session(reason)
}

/// Forget a session (its record, contexts and client selections), then stop
/// its runtime.
async fn kill_session_runtime(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    req: &KillSessionArgs,
) -> author::Result<Result<SessionAck, SessionRuntimeCommandError>> {
    let (host, _) = plugin.admitted(cx).await?;
    if host.registered_session_runtime().is_none() {
        return Ok(Err(failed_session(
            "pane-runtime manager handle not registered",
        )));
    }
    if host.attach_tokens().is_none() {
        return Ok(Err(failed_session("the host offered no attach tokens")));
    }
    let session_id = SessionId(req.session_id);
    let _ = req.force_local; // admin-principal gate + remote tear-down remain server-side for now.
    match host.session_records().forget(session_id).await {
        Ok(true) => {}
        Ok(false) => return Ok(Err(SessionRuntimeCommandError::SessionNotFound)),
        Err(error) => return Ok(Err(failed_session(format!("{error:#}")))),
    }
    Ok(stop_session_runtime(&host, session_id).await)
}

/// Stop a forgotten session's runtime and announce that it ended.
async fn stop_session_runtime(
    host: &crate::runtime::PaneRuntimeHost,
    session_id: SessionId,
) -> Result<SessionAck, SessionRuntimeCommandError> {
    let runtime_handle = host
        .registered_session_runtime()
        .ok_or_else(|| failed_session("pane-runtime manager handle not registered"))?;
    let attach_tokens = host
        .attach_tokens()
        .ok_or_else(|| failed_session("the host offered no attach tokens"))?;

    // Read before the panes leave the manager with the runtime.
    let endings = crate::runtime::execution::endings(host, session_id);
    let Some(removed_runtime) = runtime_handle.0.remove_runtime(session_id) else {
        return Err(failed_session(format!(
            "failed stopping session runtime: session {} not found",
            session_id.0
        )));
    };

    let had_attached_clients = !removed_runtime.attached_clients.is_empty();
    runtime_handle
        .0
        .shutdown_removed_runtime(removed_runtime)
        .await;
    for ending in &endings {
        crate::runtime::reservations::settle_ended(host, ending);
    }
    attach_tokens.remove_for_session(session_id);

    if had_attached_clients {
        host.publish_pane_event(PaneEvent::ClientDetached {
            session_id: session_id.0,
        });
    }

    publish_session_removed_event(host, session_id);

    Ok(SessionAck {
        session_id: session_id.0,
    })
}

pub fn restore_session_runtime() -> Result<SessionAck, SessionRuntimeCommandError> {
    Err(failed_session(
        "restore-session-runtime is driven by the snapshot orchestrator on startup; \
         clients should not invoke it directly",
    ))
}

// ── Generated provider ───────────────────────────────────────────────────

/// A closed pane's answer, after forgetting the session its close ended.
async fn ended_after<T>(
    host: &crate::runtime::PaneRuntimeHost,
    closed: Result<(T, Option<SessionId>), PaneCommandError>,
) -> Result<T, PaneCommandError> {
    let (ack, ended) = closed?;
    if let Some(session_id) = ended {
        forget_ended_session(host, session_id).await;
    }
    Ok(ack)
}

/// One pane command: admitted as every attach call is, and run on the
/// host's blocking pool under the invocation's input authority (queued PTY
/// writes settle before it answers).
pub(super) async fn settled<T: Send + 'static>(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    handler: impl FnOnce(&crate::runtime::PaneRuntimeHost, &bmux_plugin_sdk::NativeServiceContext) -> T
    + Send
    + 'static,
) -> author::Result<T> {
    plugin
        .attach_sync(cx, move |host, ctx| {
            crate::runtime::input_authority::with_local_settled(host, ctx.clone(), || {
                handler(host, ctx)
            })
        })
        .await?
        .map_err(author::Error::failed)
}

type Answer<T> = author::Result<Result<T, PaneCommandError>>;

/// A pane command that mutates `session_id`: admitted, checked against the
/// session policy for `action`, then run as every pane command is
/// ([`settled`]).
async fn mutating<T: Send + 'static>(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    session_id: Uuid,
    action: &'static str,
    handler: impl FnOnce(
        &crate::runtime::PaneRuntimeHost,
        &bmux_plugin_sdk::NativeServiceContext,
    ) -> Result<T, PaneCommandError>
    + Send
    + 'static,
) -> Answer<T> {
    let (host, ctx) = plugin.admitted(cx).await?;
    if let Err(denied) = ensure_session_mutation_allowed(&ctx, SessionId(session_id), action).await
    {
        return Ok(Err(denied));
    }
    super::attach_commands::settled_admitted(host, ctx, handler).await
}
type PaddingState = bmux_pane_runtime_plugin_api::pane_runtime_state::PanePaddingState;
type PaddingSpec = bmux_pane_runtime_plugin_api::pane_runtime_state::PanePaddingSpec;

/// Write `request` to its pane; with `partial`, only as much as its program reads now.
async fn direct_input(
    plugin: &crate::PaneRuntimePlugin,
    cx: &Call,
    request: PaneDirectInputArgs,
    partial: Option<Arc<PartialInput>>,
) -> Answer<PaneAck> {
    let (host, ctx) = plugin.attach_invocation(cx)?;
    if ctx.cancellation.is_cancelled() {
        return Err(author::Error::failed("pane direct input cancelled"));
    }
    if let Some(client) = ctx.caller_client_id {
        match super::attach_commands::fast_local_attach_input_check(
            &host,
            ClientId(client),
            SessionId(request.session_id),
        ) {
            Some(super::attach_commands::FastInputDecision::Allow) => {
                return input_authority::with_local_settled_async(&host, Arc::clone(&ctx), || {
                    input_authority::with_partial(&host, partial, || {
                        pane_direct_input(&host, request, &ctx, false)
                    })
                })
                .await
                .map_err(author::Error::failed);
            }
            Some(super::attach_commands::FastInputDecision::DenyObserver) => {
                return Err(author::Error::failed(
                    "observer connection cannot mutate pane runtime",
                ));
            }
            Some(super::attach_commands::FastInputDecision::Deny { reason }) => {
                return Ok(Err(PaneCommandError::Denied { reason }));
            }
            None => {}
        }
    }
    // A client left with no input target on purpose writes nowhere.
    let cleared = cx
        .caller_client_id()
        .is_some_and(|client| host.cleared_selections().cleared(client));
    settled(plugin, cx, move |host, ctx| {
        input_authority::with_partial(host, partial, || {
            pane_direct_input(host, request, ctx, cleared)
        })
    })
    .await
}

impl partial_api::v1::PaneRuntimePartialInputV1 for crate::PaneRuntimePlugin {
    async fn write_some(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> Answer<u32> {
        let partial = Arc::new(PartialInput::default());
        let request = PaneDirectInputArgs {
            session_id,
            pane_id,
            data,
        };
        let answer = direct_input(self, cx, request, Some(Arc::clone(&partial))).await;
        let taken = partial.settled(!matches!(answer, Ok(Ok(_))));
        Ok(answer?.map(|_| u32::try_from(taken).unwrap_or(u32::MAX)))
    }
}

impl api::v1::PaneRuntimeCommands for crate::PaneRuntimePlugin {
    async fn set_pane_padding(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
        padding: PaddingSpec,
    ) -> Answer<PaddingState> {
        settled(self, cx, move |host, _| {
            super::padding::set(
                host,
                &super::padding::SetPanePaddingArgs {
                    session_id,
                    pane_id,
                    padding,
                },
            )
        })
        .await
    }

    async fn clear_pane_padding(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Option<Uuid>,
    ) -> Answer<PaddingState> {
        settled(self, cx, move |host, _| {
            super::padding::clear(
                host,
                &super::padding::PanePaddingArgs {
                    session_id,
                    pane_id,
                },
            )
        })
        .await
    }

    async fn begin_pane_padding_preview(
        &self,
        cx: &Call,
        pane_ids: Vec<Uuid>,
        padding: PaddingSpec,
    ) -> Answer<api::PanePaddingPreviewState> {
        settled(self, cx, move |host, ctx| {
            super::padding::begin_preview(
                host,
                &super::padding::BeginPanePaddingPreviewArgs { pane_ids, padding },
                ctx,
            )
        })
        .await
    }

    async fn update_pane_padding_preview(
        &self,
        cx: &Call,
        token: Uuid,
        pane_ids: Vec<Uuid>,
        padding: PaddingSpec,
    ) -> Answer<api::PanePaddingPreviewState> {
        settled(self, cx, move |host, ctx| {
            super::padding::update_preview(
                host,
                &super::padding::UpdatePanePaddingPreviewArgs {
                    token,
                    pane_ids,
                    padding,
                },
                ctx,
            )
        })
        .await
    }

    async fn cancel_pane_padding_preview(
        &self,
        cx: &Call,
        token: Uuid,
    ) -> Answer<api::PanePaddingPreviewToken> {
        settled(self, cx, move |host, ctx| {
            super::padding::cancel_preview(host, &super::padding::PreviewTokenArgs { token }, ctx)
        })
        .await
    }

    async fn commit_pane_padding_preview(
        &self,
        cx: &Call,
        token: Uuid,
        persistence: api::PanePaddingPersistence,
    ) -> Answer<Vec<PaddingState>> {
        settled(self, cx, move |host, ctx| {
            super::padding::commit_preview(
                host,
                &super::padding::CommitPanePaddingPreviewArgs { token, persistence },
                ctx,
            )
        })
        .await
    }

    async fn clear_pane_padding_overrides(
        &self,
        cx: &Call,
        pane_ids: Vec<Uuid>,
    ) -> Answer<Vec<Uuid>> {
        settled(self, cx, move |host, _| {
            super::padding::clear_overrides(
                host,
                &super::padding::ClearPanePaddingOverridesArgs { pane_ids },
            )
        })
        .await
    }

    async fn set_global_pane_padding(&self, cx: &Call, padding: PaddingSpec) -> Answer<()> {
        settled(self, cx, move |host, _| {
            super::padding::set_global(host, &super::padding::SetGlobalPanePaddingArgs { padding })
        })
        .await
    }

    async fn split_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
        direction: String,
        ratio_percent: u8,
    ) -> Answer<PaneAck> {
        let (host, ctx) = self.admitted(cx).await?;
        Ok(split_pane(
            &host,
            &SplitPaneArgs {
                session_id,
                target,
                direction,
                ratio_percent,
            },
            &ctx,
        )
        .await)
    }

    async fn launch_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
        direction: String,
        ratio_percent: u8,
        name: Option<String>,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
    ) -> Answer<PaneAck> {
        mutating(self, cx, session_id, "pane.launch", move |host, _| {
            launch_pane(
                host,
                LaunchPaneArgs {
                    session_id,
                    target,
                    direction,
                    ratio_percent,
                    name,
                    program,
                    args,
                    cwd,
                },
            )
        })
        .await
    }

    async fn focus_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
        direction: String,
    ) -> Answer<PaneAck> {
        mutating(self, cx, session_id, "pane.focus", move |host, ctx| {
            focus_pane(
                host,
                &FocusPaneArgs {
                    session_id,
                    target,
                    direction,
                },
                ctx,
            )
        })
        .await
    }

    async fn resize_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
        direction: String,
        cells: u16,
    ) -> Answer<SessionAck> {
        mutating(self, cx, session_id, "pane.resize", move |host, _| {
            resize_pane(
                host,
                &ResizePaneArgs {
                    session_id,
                    target,
                    direction,
                    cells,
                },
            )
        })
        .await
    }

    async fn close_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
    ) -> Answer<PaneAck> {
        let (host, ctx) = self.admitted(cx).await?;
        let closed = close_pane(&host, &ClosePaneArgs { session_id, target }, &ctx).await;
        Ok(ended_after(&host, closed).await)
    }

    async fn restart_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
    ) -> Answer<PaneAck> {
        mutating(self, cx, session_id, "pane.restart", move |host, _| {
            restart_pane(host, &RestartPaneArgs { session_id, target })
        })
        .await
    }

    async fn zoom_pane(&self, cx: &Call, session_id: Uuid) -> Answer<PaneAck> {
        mutating(self, cx, session_id, "pane.zoom", move |host, ctx| {
            zoom_pane(host, &ZoomPaneArgs { session_id }, ctx)
        })
        .await
    }

    // The parameters are the BPDL operation's (`x`, `y`, `w`, `h`, `z`).
    #[allow(clippy::many_single_char_names)]
    async fn create_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        target: Option<Uuid>,
        anchor_pane_id: Option<Uuid>,
        context_id: Option<Uuid>,
        client_id: Option<Uuid>,
        x: Option<u16>,
        y: Option<u16>,
        w: Option<u16>,
        h: Option<u16>,
        z: Option<i32>,
        layer: Option<String>,
        scope: Option<String>,
        name: Option<String>,
        program: Option<String>,
        args: Vec<String>,
        cwd: Option<String>,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.create",
            move |host, ctx| {
                create_floating_pane(
                    host,
                    CreateFloatingPaneArgs {
                        session_id,
                        target,
                        anchor_pane_id,
                        context_id,
                        client_id,
                        x,
                        y,
                        w,
                        h,
                        z,
                        layer,
                        scope,
                        name,
                        program,
                        args,
                        cwd,
                    },
                    ctx,
                )
            },
        )
        .await
    }

    async fn move_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        x: u16,
        y: u16,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.move",
            move |host, ctx| {
                move_floating_pane(
                    host,
                    &MoveFloatingPaneArgs {
                        session_id,
                        pane_id,
                        x,
                        y,
                    },
                    ctx,
                )
            },
        )
        .await
    }

    async fn resize_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        w: u16,
        h: u16,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.resize",
            move |host, _| {
                resize_floating_pane(
                    host,
                    &ResizeFloatingPaneArgs {
                        session_id,
                        pane_id,
                        w,
                        h,
                    },
                )
            },
        )
        .await
    }

    async fn focus_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.focus",
            move |host, ctx| {
                focus_floating_pane(
                    host,
                    &FloatingPaneTargetArgs {
                        session_id,
                        pane_id,
                    },
                    ctx,
                )
            },
        )
        .await
    }

    async fn raise_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.raise",
            move |host, _| {
                raise_floating_pane(
                    host,
                    &FloatingPaneTargetArgs {
                        session_id,
                        pane_id,
                    },
                )
            },
        )
        .await
    }

    async fn lower_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.lower",
            move |host, _| {
                lower_floating_pane(
                    host,
                    &FloatingPaneTargetArgs {
                        session_id,
                        pane_id,
                    },
                )
            },
        )
        .await
    }

    async fn set_floating_pane_z(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        z: i32,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.set_z",
            move |host, _| {
                set_floating_pane_z(
                    host,
                    &SetFloatingPaneZArgs {
                        session_id,
                        pane_id,
                        z,
                    },
                )
            },
        )
        .await
    }

    async fn set_floating_pane_layer(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        layer: String,
    ) -> Answer<FloatingPaneAck> {
        mutating(
            self,
            cx,
            session_id,
            "pane.floating.set_layer",
            move |host, _| {
                set_floating_pane_layer(
                    host,
                    &SetFloatingPaneLayerArgs {
                        session_id,
                        pane_id,
                        layer,
                    },
                )
            },
        )
        .await
    }

    async fn close_floating_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Answer<FloatingPaneAck> {
        let (host, ctx) = self.admitted(cx).await?;
        let closed = close_floating_pane(
            &host,
            &FloatingPaneTargetArgs {
                session_id,
                pane_id,
            },
            &ctx,
        )
        .await;
        Ok(ended_after(&host, closed).await)
    }

    async fn pane_direct_input(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> Answer<PaneAck> {
        let request = PaneDirectInputArgs {
            session_id,
            pane_id,
            data,
        };
        direct_input(self, cx, request, None).await
    }

    async fn execution_pane_input(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> Answer<PaneAck> {
        settled(self, cx, move |host, _| {
            execution_pane_input(
                host,
                ExecutionPaneInputArgs {
                    session_id,
                    pane_id,
                    data,
                },
            )
        })
        .await
    }

    async fn destroy_execution_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
    ) -> Answer<PaneAck> {
        let (host, _) = self.admitted(cx).await?;
        Ok(destroy_execution_pane(
            &host,
            &ExecutionPaneTargetArgs {
                session_id,
                pane_id,
            },
        )
        .await)
    }

    async fn ensure_execution_pane(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        name: Option<String>,
        program: Option<String>,
        args: Vec<String>,
        cwd: Option<String>,
        env: Vec<api::EnvironmentEntry>,
        rows: u16,
        cols: u16,
    ) -> Answer<PaneAck> {
        settled(self, cx, move |host, _| {
            ensure_execution_pane(
                host,
                EnsureExecutionPaneArgs {
                    session_id,
                    pane_id,
                    name,
                    program,
                    args,
                    cwd,
                    env,
                    rows,
                    cols,
                },
            )
        })
        .await
    }

    async fn pane_set_pty_size(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        rows: u16,
        cols: u16,
    ) -> Answer<PaneAck> {
        settled(self, cx, move |host, _| {
            pane_set_pty_size(
                host,
                &PaneSetPtySizeArgs {
                    session_id,
                    pane_id,
                    rows,
                    cols,
                },
            )
        })
        .await
    }

    async fn pane_signal(
        &self,
        cx: &Call,
        session_id: Uuid,
        pane_id: Uuid,
        signal: api::PaneProcessSignal,
    ) -> Answer<PaneAck> {
        settled(self, cx, move |host, _| {
            pane_signal(
                host,
                &PaneSignalArgs {
                    session_id,
                    pane_id,
                    signal,
                },
            )
        })
        .await
    }

    async fn set_client_write_permission(
        &self,
        cx: &Call,
        session_id: Uuid,
        client_id: Uuid,
        allowed: bool,
    ) -> Answer<u8> {
        settled(self, cx, move |host, _| {
            set_client_write_permission(
                host,
                &SetClientWritePermissionArgs {
                    session_id,
                    client_id,
                    allowed,
                },
            )
        })
        .await
    }

    async fn new_session_with_runtime(
        &self,
        cx: &Call,
        name: Option<String>,
    ) -> author::Result<Result<SessionAck, SessionRuntimeCommandError>> {
        new_session_with_runtime(self, cx, name).await
    }

    async fn kill_session_runtime(
        &self,
        cx: &Call,
        session_id: Uuid,
        force_local: bool,
    ) -> author::Result<Result<SessionAck, SessionRuntimeCommandError>> {
        kill_session_runtime(
            self,
            cx,
            &KillSessionArgs {
                session_id,
                force_local,
            },
        )
        .await
    }

    async fn restore_session_runtime(
        &self,
        cx: &Call,
        _session_id: Uuid,
        _snapshot_payload: Vec<u8>,
    ) -> author::Result<Result<SessionAck, SessionRuntimeCommandError>> {
        settled(self, cx, |_, _| restore_session_runtime()).await
    }
}

#[cfg(test)]
mod creation_failure_tests {
    use super::*;

    #[test]
    fn rollback_failure_preserves_both_errors_and_resource_identity() {
        let session_id = SessionId(crate::ids::new_uuid());
        let error = runtime_creation_failure(
            session_id,
            &bmux_error::err!("runtime unavailable"),
            Err("storage unavailable"),
        );
        let SessionRuntimeCommandError::Failed { reason } = error else {
            panic!("expected explicit failure");
        };
        assert!(reason.contains("runtime unavailable"));
        assert!(reason.contains("storage unavailable"));
        assert!(reason.contains(&session_id.0.to_string()));
    }

    #[test]
    fn successful_rollback_does_not_claim_cleanup_failed() {
        let error = runtime_creation_failure(
            SessionId(crate::ids::new_uuid()),
            &bmux_error::err!("runtime unavailable"),
            Ok::<(), String>(()),
        );
        let SessionRuntimeCommandError::Failed { reason } = error else {
            panic!("expected startup failure");
        };
        assert_eq!(
            reason,
            "failed creating session runtime: runtime unavailable"
        );
    }
}
