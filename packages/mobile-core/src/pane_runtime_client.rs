use bmux_attach_layout_protocol::{
    AttachPaneChunk, AttachPaneInputMode, AttachPaneMouseProtocol, AttachScene, PaneLayoutNode,
    PaneSummary,
};
use bmux_attach_token_state::AttachGrant;
use bmux_client::{AttachLayoutState, AttachOpenInfo, AttachSnapshotState, ClientError};
use bmux_ipc::ErrorCode;
use bmux_pane_runtime_plugin_api::{
    attach_runtime_commands as attach_commands, attach_runtime_state as attach_state,
    pane_runtime_pointer_grid_v2 as pointer_grid,
};
use bmux_session_models::SessionSelector;
use std::future::Future;
use switchy_uuid::Uuid;

type ClientResult<T> = bmux_client::Result<T>;

// Explicit BPDL representation selection, not a guessed legacy JSON extension.
const POINTER_GRID_FORMAT_VERSION: u32 = 1;

#[cfg(test)]
#[path = "pane_runtime_client_tests.rs"]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneGridSnapshotResult {
    pub pane_id: Uuid,
    pub stream_end: u64,
    pub encoded: Vec<u8>,
}

/// A frame for one pane's replica, as received: decode `encoded` with `bmux_ipc::decode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneFrameResult {
    pub pane_id: Uuid,
    pub sync_update_active: bool,
    pub encoded: Vec<u8>,
}

pub async fn attach_pane_grid_snapshot_state_streaming(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_rows_per_pane: usize,
) -> ClientResult<Vec<PaneGridSnapshotResult>> {
    let max_rows_per_pane = u32::try_from(max_rows_per_pane).unwrap_or(u32::MAX);
    match pointer_grid::client::snapshots(
        client,
        POINTER_GRID_FORMAT_VERSION,
        session_id,
        pane_ids,
        max_rows_per_pane,
    )
    .await
    {
        Ok(Ok(state)) => Ok(state
            .snapshots
            .into_iter()
            .map(|snapshot| PaneGridSnapshotResult {
                pane_id: snapshot.pane_id,
                stream_end: snapshot.stream_end,
                encoded: snapshot.encoded,
            })
            .collect()),
        Ok(Err(err)) => typed_server_error("pointer-grid-v2 snapshots", &err),
        Err(err) => typed_dispatch_error("pointer-grid-v2 snapshots", &err),
    }
}

/// Frames bringing this client's replicas of `pane_ids` level with their grids, and whether
/// more remain for another call.
pub async fn attach_pane_frames_streaming(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
) -> ClientResult<(Vec<PaneFrameResult>, bool)> {
    let max_history_lines = u32::try_from(max_history_lines).unwrap_or(u32::MAX);
    match pointer_grid::client::frames(
        client,
        POINTER_GRID_FORMAT_VERSION,
        session_id,
        pane_ids,
        max_history_lines,
    )
    .await
    {
        Ok(Ok(state)) => Ok((
            state
                .frames
                .into_iter()
                .map(|frame| PaneFrameResult {
                    pane_id: frame.pane_id,
                    sync_update_active: frame.sync_update_active,
                    encoded: frame.encoded,
                })
                .collect(),
            state.frames_still_pending,
        )),
        Ok(Err(err)) => typed_server_error("pointer-grid-v2 frames", &err),
        Err(err) => typed_dispatch_error("pointer-grid-v2 frames", &err),
    }
}

/// Start this client's replicas of `pane_ids` over: their next frames are reset frames.
pub async fn reset_attach_pane_frames_streaming(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
) -> ClientResult<()> {
    match attach_state::client::attach_pane_frames_reset(client, session_id, pane_ids).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => typed_server_error("attach-pane-frames-reset", &err),
        Err(err) => typed_dispatch_error("attach-pane-frames-reset", &err),
    }
}

#[derive(serde::Deserialize)]
struct LayoutPayload {
    panes: Vec<PaneSummary>,
    layout_root: PaneLayoutNode,
    scene: AttachScene,
    zoomed: bool,
}

#[derive(serde::Deserialize)]
struct SnapshotLayoutPayload {
    panes: Vec<PaneSummary>,
    layout_root: PaneLayoutNode,
    scene: AttachScene,
}

pub trait PaneRuntimeClientExt {
    fn attach_grant(
        &mut self,
        selector: SessionSelector,
    ) -> impl Future<Output = ClientResult<AttachGrant>> + Send;

    fn open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> impl Future<Output = ClientResult<AttachOpenInfo>> + Send;

    fn attach_set_viewport(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> impl Future<Output = ClientResult<(u16, u16)>> + Send;

    #[allow(
        clippy::too_many_arguments,
        reason = "the four independent viewport edges mirror the generated typed attach contract; a second wrapper DTO would obscure that boundary"
    )]
    fn attach_set_viewport_with_insets(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
    ) -> impl Future<Output = ClientResult<(u16, u16)>> + Send;

    fn attach_input(
        &mut self,
        session_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<usize>> + Send;

    fn attach_layout(
        &mut self,
        session_id: Uuid,
    ) -> impl Future<Output = ClientResult<AttachLayoutState>> + Send;

    fn attach_snapshot(
        &mut self,
        session_id: Uuid,
        max_bytes_per_pane: usize,
    ) -> impl Future<Output = ClientResult<AttachSnapshotState>> + Send;

    fn detach(&mut self) -> impl Future<Output = ClientResult<()>> + Send;
}

impl PaneRuntimeClientExt for bmux_client::BmuxClient {
    async fn attach_grant(&mut self, selector: SessionSelector) -> ClientResult<AttachGrant> {
        attach_grant(self, selector).await
    }

    async fn open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> ClientResult<AttachOpenInfo> {
        open_attach_stream_info(self, grant).await
    }

    async fn attach_set_viewport(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> ClientResult<(u16, u16)> {
        attach_set_viewport_with_insets(self, session_id, cols, rows, 0, 0, 0, 0).await
    }

    async fn attach_set_viewport_with_insets(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
    ) -> ClientResult<(u16, u16)> {
        attach_set_viewport_with_insets(
            self,
            session_id,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
        )
        .await
    }

    async fn attach_input(&mut self, session_id: Uuid, data: Vec<u8>) -> ClientResult<usize> {
        attach_input(self, session_id, data).await
    }

    async fn attach_layout(&mut self, session_id: Uuid) -> ClientResult<AttachLayoutState> {
        attach_layout(self, session_id).await
    }

    async fn attach_snapshot(
        &mut self,
        session_id: Uuid,
        max_bytes_per_pane: usize,
    ) -> ClientResult<AttachSnapshotState> {
        attach_snapshot(self, session_id, max_bytes_per_pane).await
    }

    async fn detach(&mut self) -> ClientResult<()> {
        detach(self).await
    }
}

impl PaneRuntimeClientExt for bmux_client::StreamingBmuxClient {
    async fn attach_grant(&mut self, selector: SessionSelector) -> ClientResult<AttachGrant> {
        attach_grant(self, selector).await
    }

    async fn open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> ClientResult<AttachOpenInfo> {
        open_attach_stream_info(self, grant).await
    }

    async fn attach_set_viewport(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> ClientResult<(u16, u16)> {
        attach_set_viewport_with_insets(self, session_id, cols, rows, 0, 0, 0, 0).await
    }

    async fn attach_set_viewport_with_insets(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
    ) -> ClientResult<(u16, u16)> {
        attach_set_viewport_with_insets(
            self,
            session_id,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
        )
        .await
    }

    async fn attach_input(&mut self, session_id: Uuid, data: Vec<u8>) -> ClientResult<usize> {
        attach_input(self, session_id, data).await
    }

    async fn attach_layout(&mut self, session_id: Uuid) -> ClientResult<AttachLayoutState> {
        attach_layout(self, session_id).await
    }

    async fn attach_snapshot(
        &mut self,
        session_id: Uuid,
        max_bytes_per_pane: usize,
    ) -> ClientResult<AttachSnapshotState> {
        attach_snapshot(self, session_id, max_bytes_per_pane).await
    }

    async fn detach(&mut self) -> ClientResult<()> {
        detach(self).await
    }
}

async fn attach_grant(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    selector: SessionSelector,
) -> ClientResult<AttachGrant> {
    match attach_commands::client::attach_session(client, session_selector(selector), true).await {
        Ok(Ok(grant)) => Ok(AttachGrant {
            attach_token: grant.token,
            session_id: grant.session_id,
            context_id: grant.context_id,
            expires_at_epoch_ms: grant.expires_epoch_ms,
        }),
        Ok(Err(err)) => typed_server_error("attach-session", &err),
        Err(err) => typed_dispatch_error("attach-session", &err),
    }
}

async fn open_attach_stream_info(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    grant: &AttachGrant,
) -> ClientResult<AttachOpenInfo> {
    match attach_commands::client::attach_open(client, grant.session_id, grant.attach_token).await {
        Ok(Ok(ready)) => Ok(AttachOpenInfo {
            context_id: ready.context_id,
            session_id: ready.session_id,
            can_write: ready.can_write,
        }),
        Ok(Err(err)) => typed_server_error("attach-open", &err),
        Err(err) => typed_dispatch_error("attach-open", &err),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "the four independent viewport edges mirror the generated typed attach contract; a second wrapper DTO would obscure that boundary"
)]
async fn attach_set_viewport_with_insets(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    cols: u16,
    rows: u16,
    top_inset: u16,
    right_inset: u16,
    bottom_inset: u16,
    left_inset: u16,
) -> ClientResult<(u16, u16)> {
    match attach_commands::client::attach_set_viewport(
        client,
        session_id,
        cols,
        rows,
        top_inset,
        right_inset,
        bottom_inset,
        left_inset,
        0,
        0,
    )
    .await
    {
        Ok(Ok(set)) => Ok((set.cols, set.rows)),
        Ok(Err(err)) => typed_server_error("attach-set-viewport", &err),
        Err(err) => typed_dispatch_error("attach-set-viewport", &err),
    }
}

async fn attach_input(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    data: Vec<u8>,
) -> ClientResult<usize> {
    match attach_commands::client::attach_input(client, session_id, data).await {
        Ok(Ok(accepted)) => Ok(accepted.bytes as usize),
        Ok(Err(err)) => typed_server_error("attach-input", &err),
        Err(err) => typed_dispatch_error("attach-input", &err),
    }
}

async fn attach_layout(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
) -> ClientResult<AttachLayoutState> {
    match attach_state::client::attach_layout_state(client, session_id).await {
        Ok(Ok(layout)) => decode_attach_layout(&layout),
        Ok(Err(err)) => typed_server_error("attach-layout-state", &err),
        Err(err) => typed_dispatch_error("attach-layout-state", &err),
    }
}

async fn attach_snapshot(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    max_bytes_per_pane: usize,
) -> ClientResult<AttachSnapshotState> {
    let max_bytes_u32 = u32::try_from(max_bytes_per_pane).unwrap_or(u32::MAX);
    match attach_state::client::attach_snapshot_state(client, session_id, max_bytes_u32).await {
        Ok(Ok(snap)) => decode_attach_snapshot(snap),
        Ok(Err(err)) => typed_server_error("attach-snapshot-state", &err),
        Err(err) => typed_dispatch_error("attach-snapshot-state", &err),
    }
}

async fn detach(client: &mut impl bmux_plugin_sdk::TypedDispatchClient) -> ClientResult<()> {
    match attach_commands::client::detach(client).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => typed_server_error("detach", &err),
        Err(err) => typed_dispatch_error("detach", &err),
    }
}

fn decode_attach_layout(layout: &attach_state::AttachLayout) -> ClientResult<AttachLayoutState> {
    let payload: LayoutPayload =
        serde_json::from_slice(&layout.encoded).map_err(|e| ClientError::ServerError {
            code: ErrorCode::Internal,
            message: format!("decode attach-layout payload: {e}"),
        })?;
    Ok(AttachLayoutState {
        context_id: layout.context_id,
        session_id: layout.session_id,
        focused_pane_id: layout.focused_pane_id,
        panes: payload.panes,
        layout_root: payload.layout_root,
        scene: payload.scene,
        zoomed: payload.zoomed,
    })
}

fn decode_attach_snapshot(snap: attach_state::AttachSnapshot) -> ClientResult<AttachSnapshotState> {
    let layout: SnapshotLayoutPayload =
        serde_json::from_slice(&snap.layout_encoded).map_err(|e| ClientError::ServerError {
            code: ErrorCode::Internal,
            message: format!("decode attach-snapshot layout payload: {e}"),
        })?;
    Ok(AttachSnapshotState {
        context_id: snap.context_id,
        session_id: snap.session_id,
        focused_pane_id: snap.focused_pane_id,
        panes: layout.panes,
        layout_root: layout.layout_root,
        scene: layout.scene,
        chunks: snap
            .chunks
            .into_iter()
            .map(pane_chunk_from_record)
            .collect(),
        pane_mouse_protocols: snap
            .pane_mouse_protocols
            .iter()
            .map(pane_mouse_from_record)
            .collect::<std::result::Result<Vec<_>, _>>()?,
        pane_input_modes: snap
            .pane_input_modes
            .iter()
            .map(pane_input_mode_from_record)
            .collect::<std::result::Result<Vec<_>, _>>()?,
        zoomed: snap.zoomed,
    })
}

fn pane_chunk_from_record(chunk: attach_state::PaneChunk) -> AttachPaneChunk {
    AttachPaneChunk {
        pane_id: chunk.pane_id,
        data: chunk.data,
        stream_start: chunk.stream_start,
        stream_end: chunk.stream_end,
        stream_gap: chunk.stream_gap,
        sync_update_active: chunk.sync_update_active,
    }
}

fn pane_mouse_from_record(
    mouse: &attach_state::PaneMouseProtocol,
) -> ClientResult<AttachPaneMouseProtocol> {
    let protocol =
        serde_json::from_slice(&mouse.encoded).map_err(|e| ClientError::ServerError {
            code: ErrorCode::Internal,
            message: format!("decode pane mouse-protocol record: {e}"),
        })?;
    Ok(AttachPaneMouseProtocol {
        pane_id: mouse.pane_id,
        protocol,
    })
}

fn pane_input_mode_from_record(
    mode: &attach_state::PaneInputMode,
) -> ClientResult<AttachPaneInputMode> {
    let decoded = serde_json::from_slice(&mode.encoded).map_err(|e| ClientError::ServerError {
        code: ErrorCode::Internal,
        message: format!("decode pane input-mode record: {e}"),
    })?;
    Ok(AttachPaneInputMode {
        pane_id: mode.pane_id,
        mode: decoded,
    })
}

fn session_selector(selector: SessionSelector) -> attach_commands::SessionSelector {
    match selector {
        SessionSelector::ById(id) => attach_commands::SessionSelector {
            id: Some(id),
            name: None,
        },
        SessionSelector::ByName(name) => attach_commands::SessionSelector {
            id: None,
            name: Some(name),
        },
    }
}

/// The error code a pane-runtime domain rejection reports to callers.
trait DomainErrorCode: std::fmt::Debug {
    fn error_code(&self) -> ErrorCode;
}

impl DomainErrorCode for attach_state::AttachStateError {
    fn error_code(&self) -> ErrorCode {
        match self {
            Self::SessionNotFound => ErrorCode::NotFound,
            Self::NotAttached => ErrorCode::InvalidRequest,
            Self::Failed { .. } => ErrorCode::Internal,
        }
    }
}

impl DomainErrorCode for attach_commands::AttachCommandError {
    fn error_code(&self) -> ErrorCode {
        match self {
            Self::SessionNotFound | Self::ContextNotFound => ErrorCode::NotFound,
            Self::InvalidGrant | Self::ExpiredGrant | Self::Denied { .. } => {
                ErrorCode::InvalidRequest
            }
            Self::Failed { .. } => ErrorCode::Internal,
        }
    }
}

/// The provider answered `operation` with a domain rejection.
fn typed_server_error<T>(operation: &str, err: &impl DomainErrorCode) -> ClientResult<T> {
    Err(ClientError::ServerError {
        code: err.error_code(),
        message: format!("{operation} failed: {err:?}"),
    })
}

/// The typed call for `operation` did not get an answer from its provider:
/// keep its kind (timeout, lost connection, server code) for the caller.
fn typed_dispatch_error<T>(
    operation: &str,
    err: &bmux_plugin_sdk::TypedServiceClientError,
) -> ClientResult<T> {
    Err(ClientError::from_typed_service_error(operation, err))
}
