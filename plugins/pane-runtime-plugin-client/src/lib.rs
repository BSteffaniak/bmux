//! Typed attach and pane calls of the pane runtime plugin, for programs that
//! hold a bmux connection.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
use bmux_attach_image_protocol::AttachPaneImageDelta;
use bmux_attach_layout_protocol::{
    AttachPaneChunk, AttachPaneInputMode, AttachPaneMouseProtocol, AttachScene, PaneLayoutNode,
    PaneSummary,
};
use bmux_attach_token_state::AttachGrant;
use bmux_client::{
    AttachLayoutState, AttachOpenInfo, AttachPaneSnapshotState, AttachSnapshotState, ClientError,
    PaneOutputBatchResult,
};
use bmux_context_state::ContextSelector;
use bmux_ipc::ErrorCode;
use bmux_pane_runtime_plugin_api::{
    attach_runtime_commands as AttachCommands, attach_runtime_state as AttachState,
    pane_runtime_commands as PaneCommands, pane_runtime_pointer_grid_v3 as PointerGrid,
    pane_runtime_state as PaneState,
};
use bmux_session_models::SessionSelector;
use std::future::Future;
use switchy_uuid::Uuid;

type ClientResult<T> = bmux_client::Result<T>;

// No downgrade on authorization, malformed response, or transport failure. Only
// the server's exact absent-provider diagnostic permits a legacy selection.
pub async fn pointer_grid_available(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
) -> ClientResult<bool> {
    match PointerGrid::client::capabilities(client).await {
        Ok(capabilities) if capabilities.format_versions.contains(&1) => Ok(true),
        Ok(_) => Err(ClientError::ServerError {
            code: ErrorCode::UnsupportedRepresentation,
            message: "pointer-grid provider does not support format_version=1".into(),
        }),
        Err(bmux_plugin_sdk::TypedServiceClientError::Dispatch(
            bmux_plugin_sdk::TypedDispatchClientError::Server { details, .. },
        ))
            if details.contains("no provider for service capability='bmux.pane_runtime.pointer_grid.v1' kind='Command' interface='pane-runtime-pointer-grid-v3' operation='capabilities'") => Ok(false),
        Err(error) => typed_dispatch_error("pointer-grid capabilities", &error),
    }
}

#[allow(
    dead_code,
    reason = "structured attach hydration is wired in follow-up phases"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneGridSnapshotResult {
    pub pane_id: Uuid,
    pub stream_end: u64,
    pub encoded: Vec<u8>,
}

#[allow(
    dead_code,
    reason = "structured attach hydration is wired in follow-up phases"
)]
pub async fn attach_pane_grid_snapshot_state(
    client: &mut bmux_client::BmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_rows_per_pane: usize,
) -> ClientResult<Vec<PaneGridSnapshotResult>> {
    let max_rows_per_pane = u32::try_from(max_rows_per_pane).unwrap_or(u32::MAX);
    let response = if pointer_grid_available(client).await? {
        PointerGrid::client::snapshots(client, 1, session_id, pane_ids, max_rows_per_pane).await
    } else {
        AttachState::client::attach_pane_grid_snapshot_state(
            client,
            session_id,
            pane_ids,
            max_rows_per_pane,
        )
        .await
    };
    match response {
        Ok(Ok(state)) => Ok(state
            .snapshots
            .into_iter()
            .map(|snapshot| PaneGridSnapshotResult {
                pane_id: snapshot.pane_id,
                stream_end: snapshot.stream_end,
                encoded: snapshot.encoded,
            })
            .collect()),
        Ok(Err(err)) => typed_server_error("attach-pane-grid-snapshot-state", &err),
        Err(err) => typed_dispatch_error("attach-pane-grid-snapshot-state", &err),
    }
}

/// Whether `error` is the server's report that no plugin provides `interface`.
pub fn absent_provider(error: &bmux_plugin_sdk::TypedServiceClientError, interface: &str) -> bool {
    matches!(
        error,
        bmux_plugin_sdk::TypedServiceClientError::Dispatch(
            bmux_plugin_sdk::TypedDispatchClientError::Server { details, .. },
        ) if details.contains("no provider for service")
            && details.contains(&format!("interface='{interface}'"))
    )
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

/// What an attachment asks the server to grant.
#[derive(Clone, Debug)]
pub enum AttachGrantTarget {
    Session(SessionSelector),
    Context(ContextSelector),
}

/// Why [`grant_and_open`] failed: asking for the grant, or opening it.
#[derive(Debug)]
pub enum GrantAndOpenError {
    Grant(ClientError),
    Open(ClientError),
}

impl From<GrantAndOpenError> for ClientError {
    fn from(error: GrantAndOpenError) -> Self {
        match error {
            GrantAndOpenError::Grant(error) | GrantAndOpenError::Open(error) => error,
        }
    }
}

/// How many grants [`grant_and_open`] asks for before an expiring grant fails
/// admission.
pub const ATTACH_GRANT_ATTEMPTS: usize = 3;

/// The two calls of an attach admission.
pub trait AttachAdmissionCalls {
    fn grant(
        &mut self,
        target: &AttachGrantTarget,
    ) -> impl Future<Output = ClientResult<AttachGrant>> + Send;

    fn open(
        &mut self,
        grant: &AttachGrant,
    ) -> impl Future<Output = ClientResult<Option<AttachOpenInfo>>> + Send;
}

impl<C: BmuxPaneRuntimeClientExt + Send> AttachAdmissionCalls for C {
    async fn grant(&mut self, target: &AttachGrantTarget) -> ClientResult<AttachGrant> {
        match target {
            AttachGrantTarget::Session(selector) => self.attach_grant(selector.clone()).await,
            AttachGrantTarget::Context(selector) => {
                self.attach_context_grant(selector.clone()).await
            }
        }
    }

    async fn open(&mut self, grant: &AttachGrant) -> ClientResult<Option<AttachOpenInfo>> {
        self.try_open_attach_stream_info(grant).await
    }
}

/// Ask for a grant on `target` and open it.
///
/// A grant lives only briefly (the server's attach token TTL), and a client
/// can take longer than that between the two calls: a loaded host, or other
/// work on the same thread. An open that finds its grant expired had no
/// effect, so a fresh grant is asked for, up to [`ATTACH_GRANT_ATTEMPTS`]
/// grants; past that admission fails with the expiry instead of retrying
/// forever.
///
/// # Errors
/// Returns the failed grant or open, or the expiry of the last grant.
pub async fn grant_and_open(
    client: &mut impl AttachAdmissionCalls,
    target: &AttachGrantTarget,
) -> Result<AttachOpenInfo, GrantAndOpenError> {
    for _ in 0..ATTACH_GRANT_ATTEMPTS {
        let grant = client
            .grant(target)
            .await
            .map_err(GrantAndOpenError::Grant)?;
        if let Some(opened) = client.open(&grant).await.map_err(GrantAndOpenError::Open)? {
            return Ok(opened);
        }
        switchy_log::warn!(
            session_id = %grant.session_id,
            "attach grant expired before it was opened; asking for a fresh grant"
        );
    }
    Err(GrantAndOpenError::Open(ClientError::ServerError {
        code: ErrorCode::InvalidRequest,
        message: format!(
            "attach-open failed: each of {ATTACH_GRANT_ATTEMPTS} attach grants expired before it was opened"
        ),
    }))
}

pub trait BmuxPaneRuntimeClientExt {
    fn attach_grant(
        &mut self,
        selector: SessionSelector,
    ) -> impl Future<Output = ClientResult<AttachGrant>> + Send;

    fn attach_context_grant(
        &mut self,
        selector: ContextSelector,
    ) -> impl Future<Output = ClientResult<AttachGrant>> + Send;

    fn retarget_attach_context(
        &mut self,
        context_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> impl Future<Output = ClientResult<AttachOpenInfo>> + Send;

    #[allow(
        clippy::too_many_arguments,
        reason = "the four independent viewport edges mirror the generated typed attach contract; a second wrapper DTO would obscure that boundary"
    )]
    fn retarget_attach_context_with_insets(
        &mut self,
        context_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
    ) -> impl Future<Output = ClientResult<AttachOpenInfo>> + Send;

    fn open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> impl Future<Output = ClientResult<AttachOpenInfo>> + Send;

    /// Open the attach stream `grant` authorizes, or `Ok(None)` when the grant
    /// expired before the open reached the server: the open had no effect,
    /// so the caller may ask for a fresh grant.
    fn try_open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> impl Future<Output = ClientResult<Option<AttachOpenInfo>>> + Send;

    fn detach(&mut self) -> impl Future<Output = ClientResult<()>> + Send;

    fn set_attach_policy(
        &mut self,
        allow_detach: bool,
    ) -> impl Future<Output = ClientResult<()>> + Send;

    /// Restrict this connection for its lifetime (see `restrict-client`).
    fn restrict_client(
        &mut self,
        deny_input: bool,
        pin_session: bool,
    ) -> impl Future<Output = ClientResult<()>> + Send;

    fn attach_input(
        &mut self,
        session_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<usize>> + Send;

    fn pane_direct_input(
        &mut self,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<usize>> + Send;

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

    fn attach_layout(
        &mut self,
        session_id: Uuid,
    ) -> impl Future<Output = ClientResult<AttachLayoutState>> + Send;

    fn attach_pane_output_batch(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes: usize,
    ) -> impl Future<Output = ClientResult<PaneOutputBatchResult>> + Send;

    // Used by the attach runtime binary path; `cargo check -p bmux_cli` checks the
    // library target separately and reports this trait item as otherwise unused.
    #[allow(dead_code)]
    fn attach_pane_images(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        since_sequences: Vec<u64>,
    ) -> impl Future<Output = ClientResult<Vec<AttachPaneImageDelta>>> + Send;

    fn attach_snapshot(
        &mut self,
        session_id: Uuid,
        max_bytes_per_pane: usize,
    ) -> impl Future<Output = ClientResult<AttachSnapshotState>> + Send;

    fn attach_pane_snapshot(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes_per_pane: usize,
    ) -> impl Future<Output = ClientResult<AttachPaneSnapshotState>> + Send;
}

impl BmuxPaneRuntimeClientExt for bmux_client::BmuxClient {
    async fn attach_grant(&mut self, selector: SessionSelector) -> ClientResult<AttachGrant> {
        match AttachCommands::client::attach_session(
            self,
            pane_runtime_session_selector(selector),
            true,
        )
        .await
        {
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

    async fn attach_context_grant(
        &mut self,
        selector: ContextSelector,
    ) -> ClientResult<AttachGrant> {
        match AttachCommands::client::attach_context(
            self,
            pane_runtime_context_selector(selector),
            true,
        )
        .await
        {
            Ok(Ok(grant)) => Ok(AttachGrant {
                attach_token: grant.token,
                session_id: grant.session_id,
                context_id: grant.context_id,
                expires_at_epoch_ms: grant.expires_epoch_ms,
            }),
            Ok(Err(err)) => typed_server_error("attach-context", &err),
            Err(err) => typed_dispatch_error("attach-context", &err),
        }
    }

    async fn retarget_attach_context(
        &mut self,
        context_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> ClientResult<AttachOpenInfo> {
        self.retarget_attach_context_with_insets(context_id, cols, rows, 0, 0, 0, 0)
            .await
    }

    async fn retarget_attach_context_with_insets(
        &mut self,
        context_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
    ) -> ClientResult<AttachOpenInfo> {
        match AttachCommands::client::attach_retarget_context(
            self,
            context_id,
            true,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
            cell_pixel_width(),
            cell_pixel_height(),
        )
        .await
        {
            Ok(Ok(ready)) => Ok(AttachOpenInfo {
                context_id: ready.context_id,
                session_id: ready.session_id,
                can_write: ready.can_write,
            }),
            Ok(Err(err)) => typed_server_error("attach-retarget-context", &err),
            Err(err) => typed_dispatch_error("attach-retarget-context", &err),
        }
    }

    async fn open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> ClientResult<AttachOpenInfo> {
        match AttachCommands::client::attach_open(self, grant.session_id, grant.attach_token).await
        {
            Ok(Ok(ready)) => Ok(AttachOpenInfo {
                context_id: ready.context_id,
                session_id: ready.session_id,
                can_write: ready.can_write,
            }),
            Ok(Err(err)) => typed_server_error("attach-open", &err),
            Err(err) => typed_dispatch_error("attach-open", &err),
        }
    }

    async fn try_open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> ClientResult<Option<AttachOpenInfo>> {
        match AttachCommands::client::attach_open(self, grant.session_id, grant.attach_token).await
        {
            Ok(Ok(ready)) => Ok(Some(AttachOpenInfo {
                context_id: ready.context_id,
                session_id: ready.session_id,
                can_write: ready.can_write,
            })),
            Ok(Err(AttachCommands::AttachCommandError::ExpiredGrant)) => Ok(None),
            Ok(Err(err)) => typed_server_error("attach-open", &err),
            Err(err) => typed_dispatch_error("attach-open", &err),
        }
    }

    async fn detach(&mut self) -> ClientResult<()> {
        match AttachCommands::client::detach(self).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("detach", &err),
            Err(err) => typed_dispatch_error("detach", &err),
        }
    }

    async fn set_attach_policy(&mut self, allow_detach: bool) -> ClientResult<()> {
        match AttachCommands::client::set_client_attach_policy(self, allow_detach).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("set-client-attach-policy", &err),
            Err(err) => typed_dispatch_error("set-client-attach-policy", &err),
        }
    }

    async fn restrict_client(&mut self, deny_input: bool, pin_session: bool) -> ClientResult<()> {
        match bmux_pane_runtime_plugin_api::attach_client_restrictions_v1::client::restrict_client(
            self,
            deny_input,
            pin_session,
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("restrict-client", &err),
            Err(err) => typed_dispatch_error("restrict-client", &err),
        }
    }

    async fn attach_input(&mut self, session_id: Uuid, data: Vec<u8>) -> ClientResult<usize> {
        match AttachCommands::client::attach_input(self, session_id, data).await {
            Ok(Ok(accepted)) => Ok(accepted.bytes as usize),
            Ok(Err(err)) => typed_server_error("attach-input", &err),
            Err(err) => typed_dispatch_error("attach-input", &err),
        }
    }

    async fn pane_direct_input(
        &mut self,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> ClientResult<usize> {
        let bytes_len = data.len();
        match PaneCommands::client::pane_direct_input(self, session_id, pane_id, data).await {
            Ok(Ok(_ack)) => Ok(bytes_len),
            Ok(Err(err)) => typed_server_error("pane-direct-input", &err),
            Err(err) => typed_dispatch_error("pane-direct-input", &err),
        }
    }

    async fn attach_set_viewport(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> ClientResult<(u16, u16)> {
        self.attach_set_viewport_with_insets(session_id, cols, rows, 0, 0, 0, 0)
            .await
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
        match AttachCommands::client::attach_set_viewport(
            self,
            session_id,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
            cell_pixel_width(),
            cell_pixel_height(),
        )
        .await
        {
            Ok(Ok(set)) => Ok((set.cols, set.rows)),
            Ok(Err(err)) => typed_server_error("attach-set-viewport", &err),
            Err(err) => typed_dispatch_error("attach-set-viewport", &err),
        }
    }

    async fn attach_layout(&mut self, session_id: Uuid) -> ClientResult<AttachLayoutState> {
        match AttachState::client::attach_layout_state(self, session_id).await {
            Ok(Ok(layout)) => decode_attach_layout(&layout),
            Ok(Err(err)) => typed_server_error("attach-layout-state", &err),
            Err(err) => typed_dispatch_error("attach-layout-state", &err),
        }
    }

    async fn attach_pane_output_batch(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes: usize,
    ) -> ClientResult<PaneOutputBatchResult> {
        let max_bytes_u32 = u32::try_from(max_bytes).unwrap_or(u32::MAX);
        match AttachState::client::attach_pane_output_batch(
            self,
            session_id,
            pane_ids,
            max_bytes_u32,
        )
        .await
        {
            Ok(Ok(batch)) => Ok(PaneOutputBatchResult {
                chunks: batch
                    .chunks
                    .into_iter()
                    .map(pane_chunk_from_record)
                    .collect(),
                output_still_pending: batch.output_still_pending,
            }),
            Ok(Err(err)) => typed_server_error("attach-pane-output-batch", &err),
            Err(err) => typed_dispatch_error("attach-pane-output-batch", &err),
        }
    }

    async fn attach_pane_images(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        since_sequences: Vec<u64>,
    ) -> ClientResult<Vec<AttachPaneImageDelta>> {
        match AttachState::client::attach_pane_images(self, session_id, pane_ids, since_sequences)
            .await
        {
            Ok(Ok(images)) => serde_json::from_slice::<Vec<AttachPaneImageDelta>>(&images.encoded)
                .map_err(|e| ClientError::ServerError {
                    code: ErrorCode::Internal,
                    message: format!("decode pane-images deltas: {e}"),
                }),
            Ok(Err(err)) => typed_server_error("attach-pane-images", &err),
            Err(err) => typed_dispatch_error("attach-pane-images", &err),
        }
    }

    async fn attach_snapshot(
        &mut self,
        session_id: Uuid,
        max_bytes_per_pane: usize,
    ) -> ClientResult<AttachSnapshotState> {
        let max_bytes_u32 = u32::try_from(max_bytes_per_pane).unwrap_or(u32::MAX);
        match AttachState::client::attach_snapshot_state(self, session_id, max_bytes_u32).await {
            Ok(Ok(snap)) => decode_attach_snapshot(snap),
            Ok(Err(err)) => typed_server_error("attach-snapshot-state", &err),
            Err(err) => typed_dispatch_error("attach-snapshot-state", &err),
        }
    }

    async fn attach_pane_snapshot(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes_per_pane: usize,
    ) -> ClientResult<AttachPaneSnapshotState> {
        let max_bytes_u32 = u32::try_from(max_bytes_per_pane).unwrap_or(u32::MAX);
        match AttachState::client::attach_pane_snapshot_state(
            self,
            session_id,
            pane_ids,
            max_bytes_u32,
        )
        .await
        {
            Ok(Ok(snap)) => Ok(AttachPaneSnapshotState {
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
            }),
            Ok(Err(err)) => typed_server_error("attach-pane-snapshot-state", &err),
            Err(err) => typed_dispatch_error("attach-pane-snapshot-state", &err),
        }
    }
}

impl BmuxPaneRuntimeClientExt for bmux_client::StreamingBmuxClient {
    async fn attach_grant(&mut self, selector: SessionSelector) -> ClientResult<AttachGrant> {
        match AttachCommands::client::attach_session(
            self,
            pane_runtime_session_selector(selector),
            true,
        )
        .await
        {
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

    async fn attach_context_grant(
        &mut self,
        selector: ContextSelector,
    ) -> ClientResult<AttachGrant> {
        match AttachCommands::client::attach_context(
            self,
            pane_runtime_context_selector(selector),
            true,
        )
        .await
        {
            Ok(Ok(grant)) => Ok(AttachGrant {
                attach_token: grant.token,
                session_id: grant.session_id,
                context_id: grant.context_id,
                expires_at_epoch_ms: grant.expires_epoch_ms,
            }),
            Ok(Err(err)) => typed_server_error("attach-context", &err),
            Err(err) => typed_dispatch_error("attach-context", &err),
        }
    }

    async fn retarget_attach_context(
        &mut self,
        context_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> ClientResult<AttachOpenInfo> {
        self.retarget_attach_context_with_insets(context_id, cols, rows, 0, 0, 0, 0)
            .await
    }

    async fn retarget_attach_context_with_insets(
        &mut self,
        context_id: Uuid,
        cols: u16,
        rows: u16,
        top_inset: u16,
        right_inset: u16,
        bottom_inset: u16,
        left_inset: u16,
    ) -> ClientResult<AttachOpenInfo> {
        match AttachCommands::client::attach_retarget_context(
            self,
            context_id,
            true,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
            cell_pixel_width(),
            cell_pixel_height(),
        )
        .await
        {
            Ok(Ok(ready)) => Ok(AttachOpenInfo {
                context_id: ready.context_id,
                session_id: ready.session_id,
                can_write: ready.can_write,
            }),
            Ok(Err(err)) => typed_server_error("attach-retarget-context", &err),
            Err(err) => typed_dispatch_error("attach-retarget-context", &err),
        }
    }

    async fn open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> ClientResult<AttachOpenInfo> {
        match AttachCommands::client::attach_open(self, grant.session_id, grant.attach_token).await
        {
            Ok(Ok(ready)) => Ok(AttachOpenInfo {
                context_id: ready.context_id,
                session_id: ready.session_id,
                can_write: ready.can_write,
            }),
            Ok(Err(err)) => typed_server_error("attach-open", &err),
            Err(err) => typed_dispatch_error("attach-open", &err),
        }
    }

    async fn try_open_attach_stream_info(
        &mut self,
        grant: &AttachGrant,
    ) -> ClientResult<Option<AttachOpenInfo>> {
        match AttachCommands::client::attach_open(self, grant.session_id, grant.attach_token).await
        {
            Ok(Ok(ready)) => Ok(Some(AttachOpenInfo {
                context_id: ready.context_id,
                session_id: ready.session_id,
                can_write: ready.can_write,
            })),
            Ok(Err(AttachCommands::AttachCommandError::ExpiredGrant)) => Ok(None),
            Ok(Err(err)) => typed_server_error("attach-open", &err),
            Err(err) => typed_dispatch_error("attach-open", &err),
        }
    }

    async fn detach(&mut self) -> ClientResult<()> {
        match AttachCommands::client::detach(self).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("detach", &err),
            Err(err) => typed_dispatch_error("detach", &err),
        }
    }

    async fn set_attach_policy(&mut self, allow_detach: bool) -> ClientResult<()> {
        match AttachCommands::client::set_client_attach_policy(self, allow_detach).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("set-client-attach-policy", &err),
            Err(err) => typed_dispatch_error("set-client-attach-policy", &err),
        }
    }

    async fn restrict_client(&mut self, deny_input: bool, pin_session: bool) -> ClientResult<()> {
        match bmux_pane_runtime_plugin_api::attach_client_restrictions_v1::client::restrict_client(
            self,
            deny_input,
            pin_session,
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("restrict-client", &err),
            Err(err) => typed_dispatch_error("restrict-client", &err),
        }
    }

    async fn attach_input(&mut self, session_id: Uuid, data: Vec<u8>) -> ClientResult<usize> {
        match AttachCommands::client::attach_input(self, session_id, data).await {
            Ok(Ok(accepted)) => Ok(accepted.bytes as usize),
            Ok(Err(err)) => typed_server_error("attach-input", &err),
            Err(err) => typed_dispatch_error("attach-input", &err),
        }
    }

    async fn pane_direct_input(
        &mut self,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> ClientResult<usize> {
        let bytes_len = data.len();
        match PaneCommands::client::pane_direct_input(self, session_id, pane_id, data).await {
            Ok(Ok(_ack)) => Ok(bytes_len),
            Ok(Err(err)) => typed_server_error("pane-direct-input", &err),
            Err(err) => typed_dispatch_error("pane-direct-input", &err),
        }
    }

    async fn attach_set_viewport(
        &mut self,
        session_id: Uuid,
        cols: u16,
        rows: u16,
    ) -> ClientResult<(u16, u16)> {
        self.attach_set_viewport_with_insets(session_id, cols, rows, 0, 0, 0, 0)
            .await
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
        match AttachCommands::client::attach_set_viewport(
            self,
            session_id,
            cols,
            rows,
            top_inset,
            right_inset,
            bottom_inset,
            left_inset,
            cell_pixel_width(),
            cell_pixel_height(),
        )
        .await
        {
            Ok(Ok(set)) => Ok((set.cols, set.rows)),
            Ok(Err(err)) => typed_server_error("attach-set-viewport", &err),
            Err(err) => typed_dispatch_error("attach-set-viewport", &err),
        }
    }

    async fn attach_layout(&mut self, session_id: Uuid) -> ClientResult<AttachLayoutState> {
        match AttachState::client::attach_layout_state(self, session_id).await {
            Ok(Ok(layout)) => decode_attach_layout(&layout),
            Ok(Err(err)) => typed_server_error("attach-layout-state", &err),
            Err(err) => typed_dispatch_error("attach-layout-state", &err),
        }
    }

    async fn attach_pane_output_batch(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes: usize,
    ) -> ClientResult<PaneOutputBatchResult> {
        let max_bytes_u32 = u32::try_from(max_bytes).unwrap_or(u32::MAX);
        match AttachState::client::attach_pane_output_batch(
            self,
            session_id,
            pane_ids,
            max_bytes_u32,
        )
        .await
        {
            Ok(Ok(batch)) => Ok(PaneOutputBatchResult {
                chunks: batch
                    .chunks
                    .into_iter()
                    .map(pane_chunk_from_record)
                    .collect(),
                output_still_pending: batch.output_still_pending,
            }),
            Ok(Err(err)) => typed_server_error("attach-pane-output-batch", &err),
            Err(err) => typed_dispatch_error("attach-pane-output-batch", &err),
        }
    }

    async fn attach_pane_images(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        since_sequences: Vec<u64>,
    ) -> ClientResult<Vec<AttachPaneImageDelta>> {
        match AttachState::client::attach_pane_images(self, session_id, pane_ids, since_sequences)
            .await
        {
            Ok(Ok(images)) => serde_json::from_slice::<Vec<AttachPaneImageDelta>>(&images.encoded)
                .map_err(|e| ClientError::ServerError {
                    code: ErrorCode::Internal,
                    message: format!("decode pane-images deltas: {e}"),
                }),
            Ok(Err(err)) => typed_server_error("attach-pane-images", &err),
            Err(err) => typed_dispatch_error("attach-pane-images", &err),
        }
    }

    async fn attach_snapshot(
        &mut self,
        session_id: Uuid,
        max_bytes_per_pane: usize,
    ) -> ClientResult<AttachSnapshotState> {
        let max_bytes_u32 = u32::try_from(max_bytes_per_pane).unwrap_or(u32::MAX);
        match AttachState::client::attach_snapshot_state(self, session_id, max_bytes_u32).await {
            Ok(Ok(snap)) => decode_attach_snapshot(snap),
            Ok(Err(err)) => typed_server_error("attach-snapshot-state", &err),
            Err(err) => typed_dispatch_error("attach-snapshot-state", &err),
        }
    }

    async fn attach_pane_snapshot(
        &mut self,
        session_id: Uuid,
        pane_ids: Vec<Uuid>,
        max_bytes_per_pane: usize,
    ) -> ClientResult<AttachPaneSnapshotState> {
        let max_bytes_u32 = u32::try_from(max_bytes_per_pane).unwrap_or(u32::MAX);
        match AttachState::client::attach_pane_snapshot_state(
            self,
            session_id,
            pane_ids,
            max_bytes_u32,
        )
        .await
        {
            Ok(Ok(snap)) => Ok(AttachPaneSnapshotState {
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
            }),
            Ok(Err(err)) => typed_server_error("attach-pane-snapshot-state", &err),
            Err(err) => typed_dispatch_error("attach-pane-snapshot-state", &err),
        }
    }
}

fn decode_attach_layout(layout: &AttachState::AttachLayout) -> ClientResult<AttachLayoutState> {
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

fn decode_attach_snapshot(snap: AttachState::AttachSnapshot) -> ClientResult<AttachSnapshotState> {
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

pub fn pane_chunk_from_record(chunk: AttachState::PaneChunk) -> AttachPaneChunk {
    AttachPaneChunk {
        pane_id: chunk.pane_id,
        data: chunk.data,
        stream_start: chunk.stream_start,
        stream_end: chunk.stream_end,
        stream_gap: chunk.stream_gap,
        sync_update_active: chunk.sync_update_active,
    }
}

pub fn pane_mouse_from_record(
    mouse: &AttachState::PaneMouseProtocol,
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

pub fn pane_input_mode_from_record(
    mode: &AttachState::PaneInputMode,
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

pub fn pane_runtime_session_selector(selector: SessionSelector) -> AttachCommands::SessionSelector {
    match selector {
        SessionSelector::ById(id) => AttachCommands::SessionSelector {
            id: Some(id),
            name: None,
        },
        SessionSelector::ByName(name) => AttachCommands::SessionSelector {
            id: None,
            name: Some(name),
        },
    }
}

pub fn pane_runtime_context_selector(selector: ContextSelector) -> AttachCommands::ContextSelector {
    match selector {
        ContextSelector::ById(id) => AttachCommands::ContextSelector {
            id: Some(id),
            name: None,
        },
        ContextSelector::ByName(name) => AttachCommands::ContextSelector {
            id: None,
            name: Some(name),
        },
    }
}

pub trait DomainErrorCode: std::fmt::Debug {
    fn error_code(&self) -> ErrorCode;
}

impl DomainErrorCode for AttachState::AttachStateError {
    fn error_code(&self) -> ErrorCode {
        match self {
            Self::SessionNotFound => ErrorCode::NotFound,
            Self::NotAttached => ErrorCode::InvalidRequest,
            Self::Failed { .. } => ErrorCode::Internal,
        }
    }
}

impl DomainErrorCode for AttachCommands::AttachCommandError {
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

impl DomainErrorCode for PaneState::PaneStateError {
    fn error_code(&self) -> ErrorCode {
        match self {
            Self::SessionNotFound | Self::PaneNotFound => ErrorCode::NotFound,
            Self::ProcessesUnavailable => ErrorCode::Unavailable,
        }
    }
}

impl DomainErrorCode for PaneCommands::PaneCommandError {
    fn error_code(&self) -> ErrorCode {
        match self {
            Self::SessionNotFound | Self::PaneNotFound => ErrorCode::NotFound,
            Self::Denied { .. } => ErrorCode::InvalidRequest,
            Self::Failed { .. } => ErrorCode::Internal,
        }
    }
}

/// The provider answered `operation` with a domain rejection.
pub fn typed_server_error<T>(operation: &str, err: &impl DomainErrorCode) -> ClientResult<T> {
    Err(ClientError::ServerError {
        code: err.error_code(),
        message: format!("{operation} failed: {err:?}"),
    })
}

/// The typed call for `operation` did not get an answer from its provider:
/// keep its kind (timeout, lost connection, server code) for the caller.
pub fn typed_dispatch_error<T>(
    operation: &str,
    err: &bmux_plugin_sdk::TypedServiceClientError,
) -> ClientResult<T> {
    Err(ClientError::from_typed_service_error(operation, err))
}

#[cfg(unix)]
/// The width in pixels of one cell of this process's terminal, 0 when unknown.
#[must_use]
pub fn cell_pixel_width() -> u16 {
    let (w, _) = cell_pixel_size_from_ioctl();
    w
}

#[cfg(unix)]
/// The height in pixels of one cell of this process's terminal, 0 when unknown.
#[must_use]
pub fn cell_pixel_height() -> u16 {
    let (_, h) = cell_pixel_size_from_ioctl();
    h
}

#[cfg(unix)]
fn cell_pixel_size_from_ioctl() -> (u16, u16) {
    use std::os::unix::io::AsRawFd;

    #[repr(C)]
    #[allow(clippy::struct_field_names)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: u64 = 0x4008_7468;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const TIOCGWINSZ: u64 = 0x5413;

    let fd = std::io::stdout().as_raw_fd();
    let mut ws = std::mem::MaybeUninit::<Winsize>::uninit();
    let ret = unsafe {
        unsafe extern "C" {
            fn ioctl(fd: i32, request: u64, ...) -> i32;
        }
        ioctl(fd, TIOCGWINSZ, ws.as_mut_ptr())
    };
    if ret != 0 {
        return (0, 0);
    }
    let ws = unsafe { ws.assume_init() };
    if ws.ws_col == 0 || ws.ws_row == 0 || ws.ws_xpixel == 0 || ws.ws_ypixel == 0 {
        return (0, 0);
    }
    (ws.ws_xpixel / ws.ws_col, ws.ws_ypixel / ws.ws_row)
}

#[cfg(windows)]
/// The width in pixels of one cell of this process's terminal, 0 when unknown.
#[must_use]
pub fn cell_pixel_width() -> u16 {
    let (w, _) = cell_pixel_size_from_console();
    w
}

#[cfg(windows)]
/// The height in pixels of one cell of this process's terminal, 0 when unknown.
#[must_use]
pub fn cell_pixel_height() -> u16 {
    let (_, h) = cell_pixel_size_from_console();
    h
}

#[cfg(windows)]
fn cell_pixel_size_from_console() -> (u16, u16) {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct Coord {
        X: i16,
        Y: i16,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ConsoleFontInfoEx {
        cbSize: u32,
        nFont: u32,
        dwFontSize: Coord,
        FontFamily: u32,
        FontWeight: u32,
        FaceName: [u16; 32],
    }

    unsafe {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            GetCurrentConsoleFontEx, GetStdHandle, STD_OUTPUT_HANDLE,
        };

        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return (0, 0);
        }
        let Ok(info_size) = u32::try_from(std::mem::size_of::<ConsoleFontInfoEx>()) else {
            return (0, 0);
        };
        let mut info = ConsoleFontInfoEx {
            cbSize: info_size,
            nFont: 0,
            dwFontSize: Coord { X: 0, Y: 0 },
            FontFamily: 0,
            FontWeight: 0,
            FaceName: [0; 32],
        };
        if GetCurrentConsoleFontEx(handle, 0, std::ptr::addr_of_mut!(info).cast()) == 0 {
            return (0, 0);
        }
        (
            u16::try_from(info.dwFontSize.X).unwrap_or(0),
            u16::try_from(info.dwFontSize.Y).unwrap_or(0),
        )
    }
}

#[cfg(not(any(unix, windows)))]
/// The width in pixels of one cell of this process's terminal, 0 when unknown.
#[must_use]
pub fn cell_pixel_width() -> u16 {
    0
}

#[cfg(not(any(unix, windows)))]
/// The height in pixels of one cell of this process's terminal, 0 when unknown.
#[must_use]
pub fn cell_pixel_height() -> u16 {
    0
}

#[cfg(test)]
mod grant_and_open_tests {
    use super::*;

    /// Grants that the server answers in order; each open finds its grant
    /// expired until `expired_opens` runs out.
    struct SlowClient {
        expired_opens: usize,
        grants: Vec<Uuid>,
        opened: Vec<Uuid>,
    }

    impl AttachAdmissionCalls for SlowClient {
        fn grant(
            &mut self,
            _target: &AttachGrantTarget,
        ) -> impl Future<Output = ClientResult<AttachGrant>> + Send {
            let token = Uuid::from_u128(self.grants.len() as u128 + 1);
            self.grants.push(token);
            std::future::ready(Ok(AttachGrant {
                attach_token: token,
                session_id: Uuid::from_u128(0x5e55),
                context_id: None,
                expires_at_epoch_ms: 0,
            }))
        }

        fn open(
            &mut self,
            grant: &AttachGrant,
        ) -> impl Future<Output = ClientResult<Option<AttachOpenInfo>>> + Send {
            self.opened.push(grant.attach_token);
            let opened = if self.expired_opens > 0 {
                self.expired_opens -= 1;
                None
            } else {
                Some(AttachOpenInfo {
                    context_id: None,
                    session_id: grant.session_id,
                    can_write: true,
                })
            };
            std::future::ready(Ok(opened))
        }
    }

    fn target() -> AttachGrantTarget {
        AttachGrantTarget::Session(SessionSelector::ById(Uuid::from_u128(0x5e55)))
    }

    /// A client slower than the grant's lifetime between grant and open (the
    /// `tab_selection_isolation` failure: 10.6s and 12.5s against a 10s token)
    /// still attaches: the expired grant had no effect, so a fresh one is
    /// asked for and opened.
    #[switchy_async::test]
    async fn an_expired_grant_is_replaced_and_opened() {
        let mut client = SlowClient {
            expired_opens: 1,
            grants: Vec::new(),
            opened: Vec::new(),
        };
        let opened = grant_and_open(&mut client, &target())
            .await
            .expect("the fresh grant opens");
        assert_eq!(opened.session_id, Uuid::from_u128(0x5e55));
        assert_eq!(client.grants.len(), 2);
        assert_eq!(client.opened, client.grants, "each grant is opened once");
    }

    /// A client that never reaches the open in time fails with the expiry
    /// after a bounded number of grants.
    #[switchy_async::test]
    async fn admission_gives_up_after_bounded_expired_grants() {
        let mut client = SlowClient {
            expired_opens: usize::MAX,
            grants: Vec::new(),
            opened: Vec::new(),
        };
        let error = grant_and_open(&mut client, &target())
            .await
            .expect_err("every grant expired");
        assert!(matches!(error, GrantAndOpenError::Open(_)), "{error:?}");
        assert!(format!("{:?}", ClientError::from(error)).contains("expired"));
        assert_eq!(client.grants.len(), ATTACH_GRANT_ATTEMPTS);
    }
}
