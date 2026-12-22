use bmux_attach_image_protocol::AttachPaneImageDelta;
use bmux_attach_layout_protocol::{
    AttachPaneChunk, AttachPaneInputMode, AttachPaneMouseProtocol, AttachScene, PaneLayoutNode,
    PaneSummary,
};
use bmux_attach_token_state::AttachGrant;
#[cfg(feature = "bundled-plugin-playbook")]
use bmux_client::PaneOutputBatchResult;
use bmux_client::{
    AttachLayoutState, AttachOpenInfo, AttachPaneSnapshotState, AttachSnapshotState, ClientError,
};
use bmux_context_state::ContextSelector;
use bmux_ipc::ErrorCode;
use bmux_pane_runtime_plugin_api::{
    attach_capture_slices_v1 as CaptureSlices, attach_paced_frames_v1 as PacedFrames,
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
async fn pointer_grid_available(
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

/// Probe pointer-grid support at most once per connection using `cache`.
///
/// Transport errors, timeouts, and unsupported-version diagnostics are never
/// cached so subsequent calls re-probe rather than silently downgrading.
pub async fn pointer_grid_available_cached(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    cache: &mut Option<bool>,
) -> ClientResult<bool> {
    if let Some(available) = *cache {
        return Ok(available);
    }
    let available = pointer_grid_available(client).await?;
    *cache = Some(available);
    Ok(available)
}

struct PipelinedSlot {
    request: Option<bmux_ipc::Request>,
    response: Option<bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>,
}

/// Single-RPC [`bmux_plugin_sdk::TypedDispatchClient`] adapter used with
/// [`start_pipelined_typed_call`] to capture a BPDL-encoded
/// `Request::InvokeService`, send it via
/// [`bmux_client::StreamingBmuxClient::start_request`], and decode the reply
/// once the server responds.
pub struct PipelinedCaptureClient {
    checked_service_contracts: bool,
    slot: std::sync::Arc<std::sync::Mutex<PipelinedSlot>>,
}

impl bmux_plugin_sdk::TypedDispatchClient for PipelinedCaptureClient {
    fn requires_service_contracts(&self) -> bool {
        self.checked_service_contracts
    }

    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>> + Send {
        let request = bmux_ipc::Request::InvokeService {
            capability: capability.to_owned(),
            kind,
            interface_id: interface_id.to_owned(),
            operation: operation.to_owned(),
            payload,
        };
        let slot = std::sync::Arc::clone(&self.slot);
        if let Ok(mut guard) = slot.lock() {
            guard.request = Some(request);
        }
        std::future::poll_fn(move |_cx| {
            slot.lock()
                .ok()
                .and_then(|mut guard| guard.response.take())
                .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
        })
    }
}

fn pipelined_transport_failure(err: &ClientError) -> bmux_plugin_sdk::TransportFailure {
    match err {
        ClientError::Timeout(after) => bmux_plugin_sdk::TransportFailure::Timeout {
            after: Some(*after),
        },
        ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(error)) => {
            bmux_plugin_sdk::TransportFailure::ConnectionLost(error.kind())
        }
        other => match other.class() {
            bmux_ipc::ErrorClass::Protocol => bmux_plugin_sdk::TransportFailure::Protocol,
            bmux_ipc::ErrorClass::Transient
            | bmux_ipc::ErrorClass::ConnectionLost
            | bmux_ipc::ErrorClass::Rejected
            | bmux_ipc::ErrorClass::Local => bmux_plugin_sdk::TransportFailure::Other,
        },
    }
}

fn map_pipelined_client_error(
    interface: &str,
    operation: &str,
    err: ClientError,
) -> bmux_plugin_sdk::TypedDispatchClientError {
    match err {
        ClientError::ServerError { code, message } => {
            bmux_plugin_sdk::TypedDispatchClientError::server_code(
                interface,
                operation,
                code,
                format!("{code:?}: {message}"),
            )
        }
        ClientError::UnexpectedResponse(details) => {
            bmux_plugin_sdk::TypedDispatchClientError::unexpected_response(
                interface, operation, details,
            )
        }
        other => bmux_plugin_sdk::TypedDispatchClientError::transport_failure(
            interface,
            operation,
            pipelined_transport_failure(&other),
            other.to_string(),
        ),
    }
}

fn decode_pipelined_response(
    interface: &str,
    operation: &str,
    response: ClientResult<bmux_ipc::Response>,
) -> bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>> {
    match response.map_err(|err| map_pipelined_client_error(interface, operation, err))? {
        bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::ServiceInvoked { payload }) => {
            Ok(payload)
        }
        bmux_ipc::Response::Err(error) => {
            Err(bmux_plugin_sdk::TypedDispatchClientError::server_code(
                interface,
                operation,
                error.code,
                format!("{:?}: {}", error.code, error.message),
            ))
        }
        bmux_ipc::Response::Ok(_) => Err(
            bmux_plugin_sdk::TypedDispatchClientError::unexpected_response(
                interface,
                operation,
                "expected service invoked",
            ),
        ),
    }
}

/// Start a single-RPC BPDL client call on `client` without waiting for its
/// reply, returning an independently owned completion future so multiple
/// independent RPCs can overlap in flight on the same connection.
pub async fn start_pipelined_typed_call<T, F, Fut>(
    client: &mut bmux_client::StreamingBmuxClient,
    call: F,
) -> std::pin::Pin<Box<dyn Future<Output = T> + Send>>
where
    T: Send + 'static,
    F: FnOnce(PipelinedCaptureClient) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
{
    let slot = std::sync::Arc::new(std::sync::Mutex::new(PipelinedSlot {
        request: None,
        response: None,
    }));
    let capture = PipelinedCaptureClient {
        checked_service_contracts: bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(
            client,
        ),
        slot: std::sync::Arc::clone(&slot),
    };
    let mut fut = Box::pin(call(capture));
    let immediate = {
        let mut noop_cx = std::task::Context::from_waker(std::task::Waker::noop());
        fut.as_mut().poll(&mut noop_cx)
    };
    if let std::task::Poll::Ready(output) = immediate {
        return Box::pin(std::future::ready(output));
    }
    let request = slot.lock().ok().and_then(|mut guard| guard.request.take());
    let Some(request) = request else {
        return fut;
    };
    let (interface_id, operation) = match &request {
        bmux_ipc::Request::InvokeService {
            interface_id,
            operation,
            ..
        } => (interface_id.clone(), operation.clone()),
        _ => (String::new(), String::new()),
    };
    let started = client.start_request(request).await;
    Box::pin(async move {
        let response = match started {
            Ok(reply_fut) => reply_fut.await,
            Err(error) => Err(error),
        };
        let dispatch_result = decode_pipelined_response(&interface_id, &operation, response);
        if let Ok(mut guard) = slot.lock() {
            guard.response = Some(dispatch_result);
        }
        fut.await
    })
}

#[cfg(test)]
mod typed_error_tests {
    use super::*;
    use bmux_plugin_sdk::{TransportFailure, TypedDispatchClientError, TypedServiceClientError};

    fn dispatch(error: TypedDispatchClientError) -> ClientError {
        typed_dispatch_error::<()>(
            "attach-retarget-context",
            &TypedServiceClientError::Dispatch(error),
        )
        .unwrap_err()
    }

    #[test]
    fn timed_out_dispatch_stays_a_timeout() {
        let error = dispatch(TypedDispatchClientError::transport_failure(
            "attach-runtime-commands",
            "attach-retarget-context",
            TransportFailure::Timeout {
                after: Some(std::time::Duration::from_secs(5)),
            },
            "request timed out after 5s",
        ));
        assert!(
            matches!(error, ClientError::Timeout(after) if after.as_secs() == 5),
            "{error:?}"
        );
        assert_eq!(error.class(), bmux_ipc::ErrorClass::Transient);
    }

    #[test]
    fn lost_connection_and_server_codes_survive_dispatch() {
        let lost = dispatch(TypedDispatchClientError::transport_failure(
            "attach-runtime-commands",
            "attach-retarget-context",
            TransportFailure::ConnectionLost(std::io::ErrorKind::BrokenPipe),
            "reader task dropped before response",
        ));
        assert_eq!(lost.class(), bmux_ipc::ErrorClass::ConnectionLost);
        assert!(
            lost.to_string().contains("attach-retarget-context"),
            "{lost}"
        );

        let rejected = dispatch(TypedDispatchClientError::server_code(
            "attach-runtime-commands",
            "attach-retarget-context",
            ErrorCode::Unavailable,
            "Unavailable: host unavailable",
        ));
        assert!(matches!(
            &rejected,
            ClientError::ServerError { code: ErrorCode::Unavailable, message }
                if message.contains("attach-retarget-context")
        ));
    }

    #[test]
    fn domain_rejections_report_their_own_code() {
        let error = typed_server_error::<()>(
            "attach-retarget-context",
            &AttachCommands::AttachCommandError::ContextNotFound,
        )
        .unwrap_err();
        assert!(matches!(
            &error,
            ClientError::ServerError { code: ErrorCode::NotFound, message }
                if message.contains("attach-retarget-context")
        ));
        let error = typed_server_error::<()>(
            "attach-layout-state",
            &AttachState::AttachStateError::Failed {
                reason: "boom".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ClientError::ServerError {
                code: ErrorCode::Internal,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod pointer_grid_negotiation_tests {
    use super::*;

    struct Probe(u8);
    impl bmux_plugin_sdk::TypedDispatchClient for Probe {
        fn invoke_service_raw(
            &mut self,
            capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            interface: &str,
            operation: &str,
            _payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            switchy_async::future::lazy(move |_| {
                assert_eq!(capability, "bmux.pane_runtime.pointer_grid.v1");
                assert_eq!(interface, "pane-runtime-pointer-grid-v3");
                assert_eq!(operation, "capabilities");
                match self.0 {
                    0 | 1 => Ok(bmux_plugin_sdk::encode_service_message(
                        &PointerGrid::GridCapabilities {
                            format_versions: if self.0 == 1 { vec![1] } else { vec![2] },
                        },
                    )
                    .unwrap()),
                    2 => Err(bmux_plugin_sdk::TypedDispatchClientError::server(
                        interface,
                        operation,
                        "no provider for service capability='bmux.pane_runtime.pointer_grid.v1' kind='Command' interface='pane-runtime-pointer-grid-v3' operation='capabilities'",
                    )),
                    _ => Err(bmux_plugin_sdk::TypedDispatchClientError::transport(
                        interface,
                        operation,
                        "connection reset",
                    )),
                }
            })
        }
    }

    #[switchy_async::test]
    async fn selection_is_explicit_and_only_absent_provider_downgrades() {
        assert!(pointer_grid_available(&mut Probe(1)).await.unwrap());
        assert!(!pointer_grid_available(&mut Probe(2)).await.unwrap());
        assert!(pointer_grid_available(&mut Probe(0)).await.is_err());
        assert!(pointer_grid_available(&mut Probe(3)).await.is_err());
    }

    struct CountingProbe {
        mode: u8,
        calls: usize,
    }

    impl bmux_plugin_sdk::TypedDispatchClient for CountingProbe {
        fn invoke_service_raw(
            &mut self,
            capability: &str,
            kind: bmux_ipc::InvokeServiceKind,
            interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            self.calls += 1;
            let mut inner = Probe(self.mode);
            let cap = capability.to_owned();
            let iface = interface.to_owned();
            let op = operation.to_owned();
            async move {
                inner
                    .invoke_service_raw(&cap, kind, &iface, &op, payload)
                    .await
            }
        }
    }

    #[switchy_async::test]
    async fn cached_probe_runs_once_per_connection_and_resets_when_cleared() {
        let mut cache = None;
        let mut supported = CountingProbe { mode: 1, calls: 0 };
        assert!(
            pointer_grid_available_cached(&mut supported, &mut cache)
                .await
                .unwrap()
        );
        assert!(
            pointer_grid_available_cached(&mut supported, &mut cache)
                .await
                .unwrap()
        );
        assert_eq!(cache, Some(true));
        assert_eq!(supported.calls, 1, "cached hit must not re-probe server");

        // Clearing the cache on reconnect triggers a fresh probe on the new connection.
        cache = None;
        let mut absent = CountingProbe { mode: 2, calls: 0 };
        assert!(
            !pointer_grid_available_cached(&mut absent, &mut cache)
                .await
                .unwrap()
        );
        assert!(
            !pointer_grid_available_cached(&mut absent, &mut cache)
                .await
                .unwrap()
        );
        assert_eq!(cache, Some(false));
        assert_eq!(absent.calls, 1, "cached negative result must not re-probe");

        // Errors must never populate the cache.
        cache = None;
        let mut failing = CountingProbe { mode: 3, calls: 0 };
        assert!(
            pointer_grid_available_cached(&mut failing, &mut cache)
                .await
                .is_err()
        );
        assert_eq!(cache, None);
        assert!(
            pointer_grid_available_cached(&mut failing, &mut cache)
                .await
                .is_err()
        );
        assert_eq!(failing.calls, 2, "errors must re-probe on retry");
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

/// A frame for one pane's replica, as received: decode `encoded` with `bmux_ipc::decode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneFrameResult {
    pub pane_id: Uuid,
    pub sync_update_active: bool,
    /// How many synchronized updates the pane's program has finished as of this frame.
    pub sync_updates_ended: u64,
    pub encoded: Vec<u8>,
    /// `bmux-bench replay` markers written since the last frame, as written.
    pub replay_markers: Vec<u8>,
    /// Clipboard texts the pane's program set (OSC 52) since the last frame.
    pub clipboard_writes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneGridWindowRequest {
    pub pane_id: Uuid,
    pub scrollback_offset: usize,
    pub rows: usize,
    pub anchor_total_scrolled_rows: Option<u64>,
    pub pin_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneGridWindowResult {
    pub pane_id: Uuid,
    pub scrollback_offset: usize,
    pub max_scrollback_offset: usize,
    pub total_scrolled_rows: u64,
    pub anchor_delta_rows: usize,
    pub anchor_clamped: bool,
    pub stream_end: u64,
    pub encoded: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneScrollbackPinResult {
    pub capture: bmux_attach_pipeline::ScrollbackCapture,
    pub pane_id: Uuid,
    pub pin_id: u64,
    pub total_scrolled_rows: u64,
    pub max_scrollback_offset: usize,
    pub stream_end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneScrollbackRuleMetadata {
    pub name: Option<String>,
    pub shell: String,
    pub active_command: Option<String>,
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

#[allow(
    dead_code,
    reason = "structured attach hydration is wired in follow-up phases"
)]
pub async fn attach_pane_grid_snapshot_state_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_rows_per_pane: usize,
) -> ClientResult<Vec<PaneGridSnapshotResult>> {
    let mut cache = None;
    attach_pane_grid_snapshot_state_streaming_cached(
        client,
        &mut cache,
        session_id,
        pane_ids,
        max_rows_per_pane,
    )
    .await
}

/// Fetch structured pane grid snapshots using a per-connection cached
/// pointer-grid capability probe so steady-state tab switches avoid a
/// redundant `capabilities` round-trip.
pub async fn attach_pane_grid_snapshot_state_streaming_cached(
    client: &mut bmux_client::StreamingBmuxClient,
    pointer_grid_cache: &mut Option<bool>,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_rows_per_pane: usize,
) -> ClientResult<Vec<PaneGridSnapshotResult>> {
    let use_pointer_grid = pointer_grid_available_cached(client, pointer_grid_cache).await?;
    start_attach_pane_grid_snapshot_state_streaming(
        client,
        use_pointer_grid,
        session_id,
        pane_ids,
        max_rows_per_pane,
    )
    .await
    .await
}

/// Start a structured pane grid snapshot RPC on `client` without waiting for
/// its reply so it can overlap in flight with independent read-only RPCs.
pub async fn start_attach_pane_grid_snapshot_state_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    use_pointer_grid: bool,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_rows_per_pane: usize,
) -> std::pin::Pin<Box<dyn Future<Output = ClientResult<Vec<PaneGridSnapshotResult>>> + Send>> {
    let max_rows_per_pane = u32::try_from(max_rows_per_pane).unwrap_or(u32::MAX);
    start_pipelined_typed_call(client, move |mut capture| async move {
        let response = if use_pointer_grid {
            PointerGrid::client::snapshots(&mut capture, 1, session_id, pane_ids, max_rows_per_pane)
                .await
        } else {
            AttachState::client::attach_pane_grid_snapshot_state(
                &mut capture,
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
    })
    .await
}

pub async fn attach_pane_grid_window_state_streaming(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    windows: Vec<PaneGridWindowRequest>,
) -> ClientResult<Vec<PaneGridWindowResult>> {
    let windows = windows
        .into_iter()
        .map(|window| AttachState::PaneGridWindowRequest {
            pane_id: window.pane_id,
            scrollback_offset: u32::try_from(window.scrollback_offset).unwrap_or(u32::MAX),
            rows: u32::try_from(window.rows).unwrap_or(u32::MAX),
            anchor_total_scrolled_rows: window.anchor_total_scrolled_rows,
            pin_id: window.pin_id,
        })
        .collect::<Vec<_>>();
    let response = if pointer_grid_available(client).await? {
        PointerGrid::client::windows(client, 1, session_id, windows).await
    } else {
        AttachState::client::attach_pane_grid_window_state(client, session_id, windows).await
    };
    match response {
        Ok(Ok(state)) => Ok(state
            .windows
            .into_iter()
            .map(|window| PaneGridWindowResult {
                pane_id: window.pane_id,
                scrollback_offset: window.scrollback_offset as usize,
                max_scrollback_offset: window.max_scrollback_offset as usize,
                total_scrolled_rows: window.total_scrolled_rows,
                anchor_delta_rows: window.anchor_delta_rows as usize,
                anchor_clamped: window.anchor_clamped,
                stream_end: window.stream_end,
                encoded: window.encoded,
            })
            .collect()),
        Ok(Err(err)) => typed_server_error("attach-pane-grid-window-state", &err),
        Err(err) => typed_dispatch_error("attach-pane-grid-window-state", &err),
    }
}

pub async fn pane_scrollback_rule_metadata_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_id: Uuid,
) -> ClientResult<PaneScrollbackRuleMetadata> {
    match PaneState::client::get_pane(client, session_id, pane_id).await {
        Ok(Ok(pane)) => Ok(PaneScrollbackRuleMetadata {
            name: pane.name,
            shell: pane.shell,
            active_command: pane.active_command,
        }),
        Ok(Err(err)) => typed_server_error("get-pane", &err),
        Err(err) => typed_dispatch_error("get-pane", &err),
    }
}

/// Assemble a requested logical line from an existing immutable capture.
/// The caller owns the pin lifetime; failures never substitute a new capture.
async fn fetch_captured_history_line(
    client: &mut CaptureReadCache<'_, impl bmux_plugin_sdk::TypedDispatchClient>,
    session_id: Uuid,
    capture: &AttachState::HistoryCaptureV1,
    line_index: u32,
    remaining: &mut usize,
    styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    requests_left: &mut usize,
) -> ClientResult<bmux_terminal_grid::HistoryLineAssembly> {
    use bmux_terminal_grid::{HistoryLineAssembly, HistorySlice, HistorySliceEnd};
    if u64::from(line_index) >= capture.history_line_count {
        return Err(ClientError::ServerError {
            code: ErrorCode::InvalidRequest,
            message: "history-line failed: \"line outside capture\"".into(),
        });
    }
    let mut line = HistoryLineAssembly::new(
        capture.capture_id.as_u128(),
        line_index as usize,
        *remaining,
        capture.history_truncated && line_index == 0,
    );
    while line.completed().is_none() {
        let offset =
            u32::try_from(line.next_offset()).map_err(|error| history_decode_error(&error))?;
        let reply = client
            .read_slice(
                session_id,
                capture,
                (SliceRegion::History, line_index, offset),
                (styles, remaining, requests_left),
            )
            .await?;
        let end = match reply.end_kind {
            AttachState::HistoryEnd::Continue => HistorySliceEnd::Continue,
            AttachState::HistoryEnd::HardBreak => HistorySliceEnd::HardBreak,
            AttachState::HistoryEnd::Open => HistorySliceEnd::Open,
        };
        let next = usize::try_from(reply.next_cell_offset)
            .map_err(|error| history_decode_error(&error))?;
        line.append(
            capture.capture_id.as_u128(),
            line_index as usize,
            offset as usize,
            &HistorySlice {
                cells: std::borrow::Cow::Borrowed(&reply.cells),
                next_cell_offset: next,
                end,
            },
        )
        .map_err(|error| history_decode_error(&format!("{error:?}")))?;
    }
    Ok(line)
}

#[cfg(test)]
mod history_tests {
    use switchy_uuid::Uuid;

    #[test]
    fn projection_is_bounded_by_the_viewport_and_resident_text() {
        use bmux_terminal_grid::{
            Cell, HistoryLineAssembly, HistorySlice, HistorySliceEnd, StyleId,
        };
        let mut line = HistoryLineAssembly::new(1, 0, 4096, false);
        line.append(
            1,
            0,
            0,
            &HistorySlice {
                cells: std::borrow::Cow::Borrowed(&[Cell::new("X".to_owned(), StyleId(0), 1)]),
                next_cell_offset: 1,
                end: HistorySliceEnd::HardBreak,
            },
        )
        .unwrap();
        // A one-row viewport projects one row; a second is a selection bug,
        // refused before anything is charged or materialized.
        let mut allowance = super::ProjectionAllowance::for_viewport(1, 8);
        let rows = super::project_captured_range(&line, 8, 0..1, &mut allowance).unwrap();
        assert_eq!(rows[0].cells()[0].text(), "X");
        assert_eq!(allowance.cells, 0);
        let text = allowance.text;
        assert!(super::project_captured_range(&line, 8, 0..1, &mut allowance).is_err());
        assert_eq!((allowance.cells, allowance.text), (0, text));
        // Text is the one unbounded part, guarded separately.
        let mut allowance = super::ProjectionAllowance { cells: 8, text: 0 };
        assert!(super::project_captured_range(&line, 8, 0..1, &mut allowance).is_err());
        assert_eq!((allowance.cells, allowance.text), (8, 0));
        let mut output = Vec::new();
        super::append_tail_projection(&line, 8, 1, &mut output).unwrap();
        assert_eq!(output.len(), 1);
    }

    /// How a server from before bulk capture reads answers one.
    fn without_bulk_reads(operation: &str) -> Option<bmux_plugin_sdk::TypedDispatchClientError> {
        (operation == "read-capture-slices").then(|| {
            bmux_plugin_sdk::TypedDispatchClientError::server(
                "attach-capture-slices-v1",
                operation,
                "no provider for service interface='attach-capture-slices-v1'",
            )
        })
    }

    struct TailClient(usize);
    impl bmux_plugin_sdk::TypedDispatchClient for TailClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            _payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            switchy_async::future::lazy(move |_| {
                use super::AttachState::{HistoryEnd, HistoryFetchError, HistorySliceV1};
                if let Some(error) = without_bulk_reads(operation) {
                    return Err(error);
                }
                if operation == "attach-history-slice-v1" {
                    return Ok(bmux_plugin_sdk::encode_service_message(
                        &Ok::<_, HistoryFetchError>(HistorySliceV1 {
                            encoded: serde_json::to_vec(&[(
                                "P",
                                1_u8,
                                bmux_terminal_grid::Style::default(),
                            )])
                            .unwrap(),
                            next_cell_offset: 1,
                            end_kind: HistoryEnd::Open,
                        }),
                    )
                    .unwrap());
                }
                assert_eq!(operation, "attach-main-row-slice-v1");
                let (text, next, end) = match self.0 {
                    0 => ("X", 1, HistoryEnd::HardBreak),
                    1 => ("A", 1, HistoryEnd::Continue),
                    2 => ("B", 2, HistoryEnd::Open),
                    3 => ("C", 1, HistoryEnd::HardBreak),
                    _ => panic!("unexpected fetch"),
                };
                self.0 += 1;
                Ok(
                    bmux_plugin_sdk::encode_service_message(&Ok::<_, HistoryFetchError>(
                        HistorySliceV1 {
                            encoded: serde_json::to_vec(&[(
                                text,
                                1_u8,
                                bmux_terminal_grid::Style::default(),
                            )])
                            .unwrap(),
                            next_cell_offset: next,
                            end_kind: end,
                        },
                    ))
                    .unwrap(),
                )
            })
        }
    }

    #[switchy_async::test]
    async fn tail_joins_paginated_wrapped_rows_with_capture_width_padding() {
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: switchy_uuid::Uuid::new_v4(),
                lines: 1,
                truncated: false,
                width: 4,
                height: 3,
            }),
            pin_id: 1,
            total_scrolled_rows: 1,
            max_scrollback_offset: 1,
            stream_end: 0,
            created_epoch_secs: 0,
        };
        let first = super::captured_tail_window(
            &mut TailClient(0),
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            2,
            1,
            8,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            first.rows[0]
                .cells()
                .iter()
                .map(bmux_terminal_grid::Cell::text)
                .collect::<String>(),
            "PX"
        );
        let initial = super::captured_history_window_outcome(
            &mut TailClient(0),
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            3,
            1,
            (8, None, 0),
        )
        .await
        .unwrap();
        let super::CapturedWindowOutcome::Window(initial) = initial else {
            panic!("pending entry should resolve");
        };
        assert_eq!(
            bmux_terminal_grid::row_text(&initial.rows[0], 8),
            "PX      "
        );
        let refreshed = super::captured_history_window_outcome(
            &mut TailClient(0),
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            3,
            1,
            (8, initial.row_anchors.last().copied(), 0),
        )
        .await
        .unwrap();
        let super::CapturedWindowOutcome::Window(refreshed) = refreshed else {
            panic!("pending refresh should resolve");
        };
        assert_eq!(initial.rows, refreshed.rows);
        assert_eq!(initial.row_anchors, refreshed.row_anchors);
        let mut client = TailClient(0);
        let window = super::captured_tail_window(
            &mut client,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            0,
            1,
            8,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(client.0, 4);
        assert_eq!(
            window.rows[0]
                .cells()
                .iter()
                .map(bmux_terminal_grid::Cell::text)
                .collect::<String>(),
            "AB  C"
        );
    }

    #[switchy_async::test]
    async fn entry_resolves_physical_boundary_without_fetching_target_or_later_rows() {
        let capture = super::AttachState::HistoryCaptureV1 {
            width: 4,
            height: 3,
            capture_id: switchy_uuid::Uuid::new_v4(),
            history_line_count: 1,
            history_truncated: false,
            pin: super::AttachState::PaneScrollbackPin {
                pane_id: switchy_uuid::Uuid::new_v4(),
                pin_id: 1,
                total_scrolled_rows: 1,
                max_scrollback_offset: 1,
                stream_end: 0,
            },
        };
        let mut client = TailClient(0);
        // Pending P, hard-ended X, then paginated wrapped AB: the last physical
        // row begins at column four regardless of whether it contains any cells.
        let anchor = super::resolve_tail_entry(
            &mut client,
            switchy_uuid::Uuid::new_v4(),
            &capture,
            0,
            &mut 65536,
            &mut std::sync::Arc::new(Vec::new()),
            &mut 8,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(client.0, 3);
        assert_eq!(anchor.line_index, 1);
        assert_eq!(anchor.column, 4);
        assert_eq!(anchor.capture_id, capture.capture_id);
    }

    struct EmptySuffixClient(usize);
    impl bmux_plugin_sdk::TypedDispatchClient for EmptySuffixClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            switchy_async::future::lazy(move |_| {
                use super::AttachState::{HistoryEnd, HistoryFetchError, HistorySliceV1};
                #[derive(serde::Deserialize)]
                struct RowRequest {
                    session_id: switchy_uuid::Uuid,
                    pane_id: switchy_uuid::Uuid,
                    pin_id: u64,
                    capture_id: switchy_uuid::Uuid,
                    line_index: u32,
                    cell_offset: u32,
                    max_columns: u32,
                    max_text_bytes: u32,
                }
                if let Some(error) = without_bulk_reads(operation) {
                    return Err(error);
                }
                assert_eq!(operation, "attach-main-row-slice-v1");
                let request: RowRequest =
                    bmux_plugin_sdk::decode_service_message(&payload).unwrap();
                let _ = (
                    request.session_id,
                    request.pane_id,
                    request.pin_id,
                    request.capture_id,
                    request.cell_offset,
                    request.max_columns,
                    request.max_text_bytes,
                );
                let empty = request.line_index == 1;
                self.0 += 1;
                let cells = if empty {
                    vec![]
                } else {
                    vec![("A", 1_u8, bmux_terminal_grid::Style::default())]
                };
                Ok(
                    bmux_plugin_sdk::encode_service_message(&Ok::<_, HistoryFetchError>(
                        HistorySliceV1 {
                            encoded: serde_json::to_vec(&cells).unwrap(),
                            next_cell_offset: u64::from(!empty),
                            end_kind: if empty {
                                HistoryEnd::HardBreak
                            } else {
                                HistoryEnd::Open
                            },
                        },
                    ))
                    .unwrap(),
                )
            })
        }
    }

    #[switchy_async::test]
    async fn empty_suffix_entry_and_refresh_preserve_boundary() {
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: switchy_uuid::Uuid::new_v4(),
                lines: 0,
                truncated: false,
                width: 4,
                height: 2,
            }),
            pin_id: 1,
            total_scrolled_rows: 0,
            max_scrollback_offset: 0,
            stream_end: 0,
            created_epoch_secs: 0,
        };
        let window = super::captured_history_window(
            &mut EmptySuffixClient(0),
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            0,
            1,
            (4, None, 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(window.row_anchors[0].column, 4);
        assert_eq!(bmux_terminal_grid::row_text(&window.rows[0], 4), "    ");
        let refreshed = super::captured_history_window(
            &mut EmptySuffixClient(1),
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            0,
            1,
            (4, window.row_anchors.last().copied(), 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(window.rows, refreshed.rows);
        assert_eq!(window.row_anchors, refreshed.row_anchors);
        for width in [2, 8] {
            let resized = super::captured_history_window(
                &mut EmptySuffixClient(1),
                switchy_uuid::Uuid::new_v4(),
                switchy_uuid::Uuid::new_v4(),
                pin,
                0,
                1,
                (width, window.row_anchors.last().copied(), 0),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                resized.row_anchors[0].capture_id,
                window.row_anchors[0].capture_id
            );
            assert_eq!(
                resized.row_anchors[0].column,
                if width == 2 { 4 } else { 0 }
            );
        }
        let backward = super::captured_history_window(
            &mut EmptySuffixClient(1),
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            1,
            1,
            (2, window.row_anchors.last().copied(), 1),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(backward.row_anchors[0].column, 2);
        assert_eq!(bmux_terminal_grid::row_text(&backward.rows[0], 2), "  ");
    }

    #[switchy_async::test]
    async fn decoded_line_cache_reuses_admitted_assembly_without_budget_charge() {
        let capture = super::AttachState::HistoryCaptureV1 {
            width: 2,
            height: 2,
            capture_id: switchy_uuid::Uuid::new_v4(),
            history_line_count: 1,
            history_truncated: false,
            pin: super::AttachState::PaneScrollbackPin {
                pane_id: switchy_uuid::Uuid::new_v4(),
                pin_id: 1,
                total_scrolled_rows: 1,
                max_scrollback_offset: 1,
                stream_end: 0,
            },
        };
        let mut cache = super::CapturedLineCache::default();
        let mut remaining = 65536;
        let mut styles = std::sync::Arc::new(Vec::new());
        let mut requests = 8;
        let session = switchy_uuid::Uuid::new_v4();
        let first = cache
            .resolve(
                &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                session,
                &capture,
                0,
                (&mut remaining, &mut styles, &mut requests),
            )
            .await
            .unwrap()
            .unwrap();
        let admitted = (remaining, requests, styles.len());
        let second = cache
            .resolve(
                &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                session,
                &capture,
                0,
                (&mut remaining, &mut styles, &mut requests),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(admitted, (remaining, requests, styles.len()));
    }

    #[switchy_async::test]
    async fn small_capture_assembles_each_screen_row_once() {
        struct CountingClient(usize);
        impl bmux_plugin_sdk::TypedDispatchClient for CountingClient {
            async fn invoke_service_raw(
                &mut self,
                capability: &str,
                kind: bmux_ipc::InvokeServiceKind,
                interface: &str,
                operation: &str,
                payload: Vec<u8>,
            ) -> bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>> {
                let reply = HistoryClient
                    .invoke_service_raw(capability, kind, interface, operation, payload)
                    .await;
                // Count slices served; the refused bulk read is asked once.
                self.0 += usize::from(reply.is_ok());
                reply
            }
        }
        let mut client = CountingClient(0);
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: Uuid::new_v4(),
                lines: 0,
                truncated: false,
                width: 2,
                height: 60,
            }),
            pin_id: 1,
            total_scrolled_rows: 0,
            max_scrollback_offset: 0,
            stream_end: 0,
            created_epoch_secs: 0,
        };
        let mut cache = super::CapturedHistoryCache::default();
        let identity = (Uuid::new_v4(), Uuid::new_v4(), pin);
        let outcome = super::captured_history_window_cached(
            &mut client,
            identity,
            0,
            60,
            (2, None, 0),
            &mut cache,
        )
        .await
        .unwrap();
        let super::CapturedWindowOutcome::Window(window) = outcome else {
            panic!("missing window")
        };
        assert_eq!(window.rows.len(), 60);
        assert_eq!(client.0, 60);
        let remaining = cache.remaining;
        for _ in 0..10 {
            let next = super::captured_history_window_cached(
                &mut client,
                identity,
                0,
                60,
                (2, None, 0),
                &mut cache,
            )
            .await
            .unwrap();
            assert!(matches!(next, super::CapturedWindowOutcome::Window(_)));
        }
        assert_eq!(client.0, 60, "warm fetches must not read services");
        assert_eq!(
            cache.remaining, remaining,
            "projection must not consume retained budget"
        );
        cache.retain_images(2, &window.row_anchors, &[]);
        cache.prepare_resident_index(2, 30);
        let admitted = cache.remaining;
        for offset in 0..40 {
            let indexed = cache
                .indexed_window(
                    offset,
                    20,
                    (
                        2,
                        window.row_anchors.last().copied(),
                        isize::try_from(offset).unwrap(),
                    ),
                )
                .unwrap();
            let local = cache
                .resident_window(identity, offset, 20, (2, None, 0))
                .unwrap();
            assert_eq!(local.rows.len(), 20);
            assert_eq!(indexed.rows, local.rows);
            assert_eq!(indexed.row_anchors, local.row_anchors);
        }
        assert_eq!(cache.remaining, admitted);
        assert!(
            cache
                .resident_window(identity, 0, 20, (1, None, 0))
                .is_none(),
            "unknown resized image coverage must fetch"
        );
        assert_warm_worker_needs_no_service(&cache, identity).await;
        assert_resident_under_pressure(&mut cache, identity, &window);
        assert_resized_worker_needs_no_service(&mut cache, identity, &window).await;
        assert_capture_replacement(&mut cache, identity);
    }

    async fn assert_warm_worker_needs_no_service(
        cache: &super::CapturedHistoryCache,
        identity: (
            switchy_uuid::Uuid,
            switchy_uuid::Uuid,
            bmux_attach_pipeline::ScrollbackPin,
        ),
    ) {
        use crate::runtime::attach::scrollback_fetch::{Request, fetch_with_client};

        let (sender, mut receiver) = switchy_async::sync::mpsc::channel(1);
        // No responder runs: any accidental service call stalls until the timeout.
        let mut client = bmux_plugin::AsyncServiceClient::bind(1, sender)
            .unwrap()
            .with_backpressure();
        let mut resident = cache.clone();
        // Indexed navigation must remain usable even when no decode admission
        // remains; falling through to general assembly would fail this case.
        resident.remaining = 0;
        let revision = resident.revision.clone();
        let cache = std::sync::Arc::new(switchy_async::sync::Mutex::new(resident));
        for offset in [0, 40, 20, 1, 39, 0] {
            let request = Request {
                boundary: None,
                session: identity.0,
                pane: identity.1,
                pin: Some(identity.2),
                offset,
                width: 2,
                rows: 20,
                total: Some(60),
                anchor: None,
                delta: 0,
            };
            let window = switchy_async::time::timeout(
                std::time::Duration::from_secs(1),
                fetch_with_client(&mut client, request, cache.clone()),
            )
            .await
            .expect("resident worker must not await the service")
            .unwrap();
            assert_eq!(window.rows.len(), 20);
            assert_eq!(window.scrollback_offset, offset);
            assert_eq!(
                window.row_anchors[0].line_index,
                u32::try_from(40 - offset).unwrap()
            );
            assert!(receiver.try_recv().is_err(), "resident worker sent IPC");
            let resident = cache.lock().await;
            assert_eq!(resident.remaining, 0);
            assert!(std::sync::Arc::ptr_eq(&revision, &resident.revision));
            drop(resident);
        }
    }

    async fn assert_resized_worker_needs_no_service(
        cache: &mut super::CapturedHistoryCache,
        identity: (
            switchy_uuid::Uuid,
            switchy_uuid::Uuid,
            bmux_attach_pipeline::ScrollbackPin,
        ),
        window: &bmux_attach_pipeline::PaneScrollbackWindow,
    ) {
        use crate::runtime::attach::scrollback_fetch::{Request, fetch_with_client};

        assert_partial_index(cache, window);
        cache.prepare_resident_index(1, 30);
        let capture_id = identity.2.capture.unwrap().identity;
        let anchors = (0..60)
            .flat_map(|line_index| {
                (0..2).map(move |column| bmux_attach_pipeline::CapturedHistoryAnchor {
                    capture_id,
                    line_index,
                    column,
                })
            })
            .collect::<Vec<_>>();
        // Image coverage must be explicitly available at the reflowed width.
        cache.retain_images(1, &anchors, &[]);
        cache.remaining = 0;
        let revision = cache.revision.clone();
        let shared = std::sync::Arc::new(switchy_async::sync::Mutex::new(cache.clone()));
        let (sender, mut receiver) = switchy_async::sync::mpsc::channel(1);
        let mut client = bmux_plugin::AsyncServiceClient::bind(1, sender)
            .unwrap()
            .with_backpressure();
        for delta in [0, 100, 40, 1, 99, 0] {
            let request = Request {
                boundary: None,
                session: identity.0,
                pane: identity.1,
                pin: Some(identity.2),
                offset: 0,
                width: 1,
                rows: 20,
                total: Some(60),
                anchor: anchors.last().copied(),
                delta,
            };
            let window = switchy_async::time::timeout(
                std::time::Duration::from_secs(1),
                fetch_with_client(&mut client, request, shared.clone()),
            )
            .await
            .expect("resident resized viewport must not wait for services")
            .unwrap();
            let start = 100 - usize::try_from(delta).unwrap();
            assert_eq!(window.row_anchors, anchors[start..start + 20]);
            assert_eq!(window.projection_width, 1);
            assert!(receiver.try_recv().is_err());
        }
        assert!(std::sync::Arc::ptr_eq(
            &revision,
            &shared.lock().await.revision
        ));
    }

    fn assert_capture_replacement(
        cache: &mut super::CapturedHistoryCache,
        identity: (
            switchy_uuid::Uuid,
            switchy_uuid::Uuid,
            bmux_attach_pipeline::ScrollbackPin,
        ),
    ) {
        assert!(cache.matches_capture(identity));
        cache.prepare(switchy_uuid::Uuid::new_v4(), identity.1, identity.2);
        assert!(!cache.matches_capture(identity));
        assert!(cache.decoded.lines.is_empty());
        let anchor = bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: identity.2.capture.unwrap().identity,
            line_index: 0,
            column: 0,
        };
        cache.retain_images(2, &[anchor], &[]);
        let bytes = cache.image_bytes;
        let revision = cache.revision.clone();
        cache.retain_images(
            2,
            &[bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: switchy_uuid::Uuid::new_v4(),
                ..anchor
            }],
            &[],
        );
        assert_eq!(cache.image_bytes, bytes);
        assert_eq!(cache.image_coverage.len(), 1);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
    }

    fn assert_resident_under_pressure(
        cache: &mut super::CapturedHistoryCache,
        identity: (
            switchy_uuid::Uuid,
            switchy_uuid::Uuid,
            bmux_attach_pipeline::ScrollbackPin,
        ),
        window: &bmux_attach_pipeline::PaneScrollbackWindow,
    ) {
        assert_numeric_index(cache, identity);
        let remaining = cache.remaining;
        let revision = cache.revision.clone();
        cache.remaining = 0;
        let local = cache
            .resident_window(identity, 0, 20, (2, window.row_anchors.last().copied(), 0))
            .unwrap();
        assert_eq!(local.rows.len(), 20);
        assert_eq!(cache.remaining, 0);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
        let mut replaced = identity;
        replaced.2.pin_id += 1;
        assert!(
            cache
                .resident_window(replaced, 0, 20, (2, window.row_anchors.last().copied(), 0))
                .is_none()
        );
        cache.remaining = remaining;
    }

    fn assert_numeric_index(
        cache: &mut super::CapturedHistoryCache,
        identity: (
            switchy_uuid::Uuid,
            switchy_uuid::Uuid,
            bmux_attach_pipeline::ScrollbackPin,
        ),
    ) {
        let remaining = cache.remaining;
        cache.remaining = 0;
        for offset in 0..=40 {
            let view = cache
                .resident_window(identity, offset, 20, (2, None, 0))
                .unwrap();
            assert_eq!(
                view.row_anchors[0].line_index,
                u32::try_from(40 - offset).unwrap()
            );
        }
        cache.remaining = remaining;
    }

    fn assert_partial_index(
        cache: &mut super::CapturedHistoryCache,
        window: &bmux_attach_pipeline::PaneScrollbackWindow,
    ) {
        let removed = cache.decoded.lines.clone();
        cache.indexed = None;
        std::sync::Arc::make_mut(&mut cache.decoded.lines).retain(|line, _| *line >= 20);
        cache.prepare_resident_index(2, 40);
        assert_eq!(cache.indexed.as_ref().unwrap().first_line, 20);
        cache.prepare_resident_index(1, 40);
        assert_eq!(cache.indexed.as_ref().unwrap().width, 1);
        assert_eq!(
            cache.indexed.as_ref().unwrap().content.row_count(),
            Some(80)
        );
        let revision = cache.revision.clone();
        cache.prepare_resident_index(0, 40);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
        assert_eq!(cache.indexed.as_ref().unwrap().width, 1);
        cache.prepare_resident_index(2, 40);
        let partial = cache
            .indexed_window(0, 20, (2, window.row_anchors.last().copied(), 0))
            .unwrap();
        assert_eq!(partial.row_anchors[0].line_index, 40);
        assert!(
            cache
                .indexed_window(50, 20, (2, window.row_anchors.last().copied(), 50))
                .is_none()
        );
        let previous = cache.indexed.clone().unwrap();
        cache.decoded.lines = removed;
        cache.prepare_resident_index(2, 40);
        assert_eq!(cache.indexed.as_ref().unwrap().first_line, 0);
        assert_eq!(
            previous.first_line, 20,
            "published projection stays immutable"
        );
        let refreshed = cache.indexed.clone().unwrap();
        let revision = cache.revision.clone();
        cache.prepare_resident_index(2, 40);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
        assert!(std::sync::Arc::ptr_eq(
            &refreshed,
            cache.indexed.as_ref().unwrap()
        ));
        let worker = cache.clone();
        cache.prepare_resident_index(1, 40);
        assert!(!std::sync::Arc::ptr_eq(&revision, &cache.revision));
        assert!(!cache.publish_if_current(&worker, worker.clone()));
        assert_eq!(cache.indexed.as_ref().unwrap().width, 1);
        drop(worker);
        let revision = cache.revision.clone();
        cache.prepare_resident_index(2, 40);
        assert!(!std::sync::Arc::ptr_eq(&revision, &cache.revision));
    }

    #[switchy_async::test]
    async fn captured_tail_boundary_retries_do_not_duplicate_decoded_lines() {
        let capture = super::AttachState::HistoryCaptureV1 {
            width: 2,
            height: 50,
            capture_id: switchy_uuid::Uuid::new_v4(),
            history_line_count: 0,
            history_truncated: false,
            pin: super::AttachState::PaneScrollbackPin {
                pane_id: switchy_uuid::Uuid::new_v4(),
                pin_id: 1,
                total_scrolled_rows: 0,
                max_scrollback_offset: 0,
                stream_end: 0,
            },
        };
        let mut cache = super::CapturedLineCache::default();
        let mut remaining = 2 * 1024 * 1024;
        let mut styles = std::sync::Arc::new(Vec::new());
        let session = switchy_uuid::Uuid::new_v4();
        // Incrementally resolving tail lines used to retain each preceding
        // prefix again, exceeding 256 entries with only 23 source lines.
        let mut requests = 50;
        for index in 0..50 {
            assert!(
                cache
                    .resolve(
                        &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                        session,
                        &capture,
                        index,
                        (&mut remaining, &mut styles, &mut requests)
                    )
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(cache.lines.len(), index as usize + 1);
        }
        assert_eq!(requests, 0, "exactly one request per source row");
        assert!(
            cache
                .resolve(
                    &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                    session,
                    &capture,
                    50,
                    (&mut remaining, &mut styles, &mut requests)
                )
                .await
                .unwrap()
                .is_none()
        );
        let admitted = remaining;
        for _ in 0..100 {
            let mut requests = 0;
            assert!(
                cache
                    .resolve(
                        &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                        session,
                        &capture,
                        50,
                        (&mut remaining, &mut styles, &mut requests)
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                cache
                    .resolve(
                        &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                        session,
                        &capture,
                        49,
                        (&mut remaining, &mut styles, &mut requests)
                    )
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(cache.lines.len(), 50);
        assert_eq!(remaining, admitted);
    }

    #[switchy_async::test]
    async fn decoded_cache_retains_more_than_256_short_lines_within_byte_budget() {
        let capture = super::AttachState::HistoryCaptureV1 {
            width: 2,
            height: 50,
            capture_id: switchy_uuid::Uuid::new_v4(),
            history_line_count: 1024,
            history_truncated: false,
            pin: super::AttachState::PaneScrollbackPin {
                pane_id: switchy_uuid::Uuid::new_v4(),
                pin_id: 1,
                total_scrolled_rows: 1024,
                max_scrollback_offset: 1024,
                stream_end: 0,
            },
        };
        let mut cache = super::CapturedLineCache::default();
        let mut remaining = 16 * 1024 * 1024;
        let mut styles = std::sync::Arc::new(Vec::new());
        let session = switchy_uuid::Uuid::new_v4();
        for index in 0..1024 {
            let mut requests = 2;
            assert!(
                cache
                    .resolve(
                        &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                        session,
                        &capture,
                        index,
                        (&mut remaining, &mut styles, &mut requests)
                    )
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(cache.lines.len(), 1024);
        let resident_identity = capture.capture_id;
        let mut replica = super::CapturedHistoryCache {
            decoded: cache.clone(),
            remaining: 0,
            ..super::CapturedHistoryCache::default()
        };
        replica.evict_distant(500);
        assert!(replica.decoded.lines.contains_key(&500));
        assert!(!replica.decoded.lines.contains_key(&0));
        assert!(replica.remaining > 4 * 1024 * 1024);
        assert_eq!(capture.capture_id, resident_identity);
        assert_eq!(
            cache.lines.len(),
            1024,
            "eviction must isolate worker snapshots"
        );
        let admitted = remaining;
        for index in (0..1024).rev() {
            let mut requests = 0;
            assert!(
                cache
                    .resolve(
                        &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                        session,
                        &capture,
                        index,
                        (&mut remaining, &mut styles, &mut requests)
                    )
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(remaining, admitted);
        assert!(remaining > 0);
    }

    #[test]
    fn empty_image_coverage_is_local_but_never_crosses_capture_or_width() {
        let id = switchy_uuid::Uuid::new_v4();
        let anchors = (0..50)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: id,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors, &[]);
        for start in 0..30 {
            assert_eq!(
                cache
                    .cached_images(80, &anchors[start..start + 20])
                    .unwrap(),
                [] as [bmux_attach_image_protocol::AttachPaneImage; 0]
            );
        }
        assert!(cache.cached_images(40, &anchors[..20]).is_none());
        let mut other = anchors.clone();
        other[0].capture_id = switchy_uuid::Uuid::new_v4();
        assert!(cache.cached_images(80, &other[..20]).is_none());
        assert!(cache.cached_images(80, &[]).is_none());
    }

    #[test]
    fn decoded_image_coverage_preserves_payload_and_bounds_eviction() {
        let mut cache = super::CapturedHistoryCache::default();
        let anchor = bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: switchy_uuid::Uuid::new_v4(),
            line_index: 0,
            column: 0,
        };
        let image = bmux_attach_image_protocol::AttachPaneImage {
            id: 7,
            protocol: bmux_attach_image_protocol::AttachImageProtocol::Sixel,
            compression: bmux_attach_image_protocol::CompressionId::None,
            raw_data: vec![1, 2, 3].into(),
            position_row: 0,
            position_col: 1,
            cell_rows: 1,
            cell_cols: 2,
            pixel_width: 16,
            pixel_height: 16,
        };
        cache.retain_images(80, &[anchor], std::slice::from_ref(&image));
        assert_eq!(cache.cached_images(80, &[anchor]).unwrap(), vec![image]);
        assert!(cache.cached_images(40, &[anchor]).is_none());
        for line_index in 1..=256 {
            cache.retain_images(
                80,
                &[bmux_attach_pipeline::CapturedHistoryAnchor {
                    line_index,
                    ..anchor
                }],
                &[],
            );
        }
        assert!(cache.cached_images(80, &[anchor]).is_none());
        assert_eq!(cache.image_coverage.len(), 256);
        assert_eq!(
            cache.image_bytes,
            cache
                .image_coverage
                .iter()
                .map(|entry| entry.bytes)
                .sum::<usize>()
        );
        assert!(cache.image_bytes <= 8 * 1024 * 1024);
    }

    #[test]
    #[ignore = "manual resident navigation benchmark; run with --ignored --nocapture"]
    fn resident_history_navigation_benchmark() {
        use bmux_terminal_grid::{
            Cell, HistoryLineAssembly, HistorySlice, HistorySliceEnd, StyleId,
        };
        let mut cache = super::CapturedHistoryCache::default();
        let capture = switchy_uuid::Uuid::new_v4();
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: capture,
                lines: 10_000,
                truncated: false,
                width: 80,
                height: 24,
            }),
            pin_id: 1,
            total_scrolled_rows: 10_000,
            max_scrollback_offset: 10_000,
            stream_end: 0,
            created_epoch_secs: 0,
        };
        let identity = (
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
        );
        cache.prepare(identity.0, identity.1, identity.2);
        for index in 0..10_000_u32 {
            let text = format!("row-{index:05} abcdefghijklmnopqrstuvwxyz");
            let cells = text
                .chars()
                .map(|ch| Cell::new(ch.to_string(), StyleId::DEFAULT, 1))
                .collect::<Vec<_>>();
            let mut line =
                HistoryLineAssembly::new(capture.as_u128(), index as usize, 65536, false);
            line.append(
                capture.as_u128(),
                index as usize,
                0,
                &HistorySlice {
                    cells: std::borrow::Cow::Borrowed(&cells),
                    next_cell_offset: cells.len(),
                    end: HistorySliceEnd::HardBreak,
                },
            )
            .unwrap();
            std::sync::Arc::make_mut(&mut cache.history).insert(index, std::sync::Arc::new(line));
        }
        let anchors = (4900..5100)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: capture,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        cache.retain_images(80, &anchors, &[]);
        let started = std::time::Instant::now();
        cache.prepare_resident_index(80, 5000);
        let build = started.elapsed();
        let mut samples = Vec::with_capacity(2000);
        for step in 0..2000 {
            let distance = step % 100;
            let started = std::time::Instant::now();
            let window = cache
                .resident_window(
                    identity,
                    distance,
                    24,
                    (
                        80,
                        anchors.last().copied(),
                        isize::try_from(distance).unwrap(),
                    ),
                )
                .unwrap();
            std::hint::black_box(&window);
            samples.push(started.elapsed().as_nanos());
            assert_eq!(window.rows.len(), 24);
            assert_eq!(
                window.row_anchors.last().unwrap().line_index,
                5099 - u32::try_from(distance).unwrap()
            );
        }
        samples.sort_unstable();
        eprintln!(
            "resident_history lines=10000 width=80 rows=24 samples=2000 index_build_us={} p50_ns={} p95_ns={} p99_ns={} max_ns={}",
            build.as_micros(),
            samples[1000],
            samples[1900],
            samples[1980],
            samples[1999]
        );
    }

    #[test]
    fn adjacent_empty_image_ranges_cover_navigation_without_rpc() {
        let capture = switchy_uuid::Uuid::new_v4();
        let anchors = (0..60)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: capture,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors[..20], &[]);
        cache.retain_images(80, &anchors[20..40], &[]);
        cache.retain_images(80, &anchors[40..], &[]);
        for start in 0..=40 {
            assert_eq!(
                cache.cached_images(80, &anchors[start..start + 20]),
                Some(Vec::new())
            );
        }
        assert!(cache.cached_images(40, &anchors[10..30]).is_none());
        cache.image_coverage.remove(1);
        assert!(cache.cached_images(80, &anchors[10..30]).is_none());
        let other = [bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: switchy_uuid::Uuid::new_v4(),
            ..anchors[0]
        }];
        assert!(cache.cached_images(80, &other).is_none());
    }

    #[switchy_async::test]
    async fn worker_snapshot_shares_line_index_until_mutation() {
        let capture = super::AttachState::HistoryCaptureV1 {
            width: 2,
            height: 2,
            capture_id: switchy_uuid::Uuid::new_v4(),
            history_line_count: 10,
            history_truncated: false,
            pin: super::AttachState::PaneScrollbackPin {
                pane_id: switchy_uuid::Uuid::new_v4(),
                pin_id: 1,
                total_scrolled_rows: 10,
                max_scrollback_offset: 10,
                stream_end: 0,
            },
        };
        let mut resident = super::CapturedLineCache::default();
        let mut bytes = 65536;
        let mut styles = std::sync::Arc::new(Vec::new());
        let mut requests = 10;
        let session = switchy_uuid::Uuid::new_v4();
        resident
            .resolve(
                &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                session,
                &capture,
                0,
                (&mut bytes, &mut styles, &mut requests),
            )
            .await
            .unwrap();
        let mut worker = resident.clone();
        assert!(std::sync::Arc::ptr_eq(&resident.lines, &worker.lines));
        worker
            .resolve(
                &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                session,
                &capture,
                0,
                (&mut bytes, &mut styles, &mut requests),
            )
            .await
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&resident.lines, &worker.lines));
        worker
            .resolve(
                &mut super::CaptureReadCache::new(&mut HistoryClient, Some(false)),
                session,
                &capture,
                1,
                (&mut bytes, &mut styles, &mut requests),
            )
            .await
            .unwrap();
        assert_eq!(resident.lines.len(), 1);
        assert_eq!(worker.lines.len(), 2);
        assert!(!std::sync::Arc::ptr_eq(&resident.lines, &worker.lines));
        assert!(std::sync::Arc::ptr_eq(
            &resident.lines[&0],
            &worker.lines[&0]
        ));
    }

    #[test]
    fn worker_publication_rejects_same_source_revision_changes() {
        let mut resident = super::CapturedHistoryCache::default();
        let original = resident.clone();
        let mut first = original.clone();
        first.remaining = 1234;
        assert!(resident.publish_if_current(&original, first));
        let mut obsolete = original.clone();
        obsolete.remaining = 9876;
        assert!(!resident.publish_if_current(&original, obsolete));
        assert_eq!(resident.remaining, 1234);
        let before_reset = resident.clone();
        resident = super::CapturedHistoryCache::default();
        assert!(!resident.publish_if_current(&before_reset, before_reset.clone()));
    }

    #[test]
    fn resident_probe_miss_preserves_cache_and_admission_revision() {
        let mut cache = super::CapturedHistoryCache::default();
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: switchy_uuid::Uuid::new_v4(),
                lines: 50,
                truncated: false,
                width: 80,
                height: 24,
            }),
            pin_id: 1,
            total_scrolled_rows: 50,
            max_scrollback_offset: 50,
            stream_end: 0,
            created_epoch_secs: 0,
        };
        let identity = (
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
        );
        cache.prepare(identity.0, identity.1, pin);
        let before = cache.clone();
        for _ in 0..100 {
            assert!(
                cache
                    .resident_window(identity, 0, 24, (80, None, 0))
                    .is_none()
            );
        }
        assert!(std::sync::Arc::ptr_eq(&before.revision, &cache.revision));
        assert!(std::sync::Arc::ptr_eq(
            &before.decoded.lines,
            &cache.decoded.lines
        ));
        assert_eq!(cache.remaining, before.remaining);
        assert_eq!(cache.decoded.end, before.decoded.end);
        assert_eq!(cache.decoded.tail_resume, before.decoded.tail_resume);
        assert_eq!(cache.tail_loaded, before.tail_loaded);
        assert_eq!(cache.styles, before.styles);
    }

    #[test]
    fn decoding_existing_styles_does_not_detach_shared_palette() {
        let style = bmux_terminal_grid::Style::default();
        let mut styles = std::sync::Arc::new(vec![style]);
        let published = styles.clone();
        let encoded = serde_json::to_vec(&vec![("a", 1_u8, style)]).unwrap();
        super::decode_history_cells(&encoded, &mut styles, &mut 65536).unwrap();
        assert!(std::sync::Arc::ptr_eq(&styles, &published));
        let bold = bmux_terminal_grid::Style {
            bold: true,
            ..style
        };
        let encoded = serde_json::to_vec(&vec![("b", 1_u8, bold)]).unwrap();
        super::decode_history_cells(&encoded, &mut styles, &mut 65536).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&styles, &published));
        assert_eq!(published.as_slice(), &[style]);
        assert_eq!(styles.as_slice(), &[style, bold]);
    }

    #[switchy_async::test]
    async fn eviction_refetches_missing_lines_without_replacing_capture() {
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: switchy_uuid::Uuid::new_v4(),
                lines: 1024,
                truncated: false,
                width: 2,
                height: 2,
            }),
            pin_id: 7,
            total_scrolled_rows: 1024,
            max_scrollback_offset: 1024,
            stream_end: 9000,
            created_epoch_secs: 0,
        };
        let identity = (
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
        );
        let mut cache = super::CapturedHistoryCache::default();
        // Content anchors establish separated ranges without an unrelated
        // distant-offset scan.
        for offset in [500, 900] {
            let result = super::captured_history_window_cached(
                &mut HistoryClient,
                identity,
                offset as usize,
                2,
                (
                    2,
                    Some(bmux_attach_pipeline::CapturedHistoryAnchor {
                        capture_id: pin.capture.unwrap().identity,
                        line_index: offset,
                        column: 0,
                    }),
                    0,
                ),
                &mut cache,
            )
            .await
            .unwrap();
            assert!(matches!(result, super::CapturedWindowOutcome::Window(_)));
        }
        let old = cache.clone();
        let near = *cache.decoded.lines.keys().next_back().unwrap();
        let distant = *cache.decoded.lines.keys().next().unwrap();
        cache.remaining = 0;
        cache.evict_distant(near);
        assert!(cache.matches_capture(identity));
        assert!(!cache.decoded.lines.contains_key(&distant));
        assert!(cache.decoded.lines.contains_key(&near));
        assert!(old.decoded.lines.contains_key(&distant));
        let result = super::captured_history_window_cached(
            &mut HistoryClient,
            identity,
            900,
            2,
            (
                2,
                Some(bmux_attach_pipeline::CapturedHistoryAnchor {
                    capture_id: pin.capture.unwrap().identity,
                    line_index: 500,
                    column: 0,
                }),
                0,
            ),
            &mut cache,
        )
        .await
        .unwrap();
        let super::CapturedWindowOutcome::Window(window) = result else {
            panic!("missing refetched window")
        };
        assert_eq!(window.rows.len(), 2);
        assert!(
            window
                .row_anchors
                .iter()
                .all(|anchor| anchor.capture_id == pin.capture.unwrap().identity)
        );
        assert!(cache.decoded.lines.contains_key(&distant));
        assert!(cache.matches_capture(identity));
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[test]
    fn resident_image_subrange_rebases_placement_locally() {
        let capture = switchy_uuid::Uuid::new_v4();
        let anchors = (0..4)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: capture,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        let image = bmux_attach_image_protocol::AttachPaneImage {
            id: 1,
            protocol: bmux_attach_image_protocol::AttachImageProtocol::Sixel,
            raw_data: vec![1, 2].into(),
            compression: bmux_attach_image_protocol::CompressionId::None,
            position_row: 2,
            position_col: 0,
            cell_rows: 1,
            cell_cols: 1,
            pixel_width: 1,
            pixel_height: 1,
        };
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors, std::slice::from_ref(&image));
        let projected = cache.cached_images(80, &anchors[1..]).unwrap();
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].position_row, 1);
        assert_eq!(projected[0].raw_data, image.raw_data);
        assert_eq!(
            cache.cached_images(80, &anchors[..1]).unwrap(),
            [] as [bmux_attach_image_protocol::AttachPaneImage; 0]
        );
        assert_eq!(
            cache.cached_images(80, &anchors).unwrap()[0].position_row,
            2
        );
    }

    #[test]
    fn resident_image_coverage_validates_source_width_and_gaps() {
        let capture = switchy_uuid::Uuid::new_v4();
        let anchors = (0..10_000)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: capture,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors, &[]);
        // Reversals and both boundaries reuse admitted known-empty coverage.
        for start in [0, 9_976, 5_000, 20, 9_976, 0] {
            assert_eq!(
                cache.cached_images(80, &anchors[start..start + 24]),
                Some(vec![])
            );
        }
        assert!(cache.cached_images(40, &anchors[..24]).is_none());
        let mut replaced = anchors[..24].to_vec();
        replaced[12].capture_id = switchy_uuid::Uuid::new_v4();
        assert!(cache.cached_images(80, &replaced).is_none());
        let mut missing = anchors[9_976..].to_vec();
        missing.last_mut().unwrap().line_index = 10_000;
        assert!(cache.cached_images(80, &missing).is_none());
        assert!(cache.cached_images(80, &[]).is_none());

        let mut partial = super::CapturedHistoryCache::default();
        partial.retain_images(80, &anchors[..12], &[]);
        partial.retain_images(80, &anchors[13..24], &[]);
        assert!(partial.cached_images(80, &anchors[..24]).is_none());
        partial.retain_images(80, &anchors[12..13], &[]);
        assert_eq!(partial.cached_images(80, &anchors[..24]), Some(vec![]));
        // A newer sparse range must not hide complete older coverage. Advance
        // only through matching runs, then resume lookup at the exact next row.
        partial.retain_images(80, &[anchors[0], anchors[2], anchors[25]], &[]);
        assert_eq!(partial.cached_images(80, &anchors[..24]), Some(vec![]));
        assert!(partial.cached_images(80, &anchors[..26]).is_none());
    }

    #[test]
    fn repeated_image_admission_preserves_budget_revision_and_other_ranges() {
        let capture_id = switchy_uuid::Uuid::new_v4();
        let anchors = (0..2)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors[..1], &[]);
        cache.retain_images(80, &anchors[1..], &[]);
        let bytes = cache.image_bytes;
        let revision = cache.revision.clone();
        for _ in 0..300 {
            cache.retain_images(80, &anchors[1..], &[]);
        }
        assert_eq!(cache.image_bytes, bytes);
        assert_eq!(cache.image_coverage.len(), 2);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
        assert_eq!(cache.cached_images(80, &anchors), Some(vec![]));
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    #[test]
    fn refreshed_image_coverage_replaces_charge_without_mutating_snapshot() {
        let anchors = [bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: switchy_uuid::Uuid::new_v4(),
            line_index: 0,
            column: 0,
        }];
        let image = bmux_attach_image_protocol::AttachPaneImage {
            id: 1,
            protocol: bmux_attach_image_protocol::AttachImageProtocol::Sixel,
            raw_data: vec![1, 2].into(),
            compression: bmux_attach_image_protocol::CompressionId::None,
            position_row: 0,
            position_col: 0,
            cell_rows: 1,
            cell_cols: 1,
            pixel_width: 1,
            pixel_height: 1,
        };
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors, std::slice::from_ref(&image));
        let snapshot = cache.clone();
        assert!(!cache.has_empty_image_coverage(80, &anchors));
        cache.retain_images(80, &anchors, &[]);
        assert!(cache.has_empty_image_coverage(80, &anchors));
        assert!(!snapshot.has_empty_image_coverage(80, &anchors));
        assert_eq!(cache.image_coverage.len(), 1);
        assert!(cache.image_bytes < snapshot.image_bytes);
        assert!(!std::sync::Arc::ptr_eq(&cache.revision, &snapshot.revision));
        assert_eq!(cache.cached_images(80, &anchors), Some(vec![]));
        assert_eq!(snapshot.cached_images(80, &anchors), Some(vec![image]));
        assert_eq!(cache.image_bytes, cache.image_coverage[0].bytes);
    }

    #[test]
    fn overlapping_empty_image_admission_reuses_existing_coverage() {
        let capture_id = switchy_uuid::Uuid::new_v4();
        let anchors = (0..1000)
            .map(|line_index| bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id,
                line_index,
                column: 0,
            })
            .collect::<Vec<_>>();
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &anchors[..500], &[]);
        cache.retain_images(80, &anchors[500..], &[]);
        let bytes = cache.image_bytes;
        let revision = cache.revision.clone();
        for start in 0..=976 {
            cache.retain_images(80, &anchors[start..start + 24], &[]);
        }
        assert_eq!(cache.image_coverage.len(), 2);
        assert_eq!(cache.image_bytes, bytes);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
        assert_eq!(cache.cached_images(80, &anchors), Some(vec![]));
        cache.retain_images(40, &anchors[..24], &[]);
        assert_eq!(cache.image_coverage.len(), 3);
        assert!(cache.image_bytes > bytes);
    }

    #[test]
    fn mixed_capture_image_admission_is_transactionally_rejected() {
        let first = bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: switchy_uuid::Uuid::from_u128(1),
            line_index: 0,
            column: 0,
        };
        let second = bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: switchy_uuid::Uuid::from_u128(2),
            ..first
        };
        let mut cache = super::CapturedHistoryCache::default();
        cache.retain_images(80, &[first], &[]);
        let bytes = cache.image_bytes;
        let revision = cache.revision.clone();
        // UUID ordering used to allow this range despite crossing captures.
        cache.retain_images(80, &[first, second], &[]);
        assert_eq!(cache.image_coverage.len(), 1);
        assert_eq!(cache.image_bytes, bytes);
        assert!(std::sync::Arc::ptr_eq(&revision, &cache.revision));
        assert!(cache.cached_images(80, &[second]).is_none());
        assert_eq!(cache.cached_images(80, &[first]), Some(vec![]));
    }

    #[test]
    fn retained_charge_includes_allocated_image_queue_slots() {
        let mut cache = super::CapturedHistoryCache::default();
        let anchor = bmux_attach_pipeline::CapturedHistoryAnchor {
            capture_id: switchy_uuid::Uuid::new_v4(),
            line_index: 0,
            column: 0,
        };
        cache.retain_images(80, &[anchor], &[]);
        let slots = cache.image_coverage.capacity()
            * std::mem::size_of::<std::sync::Arc<super::CapturedImageCoverage>>();
        assert!(slots > 0);
        assert_eq!(
            cache.retained_charge(),
            std::mem::size_of_val(&cache) + cache.image_bytes + slots
        );
        cache.image_coverage.clear();
        cache.image_bytes = 0;
        assert_eq!(
            cache.retained_charge(),
            std::mem::size_of_val(&cache) + slots
        );
    }

    struct HistoryClient;
    impl bmux_plugin_sdk::TypedDispatchClient for HistoryClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            _payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            switchy_async::future::lazy(move |_| {
                if let Some(error) = without_bulk_reads(operation) {
                    return Err(error);
                }
                assert!(matches!(
                    operation,
                    "attach-history-slice-v1" | "attach-main-row-slice-v1"
                ));
                let reply = super::AttachState::HistorySliceV1 {
                    encoded: serde_json::to_vec(&vec![
                        ("A", 1_u8, bmux_terminal_grid::Style::default()),
                        ("B", 1_u8, bmux_terminal_grid::Style::default()),
                    ])
                    .unwrap(),
                    next_cell_offset: 2,
                    end_kind: super::AttachState::HistoryEnd::HardBreak,
                };
                Ok(bmux_plugin_sdk::encode_service_message(&Ok::<
                    _,
                    super::AttachState::HistoryFetchError,
                >(reply))
                .unwrap())
            })
        }
    }

    struct CheckedHistoryClient;

    impl bmux_plugin_sdk::TypedDispatchClient for CheckedHistoryClient {
        fn requires_service_contracts(&self) -> bool {
            true
        }

        async fn invoke_service_raw(
            &mut self,
            capability: &str,
            kind: bmux_ipc::InvokeServiceKind,
            interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>> {
            if let Some(error) = without_bulk_reads(operation) {
                return Err(error);
            }
            // Model the same ingress validation as a checked IPC connection.
            let payload = bmux_plugin_sdk::service_contract::decode_for(
                interface,
                super::AttachState::SERVICE_CONTRACT,
                &payload,
            )
            .map_err(|error| {
                bmux_plugin_sdk::TypedDispatchClientError::server(
                    interface,
                    operation,
                    error.to_string(),
                )
            })?;
            let reply = bmux_plugin_sdk::TypedDispatchClient::invoke_service_raw(
                &mut HistoryClient,
                capability,
                kind,
                interface,
                operation,
                payload.to_vec(),
            )
            .await?;
            Ok(bmux_plugin_sdk::service_contract::encode_response(&reply))
        }
    }

    #[switchy_async::test]
    async fn captured_window_preserves_checked_contract_through_read_cache() {
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: switchy_uuid::Uuid::new_v4(),
                lines: 1,
                truncated: false,
                width: 2,
                height: 1,
            }),
            pin_id: 1,
            total_scrolled_rows: 1,
            max_scrollback_offset: 1,
            stream_end: 9,
            created_epoch_secs: 0,
        };
        let window = super::captured_history_window(
            &mut CheckedHistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            2,
            1,
            (2, None, 0),
        )
        .await
        .expect("captured selection must retain checked request and response evidence")
        .expect("captured history must be available");
        assert_eq!(bmux_terminal_grid::row_text(&window.rows[0], 2), "AB");
    }

    #[switchy_async::test]
    #[allow(
        clippy::too_many_lines,
        reason = "sequential fetch, resize and navigation assertions share one immutable capture"
    )]
    async fn captured_window_fetches_and_projects_history_without_live_tail() {
        let pin = bmux_attach_pipeline::ScrollbackPin {
            capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                identity: switchy_uuid::Uuid::new_v4(),
                lines: 1,
                truncated: false,
                width: 2,
                height: 2,
            }),
            pin_id: 1,
            total_scrolled_rows: 1,
            max_scrollback_offset: 1,
            stream_end: 9,
            created_epoch_secs: 0,
        };
        let window = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            2,
            1,
            (2, None, 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bmux_terminal_grid::row_text(&window.rows[0], 2), "AB");
        assert_eq!(window.scrollback_offset, 2);
        let anchor = window.content_anchor(0, 1).unwrap();
        assert_eq!(anchor.capture_id, pin.capture.unwrap().identity);
        assert_eq!(anchor.line_index, 0);
        assert_eq!(anchor.column, 1);
        let narrow = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            2,
            2,
            (1, None, 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(narrow.projection_width, 1);
        assert_eq!(bmux_terminal_grid::row_text(&narrow.rows[0], 1), "A");
        assert_eq!(bmux_terminal_grid::row_text(&narrow.rows[1], 1), "B");
        assert_eq!(narrow.content_anchor(1, 0), Some(anchor));
        let anchored = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            2,
            1,
            (1, window.row_anchors.last().copied(), 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bmux_terminal_grid::row_text(&anchored.rows[0], 1), "A");
        let scrolled = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            3,
            1,
            (1, narrow.row_anchors.last().copied(), 1),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bmux_terminal_grid::row_text(&scrolled.rows[0], 1), "A");
        let returned = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            2,
            1,
            (1, scrolled.row_anchors.last().copied(), -1),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bmux_terminal_grid::row_text(&returned.rows[0], 1), "B");
        assert_eq!(returned.row_anchors.last(), narrow.row_anchors.last());
        let boundary = super::captured_history_window_outcome(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            1,
            1,
            (1, returned.row_anchors.last().copied(), -1),
        )
        .await
        .unwrap();
        let super::CapturedWindowOutcome::Window(boundary) = boundary else {
            panic!("tail should retain a logical anchor");
        };
        assert_eq!(boundary.row_anchors[0].line_index, 1);
        assert_eq!(bmux_terminal_grid::row_text(&boundary.rows[0], 1), "A");
        let refreshed = super::captured_history_window_outcome(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            1,
            1,
            (1, boundary.row_anchors.last().copied(), -1),
        )
        .await
        .unwrap();
        let super::CapturedWindowOutcome::Window(refreshed) = refreshed else {
            panic!("tail anchor must resolve again");
        };
        assert_eq!(bmux_terminal_grid::row_text(&refreshed.rows[0], 1), "B");
        assert_eq!(refreshed.row_anchors[0].line_index, 1);
        let overshoot = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            0,
            1,
            (1, refreshed.row_anchors.last().copied(), -100),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(overshoot.row_anchors[0].line_index, 2);
        assert_eq!(overshoot.row_anchors[0].column, 1);
        assert_eq!(bmux_terminal_grid::row_text(&overshoot.rows[0], 1), "B");
        let entered = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            1,
            1,
            (2, None, 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(entered.row_anchors[0].line_index, 1);
        let refreshed = super::captured_history_window(
            &mut HistoryClient,
            switchy_uuid::Uuid::new_v4(),
            switchy_uuid::Uuid::new_v4(),
            pin,
            1,
            1,
            (2, entered.row_anchors.last().copied(), 0),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(entered.rows, refreshed.rows);
        assert_eq!(entered.row_anchors, refreshed.row_anchors);
    }

    /// Serves capture slices from a real terminal grid, encoded the way the
    /// pane runtime encodes them, and counts the requests it answers.
    struct GridHistoryClient {
        grid: bmux_terminal_grid::TerminalGrid,
        /// Whether it answers bulk reads, as current servers do.
        bulk: bool,
        requests: usize,
    }

    /// The cells a slice sends with their widths, as the pane runtime sends
    /// them, and where the slice ends.
    type SentSlice = (
        Vec<(String, u8, bmux_terminal_grid::StyleId)>,
        usize,
        super::AttachState::HistoryEnd,
    );

    impl GridHistoryClient {
        /// A `width` x `height` pane that printed `lines` numbered lines; every
        /// seventh is long enough to soft-wrap over several rows.
        fn filled(width: u16, height: u16, lines: usize) -> Self {
            let mut grid = bmux_terminal_grid::TerminalGrid::new(
                width,
                height,
                bmux_terminal_grid::GridLimits::default(),
            )
            .unwrap();
            for line in 0..lines {
                let length = if line % 7 == 0 {
                    usize::from(width) * 5 / 2
                } else {
                    usize::from(width) - 1
                };
                let fill = char::from(b'a' + u8::try_from(line % 26).unwrap());
                // A few colours, so styles must travel with the cells.
                let colour = format!("\x1b[3{}m", line % 4);
                let text = format!("{line:06}|")
                    .chars()
                    .chain(std::iter::repeat(fill))
                    .take(length)
                    .collect::<String>();
                grid.process(colour.as_bytes());
                grid.process(text.as_bytes());
                grid.process(b"\x1b[0m\r\n");
            }
            grid.process(b"prompt> ");
            Self {
                grid,
                bulk: true,
                requests: 0,
            }
        }

        fn pin(&self) -> bmux_attach_pipeline::ScrollbackPin {
            bmux_attach_pipeline::ScrollbackPin {
                capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                    identity: Uuid::new_v4(),
                    lines: self.grid.history_line_count() as u64,
                    truncated: self.grid.history_truncated(),
                    width: u16::try_from(self.grid.width()).unwrap(),
                    height: u16::try_from(self.grid.height()).unwrap(),
                }),
                pin_id: 1,
                total_scrolled_rows: self.grid.total_scrolled_rows(),
                max_scrollback_offset: self.grid.max_scrollback_offset(),
                stream_end: 0,
                created_epoch_secs: 0,
            }
        }

        /// The rows a live grid shows `offset` rows up, as text.
        fn screen(&self, offset: usize, rows: usize) -> Vec<String> {
            self.grid
                .display_rows(offset, rows)
                .iter()
                .map(|row| bmux_terminal_grid::row_text(row, self.grid.width()))
                .collect()
        }

        fn slice(
            &self,
            main: bool,
            position: (usize, usize),
            limits: (usize, usize),
        ) -> Result<SentSlice, bmux_terminal_grid::HistorySliceError> {
            use super::AttachState::HistoryEnd;
            let grid = &self.grid;
            let (columns, text) = (limits.0.min(4096), limits.1.min(64 * 1024));
            let slice = if main {
                grid.main_row_slice(grid.revision(), position.0, position.1, columns, text)
            } else {
                grid.history_slice(grid.revision(), position.0, position.1, columns, text)
            }?;
            let cells = slice
                .cells
                .iter()
                .enumerate()
                .filter(|(_, cell)| !main || !cell.is_wide_continuation())
                .map(|(index, cell)| {
                    // A wide glyph clipped at a main row's edge occupies one column.
                    let clipped = main
                        && cell.width() == 2
                        && !slice
                            .cells
                            .get(index + 1)
                            .is_some_and(bmux_terminal_grid::Cell::is_wide_continuation);
                    (
                        cell.text().to_owned(),
                        if clipped { 1 } else { cell.width() },
                        cell.style(),
                    )
                })
                .collect();
            let end = match slice.end {
                bmux_terminal_grid::HistorySliceEnd::Continue => HistoryEnd::Continue,
                bmux_terminal_grid::HistorySliceEnd::HardBreak => HistoryEnd::HardBreak,
                bmux_terminal_grid::HistorySliceEnd::Open => HistoryEnd::Open,
            };
            Ok((cells, slice.next_cell_offset, end))
        }

        fn bulk_read(&self, payload: &[u8]) -> Vec<u8> {
            use super::AttachState::{HistoryEnd, HistoryFetchError};
            use super::CaptureSlices::{CaptureRegion, CaptureSlice, CaptureSlices};
            #[derive(serde::Deserialize)]
            struct BulkRequest {
                session_id: Uuid,
                pane_id: Uuid,
                pin_id: u64,
                capture_id: Uuid,
                region: CaptureRegion,
                line_index: u32,
                cell_offset: u32,
                descending: bool,
                max_lines: u32,
                max_columns: u32,
                max_text_bytes: u32,
                max_reply_bytes: u32,
            }
            let request: BulkRequest = bmux_plugin_sdk::decode_service_message(payload).unwrap();
            let _ = (
                request.session_id,
                request.pane_id,
                request.pin_id,
                request.capture_id,
            );
            let main = request.region == CaptureRegion::MainRows;
            let limits = (
                request.max_columns as usize,
                request.max_text_bytes as usize,
            );
            let mut index = std::collections::BTreeMap::new();
            let mut styles = Vec::new();
            let mut slices = Vec::new();
            let mut used = 0;
            let (mut line, mut offset) = (request.line_index, request.cell_offset);
            let mut lines = 0;
            loop {
                let Ok((cells, next, end)) =
                    self.slice(main, (line as usize, offset as usize), limits)
                else {
                    assert!(!slices.is_empty(), "first bulk slice unavailable");
                    break;
                };
                let before = styles.len();
                let cells = cells
                    .into_iter()
                    .map(|(text, width, style)| {
                        let next = index.len();
                        let at = *index.entry(style).or_insert_with(|| {
                            styles.push(self.grid.palette().get(style));
                            next
                        });
                        (text, width, at)
                    })
                    .collect::<Vec<_>>();
                let encoded = serde_json::to_vec(&cells).unwrap();
                let cost =
                    encoded.len() + serde_json::to_vec(&styles[before..]).unwrap().len() + 32;
                if !slices.is_empty() && used + cost > request.max_reply_bytes as usize {
                    styles.truncate(before);
                    break;
                }
                used += cost;
                slices.push(CaptureSlice {
                    line_index: line,
                    cell_offset: offset,
                    encoded,
                    next_cell_offset: next as u64,
                    end_kind: end,
                });
                if end == HistoryEnd::Continue {
                    offset = u32::try_from(next).unwrap();
                    continue;
                }
                lines += 1;
                if lines >= request.max_lines {
                    break;
                }
                offset = 0;
                line = if request.descending {
                    let Some(previous) = line.checked_sub(1) else {
                        break;
                    };
                    previous
                } else {
                    line + 1
                };
            }
            bmux_plugin_sdk::encode_service_message(&Ok::<_, HistoryFetchError>(CaptureSlices {
                styles: serde_json::to_vec(&styles).unwrap(),
                slices,
            }))
            .unwrap()
        }
    }

    impl bmux_plugin_sdk::TypedDispatchClient for GridHistoryClient {
        fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: bmux_ipc::InvokeServiceKind,
            _interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> impl std::future::Future<Output = bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>>>
        {
            std::future::ready(self.answer(operation, &payload))
        }
    }

    impl GridHistoryClient {
        fn answer(
            &mut self,
            operation: &str,
            payload: &[u8],
        ) -> bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>> {
            use super::AttachState::{HistoryFetchError, HistorySliceV1};
            #[derive(serde::Deserialize)]
            struct SliceRequest {
                session_id: Uuid,
                pane_id: Uuid,
                pin_id: u64,
                capture_id: Uuid,
                line_index: u32,
                cell_offset: u32,
                max_columns: u32,
                max_text_bytes: u32,
            }
            if operation == "read-capture-slices" {
                if !self.bulk {
                    return Err(without_bulk_reads(operation).unwrap());
                }
                self.requests += 1;
                return Ok(self.bulk_read(payload));
            }
            self.requests += 1;
            let request: SliceRequest = bmux_plugin_sdk::decode_service_message(payload).unwrap();
            let _ = (
                request.session_id,
                request.pane_id,
                request.pin_id,
                request.capture_id,
            );
            let main = match operation {
                "attach-history-slice-v1" => false,
                "attach-main-row-slice-v1" => true,
                other => panic!("unexpected operation {other}"),
            };
            let (cells, next, end) = self
                .slice(
                    main,
                    (request.line_index as usize, request.cell_offset as usize),
                    (
                        request.max_columns as usize,
                        request.max_text_bytes as usize,
                    ),
                )
                .unwrap();
            let cells = cells
                .into_iter()
                .map(|(text, width, style)| (text, width, self.grid.palette().get(style)))
                .collect::<Vec<_>>();
            let reply = HistorySliceV1 {
                encoded: serde_json::to_vec(&cells).unwrap(),
                next_cell_offset: next as u64,
                end_kind: end,
            };
            Ok(
                bmux_plugin_sdk::encode_service_message(&Ok::<_, HistoryFetchError>(reply))
                    .unwrap(),
            )
        }
    }

    fn window_text(window: &bmux_attach_pipeline::PaneScrollbackWindow) -> Vec<String> {
        window
            .rows
            .iter()
            .map(|row| bmux_terminal_grid::row_text(row, window.projection_width))
            .collect()
    }

    /// Sizes a large monitor gives a pane (columns x rows), up to the widest and
    /// tallest a captured window serves.
    const LARGE_PANES: [(u16, u16); 4] = [(280, 150), (300, 90), (500, 200), (1000, 256)];

    #[switchy_async::test]
    async fn large_viewport_entry_and_history_windows_match_the_screen() {
        for ((width, height), bulk) in LARGE_PANES
            .into_iter()
            .flat_map(|pane| [(pane, true), (pane, false)])
        {
            let mut client = GridHistoryClient::filled(width, height, usize::from(height) * 3);
            client.bulk = bulk;
            let pin = client.pin();
            let rows = usize::from(height);
            let identity = (Uuid::new_v4(), Uuid::new_v4(), pin);
            let mut cache = super::CapturedHistoryCache::default();
            for offset in [1, rows / 2, rows + 3] {
                let outcome = super::captured_history_window_cached(
                    &mut client,
                    identity,
                    offset,
                    rows,
                    (usize::from(width), None, 0),
                    &mut cache,
                )
                .await
                .unwrap_or_else(|error| panic!("{width}x{height} at {offset}: {error}"));
                let super::CapturedWindowOutcome::Window(window) = outcome else {
                    panic!("{width}x{height} at {offset}: window unavailable");
                };
                assert_eq!(
                    window_text(&window),
                    client.screen(offset, rows),
                    "{width}x{height} at {offset}"
                );
                assert_eq!(window.row_anchors.len(), rows);
            }
        }
    }

    #[switchy_async::test]
    async fn large_viewport_oldest_boundary_shows_the_first_rows() {
        for ((width, height), bulk) in LARGE_PANES
            .into_iter()
            .flat_map(|pane| [(pane, true), (pane, false)])
        {
            let mut client = GridHistoryClient::filled(width, height, usize::from(height) * 3);
            client.bulk = bulk;
            let pin = client.pin();
            let capture = pin.capture.unwrap();
            let rows = usize::from(height);
            let outcome = super::captured_history_window_cached(
                &mut client,
                (Uuid::new_v4(), Uuid::new_v4(), pin),
                0,
                rows,
                (
                    usize::from(width),
                    Some(bmux_attach_pipeline::CapturedHistoryAnchor {
                        capture_id: capture.identity,
                        line_index: 0,
                        column: 0,
                    }),
                    0,
                ),
                &mut super::CapturedHistoryCache::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{width}x{height}: {error}"));
            let super::CapturedWindowOutcome::Window(window) = outcome else {
                panic!("{width}x{height}: window unavailable");
            };
            assert_eq!(
                window_text(&window),
                client.screen(pin.max_scrollback_offset, rows),
                "{width}x{height}"
            );
            assert_eq!(window.row_anchors[0].line_index, 0);
            assert_eq!(window.row_anchors[0].column, 0);
        }
    }

    /// Requests one window fetch makes entering scrollback one row up.
    async fn entry_requests(width: u16, height: u16, bulk: bool) -> usize {
        let mut client = GridHistoryClient::filled(width, height, usize::from(height) * 3);
        client.bulk = bulk;
        let pin = client.pin();
        let outcome = super::captured_history_window_cached(
            &mut client,
            (Uuid::new_v4(), Uuid::new_v4(), pin),
            1,
            usize::from(height),
            (usize::from(width), None, 0),
            &mut super::CapturedHistoryCache::default(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, super::CapturedWindowOutcome::Window(_)));
        client.requests
    }

    #[switchy_async::test]
    async fn entering_a_large_pane_reads_its_screen_in_a_few_requests() {
        // One slice per request needs a request per 256 cells of every
        // screen row and per history line above it: hundreds for a large
        // pane. Bulk reads need about one per 512 KiB of reply.
        for (width, height, most) in [(300, 90, 3), (280, 150, 3), (1000, 256, 8)] {
            let single = entry_requests(width, height, false).await;
            let bulk = entry_requests(width, height, true).await;
            assert!(
                bulk <= most,
                "{width}x{height}: {bulk} bulk requests (single slices: {single})"
            );
            assert!(single > usize::from(height), "{width}x{height}: {single}");
        }
    }

    #[test]
    fn decoding_charges_cells_and_rejects_exhausted_budget() {
        let style = bmux_terminal_grid::Style::default();
        let encoded = serde_json::to_vec(&vec![("界", 2_u8, style)]).unwrap();
        let mut styles = std::sync::Arc::new(Vec::new());
        let mut budget = 1024;
        let cells = super::decode_history_cells(&encoded, &mut styles, &mut budget).unwrap();
        assert_eq!(cells[0].text(), "界");
        assert_eq!(styles.as_slice(), &[style]);
        assert!(budget < 1024);
        assert!(super::decode_history_cells(&encoded, &mut styles, &mut 0).is_err());
    }
}

/// History-only windows use local width with capture-relative scroll offsets.
/// Live-tail overlap stays on the pinned snapshot path until joins are modeled.
#[allow(
    clippy::too_many_lines,
    reason = "bounded fetch, projection and budget accounting form one ordered window assembly workflow"
)]
pub enum CapturedWindowOutcome {
    /// Boxed: a window carries its captured palette and is far larger than `Unavailable`.
    Window(Box<bmux_attach_pipeline::PaneScrollbackWindow>),
    Unavailable,
}

/// Request-local memoization for immutable capture reads only. It never survives
/// a window refresh and never caches mutations or transport failures.
struct CachedCaptureReply {
    capability: String,
    interface: String,
    operation: String,
    payload: Vec<u8>,
    reply: Vec<u8>,
}

struct CaptureReadCache<'a, C> {
    client: &'a mut C,
    replies: Vec<CachedCaptureReply>,
    remaining: usize,
    /// Whether the server reads slices in bulk: unknown until asked, then
    /// remembered by the pane's history cache.
    bulk: Option<bool>,
    /// How far, and which way, a bulk read of history lines reads ahead.
    history_ahead: ReadAhead,
    /// Slices a bulk read returned ahead of their use, by region, line and
    /// cell offset. They live for one window fetch.
    ahead: std::collections::HashMap<(SliceRegion, u32, u32), PrefetchedSlice>,
    ahead_bytes: usize,
}

/// Per-slice limits every capture read uses. A bulk read returns exactly the
/// slices single reads with these limits would, so continuations line up.
const SLICE_COLUMNS: u32 = 256;
const SLICE_TEXT_BYTES: u32 = 4096;
/// One bulk reply's size: a large pane's whole screen or a viewport of
/// history, well inside the service route's 1 MiB reply limit.
const BULK_REPLY_BYTES: u32 = 512 * 1024;
/// Read-ahead slices one fetch keeps before dropping them (they are re-read
/// on demand).
const BULK_RETAINED_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum SliceRegion {
    History,
    MainRows,
}

/// The lines a bulk history read returns after the one asked for.
#[derive(Clone, Copy)]
struct ReadAhead {
    descending: bool,
    lines: u32,
}

impl ReadAhead {
    /// Older lines, as scrolling up reads them.
    fn up(rows: usize) -> Self {
        Self {
            descending: true,
            lines: rows_u32(rows),
        }
    }

    /// Newer lines, as scrolling down or filling a viewport forward reads them.
    fn down(rows: usize) -> Self {
        Self {
            descending: false,
            lines: rows_u32(rows),
        }
    }
}

fn rows_u32(rows: usize) -> u32 {
    u32::try_from(rows.min(4096)).unwrap_or(4096)
}

struct PrefetchedSlice {
    /// JSON cells: [text, width, index into `styles`].
    encoded: Vec<u8>,
    styles: std::sync::Arc<[bmux_terminal_grid::StyleId]>,
    next_cell_offset: u64,
    end_kind: AttachState::HistoryEnd,
}

/// One decoded slice, its styles in the caller's palette.
struct ReadSlice {
    cells: Vec<bmux_terminal_grid::Cell>,
    next_cell_offset: u64,
    end_kind: AttachState::HistoryEnd,
}

type SliceBudgets<'b> = (
    &'b mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    &'b mut usize,
    &'b mut usize,
);

impl<'a, C: bmux_plugin_sdk::TypedDispatchClient> CaptureReadCache<'a, C> {
    fn new(client: &'a mut C, bulk: Option<bool>) -> Self {
        Self {
            client,
            replies: Vec::new(),
            remaining: 256 * 1024,
            bulk,
            history_ahead: ReadAhead::up(1),
            ahead: std::collections::HashMap::new(),
            ahead_bytes: 0,
        }
    }

    /// Single-slice reads only, as the tail helpers tests use read.
    #[cfg(test)]
    fn single_slices(client: &'a mut C) -> Self {
        Self::new(client, Some(false))
    }

    /// The slice of `region` line `position.1` at cell `position.2`. Served
    /// from an earlier bulk read when one returned it; otherwise read in bulk
    /// (with what follows it), or alone from a server without bulk reads.
    /// `requests` counts service requests, not slices.
    async fn read_slice(
        &mut self,
        session: Uuid,
        capture: &AttachState::HistoryCaptureV1,
        position: (SliceRegion, u32, u32),
        budgets: SliceBudgets<'_>,
    ) -> ClientResult<ReadSlice> {
        let (styles, budget, requests) = budgets;
        if let Some(slice) = self.ahead.get(&position) {
            return decode_prefetched(slice, budget);
        }
        let (region, line, offset) = position;
        *requests = requests
            .checked_sub(1)
            .ok_or_else(|| history_decode_error(&"capture request limit"))?;
        if self.bulk != Some(false) {
            let (descending, lines) = match region {
                SliceRegion::History => (self.history_ahead.descending, self.history_ahead.lines),
                SliceRegion::MainRows => (false, u32::from(capture.height).saturating_sub(line)),
            };
            let reply = CaptureSlices::client::read_capture_slices(
                &mut *self.client,
                session,
                capture.pin.pane_id,
                capture.pin.pin_id,
                capture.capture_id,
                match region {
                    SliceRegion::History => CaptureSlices::CaptureRegion::History,
                    SliceRegion::MainRows => CaptureSlices::CaptureRegion::MainRows,
                },
                line,
                offset,
                descending,
                lines.max(1),
                SLICE_COLUMNS,
                SLICE_TEXT_BYTES,
                BULK_REPLY_BYTES,
            )
            .await;
            match reply {
                Ok(Ok(reply)) => {
                    self.bulk = Some(true);
                    self.admit_bulk(region, reply, styles, budget)?;
                    let slice = self.ahead.get(&position).ok_or_else(|| {
                        history_decode_error(&"bulk read skipped its first slice")
                    })?;
                    return decode_prefetched(slice, budget);
                }
                Ok(Err(error)) => return Err(history_fetch_failed(&format!("{error:?}"))),
                Err(error) if absent_provider(&error, "attach-capture-slices-v1") => {
                    self.bulk = Some(false);
                }
                Err(error) => return Err(history_fetch_failed(&error)),
            }
        }
        let reply = match region {
            SliceRegion::History => {
                AttachState::client::attach_history_slice_v1(
                    self,
                    session,
                    capture.pin.pane_id,
                    capture.pin.pin_id,
                    capture.capture_id,
                    line,
                    offset,
                    SLICE_COLUMNS,
                    SLICE_TEXT_BYTES,
                )
                .await
            }
            SliceRegion::MainRows => {
                AttachState::client::attach_main_row_slice_v1(
                    self,
                    session,
                    capture.pin.pane_id,
                    capture.pin.pin_id,
                    capture.capture_id,
                    line,
                    offset,
                    SLICE_COLUMNS,
                    SLICE_TEXT_BYTES,
                )
                .await
            }
        }
        .map_err(|error| history_fetch_failed(&error))?
        .map_err(|error| history_fetch_failed(&format!("{error:?}")))?;
        // Bound the complete JSON input before deserializing. Each cell is then
        // admitted individually; do not deserialize an unbounded Vec first.
        if reply.encoded.len() > 128 * 1024 {
            return Err(history_decode_error(&"oversized history reply"));
        }
        Ok(ReadSlice {
            cells: decode_history_cells(&reply.encoded, styles, budget)?,
            next_cell_offset: reply.next_cell_offset,
            end_kind: reply.end_kind,
        })
    }

    /// Keep a bulk reply's slices for this fetch, its styles interned into the
    /// caller's palette (new entries are charged as single reads charge them).
    fn admit_bulk(
        &mut self,
        region: SliceRegion,
        reply: CaptureSlices::CaptureSlices,
        styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
        budget: &mut usize,
    ) -> ClientResult<()> {
        let table: Vec<bmux_terminal_grid::Style> =
            serde_json::from_slice(&reply.styles).map_err(|error| history_decode_error(&error))?;
        let mut ids = Vec::new();
        ids.try_reserve_exact(table.len())
            .map_err(|error| history_decode_error(&error))?;
        for style in table {
            let index = if let Some(index) = styles.iter().position(|entry| *entry == style) {
                index
            } else {
                *budget = budget
                    .checked_sub(std::mem::size_of::<bmux_terminal_grid::Style>())
                    .ok_or_else(|| history_decode_error(&"history budget exhausted"))?;
                let palette = std::sync::Arc::make_mut(styles);
                palette
                    .try_reserve_exact(1)
                    .map_err(|error| history_decode_error(&error))?;
                palette.push(style);
                palette.len() - 1
            };
            ids.push(bmux_terminal_grid::StyleId(
                u32::try_from(index).map_err(|error| history_decode_error(&error))?,
            ));
        }
        let ids: std::sync::Arc<[bmux_terminal_grid::StyleId]> = ids.into();
        let bytes = reply
            .slices
            .iter()
            .map(|slice| slice.encoded.len())
            .sum::<usize>();
        if self.ahead_bytes.saturating_add(bytes) > BULK_RETAINED_BYTES {
            self.ahead.clear();
            self.ahead_bytes = 0;
        }
        self.ahead_bytes += bytes;
        for slice in reply.slices {
            if slice.encoded.len() > 128 * 1024 {
                return Err(history_decode_error(&"oversized history reply"));
            }
            self.ahead.insert(
                (region, slice.line_index, slice.cell_offset),
                PrefetchedSlice {
                    encoded: slice.encoded,
                    styles: std::sync::Arc::clone(&ids),
                    next_cell_offset: slice.next_cell_offset,
                    end_kind: slice.end_kind,
                },
            );
        }
        Ok(())
    }
}

/// Decode one read-ahead slice; each cell is admitted as single reads admit it.
fn decode_prefetched(slice: &PrefetchedSlice, budget: &mut usize) -> ClientResult<ReadSlice> {
    use serde::de::{Error, SeqAccess, Visitor};
    struct Cells<'a> {
        styles: &'a [bmux_terminal_grid::StyleId],
        remaining: &'a mut usize,
    }
    impl<'de> Visitor<'de> for Cells<'_> {
        type Value = Vec<bmux_terminal_grid::Cell>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("bounded indexed history cells")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            use bmux_terminal_grid::Cell;
            let mut cells = Vec::new();
            while let Some((text, width, style)) = seq.next_element::<(String, u8, u32)>()? {
                if cells.len() >= 256 || !(1..=2).contains(&width) || text.len() > 4096 {
                    return Err(A::Error::custom("invalid history cell limits"));
                }
                let style = *self
                    .styles
                    .get(style as usize)
                    .ok_or_else(|| A::Error::custom("history cell style outside its table"))?;
                // Temporary and retained cell copies coexist during assembly.
                *self.remaining = self
                    .remaining
                    .checked_sub(2 * (std::mem::size_of::<Cell>() + text.len()))
                    .ok_or_else(|| A::Error::custom("history budget exhausted"))?;
                cells.try_reserve_exact(1).map_err(A::Error::custom)?;
                cells.push(Cell::new(text, style, width));
            }
            Ok(cells)
        }
    }
    let mut decoder = serde_json::Deserializer::from_slice(&slice.encoded);
    let cells = serde::Deserializer::deserialize_seq(
        &mut decoder,
        Cells {
            styles: &slice.styles,
            remaining: budget,
        },
    )
    .map_err(|error| history_decode_error(&error))?;
    decoder
        .end()
        .map_err(|error| history_decode_error(&error))?;
    Ok(ReadSlice {
        cells,
        next_cell_offset: slice.next_cell_offset,
        end_kind: slice.end_kind,
    })
}

impl<C: bmux_plugin_sdk::TypedDispatchClient> bmux_plugin_sdk::TypedDispatchClient
    for CaptureReadCache<'_, C>
{
    fn requires_service_contracts(&self) -> bool {
        self.client.requires_service_contracts()
    }

    async fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: bmux_ipc::InvokeServiceKind,
        interface: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>> {
        let cacheable = kind == bmux_ipc::InvokeServiceKind::Query
            && matches!(
                operation,
                "attach-history-slice-v1" | "attach-main-row-slice-v1"
            );
        if cacheable
            && let Some(entry) = self.replies.iter().find(|entry| {
                entry.capability == capability
                    && entry.interface == interface
                    && entry.operation == operation
                    && entry.payload == payload
            })
        {
            return Ok(entry.reply.clone());
        }
        let key = if cacheable && payload.len() <= self.remaining && self.replies.len() < 256 {
            Some(payload.clone())
        } else {
            None
        };
        let reply = self
            .client
            .invoke_service_raw(capability, kind, interface, operation, payload)
            .await?;
        if let Some(key) = key {
            let charge = key
                .len()
                .saturating_add(reply.len())
                .saturating_add(capability.len())
                .saturating_add(interface.len())
                .saturating_add(operation.len())
                .saturating_add(std::mem::size_of::<(
                    String,
                    String,
                    String,
                    Vec<u8>,
                    Vec<u8>,
                )>());
            if charge <= self.remaining && self.replies.try_reserve_exact(1).is_ok() {
                self.remaining -= charge;
                self.replies.push(CachedCaptureReply {
                    capability: capability.to_owned(),
                    interface: interface.to_owned(),
                    operation: operation.to_owned(),
                    payload: key,
                    reply: reply.clone(),
                });
            }
        }
        Ok(reply)
    }
}

#[cfg(test)]
pub async fn captured_history_window(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    pane_id: Uuid,
    pin: bmux_attach_pipeline::ScrollbackPin,
    offset: usize,
    rows: usize,
    projection: (
        usize,
        Option<bmux_attach_pipeline::CapturedHistoryAnchor>,
        isize,
    ),
) -> ClientResult<Option<bmux_attach_pipeline::PaneScrollbackWindow>> {
    Ok(
        match captured_history_window_outcome(
            client, session_id, pane_id, pin, offset, rows, projection,
        )
        .await?
        {
            CapturedWindowOutcome::Window(window) => Some(*window),
            CapturedWindowOutcome::Unavailable => None,
        },
    )
}

/// No transport capability: a cache miss suspends until the local probe is
/// dropped. The asynchronous worker remains responsible for admission and I/O.
struct ResidentOnly;
impl bmux_plugin_sdk::TypedDispatchClient for ResidentOnly {
    async fn invoke_service_raw(
        &mut self,
        _capability: &str,
        _kind: bmux_ipc::InvokeServiceKind,
        _interface: &str,
        _operation: &str,
        _payload: Vec<u8>,
    ) -> bmux_plugin_sdk::TypedDispatchClientResult<Vec<u8>> {
        std::future::pending().await
    }
}

struct CapturedImageCoverage {
    width: usize,
    anchors: Vec<bmux_attach_pipeline::CapturedHistoryAnchor>,
    images: Vec<bmux_attach_image_protocol::AttachPaneImage>,
    bytes: usize,
}

struct ResidentIndex {
    width: usize,
    first_line: u32,
    end_line: u32,
    content: bmux_terminal_grid::ContentProjection,
    bytes: usize,
}

#[derive(Default, Clone)]
pub struct CapturedHistoryCache {
    revision: std::sync::Arc<()>,
    indexed: Option<std::sync::Arc<ResidentIndex>>,
    image_coverage: std::collections::VecDeque<std::sync::Arc<CapturedImageCoverage>>,
    image_bytes: usize,
    identity: Option<(Uuid, Uuid, bmux_attach_pipeline::ScrollbackPin)>,
    decoded: CapturedLineCache,
    styles: std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    remaining: usize,
    tail_loaded: bool,
    /// Whether the server reads capture slices in bulk, once known.
    bulk: Option<bool>,
    history: std::sync::Arc<
        std::collections::BTreeMap<u32, std::sync::Arc<bmux_terminal_grid::HistoryLineAssembly>>,
    >,
}

impl CapturedHistoryCache {
    /// Conservative admission charge: decoded allocations are charged by the
    /// decoder; derived index allocations are measured after construction.
    pub fn retained_charge(&self) -> usize {
        (if let Some((_, _, pin)) = self.identity {
            resident_admission(pin).saturating_sub(self.remaining)
        } else {
            0
        })
        .saturating_add(self.image_bytes)
        .saturating_add(
            self.image_coverage
                .capacity()
                .saturating_mul(std::mem::size_of::<std::sync::Arc<CapturedImageCoverage>>()),
        )
        .saturating_add(self.indexed.as_ref().map_or(0, |index| index.bytes))
        .saturating_add(std::mem::size_of::<Self>())
    }

    /// Publish only against the exact snapshot used to start background work.
    /// An allocation identity avoids counter wrap and same-source reset ABA.
    pub fn publish_if_current(&mut self, original: &Self, mut updated: Self) -> bool {
        if self.identity != original.identity
            || !std::sync::Arc::ptr_eq(&self.revision, &original.revision)
        {
            return false;
        }
        updated.revision = std::sync::Arc::new(());
        *self = updated;
        true
    }

    fn changed(&mut self) {
        self.revision = std::sync::Arc::new(());
    }

    #[cfg(test)]
    pub fn matches_capture(
        &self,
        identity: (Uuid, Uuid, bmux_attach_pipeline::ScrollbackPin),
    ) -> bool {
        self.identity == Some(identity)
    }

    /// Index a bounded contiguous resident range around the requested anchor.
    /// Gaps remain explicit; partial residency never renumbers source identities.
    pub fn prepare_resident_index(&mut self, width: usize, line: u32) {
        if width == 0 {
            return;
        }
        let Some((_, _, pin)) = self.identity else {
            return;
        };
        let Some(meta) = pin.capture else {
            return;
        };
        let resident = |index: u32| {
            self.decoded
                .lines
                .get(&index)
                .or_else(|| self.history.get(&index))
        };
        if resident(line).is_none() {
            return;
        }
        let mut first = line;
        let mut end = line.saturating_add(1);
        // Metadata scans are bounded independently of cell and byte budgets.
        while line - first < 2048 && first > 0 && resident(first - 1).is_some() {
            first -= 1;
        }
        while end - line < 2048 && resident(end).is_some() {
            end += 1;
        }
        // Hydration may extend the range even when the requested anchor was
        // already indexed. Reuse only after checking actual resident coverage.
        if self.indexed.as_ref().is_some_and(|index| {
            index.width == width && index.first_line == first && index.end_line == end
        }) {
            return;
        }
        if let Some(index) = self.indexed.as_mut().and_then(std::sync::Arc::get_mut)
            && index.first_line == first
            && index.end_line == end
        {
            // Reflow the retained canonical source; changing presentation width
            // does not require cloning source cells again. prepare is atomic on
            // failure, so the old width remains usable until replacement succeeds.
            if index
                .content
                .prepare(
                    width,
                    bmux_terminal_grid::ContentBudget {
                        cells: 1_000_000,
                        bytes: 32 * 1024 * 1024,
                    },
                )
                .is_ok()
            {
                index.width = width;
                index.bytes = index.content.retained_bytes();
                self.changed();
            }
            return;
        }
        let mut lines = Vec::new();
        for index in first..end {
            let Some(line) = self
                .decoded
                .lines
                .get(&index)
                .or_else(|| self.history.get(&index))
            else {
                return;
            };
            let Some((cells, end)) = line.completed() else {
                return;
            };
            lines.push((cells, end == bmux_terminal_grid::HistorySliceEnd::Open));
        }
        let budget = bmux_terminal_grid::ContentBudget {
            cells: 1_000_000,
            bytes: 32 * 1024 * 1024,
        };
        let Ok(mut content) = bmux_terminal_grid::ContentProjection::from_lines(
            meta.identity.as_u128(),
            0,
            lines,
            first != 0,
            meta.truncated,
            budget,
        ) else {
            return;
        };
        if content.prepare(width, budget).is_ok() {
            self.indexed = Some(std::sync::Arc::new(ResidentIndex {
                width,
                first_line: first,
                end_line: end,
                bytes: content.retained_bytes(),
                content,
            }));
            self.changed();
        }
    }

    fn indexed_window(
        &self,
        offset: usize,
        rows: usize,
        projection: (
            usize,
            Option<bmux_attach_pipeline::CapturedHistoryAnchor>,
            isize,
        ),
    ) -> Option<bmux_attach_pipeline::PaneScrollbackWindow> {
        let (_, _, pin) = self.identity?;
        let resident = self.indexed.as_ref()?;
        let width = resident.width;
        let index = &resident.content;
        if width != projection.0 || rows == 0 || rows > 256 {
            return None;
        }
        let total = index.row_count()?;
        let requested_end = if let Some(anchor) = projection.1 {
            let bottom = index
                .resolve(bmux_terminal_grid::ContentAnchor {
                    capture: anchor.capture_id.as_u128(),
                    line: anchor.line_index.checked_sub(resident.first_line)? as usize,
                    column: anchor.column,
                })?
                .checked_add(1)?;
            if projection.2 >= 0 {
                bottom.saturating_sub(projection.2.unsigned_abs())
            } else {
                bottom.saturating_add(projection.2.unsigned_abs())
            }
        } else {
            // Numeric offsets use capture-time physical rows. Only a complete
            // index at that width can resolve them without guessing reflow or
            // treating a partial resident range as the full history.
            let capture = pin.capture?;
            if width != usize::from(capture.width)
                || resident.first_line != 0
                || self.decoded.end != Some(resident.end_line)
                || projection.2 != 0
            {
                return None;
            }
            total.checked_sub(offset)?
        };
        if requested_end < rows || requested_end > total {
            return None;
        }
        let end = requested_end;
        let content = index
            .window(
                end.saturating_sub(rows)..end,
                viewport_projection_bytes(rows, width),
            )
            .ok()?;
        let anchors = content
            .anchors
            .iter()
            .map(|anchor| {
                Some(bmux_attach_pipeline::CapturedHistoryAnchor {
                    capture_id: Uuid::from_u128(anchor.capture),
                    line_index: u32::try_from(anchor.line)
                        .ok()?
                        .checked_add(resident.first_line)?,
                    column: anchor.column,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let images = self.cached_images(width, &anchors)?;
        Some(bmux_attach_pipeline::PaneScrollbackWindow {
            images,
            projection_width: width,
            row_anchors: anchors,
            palette: bmux_terminal_grid::StylePalette::from_shared_styles(self.styles.clone()),
            scrollback_offset: offset,
            max_scrollback_offset: pin.max_scrollback_offset,
            total_scrolled_rows: pin.total_scrolled_rows,
            rows: content.rows,
        })
    }

    /// Poll the shared resolver using resident data only. Missing content yields
    /// immediately: this caller cannot send transport requests or await I/O.
    pub fn resident_window(
        &mut self,
        identity: (Uuid, Uuid, bmux_attach_pipeline::ScrollbackPin),
        offset: usize,
        rows: usize,
        projection: (
            usize,
            Option<bmux_attach_pipeline::CapturedHistoryAnchor>,
            isize,
        ),
    ) -> Option<bmux_attach_pipeline::PaneScrollbackWindow> {
        use switchy_async::future::FutureExt;
        if self.identity != Some(identity) {
            return None;
        }
        if let Some(window) = self.indexed_window(offset, rows, projection) {
            return Some(window);
        }
        if self.remaining < 4 * 1024 * 1024 {
            // Allocation pressure cannot invalidate an existing indexed view.
            // Only a miss needs the worker's admission/eviction path.
            return None;
        }
        // Probe against a copy-on-write transaction. A missing text/image
        // range must not leave partial assembly or uncharged metadata resident.
        let mut working = self.clone();
        let outcome = captured_history_window_cached(
            &mut ResidentOnly,
            identity,
            offset,
            rows,
            projection,
            &mut working,
        )
        .now_or_never();
        let Some(Ok(CapturedWindowOutcome::Window(mut window))) = outcome else {
            return None;
        };
        window.images = working.cached_images(projection.0, &window.row_anchors)?;
        if !std::sync::Arc::ptr_eq(&self.decoded.lines, &working.decoded.lines)
            || !std::sync::Arc::ptr_eq(&self.history, &working.history)
            || self.styles.len() != working.styles.len()
            || self.decoded.end != working.decoded.end
            || self.decoded.tail_resume != working.decoded.tail_resume
            || self.tail_loaded != working.tail_loaded
            || self.remaining != working.remaining
        {
            working.changed();
            *self = working;
        }
        Some(*window)
    }

    /// A cached empty response proves absence over every subrange. Nonempty
    /// image responses are reusable only at the exact origin and geometry.
    pub fn cached_images(
        &self,
        width: usize,
        anchors: &[bmux_attach_pipeline::CapturedHistoryAnchor],
    ) -> Option<Vec<bmux_attach_image_protocol::AttachPaneImage>> {
        if anchors.is_empty() {
            return None;
        }
        self.image_coverage
            .iter()
            .rev()
            .find_map(|entry| {
                if entry.width != width {
                    return None;
                }
                if entry.anchors == anchors {
                    return Some(entry.images.clone());
                }
                // Coverage is strictly source-ordered at admission. Locate the
                // viewport in logarithmic time instead of scanning the retained
                // range on every scroll; compare only the visible anchors.
                let first = anchors.first()?;
                let start = entry
                    .anchors
                    .binary_search_by_key(
                        &(first.capture_id, first.line_index, first.column),
                        |anchor| (anchor.capture_id, anchor.line_index, anchor.column),
                    )
                    .ok()?;
                if entry
                    .anchors
                    .get(start..start.checked_add(anchors.len())?)?
                    != anchors
                {
                    return None;
                }
                crate::runtime::attach::scrollback_cache::project_images(
                    &entry.images,
                    start,
                    anchors.len(),
                )
            })
            .or_else(|| self.has_empty_image_coverage(width, anchors).then(Vec::new))
    }

    fn has_empty_image_coverage(
        &self,
        width: usize,
        anchors: &[bmux_attach_pipeline::CapturedHistoryAnchor],
    ) -> bool {
        // Inspect coverage metadata only: admission must not clone image payloads
        // merely to discover that a range is not known-empty.
        if anchors.is_empty() {
            return false;
        }
        let mut remaining = anchors;
        while let Some(anchor) = remaining.first() {
            let covered = self.image_coverage.iter().rev().find_map(|entry| {
                if entry.width != width || !entry.images.is_empty() {
                    return None;
                }
                let start = entry
                    .anchors
                    .binary_search_by_key(
                        &(anchor.capture_id, anchor.line_index, anchor.column),
                        |candidate| (candidate.capture_id, candidate.line_index, candidate.column),
                    )
                    .ok()?;
                // Validate actual source anchors, not just endpoints: resident
                // coverage may contain gaps or have different reflow boundaries.
                Some(
                    entry.anchors[start..]
                        .iter()
                        .zip(remaining)
                        .take_while(|(cached, requested)| cached == requested)
                        .count(),
                )
            });
            let Some(count) = covered.filter(|count| *count > 0) else {
                return false;
            };
            remaining = &remaining[count..];
        }
        true
    }

    pub fn retain_images(
        &mut self,
        width: usize,
        anchors: &[bmux_attach_pipeline::CapturedHistoryAnchor],
        images: &[bmux_attach_image_protocol::AttachPaneImage],
    ) {
        const LIMIT: usize = 8 * 1024 * 1024;
        let bytes = images.iter().fold(
            std::mem::size_of_val(images)
                .saturating_add(std::mem::size_of_val(anchors))
                .saturating_add(std::mem::size_of::<CapturedImageCoverage>()),
            |bytes, image| bytes.saturating_add(image.raw_data.len()),
        );
        if bytes > LIMIT
            || anchors.is_empty()
            || anchors.windows(2).any(|pair| {
                pair[0].capture_id != pair[1].capture_id
                    || (pair[0].line_index, pair[0].column) >= (pair[1].line_index, pair[1].column)
            })
        {
            return;
        }
        if self.identity.is_some_and(|(_, _, pin)| {
            pin.capture.is_none_or(|capture| {
                anchors
                    .first()
                    .is_none_or(|anchor| anchor.capture_id != capture.identity)
            })
        }) {
            return;
        }
        // Captures are immutable. Known-empty coverage assembled from existing
        // ranges is already sufficient; admitting every overlapping viewport
        // would consume slots and evict useful distant coverage during scrolling.
        if images.is_empty() && self.has_empty_image_coverage(width, anchors) {
            return;
        }
        if let Some(index) = self
            .image_coverage
            .iter()
            .position(|entry| entry.width == width && entry.anchors == anchors)
        {
            if self.image_coverage[index].images == images {
                return;
            }
            // A refreshed range replaces its old projection rather than consuming
            // a second admission slot. Arc-owned worker snapshots keep their view.
            if let Some(old) = self.image_coverage.remove(index) {
                self.image_bytes -= old.bytes;
            }
        }
        while self.image_bytes.saturating_add(bytes) > LIMIT || self.image_coverage.len() >= 256 {
            if let Some(old) = self.image_coverage.pop_front() {
                self.image_bytes -= old.bytes;
            }
        }
        self.changed();
        self.image_bytes += bytes;
        self.image_coverage
            .push_back(std::sync::Arc::new(CapturedImageCoverage {
                width,
                anchors: anchors.to_vec(),
                images: images.to_vec(),
                bytes,
            }));
    }

    fn evict_distant(&mut self, center: u32) {
        let mut radius = 256_u32;
        loop {
            let range = center.saturating_sub(radius)..=center.saturating_add(radius);
            std::sync::Arc::make_mut(&mut self.decoded.lines)
                .retain(|line, _| range.contains(line));
            std::sync::Arc::make_mut(&mut self.history).retain(|line, _| range.contains(line));
            // Dropped prefix lines must remain reloadable; tail discovery cannot
            // claim complete residency after eviction.
            self.tail_loaded = false;
            self.decoded.tail_resume = None;
            self.decoded.end = None;
            let mut bytes = self
                .styles
                .capacity()
                .saturating_mul(std::mem::size_of::<bmux_terminal_grid::Style>());
            for line in self.decoded.lines.values().chain(self.history.values()) {
                bytes = bytes
                    .saturating_add(line.retained_bytes().saturating_mul(2))
                    .saturating_add(HISTORY_INDEX_ENTRY_BYTES);
            }
            self.remaining = self
                .identity
                .map_or(RESIDENT_HISTORY_BYTES, |(_, _, pin)| {
                    resident_admission(pin)
                })
                .saturating_sub(bytes);
            if self.remaining >= 4 * 1024 * 1024 || radius == 0 {
                break;
            }
            radius /= 2;
        }
        self.changed();
    }

    fn prepare(&mut self, session: Uuid, pane: Uuid, pin: bmux_attach_pipeline::ScrollbackPin) {
        let identity = (session, pane, pin);
        // One capture per attachment worker, with a retained allocation
        // allowance sized by its screen. Eviction is reconstructible and never
        // changes the pin.
        if self.identity != Some(identity) {
            *self = Self {
                identity: Some(identity),
                remaining: resident_admission(pin),
                ..Self::default()
            };
        }
    }
}

#[cfg(test)]
pub async fn captured_history_window_outcome(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session_id: Uuid,
    pane_id: Uuid,
    pin: bmux_attach_pipeline::ScrollbackPin,
    offset: usize,
    rows: usize,
    projection: (
        usize,
        Option<bmux_attach_pipeline::CapturedHistoryAnchor>,
        isize,
    ),
) -> ClientResult<CapturedWindowOutcome> {
    captured_history_window_cached(
        client,
        (session_id, pane_id, pin),
        offset,
        rows,
        projection,
        &mut CapturedHistoryCache::default(),
    )
    .await
}

pub async fn captured_history_window_cached(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    identity: (Uuid, Uuid, bmux_attach_pipeline::ScrollbackPin),
    offset: usize,
    rows: usize,
    projection: (
        usize,
        Option<bmux_attach_pipeline::CapturedHistoryAnchor>,
        isize,
    ),
    cache: &mut CapturedHistoryCache,
) -> ClientResult<CapturedWindowOutcome> {
    let mut reader = CaptureReadCache::new(client, cache.bulk);
    let outcome = captured_window(&mut reader, identity, offset, rows, projection, cache).await;
    cache.bulk = reader.bulk;
    outcome
}

#[allow(
    clippy::too_many_lines,
    reason = "bounded navigation and assembly share capture state"
)]
async fn captured_window(
    client: &mut CaptureReadCache<'_, impl bmux_plugin_sdk::TypedDispatchClient>,
    identity: (Uuid, Uuid, bmux_attach_pipeline::ScrollbackPin),
    offset: usize,
    rows: usize,
    projection: (
        usize,
        Option<bmux_attach_pipeline::CapturedHistoryAnchor>,
        isize,
    ),
    cache: &mut CapturedHistoryCache,
) -> ClientResult<CapturedWindowOutcome> {
    let (session_id, pane_id, pin) = identity;
    cache.prepare(session_id, pane_id, pin);
    if cache.remaining < 4 * 1024 * 1024 {
        let center = projection.1.map_or_else(
            || {
                pin.capture.map_or(0, |capture| {
                    u32::try_from(capture.lines).unwrap_or(u32::MAX)
                })
            },
            |anchor| anchor.line_index,
        );
        cache.evict_distant(center);
    }
    let decoded = &mut cache.decoded;
    let (width, mut bottom_anchor, local_delta) = projection;
    let mut local_skip = usize::try_from(local_delta).unwrap_or(0);
    let Some(meta) = pin.capture else {
        return Ok(CapturedWindowOutcome::Unavailable);
    };
    if rows == 0 || rows > 256 || meta.width == 0 || width == 0 || width > 4096 {
        return Ok(CapturedWindowOutcome::Unavailable);
    }
    let capture = AttachState::HistoryCaptureV1 {
        width: meta.width,
        height: meta.height,
        capture_id: meta.identity,
        history_line_count: meta.lines,
        history_truncated: meta.truncated,
        pin: AttachState::PaneScrollbackPin {
            pane_id,
            pin_id: pin.pin_id,
            total_scrolled_rows: pin.total_scrolled_rows,
            max_scrollback_offset: u32::try_from(pin.max_scrollback_offset).unwrap_or(u32::MAX),
            stream_end: pin.stream_end,
        },
    };
    if bottom_anchor.is_some_and(|anchor| {
        anchor.capture_id != meta.identity
            || u64::from(anchor.line_index) >= meta.lines + u64::from(meta.height)
    }) {
        return Ok(CapturedWindowOutcome::Unavailable);
    }
    let remaining = &mut cache.remaining;
    // Bound work per fetch by what the viewport and the captured screen can
    // need: a request per slice of every row (single-slice servers), twice.
    let slices_per_row = usize::from(meta.width)
        .max(width)
        .div_ceil(SLICE_COLUMNS as usize);
    let mut requests_left = 256 + 2 * (rows + usize::from(meta.height)) * slices_per_row;
    let mut allowance = ProjectionAllowance::for_viewport(rows, width);
    let styles = &mut cache.styles;
    if bottom_anchor.is_none() && offset < usize::from(meta.height) {
        // Assemble the captured screen once. Resolving subsequent viewport
        // lines reuses the assemblies and their palette instead of rescanning
        // and decoding every prefix for each logical line.
        let end = u32::try_from(meta.lines + u64::from(meta.height))
            .map_err(|error| history_decode_error(&error))?;
        if !cache.tail_loaded {
            decoded
                .resolve(
                    client,
                    session_id,
                    &capture,
                    end,
                    (remaining, styles, &mut requests_left),
                )
                .await?;
            cache.tail_loaded = true;
        }
        let mut skip = offset;
        for (index, line) in decoded.lines.iter().rev() {
            let count = line.projected_rows(usize::from(meta.width));
            if skip >= count {
                skip -= count;
                continue;
            }
            bottom_anchor = Some(bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: meta.identity,
                line_index: *index,
                column: line
                    .column_for_row(usize::from(meta.width), count - skip - 1)
                    .ok_or_else(|| history_decode_error(&"invalid tail entry"))?,
            });
            break;
        }
        if bottom_anchor.is_none() {
            return Ok(CapturedWindowOutcome::Unavailable);
        }
    }
    if local_delta < 0 {
        client.history_ahead = ReadAhead::down(rows);
        let Some(mut anchor) = bottom_anchor else {
            return Ok(CapturedWindowOutcome::Unavailable);
        };
        let mut advance = local_delta.unsigned_abs();
        let mut last_valid = None;
        loop {
            let Some(line) = decoded
                .resolve(
                    client,
                    session_id,
                    &capture,
                    anchor.line_index,
                    (remaining, styles, &mut requests_left),
                )
                .await?
            else {
                let Some(last) = last_valid else {
                    return Ok(CapturedWindowOutcome::Unavailable);
                };
                bottom_anchor = Some(last);
                break;
            };
            let row = line
                .row_for_column(width, anchor.column)
                .ok_or_else(|| history_decode_error(&"unavailable navigation anchor"))?;
            let available = line.projected_rows(width).saturating_sub(row + 1);
            if advance <= available {
                anchor.column = line
                    .column_for_row(width, row + advance)
                    .ok_or_else(|| history_decode_error(&"unavailable navigation destination"))?;
                bottom_anchor = Some(anchor);
                break;
            }
            anchor.column = line
                .column_for_row(width, row + available)
                .ok_or_else(|| history_decode_error(&"unavailable final capture row"))?;
            last_valid = Some(anchor);
            advance -= available + 1;
            let Some(next) = anchor
                .line_index
                .checked_add(1)
                .filter(|index| u64::from(*index) < meta.lines + u64::from(meta.height))
            else {
                bottom_anchor = last_valid;
                break;
            };
            anchor.line_index = next;
            anchor.column = 0;
        }
    }
    let scan_end = bottom_anchor.map_or(meta.lines, |anchor| u64::from(anchor.line_index) + 1);
    let mut skip = if bottom_anchor.is_some() {
        0
    } else {
        offset - usize::from(meta.height)
    };
    let mut selected = Vec::new();
    let mut anchors = Vec::new();
    anchors
        .try_reserve_exact(rows)
        .map_err(|error| history_decode_error(&error))?;
    selected
        .try_reserve_exact(rows)
        .map_err(|error| history_decode_error(&error))?;
    // Bound scanning independently of bytes (empty lines still cost requests).
    let mut reached_oldest = false;
    client.history_ahead = ReadAhead::up(rows);
    // The newest line this scan projects from and the row its selection ends
    // at: rows below it continue the window if the oldest boundary is reached.
    let mut bottom = None;
    for index in (0..scan_end).rev().take(256) {
        reached_oldest = index == 0;
        let index = u32::try_from(index).map_err(|error| history_decode_error(&error))?;
        let mut line = if bottom_anchor.is_some() {
            let Some(line) = decoded
                .resolve(
                    client,
                    session_id,
                    &capture,
                    index,
                    (remaining, styles, &mut requests_left),
                )
                .await?
            else {
                return Ok(CapturedWindowOutcome::Unavailable);
            };
            line
        } else if let Some(line) = cache.history.get(&index) {
            std::sync::Arc::clone(line)
        } else {
            let line = std::sync::Arc::new(
                fetch_captured_history_line(
                    client,
                    session_id,
                    &capture,
                    index,
                    remaining,
                    styles,
                    &mut requests_left,
                )
                .await?,
            );
            *remaining = remaining
                .checked_sub(HISTORY_INDEX_ENTRY_BYTES)
                .ok_or_else(|| history_decode_error(&"history cache metadata budget"))?;
            std::sync::Arc::make_mut(&mut cache.history)
                .insert(index, std::sync::Arc::clone(&line));
            line
        };
        let count = line.projected_rows(usize::from(meta.width));
        if skip >= count {
            skip -= count;
            continue;
        }
        // Resolve a pending prefix through the same complete line used on refresh.
        // Its last captured row remains the boundary, not the appended main tail.
        let pending_column = if bottom_anchor.is_none()
            && matches!(
                line.completed(),
                Some((_, bmux_terminal_grid::HistorySliceEnd::Open))
            ) {
            let column = line
                .column_for_row(usize::from(meta.width), count - skip - 1)
                .ok_or_else(|| history_decode_error(&"unavailable pending boundary"))?;
            line = decoded
                .resolve(
                    client,
                    session_id,
                    &capture,
                    index,
                    (remaining, styles, &mut requests_left),
                )
                .await?
                .ok_or_else(|| history_decode_error(&"unavailable joined pending line"))?;
            Some(column)
        } else {
            None
        };
        // Offset remains in capture rows. Resolve the exclusive lower boundary
        // through content coordinates before selecting locally projected rows.
        let end = if let Some(column) = pending_column {
            line.row_for_column(width, column)
                .ok_or_else(|| history_decode_error(&"unavailable joined boundary"))?
                + 1
        } else if let Some(anchor) = bottom_anchor.filter(|anchor| anchor.line_index == index) {
            line.row_for_column(width, anchor.column)
                .ok_or_else(|| history_decode_error(&"unavailable viewport anchor"))?
                + 1
        } else if skip == 0 {
            line.projected_rows(width)
        } else {
            let column = line
                .column_for_row(usize::from(meta.width), count - skip)
                .ok_or_else(|| history_decode_error(&"unavailable capture boundary"))?;
            line.row_for_column(width, column)
                .ok_or_else(|| history_decode_error(&"unavailable projection boundary"))?
        };
        let skipped = local_skip.min(end);
        local_skip -= skipped;
        let end = end - skipped;
        let start = end.saturating_sub(rows - selected.len());
        if bottom.is_none() {
            bottom = Some((index, end, std::sync::Arc::clone(&line)));
        }
        let projected = project_captured_range(&line, width, start..end, &mut allowance)?;
        for row in (start..end).rev() {
            let column = line
                .column_for_row(width, row)
                .ok_or_else(|| history_decode_error(&"unavailable logical row origin"))?;
            anchors.push(bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: meta.identity,
                line_index: index,
                column,
            });
        }
        selected.extend(projected.into_iter().rev());
        skip = 0;
        if selected.len() == rows {
            break;
        }
    }
    let mut resolved_offset = offset;
    if selected.len() != rows && reached_oldest {
        // A boundary is a navigation result, not a missing capture. Resolve
        // the oldest viewport forward so a taller projection cannot request
        // rows before the beginning of the capture. What the scan selected is
        // already the top of that viewport: keep it and continue below it,
        // projecting each row once.
        let deficit = rows - selected.len();
        resolved_offset = offset.saturating_sub(deficit.saturating_add(local_skip));
        selected.reverse();
        anchors.reverse();
        client.history_ahead = ReadAhead::down(rows);
        let (mut index, mut first_row, mut held) = match bottom {
            Some((index, end, line)) => (index, end, Some(line)),
            None => (0, 0, None),
        };
        while selected.len() < rows {
            let line = if let Some(line) = held.take() {
                line
            } else if u64::from(index) < meta.lines + u64::from(meta.height) {
                let Some(line) = decoded
                    .resolve(
                        client,
                        session_id,
                        &capture,
                        index,
                        (remaining, styles, &mut requests_left),
                    )
                    .await?
                else {
                    break;
                };
                line
            } else {
                break;
            };
            let end = line
                .projected_rows(width)
                .min(first_row + (rows - selected.len()));
            if first_row < end {
                let projected =
                    project_captured_range(&line, width, first_row..end, &mut allowance)?;
                for row in first_row..end {
                    anchors.push(bmux_attach_pipeline::CapturedHistoryAnchor {
                        capture_id: meta.identity,
                        line_index: index,
                        column: line
                            .column_for_row(width, row)
                            .ok_or_else(|| history_decode_error(&"invalid boundary row"))?,
                    });
                }
                selected.extend(projected);
            }
            first_row = 0;
            index += 1;
        }
        // A capture shorter than the viewport is valid; only actual source
        // rows have anchors. Display padding is not fabricated source content.
        selected.reverse();
        anchors.reverse();
    }
    if selected.len() != rows && !reached_oldest {
        return Ok(CapturedWindowOutcome::Unavailable);
    }
    selected.reverse();
    anchors.reverse();
    Ok(CapturedWindowOutcome::Window(Box::new(
        bmux_attach_pipeline::PaneScrollbackWindow {
            images: Vec::new(),
            projection_width: width,
            row_anchors: anchors,
            palette: bmux_terminal_grid::StylePalette::from_shared_styles(styles.clone()),
            rows: selected,
            scrollback_offset: resolved_offset,
            max_scrollback_offset: if reached_oldest {
                resolved_offset
            } else {
                pin.max_scrollback_offset
            },
            total_scrolled_rows: pin.total_scrolled_rows,
        },
    )))
}

/// Project captured tail lines without resizing the replica.
/// The first logical line includes any pending prefix from the same capture.
#[cfg(test)]
#[allow(
    clippy::too_many_lines,
    reason = "test reference assembly keeps fetch, join and projection in one ordered pass"
)]
pub async fn captured_tail_window(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session: Uuid,
    pane: Uuid,
    pin: bmux_attach_pipeline::ScrollbackPin,
    offset: usize,
    rows: usize,
    width: usize,
) -> ClientResult<Option<bmux_attach_pipeline::PaneScrollbackWindow>> {
    use bmux_terminal_grid::{HistoryLineAssembly, HistorySlice, HistorySliceEnd};
    let Some(meta) = pin.capture else {
        return Ok(None);
    };
    if width == 0
        || width > 4096
        || rows == 0
        || rows > 256
        || offset >= usize::from(meta.height)
        || usize::from(meta.height).saturating_sub(offset) > 256
    {
        return Ok(None);
    }
    let capture = AttachState::HistoryCaptureV1 {
        width: meta.width,
        height: meta.height,
        capture_id: meta.identity,
        history_line_count: meta.lines,
        history_truncated: meta.truncated,
        pin: AttachState::PaneScrollbackPin {
            pane_id: pane,
            pin_id: pin.pin_id,
            total_scrolled_rows: pin.total_scrolled_rows,
            max_scrollback_offset: u32::try_from(pin.max_scrollback_offset).unwrap_or(u32::MAX),
            stream_end: pin.stream_end,
        },
    };
    let client = &mut CaptureReadCache::single_slices(client);
    let mut budget = 2 * 1024 * 1024;
    let mut styles = std::sync::Arc::new(Vec::new());
    let mut output = Vec::new();
    let end_row = usize::from(meta.height) - offset;
    // Fetch forward so a row is never mistaken for a logical-line start.
    // The pending-history prefix is fetched under the same pin before row zero.
    let mut requests_left = 512_usize;
    let mut line = captured_tail_prefix(
        client,
        session,
        pane,
        pin,
        &mut budget,
        &mut styles,
        &mut requests_left,
    )
    .await?;
    let mut line_index = 0;
    for row in 0..end_row {
        let mut source_offset = 0_u32;
        loop {
            let reply = client
                .read_slice(
                    session,
                    &capture,
                    (
                        SliceRegion::MainRows,
                        u32::try_from(row).map_err(|error| history_decode_error(&error))?,
                        source_offset,
                    ),
                    (&mut styles, &mut budget, &mut requests_left),
                )
                .await?;
            let (next_cell_offset, end_kind) = (reply.next_cell_offset, reply.end_kind);
            let cells =
                decode_tail_slice(reply, source_offset, meta.width, &mut styles, &mut budget)?;
            let next = tail_next_column(line.next_offset(), &cells)?;
            let end = if matches!(end_kind, AttachState::HistoryEnd::HardBreak) {
                HistorySliceEnd::HardBreak
            } else if row + 1 == end_row && matches!(end_kind, AttachState::HistoryEnd::Open) {
                HistorySliceEnd::Open
            } else {
                HistorySliceEnd::Continue
            };
            line.append(
                meta.identity.as_u128(),
                line_index,
                line.next_offset(),
                &HistorySlice {
                    cells: std::borrow::Cow::Borrowed(&cells),
                    next_cell_offset: next,
                    end,
                },
            )
            .map_err(|error| history_decode_error(&format!("{error:?}")))?;
            source_offset =
                u32::try_from(next_cell_offset).map_err(|error| history_decode_error(&error))?;
            if !matches!(end_kind, AttachState::HistoryEnd::Continue) {
                break;
            }
        }
        if line.completed().is_some() {
            append_tail_projection(&line, width, rows, &mut output)?;
            line_index = row + 1;
            line = HistoryLineAssembly::new(meta.identity.as_u128(), line_index, budget, false);
        }
    }
    if output.len() != rows {
        return Ok(None);
    }
    Ok(Some(bmux_attach_pipeline::PaneScrollbackWindow {
        images: Vec::new(),
        projection_width: width,
        row_anchors: Vec::new(),
        palette: bmux_terminal_grid::StylePalette::from_shared_styles(styles),
        rows: output,
        scrollback_offset: offset,
        max_scrollback_offset: pin.max_scrollback_offset,
        total_scrolled_rows: pin.total_scrolled_rows,
    }))
}

/// Convert a main-screen capture row into a capture-wide logical anchor.
#[cfg(test)]
async fn resolve_tail_entry(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session: Uuid,
    capture: &AttachState::HistoryCaptureV1,
    offset: usize,
    budget: &mut usize,
    styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    requests: &mut usize,
) -> ClientResult<Option<bmux_attach_pipeline::CapturedHistoryAnchor>> {
    use bmux_terminal_grid::HistorySliceEnd;
    let client = &mut CaptureReadCache::single_slices(client);
    let mut index =
        u32::try_from(capture.history_line_count).map_err(|error| history_decode_error(&error))?;
    let mut prefix_columns = 0;
    if index > 0 {
        let last = fetch_captured_history_line(
            client,
            session,
            capture,
            index - 1,
            budget,
            styles,
            requests,
        )
        .await?;
        if matches!(last.completed(), Some((_, HistorySliceEnd::Open))) {
            index -= 1;
            prefix_columns = last.next_offset();
        }
    }
    let target = usize::from(capture.height)
        .checked_sub(offset + 1)
        .ok_or_else(|| history_decode_error(&"invalid tail entry"))?;
    for row in 0..=target {
        if row == target {
            return Ok(Some(bmux_attach_pipeline::CapturedHistoryAnchor {
                capture_id: capture.capture_id,
                line_index: index,
                column: prefix_columns,
            }));
        }
        let mut cell_offset = 0;
        let end = loop {
            let reply = client
                .read_slice(
                    session,
                    capture,
                    (
                        SliceRegion::MainRows,
                        u32::try_from(row).map_err(|error| history_decode_error(&error))?,
                        cell_offset,
                    ),
                    (styles, budget, requests),
                )
                .await?;
            let (next_cell_offset, end_kind) = (reply.next_cell_offset, reply.end_kind);
            // Validate every slice, even though entry only needs row boundaries.
            decode_tail_slice(reply, cell_offset, capture.width, styles, budget)?;
            cell_offset =
                u32::try_from(next_cell_offset).map_err(|error| history_decode_error(&error))?;
            if !matches!(end_kind, AttachState::HistoryEnd::Continue) {
                break end_kind;
            }
        };
        if matches!(end, AttachState::HistoryEnd::HardBreak) {
            index = index
                .checked_add(1)
                .ok_or_else(|| history_decode_error(&"tail index overflow"))?;
            prefix_columns = 0;
        } else {
            prefix_columns = prefix_columns
                .checked_add(usize::from(capture.width))
                .ok_or_else(|| history_decode_error(&"entry column overflow"))?;
        }
    }
    Ok(None)
}

// Conservative per-entry tree-node allowance, including sparsely occupied nodes.
const HISTORY_INDEX_ENTRY_BYTES: usize = 256;

#[derive(Default, Clone)]
struct CapturedLineCache {
    /// First logical index beyond the immutable captured screen.
    end: Option<u32>,
    /// Resume only at a completed logical-line boundary. Cancelled partial
    /// assembly never advances this cursor.
    tail_resume: Option<(u16, usize)>,
    lines: std::sync::Arc<
        std::collections::BTreeMap<u32, std::sync::Arc<bmux_terminal_grid::HistoryLineAssembly>>,
    >,
}

impl CapturedLineCache {
    async fn resolve(
        &mut self,
        client: &mut CaptureReadCache<'_, impl bmux_plugin_sdk::TypedDispatchClient>,
        session: Uuid,
        capture: &AttachState::HistoryCaptureV1,
        index: u32,
        budgets: (
            &mut usize,
            &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
            &mut usize,
        ),
    ) -> ClientResult<Option<std::sync::Arc<bmux_terminal_grid::HistoryLineAssembly>>> {
        if self.end.is_some_and(|end| index >= end) {
            return Ok(None);
        }
        if let Some(line) = self.lines.get(&index) {
            return Ok(Some(std::sync::Arc::clone(line)));
        }
        let (remaining, styles, requests) = budgets;
        // Admission is byte-budgeted below, including line metadata. A fixed
        // entry count rejects cheap short lines despite ample memory headroom.
        let charge = std::mem::size_of::<bmux_terminal_grid::HistoryLineAssembly>()
            + HISTORY_INDEX_ENTRY_BYTES;
        *remaining = remaining
            .checked_sub(charge)
            .ok_or_else(|| history_decode_error(&"decoded line metadata budget"))?;
        let Some(line) = fetch_captured_content_line(
            client,
            session,
            capture,
            index,
            (remaining, styles, requests),
            self,
        )
        .await?
        else {
            // The scan reached the end of this immutable capture. Remember the
            // exact boundary, not the potentially distant requested index.
            self.end = self
                .lines
                .last_key_value()
                .map(|(key, _)| key.saturating_add(1));
            return Ok(None);
        };
        std::sync::Arc::make_mut(&mut self.lines)
            .entry(index)
            .or_insert_with(|| std::sync::Arc::clone(&line));
        Ok(Some(line))
    }
}

/// Resolve a capture-wide logical index, including the pending history/main join.
#[allow(
    clippy::too_many_lines,
    reason = "ordered prefix and paginated main-row assembly share capture identity and mutable admission budgets"
)]
async fn fetch_captured_content_line(
    client: &mut CaptureReadCache<'_, impl bmux_plugin_sdk::TypedDispatchClient>,
    session: Uuid,
    capture: &AttachState::HistoryCaptureV1,
    index: u32,
    budgets: (
        &mut usize,
        &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
        &mut usize,
    ),
    cache: &mut CapturedLineCache,
) -> ClientResult<Option<std::sync::Arc<bmux_terminal_grid::HistoryLineAssembly>>> {
    use bmux_terminal_grid::{HistoryLineAssembly, HistorySlice, HistorySliceEnd};
    let CapturedLineCache {
        lines, tail_resume, ..
    } = cache;
    let (budget, styles, requests) = budgets;
    let mut logical = usize::try_from(capture.history_line_count)
        .map_err(|error| history_decode_error(&error))?;
    let mut prefix = None;
    let resume = tail_resume.filter(|(_, logical)| index as usize >= *logical);
    if let Some((_, next_logical)) = resume {
        logical = next_logical;
    }
    if resume.is_none() && logical > 0 {
        let last = u32::try_from(logical - 1).map_err(|error| history_decode_error(&error))?;
        if index < last {
            return fetch_captured_history_line(
                client, session, capture, index, budget, styles, requests,
            )
            .await
            .map(|line| Some(std::sync::Arc::new(line)));
        }
        let history =
            fetch_captured_history_line(client, session, capture, last, budget, styles, requests)
                .await?;
        if matches!(history.completed(), Some((_, HistorySliceEnd::Open))) {
            logical -= 1;
            prefix = Some(history);
        } else if index == last {
            return Ok(Some(std::sync::Arc::new(history)));
        }
    }
    let mut line = HistoryLineAssembly::new(
        capture.capture_id.as_u128(),
        logical,
        *budget,
        capture.history_truncated && logical == 0,
    );
    if let Some(prefix) = prefix {
        let (cells, _) = prefix
            .completed()
            .ok_or_else(|| history_decode_error(&"unfinished prefix"))?;
        line.append(
            capture.capture_id.as_u128(),
            logical,
            0,
            &HistorySlice {
                cells: std::borrow::Cow::Borrowed(cells),
                next_cell_offset: prefix.next_offset(),
                end: HistorySliceEnd::Continue,
            },
        )
        .map_err(|error| history_decode_error(&format!("{error:?}")))?;
    }
    line.retain_trailing_cells();
    for row in resume.map_or(0, |(row, _)| row)..capture.height {
        let mut offset = 0;
        loop {
            let reply = client
                .read_slice(
                    session,
                    capture,
                    (SliceRegion::MainRows, u32::from(row), offset),
                    (styles, budget, requests),
                )
                .await?;
            let (next_cell_offset, end_kind) = (reply.next_cell_offset, reply.end_kind);
            let mut cells = decode_tail_slice(reply, offset, capture.width, styles, budget)?;
            if offset == 0
                && next_cell_offset == 0
                && cells.is_empty()
                && matches!(end_kind, AttachState::HistoryEnd::HardBreak)
            {
                pad_wrapped_tail(&mut cells, 1, budget, styles)?;
            }
            line.retain_trailing_cells();
            let end = match end_kind {
                AttachState::HistoryEnd::HardBreak => HistorySliceEnd::HardBreak,
                AttachState::HistoryEnd::Open if row + 1 == capture.height => HistorySliceEnd::Open,
                _ => HistorySliceEnd::Continue,
            };
            line.append(
                capture.capture_id.as_u128(),
                logical,
                line.next_offset(),
                &HistorySlice {
                    cells: std::borrow::Cow::Borrowed(&cells),
                    next_cell_offset: tail_next_column(line.next_offset(), &cells)?,
                    end,
                },
            )
            .map_err(|error| history_decode_error(&format!("{error:?}")))?;
            offset =
                u32::try_from(next_cell_offset).map_err(|error| history_decode_error(&error))?;
            if !matches!(end_kind, AttachState::HistoryEnd::Continue) {
                break;
            }
        }
        if line.completed().is_some() {
            let key = u32::try_from(logical).map_err(|error| history_decode_error(&error))?;
            if let Some(cached) = lines.get(&key) {
                *tail_resume = Some((row + 1, logical + 1));
                if logical == index as usize {
                    return Ok(Some(std::sync::Arc::clone(cached)));
                }
                logical += 1;
                line =
                    HistoryLineAssembly::new(capture.capture_id.as_u128(), logical, *budget, false);
                continue;
            }
            let charge = std::mem::size_of::<HistoryLineAssembly>() + HISTORY_INDEX_ENTRY_BYTES;
            *budget = budget
                .checked_sub(charge)
                .ok_or_else(|| history_decode_error(&"decoded line metadata budget"))?;
            let completed = std::sync::Arc::new(line);
            std::sync::Arc::make_mut(lines).insert(key, std::sync::Arc::clone(&completed));
            *tail_resume = Some((row + 1, logical + 1));
            if logical == index as usize {
                return Ok(Some(completed));
            }
            logical += 1;
            line = HistoryLineAssembly::new(capture.capture_id.as_u128(), logical, *budget, false);
        }
    }
    Ok(None)
}

fn tail_next_column(offset: usize, cells: &[bmux_terminal_grid::Cell]) -> ClientResult<usize> {
    cells
        .iter()
        .try_fold(offset, |offset, cell| {
            offset.checked_add(usize::from(cell.width()))
        })
        .ok_or_else(|| history_decode_error(&"tail column overflow"))
}

#[cfg(test)]
async fn captured_tail_prefix(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session: Uuid,
    pane: Uuid,
    pin: bmux_attach_pipeline::ScrollbackPin,
    budget: &mut usize,
    styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    requests_left: &mut usize,
) -> ClientResult<bmux_terminal_grid::HistoryLineAssembly> {
    use bmux_terminal_grid::{HistoryLineAssembly, HistorySlice, HistorySliceEnd};
    let meta = pin
        .capture
        .ok_or_else(|| history_decode_error(&"missing capture"))?;
    let mut line = HistoryLineAssembly::new(
        meta.identity.as_u128(),
        0,
        *budget,
        meta.truncated && meta.lines == 0,
    );
    if meta.lines == 0 {
        return Ok(line);
    }
    let capture = AttachState::HistoryCaptureV1 {
        width: meta.width,
        height: meta.height,
        capture_id: meta.identity,
        history_line_count: meta.lines,
        history_truncated: meta.truncated,
        pin: AttachState::PaneScrollbackPin {
            pane_id: pane,
            pin_id: pin.pin_id,
            total_scrolled_rows: pin.total_scrolled_rows,
            max_scrollback_offset: u32::try_from(pin.max_scrollback_offset).unwrap_or(u32::MAX),
            stream_end: pin.stream_end,
        },
    };
    let index = u32::try_from(meta.lines - 1).map_err(|error| history_decode_error(&error))?;
    let prefix = fetch_captured_history_line(
        &mut CaptureReadCache::single_slices(client),
        session,
        &capture,
        index,
        budget,
        styles,
        requests_left,
    )
    .await?;
    if let Some((cells, HistorySliceEnd::Open)) = prefix.completed() {
        // Reopen only the pending prefix, never a completed hard-ended history line.
        line = HistoryLineAssembly::new(
            meta.identity.as_u128(),
            0,
            *budget,
            meta.truncated && index == 0,
        );
        line.append(
            meta.identity.as_u128(),
            0,
            0,
            &HistorySlice {
                cells: std::borrow::Cow::Borrowed(cells),
                next_cell_offset: prefix.next_offset(),
                end: HistorySliceEnd::Continue,
            },
        )
        .map_err(|error| history_decode_error(&format!("{error:?}")))?;
    }
    Ok(line)
}

#[cfg(test)]
fn append_tail_projection(
    line: &bmux_terminal_grid::HistoryLineAssembly,
    width: usize,
    rows: usize,
    output: &mut Vec<bmux_terminal_grid::PhysicalRow>,
) -> ClientResult<()> {
    let count = line.projected_rows(width);
    let projected = project_captured_range(
        line,
        width,
        count.saturating_sub(rows)..count,
        &mut ProjectionAllowance::for_viewport(rows, width),
    )?;
    output
        .try_reserve_exact(projected.len())
        .map_err(|error| history_decode_error(&error))?;
    output.extend(projected);
    if output.len() > rows {
        output.drain(..output.len() - rows);
    }
    Ok(())
}

/// What one window's projection may materialize. Its cells are bounded by the
/// viewport itself (rows and width are both capped), so a correct selection
/// never exhausts them; only grapheme text is unbounded per cell, so it has a
/// guard of its own. Projected text is a copy of resident lines, which the
/// history cache already admitted, so the guard is that admission.
struct ProjectionAllowance {
    cells: usize,
    text: usize,
}

impl ProjectionAllowance {
    const fn for_viewport(rows: usize, width: usize) -> Self {
        Self {
            cells: rows.saturating_mul(width),
            text: RESIDENT_HISTORY_BYTES,
        }
    }
}

/// Decoded capture lines and their metadata one pane may keep resident,
/// before its screen's share.
const RESIDENT_HISTORY_BYTES: usize = 16 * 1024 * 1024;

/// What one pin's decoded lines may hold: the base allowance plus four
/// screens of decoded cells (each charged twice, as the decoder charges it),
/// so a large pane's screen and the history around it always fit, however
/// large the pane is.
fn resident_admission(pin: bmux_attach_pipeline::ScrollbackPin) -> usize {
    let cells = pin.capture.map_or(0, |capture| {
        usize::from(capture.width).saturating_mul(usize::from(capture.height))
    });
    cells
        .saturating_mul(8 * (std::mem::size_of::<bmux_terminal_grid::Cell>() + 1))
        .saturating_add(RESIDENT_HISTORY_BYTES)
}

/// Bytes a resident index may spend projecting `rows` of `width` cells, with
/// the same text guard as [`ProjectionAllowance`].
const fn viewport_projection_bytes(rows: usize, width: usize) -> usize {
    rows.saturating_mul(
        width
            .saturating_mul(std::mem::size_of::<bmux_terminal_grid::Cell>() + 1)
            .saturating_add(256),
    )
    .saturating_add(RESIDENT_HISTORY_BYTES)
}

fn project_captured_range(
    line: &bmux_terminal_grid::HistoryLineAssembly,
    width: usize,
    range: std::ops::Range<usize>,
    allowance: &mut ProjectionAllowance,
) -> ClientResult<Vec<bmux_terminal_grid::PhysicalRow>> {
    use bmux_terminal_grid::{Cell, PhysicalRow};
    let selected = range.end.saturating_sub(range.start);
    // Charge only text intersecting the requested projection, not the entire
    // logical line (which may be much larger than this viewport).
    let start_column = line.column_for_row(width, range.start).unwrap_or(0);
    let end_column = line.column_for_row(width, range.end).unwrap_or(usize::MAX);
    let mut column = 0_usize;
    let text = line
        .completed()
        .ok_or_else(|| history_decode_error(&"unfinished tail line"))?
        .0
        .iter()
        .try_fold(0_usize, |bytes, cell| {
            let start = column;
            column = column.saturating_add(usize::from(cell.width()));
            bytes.checked_add(if column > start_column && start < end_column {
                cell.text().len()
            } else {
                0
            })
        })
        .ok_or_else(|| history_decode_error(&"tail text overflow"))?;
    let cells = selected
        .checked_mul(width)
        .ok_or_else(|| history_decode_error(&"tail projection overflow"))?;
    // Both are charged before projecting, so a refusal leaves nothing behind.
    let cells_left = allowance
        .cells
        .checked_sub(cells)
        .ok_or_else(|| history_decode_error(&"projection larger than the viewport"))?;
    let text_left = allowance
        .text
        .checked_sub(text)
        .ok_or_else(|| history_decode_error(&"projected text exceeds resident history"))?;
    // The projection's own allocation bound: its rows, cells and text, with
    // room for the temporaries that coexist with them.
    let bound = cells
        .checked_mul(std::mem::size_of::<Cell>() + 1)
        .and_then(|bytes| {
            bytes.checked_add(selected.checked_mul(std::mem::size_of::<PhysicalRow>())?)
        })
        .and_then(|bytes| bytes.checked_add(text))
        .and_then(|bytes| bytes.checked_mul(2))
        .ok_or_else(|| history_decode_error(&"tail projection overflow"))?;
    let projected = line
        .project(width, range, bound)
        .map_err(|error| history_decode_error(&format!("{error:?}")))?;
    allowance.cells = cells_left;
    allowance.text = text_left;
    Ok(projected)
}

fn decode_tail_slice(
    reply: ReadSlice,
    offset: u32,
    width: u16,
    styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    budget: &mut usize,
) -> ClientResult<Vec<bmux_terminal_grid::Cell>> {
    let mut cells = reply.cells;
    let next = cells.iter().try_fold(u64::from(offset), |offset, cell| {
        offset.checked_add(u64::from(cell.width()))
    });
    if next != Some(reply.next_cell_offset)
        || reply.next_cell_offset > u64::from(width)
        || (matches!(reply.end_kind, AttachState::HistoryEnd::Continue)
            && reply.next_cell_offset == u64::from(offset))
    {
        return Err(history_decode_error(&"invalid tail continuation"));
    }
    if matches!(reply.end_kind, AttachState::HistoryEnd::Open) {
        let padding = usize::from(width)
            - usize::try_from(reply.next_cell_offset)
                .map_err(|error| history_decode_error(&error))?;
        pad_wrapped_tail(&mut cells, padding, budget, styles)?;
    }
    Ok(cells)
}

fn pad_wrapped_tail(
    cells: &mut Vec<bmux_terminal_grid::Cell>,
    padding: usize,
    budget: &mut usize,
    styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
) -> ClientResult<()> {
    use bmux_terminal_grid::{Cell, Style, StyleId};
    let charge = padding
        .checked_mul(2 * (std::mem::size_of::<Cell>() + 1))
        .and_then(|bytes| bytes.checked_add(std::mem::size_of::<Style>()))
        .ok_or_else(|| history_decode_error(&"tail padding overflow"))?;
    *budget = budget
        .checked_sub(charge)
        .ok_or_else(|| history_decode_error(&"tail padding budget"))?;
    let index = if let Some(index) = styles.iter().position(|style| *style == Style::default()) {
        index
    } else {
        std::sync::Arc::make_mut(styles)
            .try_reserve_exact(1)
            .map_err(|error| history_decode_error(&error))?;
        std::sync::Arc::make_mut(styles).push(Style::default());
        styles.len() - 1
    };
    let style = StyleId(u32::try_from(index).map_err(|error| history_decode_error(&error))?);
    cells
        .try_reserve_exact(padding)
        .map_err(|error| history_decode_error(&error))?;
    cells.extend((0..padding).map(|_| Cell::new(" ".to_owned(), style, 1)));
    Ok(())
}

/// This client could not decode or assemble captured history the server sent.
fn history_decode_error(error: &impl std::fmt::Display) -> ClientError {
    ClientError::Local(format!("captured history: client decode failed: {error}"))
}

/// The server, or the route to it, failed a captured-history read.
fn history_fetch_failed(error: &impl std::fmt::Display) -> ClientError {
    ClientError::ServerError {
        code: ErrorCode::Internal,
        message: format!("captured history: {error}"),
    }
}

fn decode_history_cells(
    encoded: &[u8],
    styles: &mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
    remaining: &mut usize,
) -> ClientResult<Vec<bmux_terminal_grid::Cell>> {
    use serde::de::{Error, SeqAccess, Visitor};
    struct Cells<'a> {
        styles: &'a mut std::sync::Arc<Vec<bmux_terminal_grid::Style>>,
        remaining: &'a mut usize,
    }
    impl<'de> Visitor<'de> for Cells<'_> {
        type Value = Vec<bmux_terminal_grid::Cell>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("bounded history cells")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            use bmux_terminal_grid::{Cell, Style, StyleId};
            let mut cells = Vec::new();
            while let Some((text, width, style)) = seq.next_element::<(String, u8, Style)>()? {
                if cells.len() >= 256 || !(1..=2).contains(&width) || text.len() > 4096 {
                    return Err(A::Error::custom("invalid history cell limits"));
                }
                let existing_style = self.styles.iter().position(|entry| *entry == style);
                // Temporary and retained cell copies coexist during assembly;
                // palette storage is charged only when a new slot is retained.
                let charge = 2 * (std::mem::size_of::<Cell>() + text.len())
                    + if existing_style.is_none() {
                        std::mem::size_of::<Style>()
                    } else {
                        0
                    };
                *self.remaining = self
                    .remaining
                    .checked_sub(charge)
                    .ok_or_else(|| A::Error::custom("history budget exhausted"))?;
                let index = if let Some(index) = existing_style {
                    index
                } else {
                    let styles = std::sync::Arc::make_mut(self.styles);
                    styles.try_reserve_exact(1).map_err(A::Error::custom)?;
                    styles.push(style);
                    self.styles.len() - 1
                };
                cells.try_reserve_exact(1).map_err(A::Error::custom)?;
                cells.push(Cell::new(
                    text,
                    StyleId(u32::try_from(index).map_err(A::Error::custom)?),
                    width,
                ));
            }
            Ok(cells)
        }
    }
    let mut decoder = serde_json::Deserializer::from_slice(encoded);
    let cells = serde::Deserializer::deserialize_seq(&mut decoder, Cells { styles, remaining })
        .map_err(|error| history_decode_error(&error))?;
    decoder
        .end()
        .map_err(|error| history_decode_error(&error))?;
    Ok(cells)
}

pub async fn attach_pane_scrollback_pin_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_id: Uuid,
) -> ClientResult<PaneScrollbackPinResult> {
    match AttachState::client::attach_history_capture_v1(client, session_id, pane_id).await {
        Ok(Ok(captured)) => {
            let pin = captured.pin;
            Ok(PaneScrollbackPinResult {
                capture: bmux_attach_pipeline::ScrollbackCapture {
                    identity: captured.capture_id,
                    lines: captured.history_line_count,
                    truncated: captured.history_truncated,
                    width: captured.width,
                    height: captured.height,
                },
                pane_id: pin.pane_id,
                pin_id: pin.pin_id,
                total_scrolled_rows: pin.total_scrolled_rows,
                max_scrollback_offset: pin.max_scrollback_offset as usize,
                stream_end: pin.stream_end,
            })
        }
        Ok(Err(err)) => typed_server_error("attach-pane-scrollback-pin", &err),
        Err(err) => typed_dispatch_error("attach-pane-scrollback-pin", &err),
    }
}

pub async fn attach_pane_scrollback_unpin_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_id: Uuid,
    pin_id: u64,
) -> ClientResult<bool> {
    match AttachState::client::attach_pane_scrollback_unpin(client, session_id, pane_id, pin_id)
        .await
    {
        Ok(Ok(ack)) => Ok(ack.released),
        Ok(Err(err)) => typed_server_error("attach-pane-scrollback-unpin", &err),
        Err(err) => typed_dispatch_error("attach-pane-scrollback-unpin", &err),
    }
}

/// Frames bringing this client's replicas of `pane_ids` level with their grids, and whether
/// more remain for another call.
#[cfg(test)]
pub async fn attach_pane_frames_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
) -> ClientResult<(Vec<PaneFrameResult>, bool)> {
    let mut cache = None;
    attach_pane_frames_streaming_cached(client, &mut cache, session_id, pane_ids, max_history_lines)
        .await
}

/// Like [`attach_pane_frames_streaming`], reusing a per-connection cached
/// pointer-grid capability probe.
pub async fn attach_pane_frames_streaming_cached(
    client: &mut bmux_client::StreamingBmuxClient,
    pointer_grid_cache: &mut Option<bool>,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
) -> ClientResult<(Vec<PaneFrameResult>, bool)> {
    let max_history_lines = u32::try_from(max_history_lines).unwrap_or(u32::MAX);
    let response = if pointer_grid_available_cached(client, pointer_grid_cache).await? {
        PointerGrid::client::frames(client, 1, session_id, pane_ids, max_history_lines).await
    } else {
        AttachState::client::attach_pane_frames(client, session_id, pane_ids, max_history_lines)
            .await
    };
    match response {
        Ok(Ok(state)) => Ok((
            state
                .frames
                .into_iter()
                .map(|frame| PaneFrameResult {
                    pane_id: frame.pane_id,
                    sync_update_active: frame.sync_update_active,
                    sync_updates_ended: frame.sync_updates_ended,
                    encoded: frame.encoded,
                    replay_markers: frame.replay_markers,
                    clipboard_writes: frame
                        .clipboard_writes
                        .into_iter()
                        .map(|write| write.text)
                        .collect(),
                })
                .collect(),
            state.frames_still_pending,
        )),
        Ok(Err(err)) => typed_server_error("attach-pane-frames", &err),
        Err(err) => typed_dispatch_error("attach-pane-frames", &err),
    }
}

/// Start this client's replicas of `pane_ids` over: their next frames are reset frames.
pub async fn reset_attach_pane_frames_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
) -> ClientResult<()> {
    match AttachState::client::attach_pane_frames_reset(client, session_id, pane_ids).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => typed_server_error("attach-pane-frames-reset", &err),
        Err(err) => typed_dispatch_error("attach-pane-frames-reset", &err),
    }
}

/// Have the server push this client's frames for `pane_ids` (see `attach-pane-frame-push`);
/// returns whether it now does. An empty list stops pushing.
pub async fn attach_pane_frame_push_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
) -> ClientResult<bool> {
    let max_history_lines = u32::try_from(max_history_lines).unwrap_or(u32::MAX);
    match AttachState::client::attach_pane_frame_push(
        client,
        session_id,
        pane_ids,
        max_history_lines,
    )
    .await
    {
        Ok(Ok(push)) => Ok(push.enabled),
        Ok(Err(err)) => typed_server_error("attach-pane-frame-push", &err),
        Err(err) => typed_dispatch_error("attach-pane-frame-push", &err),
    }
}

/// Have the server push this client's frames for `pane_ids`, paced by it, with at most `window`
/// pushes it has not reported applied (`attach-paced-frames-v1`). `Ok(None)` when the server
/// cannot pace them (an older server): use [`attach_pane_frame_push_streaming`] instead. An empty
/// list stops pushing.
pub async fn paced_frame_push_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
    window: u32,
) -> ClientResult<Option<PacedFrames::PacedFrameSubscription>> {
    start_paced_frame_push_streaming(client, session_id, pane_ids, max_history_lines, window)
        .await
        .await
}

/// Start a paced-frame subscription RPC on `client` without waiting for its
/// reply so it can overlap in flight with independent post-retarget RPCs.
pub async fn start_paced_frame_push_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
    window: u32,
) -> std::pin::Pin<
    Box<dyn Future<Output = ClientResult<Option<PacedFrames::PacedFrameSubscription>>> + Send>,
> {
    let max_history_lines = u32::try_from(max_history_lines).unwrap_or(u32::MAX);
    start_pipelined_typed_call(client, move |mut capture| async move {
        match PacedFrames::client::subscribe(
            &mut capture,
            session_id,
            pane_ids,
            max_history_lines,
            window,
        )
        .await
        {
            Ok(Ok(subscription)) => Ok(Some(subscription)),
            Err(error) if absent_provider(&error, "attach-paced-frames-v1") => Ok(None),
            Ok(Err(err)) => typed_server_error("attach-paced-frames-v1 subscribe", &err),
            Err(err) => typed_dispatch_error("attach-paced-frames-v1 subscribe", &err),
        }
    })
    .await
}

/// Start an `attach-pane-images` delta query on `client` without waiting for
/// its reply so it can overlap in flight with independent post-retarget RPCs.
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
pub async fn start_attach_pane_images_streaming(
    client: &mut bmux_client::StreamingBmuxClient,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    since_sequences: Vec<u64>,
) -> std::pin::Pin<Box<dyn Future<Output = ClientResult<Vec<AttachPaneImageDelta>>> + Send>> {
    start_pipelined_typed_call(client, move |mut capture| async move {
        match AttachState::client::attach_pane_images(
            &mut capture,
            session_id,
            pane_ids,
            since_sequences,
        )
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
    })
    .await
}

/// Report the paced frame pushes of `stream` through `sequence` applied, without waiting for the
/// reply: the server then sends more.
pub async fn send_paced_frames_applied(
    client: &mut bmux_client::StreamingBmuxClient,
    stream: u64,
    sequence: u64,
) -> ClientResult<()> {
    let typed_payload =
        bmux_plugin_sdk::encode_service_message(&PacedFrames::client::AppliedRequest {
            stream,
            sequence,
        })
        .map_err(|error| ClientError::ServerError {
            code: ErrorCode::Internal,
            message: format!("encoding attach-paced-frames-v1 applied payload: {error}"),
        })?;
    let request = one_way_typed_service_request::<PacedFrames::client::AppliedEndpoint>(
        typed_payload,
        bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(client),
    )?;
    client.send_one_way(request).await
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-connections")]
    fn set_attach_policy(
        &mut self,
        allow_detach: bool,
    ) -> impl Future<Output = ClientResult<()>> + Send;

    /// Restrict this connection for its lifetime (see `restrict-client`).
    #[cfg(feature = "bundled-plugin-connections")]
    fn restrict_client(
        &mut self,
        deny_input: bool,
        pin_session: bool,
    ) -> impl Future<Output = ClientResult<()>> + Send;

    #[cfg(feature = "bundled-plugin-playbook")]
    fn attach_input(
        &mut self,
        session_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<usize>> + Send;

    #[cfg(feature = "bundled-plugin-playbook")]
    fn pane_direct_input(
        &mut self,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<usize>> + Send;

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-connections")]
    async fn set_attach_policy(&mut self, allow_detach: bool) -> ClientResult<()> {
        match AttachCommands::client::set_client_attach_policy(self, allow_detach).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("set-client-attach-policy", &err),
            Err(err) => typed_dispatch_error("set-client-attach-policy", &err),
        }
    }

    #[cfg(feature = "bundled-plugin-connections")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
    async fn attach_input(&mut self, session_id: Uuid, data: Vec<u8>) -> ClientResult<usize> {
        match AttachCommands::client::attach_input(self, session_id, data).await {
            Ok(Ok(accepted)) => Ok(accepted.bytes as usize),
            Ok(Err(err)) => typed_server_error("attach-input", &err),
            Err(err) => typed_dispatch_error("attach-input", &err),
        }
    }

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

fn one_way_typed_service_request<E>(
    payload: Vec<u8>,
    checked: bool,
) -> ClientResult<bmux_ipc::Request>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
{
    let payload = if checked {
        bmux_plugin_sdk::service_contract::encode(
            E::INTERFACE_ID.as_str(),
            E::SERVICE_CONTRACT,
            &payload,
        )
        .map_err(|error| ClientError::ServerError {
            code: ErrorCode::UnsupportedRepresentation,
            message: format!(
                "encoding checked one-way {}: {error}",
                E::OPERATION.as_str()
            ),
        })?
    } else {
        payload
    };
    Ok(bmux_ipc::Request::InvokeService {
        capability: E::CAPABILITY.as_str().to_string(),
        kind: E::KIND,
        interface_id: E::INTERFACE_ID.as_str().to_string(),
        operation: E::OPERATION.as_str().to_string(),
        payload,
    })
}

#[cfg(test)]
mod one_way_input_contract_tests {
    use super::*;

    fn assert_evidence<E: bmux_plugin_sdk::TypedServiceEndpoint>(bytes: &[u8]) {
        for checked in [false, true] {
            let request = one_way_typed_service_request::<E>(bytes.to_vec(), checked).unwrap();
            let bmux_ipc::Request::InvokeService {
                capability,
                kind,
                interface_id,
                operation,
                payload,
            } = request
            else {
                panic!("expected invocation");
            };
            assert_eq!(capability, E::CAPABILITY.as_str());
            assert_eq!(kind, E::KIND);
            assert_eq!(operation, E::OPERATION.as_str());
            assert_eq!(interface_id, E::INTERFACE_ID.as_str());
            let decoded = if checked {
                bmux_plugin_sdk::service_contract::decode_for(
                    &interface_id,
                    E::SERVICE_CONTRACT,
                    &payload,
                )
                .unwrap()
            } else {
                &payload
            };
            assert_eq!(decoded, bytes);
            assert_eq!(
                bmux_plugin_sdk::service_contract::is_checked(&payload),
                checked
            );
        }
    }

    #[switchy_async::test]
    async fn checked_native_input_is_one_way_and_never_waits_for_a_reply() {
        use bmux_ipc::{Envelope, EnvelopeKind, Response, ResponsePayload};
        let (client_stream, server_stream) = switchy_async::io::duplex(8192);
        let server = switchy_async::task::spawn(async move {
            let mut stream = bmux_ipc::transport::ErasedIpcStream::new(Box::new(server_stream));
            let hello = stream.recv_envelope().await.unwrap();
            let bmux_ipc::Request::Hello { contract, .. } =
                bmux_ipc::decode(&hello.payload).unwrap()
            else {
                panic!("hello");
            };
            stream
                .send_envelope(&Envelope::new(
                    hello.request_id,
                    EnvelopeKind::Response,
                    bmux_ipc::encode(&Response::Ok(ResponsePayload::HelloNegotiated {
                        negotiated: bmux_ipc::NegotiatedProtocol {
                            wire_epoch: contract.wire_epoch,
                            revision: contract.revisions.max,
                            capabilities: vec![bmux_ipc::CAPABILITY_SERVICE_CONTRACT_V2.into()],
                        },
                    }))
                    .unwrap(),
                ))
                .await
                .unwrap();
            for _ in 0..2 {
                let request = stream.recv_envelope().await.unwrap();
                let bmux_ipc::Request::InvokeService {
                    interface_id,
                    payload,
                    ..
                } = bmux_ipc::decode(&request.payload).unwrap()
                else {
                    panic!("input invocation");
                };
                bmux_plugin_sdk::service_contract::interface_id_for(&interface_id, &payload)
                    .unwrap();
                let payload = if interface_id == AttachCommands::INTERFACE_ID.as_str() {
                    bmux_plugin_sdk::encode_service_message(&Err::<u32, _>(
                        AttachCommands::AttachCommandError::Denied {
                            reason: "observer".into(),
                        },
                    ))
                    .unwrap()
                } else {
                    bmux_plugin_sdk::encode_service_message(&Err::<PaneCommands::PaneAck, _>(
                        PaneCommands::PaneCommandError::Denied {
                            reason: "observer".into(),
                        },
                    ))
                    .unwrap()
                };
                stream
                    .send_envelope(&Envelope::new(
                        request.request_id,
                        EnvelopeKind::Response,
                        bmux_ipc::encode(&Response::Ok(ResponsePayload::ServiceInvoked {
                            payload: bmux_plugin_sdk::service_contract::encode_response(&payload),
                        }))
                        .unwrap(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let mut client = bmux_client::BmuxClient::connect_with_bridge_stream(
            bmux_ipc::transport::ErasedIpcStream::new(Box::new(client_stream)),
            std::time::Duration::from_secs(2),
            "checked-input-test",
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        client.require_service_contracts().unwrap();
        let mut client = bmux_client::StreamingBmuxClient::from_client(client).unwrap();
        let session = Uuid::new_v4();
        // Both writes complete on delivery; the server's denials arrive as
        // unclaimed responses the reader drops.
        client
            .send_one_way_attach_input(session, b"i".to_vec())
            .await
            .unwrap();
        client
            .send_one_way_pane_direct_input(session, Uuid::new_v4(), b"i".to_vec())
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[test]
    fn attach_and_direct_one_way_input_preserve_negotiated_contract_evidence() {
        let session_id = Uuid::new_v4();
        assert_evidence::<AttachCommands::client::AttachInputEndpoint>(
            &bmux_plugin_sdk::encode_service_message(&AttachCommands::client::AttachInputRequest {
                session_id,
                data: b"i".to_vec(),
            })
            .unwrap(),
        );
        assert_evidence::<PaneCommands::client::PaneDirectInputEndpoint>(
            &bmux_plugin_sdk::encode_service_message(
                &PaneCommands::client::PaneDirectInputRequest {
                    session_id,
                    pane_id: Uuid::new_v4(),
                    data: b"i".to_vec(),
                },
            )
            .unwrap(),
        );
    }
}

/// The traced native key being handled, if any: set by the native attach host when it
/// dequeues a key (`bmux_plugin_sdk::perf_telemetry::trace`), taken when that key's input
/// is written to the server, which marks `latency.key.socket_write`.
pub static ATTACH_KEY_TRACE: bmux_plugin_sdk::perf_telemetry::trace::KeyTraceSlot =
    bmux_plugin_sdk::perf_telemetry::trace::KeyTraceSlot::new();

/// Mark the traced key (if any) whose input was just written to the server.
fn mark_key_input_written(pane_id: Option<Uuid>, bytes: usize) {
    if let Some(trace) = ATTACH_KEY_TRACE.take() {
        trace.mark("key.socket_write", |fields| {
            if let Some(pane_id) = pane_id {
                fields.insert("pane_id".into(), pane_id.to_string().into());
            }
            fields.insert("bytes".into(), bytes.into());
        });
    }
}

#[allow(dead_code)]
/// Streaming input transport. Checked connections wait for the modeled reply
/// so authoritative denials surface; legacy connections retain one-way delivery.
pub trait StreamingAttachInputExt {
    fn send_one_way_attach_input(
        &mut self,
        session_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<()>> + Send;

    fn send_one_way_pane_direct_input(
        &mut self,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> impl Future<Output = ClientResult<()>> + Send;
}

#[allow(dead_code)]
impl StreamingAttachInputExt for bmux_client::StreamingBmuxClient {
    async fn send_one_way_attach_input(
        &mut self,
        session_id: Uuid,
        data: Vec<u8>,
    ) -> ClientResult<()> {
        // Input is one-way on every connection, local or connector-backed:
        // a write never waits for a reply. The server enforces write access
        // and reports a rejected writer through attach events.
        let bytes = data.len();
        let typed_payload =
            bmux_plugin_sdk::encode_service_message(&AttachCommands::client::AttachInputRequest {
                session_id,
                data,
            })
            .map_err(|error| ClientError::ServerError {
                code: bmux_ipc::ErrorCode::Internal,
                message: format!("encoding attach-input payload: {error}"),
            })?;
        self.send_one_way(one_way_typed_service_request::<
            AttachCommands::client::AttachInputEndpoint,
        >(
            typed_payload,
            bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(self),
        )?)
        .await?;
        mark_key_input_written(None, bytes);
        Ok(())
    }

    async fn send_one_way_pane_direct_input(
        &mut self,
        session_id: Uuid,
        pane_id: Uuid,
        data: Vec<u8>,
    ) -> ClientResult<()> {
        let bytes = data.len();
        let typed_payload = bmux_plugin_sdk::encode_service_message(
            &PaneCommands::client::PaneDirectInputRequest {
                session_id,
                pane_id,
                data,
            },
        )
        .map_err(|error| ClientError::ServerError {
            code: bmux_ipc::ErrorCode::Internal,
            message: format!("encoding pane-direct-input payload: {error}"),
        })?;
        self.send_one_way(one_way_typed_service_request::<
            PaneCommands::client::PaneDirectInputEndpoint,
        >(
            typed_payload,
            bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(self),
        )?)
        .await?;
        mark_key_input_written(Some(pane_id), bytes);
        Ok(())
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-connections")]
    async fn set_attach_policy(&mut self, allow_detach: bool) -> ClientResult<()> {
        match AttachCommands::client::set_client_attach_policy(self, allow_detach).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => typed_server_error("set-client-attach-policy", &err),
            Err(err) => typed_dispatch_error("set-client-attach-policy", &err),
        }
    }

    #[cfg(feature = "bundled-plugin-connections")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
    async fn attach_input(&mut self, session_id: Uuid, data: Vec<u8>) -> ClientResult<usize> {
        match AttachCommands::client::attach_input(self, session_id, data).await {
            Ok(Ok(accepted)) => Ok(accepted.bytes as usize),
            Ok(Err(err)) => typed_server_error("attach-input", &err),
            Err(err) => typed_dispatch_error("attach-input", &err),
        }
    }

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

    #[cfg(feature = "bundled-plugin-playbook")]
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

/// The frames in a pushed `bmux.pane_runtime/frame-push` message.
#[must_use]
pub fn decode_pushed_frames(payload: &[u8]) -> Option<Vec<PaneFrameResult>> {
    let batch: AttachState::AttachPaneFrames = bmux_ipc::decode(payload).ok()?;
    Some(frame_results(batch))
}

/// A paced frame push (`bmux.pane_runtime/paced-frame-push`): its stream, its sequence and its
/// frames.
#[must_use]
pub fn decode_paced_frames(payload: &[u8]) -> Option<(u64, u64, Vec<PaneFrameResult>)> {
    let push: PacedFrames::PacedFrames = bmux_ipc::decode(payload).ok()?;
    Some((push.stream, push.sequence, frame_results(push.frames)))
}

fn frame_results(batch: AttachState::AttachPaneFrames) -> Vec<PaneFrameResult> {
    batch
        .frames
        .into_iter()
        .map(|frame| PaneFrameResult {
            pane_id: frame.pane_id,
            sync_update_active: frame.sync_update_active,
            sync_updates_ended: frame.sync_updates_ended,
            encoded: frame.encoded,
            replay_markers: frame.replay_markers,
            clipboard_writes: frame
                .clipboard_writes
                .into_iter()
                .map(|write| write.text)
                .collect(),
        })
        .collect()
}

fn pane_chunk_from_record(chunk: AttachState::PaneChunk) -> AttachPaneChunk {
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

fn pane_input_mode_from_record(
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

fn pane_runtime_session_selector(selector: SessionSelector) -> AttachCommands::SessionSelector {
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

fn pane_runtime_context_selector(selector: ContextSelector) -> AttachCommands::ContextSelector {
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

/// The error code a pane-runtime domain rejection reports to callers.
/// Who sizes a session, as this client sees it (`attach-viewport-owner-v1`).
pub use bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::{
    ViewportOwnership, ViewportSizingPolicy,
};

/// Take the session's size with this terminal's viewport: the claim action,
/// or this focused terminal was resized while showing the session.
#[allow(
    clippy::too_many_arguments,
    reason = "the four independent viewport edges mirror the generated typed attach contract"
)]
pub async fn claim_attach_viewport<C: bmux_plugin_sdk::TypedDispatchClient>(
    client: &mut C,
    session_id: Uuid,
    cols: u16,
    rows: u16,
    top_inset: u16,
    right_inset: u16,
    bottom_inset: u16,
    left_inset: u16,
) -> ClientResult<ViewportOwnership> {
    match bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::client::claim_viewport(
        client,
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
        Ok(Ok(ownership)) => Ok(ownership),
        Ok(Err(err)) => typed_server_error("claim-viewport", &err),
        Err(err) => typed_dispatch_error("claim-viewport", &err),
    }
}

/// Who sizes a session this client is attached to.
pub async fn current_viewport_owner<C: bmux_plugin_sdk::TypedDispatchClient>(
    client: &mut C,
    session_id: Uuid,
) -> ClientResult<ViewportOwnership> {
    match bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::client::current_viewport_owner(
        client, session_id,
    )
    .await
    {
        Ok(Ok(ownership)) => Ok(ownership),
        Ok(Err(err)) => typed_server_error("current-viewport-owner", &err),
        Err(err) => typed_dispatch_error("current-viewport-owner", &err),
    }
}

/// Name this client for other clients' "sized by" hints.
pub async fn set_attach_client_label<C: bmux_plugin_sdk::TypedDispatchClient>(
    client: &mut C,
    label: String,
) -> ClientResult<()> {
    match bmux_pane_runtime_plugin_api::attach_viewport_owner_v1::client::set_client_label(
        client, label,
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => typed_server_error("set-client-label", &err),
        Err(err) => typed_dispatch_error("set-client-label", &err),
    }
}

trait DomainErrorCode: std::fmt::Debug {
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

#[cfg(unix)]
fn cell_pixel_width() -> u16 {
    let (w, _) = cell_pixel_size_from_ioctl();
    w
}

#[cfg(unix)]
fn cell_pixel_height() -> u16 {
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
fn cell_pixel_width() -> u16 {
    let (w, _) = cell_pixel_size_from_console();
    w
}

#[cfg(windows)]
fn cell_pixel_height() -> u16 {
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
const fn cell_pixel_width() -> u16 {
    0
}

#[cfg(not(any(unix, windows)))]
const fn cell_pixel_height() -> u16 {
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
