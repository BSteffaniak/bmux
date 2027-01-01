#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Client component for bmux terminal multiplexer.

mod attach_provider;
mod attach_session;
mod connection_pool;
pub mod reconnect;
mod transport_connector;

pub use attach_provider::{
    AttachEndpointConnectFuture, AttachEndpointConnector, AttachProvider, AttachProviderBackend,
    AttachProviderError, AttachProviderFuture, AttachProviderOpenContext,
    AttachProviderRegistration, AttachProviderRegistrationError, AttachProviderRegistry,
    AttachProviderResolutionError, AttachProviderSession, AttachTarget, ResolvedAttachTarget,
};

pub use attach_session::{
    AttachContinuityValidator, AttachControlValidator, AttachDeltaSequence, AttachDetachOutcome,
    AttachInputPayload, AttachMouseButton, AttachMouseInput, AttachMousePhase, AttachProviderAck,
    AttachProviderAction, AttachProviderChange, AttachProviderDelta, AttachProviderDisconnect,
    AttachProviderEvent, AttachProviderInput, AttachProviderSnapshot, AttachProviderViewport,
    AttachResumeState, AttachSession, AttachSessionError, AttachSessionFuture, AttachStreamCursor,
    AttachStreamFrame, AttachStreamId, AttachStreamSnapshot, AttachViewRevision,
};
pub use connection_pool::{
    ConnectionPoolAcquireError, ConnectionPoolConfigError, ConnectionPoolLimits,
    DedicatedEndpointConnection, EndpointConnectionLease, EndpointConnectionPool,
};
pub use transport_connector::{
    TransportConnectError, TransportConnectFuture, TransportConnector,
    TransportConnectorRegistration, TransportConnectorRegistry, TransportConnectorResolutionError,
    TransportOrigin,
};

use bmux_attach_layout_protocol::{
    AttachPaneChunk, AttachPaneInputMode, AttachPaneMouseProtocol, AttachScene, PaneLayoutNode,
    PaneSummary,
};
use bmux_config::{
    BmuxConfig, ConfigPaths,
    principal_id::{self, PrincipalIdError},
};
pub use bmux_ipc::ErrorClass;
pub use bmux_ipc::Event as ServerEvent;
use bmux_ipc::compression_policy::{
    ConnectionLocality, compression_capabilities, negotiated_frame_codec,
};
use bmux_ipc::transport::{
    ErasedIpcStream, ErasedIpcStreamReader, ErasedIpcStreamWriter, IpcStreamReader,
    IpcStreamWriter, IpcTransportError, IpcWriteTiming, LocalIpcStream,
};
use bmux_ipc::{
    Envelope, EnvelopeKind, ErrorCode, IncompatibilityReason, InvokeServiceKind, IpcEndpoint,
    NegotiatedProtocol, ProtocolContract, Request, Response, ResponsePayload,
    ServicePipelineRequest, ServicePipelineStepResult, decode, default_supported_capabilities,
    encode,
};
use bmux_perf_telemetry::{PhaseChannel, PhasePayload, PhaseTimer, emit as emit_phase_timing};
use bmux_plugin_sdk::{
    TransportFailure as TypedTransportFailure, TypedDispatchClient, TypedDispatchClientError,
    TypedDispatchClientResult, TypedServiceClientError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use switchy_error_derive::Error;
use switchy_log::{debug, trace, warn};
use switchy_thread::sync::{Arc, Mutex as StdMutex};
use switchy_uuid::Uuid;

/// Result type for client operations.
pub type Result<T> = std::result::Result<T, ClientError>;

/// Details returned when opening an attach stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachOpenInfo {
    pub context_id: Option<Uuid>,
    pub session_id: Uuid,
    pub can_write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachLayoutState {
    pub context_id: Option<Uuid>,
    pub session_id: Uuid,
    pub focused_pane_id: Uuid,
    pub panes: Vec<PaneSummary>,
    pub layout_root: PaneLayoutNode,
    pub scene: AttachScene,
    pub zoomed: bool,
}

/// Result of a pane output batch fetch, including whether the server's PTY
/// reader has flagged additional output that was not included in this batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneOutputBatchResult {
    pub chunks: Vec<AttachPaneChunk>,
    /// True when the server indicates at least one requested pane's PTY
    /// reader has pushed new output since the batch was read.  The client
    /// should continue draining.
    pub output_still_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachSnapshotState {
    pub context_id: Option<Uuid>,
    pub session_id: Uuid,
    pub focused_pane_id: Uuid,
    pub panes: Vec<PaneSummary>,
    pub layout_root: PaneLayoutNode,
    pub scene: AttachScene,
    pub chunks: Vec<AttachPaneChunk>,
    pub pane_mouse_protocols: Vec<AttachPaneMouseProtocol>,
    pub pane_input_modes: Vec<AttachPaneInputMode>,
    pub zoomed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachPaneSnapshotState {
    pub chunks: Vec<AttachPaneChunk>,
    pub pane_mouse_protocols: Vec<AttachPaneMouseProtocol>,
    pub pane_input_modes: Vec<AttachPaneInputMode>,
}

/// Server status details returned by status RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatusInfo {
    pub running: bool,
    pub principal_id: Uuid,
    pub server_control_principal_id: Uuid,
}

/// Principal identity details returned by whoami-principal RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrincipalIdentityInfo {
    pub principal_id: Uuid,
    pub server_control_principal_id: Uuid,
    pub force_local_permitted: bool,
}

/// Typed client errors.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("transport error: {0}")]
    Transport(#[from] IpcTransportError),
    #[error("serialization error: {0}")]
    Serialization(#[from] bmux_codec::Error),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("request id mismatch (expected {expected}, got {actual})")]
    RequestIdMismatch { expected: u64, actual: u64 },
    #[error("unexpected envelope kind: expected {expected:?}, got {actual:?}")]
    UnexpectedEnvelopeKind {
        expected: EnvelopeKind,
        actual: EnvelopeKind,
    },
    #[error("server returned error {code:?}: {message}")]
    ServerError { code: ErrorCode, message: String },
    #[error("unexpected response payload: {0}")]
    UnexpectedResponse(&'static str),
    #[error("protocol negotiation failed: {reason:?}")]
    ProtocolIncompatible { reason: IncompatibilityReason },
    #[error("failed loading config: {0}")]
    ConfigLoad(#[from] bmux_config::ConfigError),
    #[error("failed reading principal id file {path}: {source}")]
    PrincipalIdRead {
        path: String,
        source: std::io::Error,
    },
    #[error("failed writing principal id file {path}: {source}")]
    PrincipalIdWrite {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid principal id in {path}: {value}")]
    PrincipalIdParse { path: String, value: String },
    /// A typed request or response did not have the shape both peers agree
    /// on (encoding, decoding, response kind).
    #[error("protocol error: {0}")]
    Protocol(String),
    /// A typed request failed on this side, or for a reason its transport
    /// could not classify.
    #[error("{0}")]
    Local(String),
}

impl ClientError {
    /// The generic class of this error: whether the request may be retried
    /// on the same connection, the connection is gone, the server rejected
    /// the request, or the peers disagree about the protocol.
    #[must_use]
    pub const fn class(&self) -> ErrorClass {
        match self {
            Self::Timeout(_) => ErrorClass::Transient,
            Self::ServerError { code, .. } => code.class(),
            // Every transport I/O failure means the connection is unusable,
            // not only an unexpected EOF.
            Self::Transport(IpcTransportError::Io(_)) => ErrorClass::ConnectionLost,
            Self::Transport(
                IpcTransportError::FrameEncode(_) | IpcTransportError::FrameDecode(_),
            )
            | Self::Serialization(_)
            | Self::RequestIdMismatch { .. }
            | Self::UnexpectedEnvelopeKind { .. }
            | Self::UnexpectedResponse(_)
            | Self::ProtocolIncompatible { .. }
            | Self::Protocol(_) => ErrorClass::Protocol,
            Self::Transport(IpcTransportError::UnsupportedEndpoint)
            | Self::ConfigLoad(_)
            | Self::PrincipalIdRead { .. }
            | Self::PrincipalIdWrite { .. }
            | Self::PrincipalIdParse { .. }
            | Self::Local(_) => ErrorClass::Local,
        }
    }

    /// Whether nothing provides the invoked service (see
    /// [`bmux_plugin_sdk::is_service_absent`]).
    #[must_use]
    pub fn is_service_absent(&self) -> bool {
        matches!(
            self,
            Self::ServerError { code, message }
                if bmux_plugin_sdk::is_service_absent(*code, message)
        )
    }

    /// Turn a failed typed service call back into the client error of the
    /// same kind, so callers see a timeout as [`Self::Timeout`], a lost
    /// connection as [`Self::Transport`] I/O, and a server rejection as
    /// [`Self::ServerError`] with the server's code. `context` (usually the
    /// operation name) prefixes the message where the variant has one.
    #[must_use]
    pub fn from_typed_service_error(context: &str, error: &TypedServiceClientError) -> Self {
        match error {
            TypedServiceClientError::Dispatch(error) => {
                Self::from_typed_dispatch_error(context, error)
            }
            error @ TypedServiceClientError::Encode { .. } => {
                Self::Local(format!("{context}: {error}"))
            }
            error @ TypedServiceClientError::Decode { .. } => {
                Self::Protocol(format!("{context}: {error}"))
            }
        }
    }

    /// See [`Self::from_typed_service_error`].
    #[must_use]
    pub fn from_typed_dispatch_error(context: &str, error: &TypedDispatchClientError) -> Self {
        let message = || format!("{context} typed dispatch failed: {error}");
        match error {
            TypedDispatchClientError::Transport { failure, .. } => match *failure {
                TypedTransportFailure::Timeout { after } => {
                    Self::Timeout(after.unwrap_or_default())
                }
                TypedTransportFailure::ConnectionLost(kind) => {
                    Self::Transport(IpcTransportError::Io(std::io::Error::new(kind, message())))
                }
                TypedTransportFailure::Unavailable => Self::ServerError {
                    code: ErrorCode::Unavailable,
                    message: message(),
                },
                TypedTransportFailure::Protocol => Self::Protocol(message()),
                TypedTransportFailure::Other => Self::Local(message()),
            },
            TypedDispatchClientError::Server { code, .. } => Self::ServerError {
                code: *code,
                message: message(),
            },
            TypedDispatchClientError::UnexpectedResponse { .. } => Self::Protocol(message()),
        }
    }

    /// How a typed-dispatch transport reports this failure; server
    /// rejections are reported as `Server`, never through this.
    fn typed_transport_failure(&self) -> TypedTransportFailure {
        match self {
            Self::Timeout(after) => TypedTransportFailure::Timeout {
                after: Some(*after),
            },
            Self::Transport(IpcTransportError::Io(error)) => {
                TypedTransportFailure::ConnectionLost(error.kind())
            }
            other => match other.class() {
                ErrorClass::Protocol => TypedTransportFailure::Protocol,
                ErrorClass::Transient
                | ErrorClass::ConnectionLost
                | ErrorClass::Rejected
                | ErrorClass::Local => TypedTransportFailure::Other,
            },
        }
    }
}

/// Main client API for communicating with bmux server.
#[derive(Debug)]
pub struct BmuxClient {
    checked_service_contracts: bool,
    refused_calls: RefusedCalls,
    /// Set when a transport connector opened this client; `None` is the local
    /// socket default.
    transport_origin: Option<TransportOrigin>,
    locality: ConnectionLocality,
    transport_failure: TransportFailure,
    stream: ClientStream,
    timeout: Duration,
    next_request_id: u64,
    principal_id: Uuid,
    negotiated_protocol: Option<NegotiatedProtocol>,
}

#[derive(Debug)]
enum ClientStream {
    Local(LocalIpcStream),
    Bridge(ErasedIpcStream),
}

impl ClientStream {
    fn enable_frame_compression(
        &mut self,
        codec: Arc<dyn bmux_ipc::compression::CompressionCodec>,
    ) {
        match self {
            // A local connection compresses nothing.
            Self::Local(_) => {}
            Self::Bridge(stream) => {
                stream.enable_frame_compression(codec);
                stream.enable_frame_decompression();
            }
        }
    }

    async fn send_envelope_with_timing(
        &mut self,
        envelope: &Envelope,
    ) -> std::result::Result<IpcWriteTiming, IpcTransportError> {
        match self {
            Self::Local(stream) => stream.send_envelope_with_timing(envelope).await,
            Self::Bridge(stream) => stream.send_envelope_with_timing(envelope).await,
        }
    }

    async fn recv_envelope(&mut self) -> std::result::Result<Envelope, IpcTransportError> {
        match self {
            Self::Local(stream) => stream.recv_envelope().await,
            Self::Bridge(stream) => stream.recv_envelope().await,
        }
    }
}

impl BmuxClient {
    /// Require negotiated invocation-bound BPDL contracts for typed service calls.
    /// Call after connecting and on every replacement connection. Preserved by streaming conversion.
    ///
    /// # Errors
    /// Rejects peers without explicit support; never silently downgrades representation.
    pub fn require_service_contracts(&mut self) -> Result<()> {
        if !self.negotiated_protocol.as_ref().is_some_and(|protocol| {
            protocol
                .capabilities
                .iter()
                .any(|capability| capability == bmux_ipc::CAPABILITY_SERVICE_CONTRACT_V2)
        }) {
            return Err(ClientError::ServerError {
                code: ErrorCode::ServiceIncompatible,
                message: "peer does not support checked BPDL v2 service contracts".into(),
            });
        }
        self.checked_service_contracts = true;
        Ok(())
    }

    #[must_use]
    pub const fn negotiated_protocol(&self) -> Option<&NegotiatedProtocol> {
        self.negotiated_protocol.as_ref()
    }

    /// The transport connector and target that opened this client, if any.
    #[must_use]
    pub const fn transport_origin(&self) -> Option<&TransportOrigin> {
        self.transport_origin.as_ref()
    }

    /// This connection's transport failure record, shared with the streaming
    /// client made from this client.
    #[must_use]
    pub fn transport_failure(&self) -> TransportFailure {
        self.transport_failure.clone()
    }

    /// Whether this client reached its server without a transport connector,
    /// so the server shares this process's host and filesystem.
    #[must_use]
    pub const fn is_local_transport(&self) -> bool {
        self.transport_origin.is_none()
    }

    /// Connect to a server endpoint and complete protocol handshake.
    ///
    /// # Errors
    ///
    /// Returns an error if connection or handshake fails.
    pub async fn connect(
        endpoint: &IpcEndpoint,
        timeout: Duration,
        client_name: impl Into<String>,
    ) -> Result<Self> {
        Self::connect_with_principal(endpoint, timeout, client_name, Uuid::new_v4()).await
    }

    /// Connect to a server endpoint and complete protocol handshake using a caller-provided
    /// principal identity.
    ///
    /// # Errors
    ///
    /// Returns an error if connection or handshake fails.
    pub async fn connect_with_principal(
        endpoint: &IpcEndpoint,
        timeout: Duration,
        client_name: impl Into<String>,
        principal_id: Uuid,
    ) -> Result<Self> {
        let stream = connect_local(endpoint).await?;
        Self::connect_with_stream(
            stream,
            timeout,
            client_name,
            principal_id,
            ConnectionLocality::Local,
        )
        .await
    }

    /// Connect over an already-established framed duplex stream, which leads to
    /// where `locality` says.
    ///
    /// # Errors
    ///
    /// Returns an error if handshake fails.
    pub async fn connect_with_bridge_stream(
        stream: ErasedIpcStream,
        timeout: Duration,
        client_name: impl Into<String>,
        principal_id: Uuid,
        locality: ConnectionLocality,
    ) -> Result<Self> {
        Self::connect_with_stream(
            ClientStream::Bridge(stream),
            timeout,
            client_name,
            principal_id,
            locality,
        )
        .await
    }

    async fn connect_with_stream(
        stream: ClientStream,
        timeout: Duration,
        client_name: impl Into<String>,
        principal_id: Uuid,
        locality: ConnectionLocality,
    ) -> Result<Self> {
        let client_name = client_name.into();
        let mut client = Self {
            stream,
            timeout,
            next_request_id: 1,
            principal_id,
            negotiated_protocol: None,
            checked_service_contracts: false,
            refused_calls: RefusedCalls::default(),
            transport_origin: None,
            locality,
            transport_failure: TransportFailure::default(),
        };

        let mut capabilities = default_supported_capabilities();
        capabilities.push(bmux_ipc::CAPABILITY_LOCAL_TERMINAL_V1.to_owned());
        capabilities.extend(compression_capabilities(locality));
        let handshake_attempt = client
            .request(Request::Hello {
                contract: ProtocolContract::current(capabilities),
                client_name: client_name.clone(),
                principal_id,
            })
            .await;

        match handshake_attempt {
            Ok(ResponsePayload::HelloNegotiated { negotiated }) => {
                client.negotiated_protocol = Some(negotiated);
                // The server's reply to the handshake was the last plain frame.
                if let Some(codec) = negotiated_codec(client.negotiated_protocol.as_ref()) {
                    client.stream.enable_frame_compression(codec);
                }
                Ok(client)
            }
            Ok(ResponsePayload::HelloIncompatible { reason }) => {
                Err(ClientError::ProtocolIncompatible { reason })
            }
            Ok(_) => Err(ClientError::UnexpectedResponse(
                "handshake expected hello negotiation response",
            )),
            Err(error) => Err(error),
        }
    }

    /// Connect using endpoint derived from provided config paths.
    ///
    /// # Errors
    ///
    /// Returns an error if connection or handshake fails.
    pub async fn connect_with_paths(
        paths: &ConfigPaths,
        client_name: impl Into<String>,
    ) -> Result<Self> {
        let timeout = Duration::from_millis(BmuxConfig::load()?.general.server_timeout.max(1));
        Self::connect_with_paths_and_timeout(paths, client_name, timeout).await
    }

    /// Connect using the provided endpoint paths and an explicit transport timeout.
    /// Principal identity remains durable and scoped to those paths.
    ///
    /// # Errors
    ///
    /// Returns an error if identity loading, connection, or handshake fails.
    pub async fn connect_with_paths_and_timeout(
        paths: &ConfigPaths,
        client_name: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let endpoint = endpoint_from_paths(paths);
        let principal_id = principal_id::load_or_create(paths)?;
        Self::connect_with_principal(&endpoint, timeout, client_name, principal_id).await
    }

    /// Connect using default config paths.
    ///
    /// # Errors
    ///
    /// Returns an error if connection or handshake fails.
    pub async fn connect_default(client_name: impl Into<String>) -> Result<Self> {
        Self::connect_with_paths(&ConfigPaths::default(), client_name).await
    }

    /// Set the response deadline for subsequent requests, independently of the
    /// connection and handshake budget used when constructing this client.
    /// Callers reusing a client across operations should set each operation's
    /// remaining budget before dispatch; this does not retry an ambiguous call.
    pub const fn set_request_timeout(&mut self, timeout: Duration) -> Duration {
        let previous = self.timeout;
        self.timeout = timeout;
        previous
    }

    /// Ping the server.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn ping(&mut self) -> Result<()> {
        match self.request(Request::Ping).await? {
            ResponsePayload::Pong => Ok(()),
            _ => Err(ClientError::UnexpectedResponse("expected pong")),
        }
    }

    /// Return this connection's profile-scoped principal identity.
    #[must_use]
    pub const fn principal_id(&self) -> Uuid {
        self.principal_id
    }

    /// Return principal identity information for this client and server control principal.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn whoami_principal(&mut self) -> Result<PrincipalIdentityInfo> {
        match self.request(Request::WhoAmIPrincipal).await? {
            ResponsePayload::PrincipalIdentity {
                principal_id,
                server_control_principal_id,
                force_local_permitted,
            } => Ok(PrincipalIdentityInfo {
                principal_id,
                server_control_principal_id,
                force_local_permitted,
            }),
            _ => Err(ClientError::UnexpectedResponse(
                "expected principal identity",
            )),
        }
    }

    /// Retrieve server status.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn server_status(&mut self) -> Result<ServerStatusInfo> {
        match self.request(Request::ServerStatus).await? {
            ResponsePayload::ServerStatus {
                running,
                principal_id,
                server_control_principal_id,
            } => Ok(ServerStatusInfo {
                running,
                principal_id,
                server_control_principal_id,
            }),
            _ => Err(ClientError::UnexpectedResponse("expected server status")),
        }
    }

    /// Invoke a generic service request over IPC.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails transport/protocol validation.
    pub async fn invoke_service_raw(
        &mut self,
        capability: impl Into<String>,
        kind: InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>> {
        self.invoke_service_raw_as(None, capability, kind, interface_id, operation, payload)
            .await
    }

    /// [`Self::invoke_service_raw`] for the plugin `caller`, which the server
    /// is told of (see [`attribute_service_request`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails transport/protocol validation.
    pub async fn invoke_service_raw_as(
        &mut self,
        caller: Option<&str>,
        capability: impl Into<String>,
        kind: InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let capability = capability.into();
        let interface_id = interface_id.into();
        let operation = operation.into();
        let payload_len = payload.len();
        let total_timer = PhaseTimer::start();
        let request = attribute_service_request(
            self.negotiated_protocol(),
            Request::InvokeService {
                capability: capability.clone(),
                kind,
                interface_id: interface_id.clone(),
                operation: operation.clone(),
                payload,
            },
            caller,
        );
        let response = self.request(request).await?;
        match response {
            ResponsePayload::ServiceInvoked { payload } => {
                emit_phase_timing(
                    PhaseChannel::Service,
                    &service_client_invoke_phase_payload(
                        &capability,
                        kind,
                        &interface_id,
                        &operation,
                        payload_len,
                        payload.len(),
                        total_timer.elapsed_us(),
                    ),
                );
                Ok(payload)
            }
            _ => Err(ClientError::UnexpectedResponse("expected service invoked")),
        }
    }

    /// Invoke a generic service pipeline over IPC.
    ///
    /// # Errors
    ///
    /// Returns an error if a pipeline step fails or the response shape is unexpected.
    pub async fn invoke_service_pipeline_raw(
        &mut self,
        pipeline: ServicePipelineRequest,
    ) -> Result<Vec<ServicePipelineStepResult>> {
        let step_count = pipeline.steps.len();
        let total_timer = PhaseTimer::start();
        match self
            .request(Request::InvokeServicePipeline { pipeline })
            .await?
        {
            ResponsePayload::ServicePipelineInvoked { results } => {
                emit_phase_timing(
                    PhaseChannel::Service,
                    &service_client_pipeline_phase_payload(
                        step_count,
                        results.len(),
                        total_timer.elapsed_us(),
                    ),
                );
                Ok(results)
            }
            _ => Err(ClientError::UnexpectedResponse(
                "expected service pipeline invoked",
            )),
        }
    }

    /// Relay a wire-encoded payload onto the server's plugin event
    /// bus under `kind`. The server looks up the registered channel's
    /// decoder and invokes it; channels without a registered decoder
    /// silently drop the payload (returns `emitted = false`).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails transport/protocol
    /// validation or if the server's decoder returns an error.
    pub async fn emit_on_plugin_bus(
        &mut self,
        kind: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<bool> {
        match self
            .request(Request::EmitOnPluginBus {
                kind: kind.into(),
                payload,
            })
            .await?
        {
            ResponsePayload::PluginBusEmitted { emitted } => Ok(emitted),
            _ => Err(ClientError::UnexpectedResponse(
                "expected plugin bus emitted",
            )),
        }
    }

    /// Execute a raw kernel request and return the full response envelope payload.
    ///
    /// # Errors
    ///
    /// Returns an error if transport/protocol validation fails.
    pub async fn request_raw(&mut self, request: Request) -> Result<Response> {
        let result = self.request_raw_unobserved(request).await;
        if let Err(error) = &result {
            self.transport_failure.observe(error);
        }
        result
    }

    fn admit(&mut self, request: &Request) -> Result<()> {
        self.refused_calls
            .admit(self.checked_service_contracts, request)
    }

    async fn request_raw_unobserved(&mut self, request: Request) -> Result<Response> {
        self.admit(&request)?;
        let request_id = self.take_request_id();
        let request_kind = request_kind_name(&request);
        let request_detail = request_detail(&request);
        let timeout_ms = self.timeout.as_millis();
        let started_at = switchy_time::Instant::now();
        debug!(
            request_id,
            request = request_kind,
            timeout_ms,
            "ipc.request.start"
        );
        let encode_started = switchy_time::Instant::now();
        let sent =
            with_negotiated_deadline(self.negotiated_protocol.as_ref(), self.timeout, request);
        let payload = encode(&sent)?;
        let (request, _) = sent.into_deadline_parts();
        let encode_us = encode_started.elapsed().as_micros();
        let envelope = Envelope::new(request_id, EnvelopeKind::Request, payload);

        let send_started = switchy_time::Instant::now();
        let write_timing = bmux_plugin_sdk::rt::time::timeout(
            self.timeout,
            self.stream.send_envelope_with_timing(&envelope),
        )
        .await
        .map_err(|_| {
            warn!(
                request_id,
                request = request_kind,
                request_detail = request_detail.as_str(),
                timeout_ms,
                phase = "send",
                duration_ms = started_at.elapsed().as_millis(),
                "ipc.request.timeout"
            );
            ClientError::Timeout(self.timeout)
        })??;
        let send_us = send_started.elapsed().as_micros();

        trace!(
            request_id,
            request = request_kind,
            duration_ms = started_at.elapsed().as_millis(),
            "ipc.request.sent"
        );

        let recv_started = switchy_time::Instant::now();
        let response_envelope =
            bmux_plugin_sdk::rt::time::timeout(self.timeout, self.stream.recv_envelope())
                .await
                .map_err(|_| {
                    warn!(
                        request_id,
                        request = request_kind,
                        request_detail = request_detail.as_str(),
                        timeout_ms,
                        phase = "recv",
                        duration_ms = started_at.elapsed().as_millis(),
                        "ipc.request.timeout"
                    );
                    ClientError::Timeout(self.timeout)
                })??;
        let recv_us = recv_started.elapsed().as_micros();

        validate_response_envelope(&response_envelope, request_id, request_kind, &started_at)?;

        let decode_started = switchy_time::Instant::now();
        let response: Response = decode(&response_envelope.payload).map_err(ClientError::from)?;
        let decode_us = decode_started.elapsed().as_micros();
        debug!(
            request_id,
            request = request_kind,
            response = response_kind_name(&response),
            duration_ms = started_at.elapsed().as_millis(),
            "ipc.request.done"
        );
        emit_ipc_request_timing(
            &request,
            request_id,
            response_kind_name(&response),
            IpcClientTiming {
                encode: encode_us,
                send: send_us,
                frame_encode: write_timing.frame_encode_us,
                socket_write: write_timing.socket_write_us,
                recv: recv_us,
                decode: decode_us,
                total: started_at.elapsed().as_micros(),
            },
        );
        Ok(response)
    }

    /// Return whether this principal can use force-local kill bypass.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn force_local_permitted(&mut self) -> Result<bool> {
        match self.request(Request::WhoAmIPrincipal).await? {
            ResponsePayload::PrincipalIdentity {
                force_local_permitted,
                ..
            } => Ok(force_local_permitted),
            _ => Err(ClientError::UnexpectedResponse(
                "expected principal identity",
            )),
        }
    }

    /// Ask server to stop gracefully.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn stop_server(&mut self) -> Result<()> {
        match self.request(Request::ServerStop).await? {
            ResponsePayload::ServerStopping => Ok(()),
            _ => Err(ClientError::UnexpectedResponse("expected server stopping")),
        }
    }

    /// Subscribe this client to server lifecycle events.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn subscribe_events(&mut self) -> Result<()> {
        match self.request(Request::SubscribeEvents).await? {
            ResponsePayload::EventsSubscribed => Ok(()),
            _ => Err(ClientError::UnexpectedResponse(
                "expected events subscribed response",
            )),
        }
    }

    /// Poll server lifecycle events for this client subscription.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn poll_events(&mut self, max_events: usize) -> Result<Vec<ServerEvent>> {
        match self.request(Request::PollEvents { max_events }).await? {
            ResponsePayload::EventBatch { events } => Ok(events),
            _ => Err(ClientError::UnexpectedResponse(
                "expected event batch response",
            )),
        }
    }

    /// Broker an sshenv device-seal request through an attached client.
    ///
    /// # Errors
    ///
    /// Returns an error if no attached client can satisfy the request.
    pub async fn device_seal_broker(&mut self, payload: Vec<u8>) -> Result<Vec<u8>> {
        match self.request(Request::DeviceSealBroker { payload }).await? {
            ResponsePayload::DeviceSealBrokered { payload } => Ok(payload),
            _ => Err(ClientError::UnexpectedResponse(
                "expected device seal brokered response",
            )),
        }
    }

    async fn request(&mut self, request: Request) -> Result<ResponsePayload> {
        let response = self.request_raw(request).await?;
        match response {
            Response::Ok(payload) => Ok(payload),
            Response::Err(error) => {
                debug!("server returned error {:?}: {}", error.code, error.message);
                Err(ClientError::ServerError {
                    code: error.code,
                    message: error.message,
                })
            }
        }
    }

    fn take_request_id(&mut self) -> u64 {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        request_id
    }
}

fn map_client_error(
    interface: &str,
    operation: &str,
    err: ClientError,
) -> TypedDispatchClientError {
    match err {
        ClientError::ServerError { code, message } => TypedDispatchClientError::server_code(
            interface,
            operation,
            code,
            format!("{code:?}: {message}"),
        ),
        ClientError::UnexpectedResponse(details) => {
            TypedDispatchClientError::unexpected_response(interface, operation, details)
        }
        other => TypedDispatchClientError::transport_failure(
            interface,
            operation,
            other.typed_transport_failure(),
            other.to_string(),
        ),
    }
}

/// The interfaces and operations a client already said it refused.
#[derive(Debug, Default)]
struct RefusedCalls(Option<Box<KnownCalls>>);

#[derive(Debug, Default)]
struct KnownCalls(BTreeSet<(String, String)>);

impl RefusedCalls {
    /// Refuse a service call that this connection's contract requirement does not allow. That is a
    /// mistake in this program, which its callers may take for an optional service that is missing:
    /// the log names each kind of call once.
    fn admit(&mut self, required: bool, request: &Request) -> Result<()> {
        let result = validate_service_representation(required, request);
        if let Err(error) = &result {
            let calls: Vec<(&str, &str)> = match request {
                Request::InvokeService {
                    interface_id,
                    operation,
                    ..
                } => vec![(interface_id, operation)],
                Request::InvokeServicePipeline { pipeline } => pipeline
                    .steps
                    .iter()
                    .filter(|step| validate_step(step).is_err())
                    .map(|step| (step.interface_id.as_str(), step.operation.as_str()))
                    .collect(),
                _ => Vec::new(),
            };
            for (interface, operation) in calls {
                if self
                    .0
                    .get_or_insert_default()
                    .0
                    .insert((interface.to_owned(), operation.to_owned()))
                {
                    warn!(interface, operation, %error, "service call not sent: it lacks its contract");
                }
            }
        }
        result
    }
}

fn validate_service_representation(required: bool, request: &Request) -> Result<()> {
    if !required {
        return Ok(());
    }
    match request {
        Request::InvokeService {
            interface_id,
            payload,
            ..
        } => validate_checked_payload(interface_id, payload),
        Request::InvokeServicePipeline { pipeline } => {
            pipeline.steps.iter().try_for_each(validate_step)
        }
        _ => Ok(()),
    }
}

fn validate_step(step: &bmux_ipc::ServicePipelineStep) -> Result<()> {
    match &step.payload {
        bmux_ipc::ServicePipelinePayload::Encoded { payload } => {
            validate_checked_payload(&step.interface_id, payload)
        }
        bmux_ipc::ServicePipelinePayload::JsonTemplate { .. } => Err(ClientError::ServerError {
            code: ErrorCode::UnsupportedRepresentation,
            message: "checked pipelines require invocation-bound encoded steps".into(),
        }),
    }
}

fn validate_checked_payload(interface_id: &str, payload: &[u8]) -> Result<()> {
    bmux_plugin_sdk::service_contract::interface_id_for(interface_id, payload)
        .map(|_| ())
        .map_err(|error| ClientError::ServerError {
            code: ErrorCode::UnsupportedRepresentation,
            message: error.to_string(),
        })
}

/// Name the plugin that makes a typed service request, when the connected
/// server negotiated [`bmux_ipc::CAPABILITY_SERVICE_CALLER_PLUGIN_V1`]. Others
/// get the plain request, which they attribute to the host.
///
/// `caller` must come from host state bound to an admitted invocation scope
/// (the selected instance's declaration), never from plugin payloads.
#[must_use]
pub fn attribute_service_request(
    negotiated: Option<&NegotiatedProtocol>,
    request: Request,
    caller: Option<&str>,
) -> Request {
    let supported = negotiated.is_some_and(|protocol| {
        protocol
            .capabilities
            .iter()
            .any(|capability| capability == bmux_ipc::CAPABILITY_SERVICE_CALLER_PLUGIN_V1)
    });
    match (caller, request) {
        (
            Some(caller_plugin_id),
            Request::InvokeService {
                capability,
                kind,
                interface_id,
                operation,
                payload,
            },
        ) if supported => Request::InvokeServiceAsPlugin {
            caller_plugin_id: caller_plugin_id.to_string(),
            capability,
            kind,
            interface_id,
            operation,
            payload,
        },
        (_, request) => request,
    }
}

impl TypedDispatchClient for BmuxClient {
    fn requires_service_contracts(&self) -> bool {
        self.checked_service_contracts
    }

    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl std::future::Future<Output = TypedDispatchClientResult<Vec<u8>>> + Send {
        let interface_owned = interface_id.to_string();
        let op_owned = operation.to_string();
        let cap_owned = capability.to_string();
        async move {
            let iface_for_err = interface_owned.clone();
            let op_for_err = op_owned.clone();
            match self
                .request(Request::InvokeService {
                    capability: cap_owned,
                    kind,
                    interface_id: interface_owned,
                    operation: op_owned,
                    payload,
                })
                .await
                .map_err(|err| map_client_error(&iface_for_err, &op_for_err, err))?
            {
                ResponsePayload::ServiceInvoked { payload } => Ok(payload),
                _ => Err(TypedDispatchClientError::unexpected_response(
                    iface_for_err,
                    op_for_err,
                    "expected service invoked",
                )),
            }
        }
    }
}

// ── Streaming client with server-push event support ──────────────────────────

/// Thread-safe map of in-flight request IDs to their response channels.
type PendingMap = Arc<
    switchy_async::sync::Mutex<
        BTreeMap<u64, switchy_async::sync::oneshot::Sender<Result<Response>>>,
    >,
>;

type TimedOutMap = Arc<switchy_async::sync::Mutex<BTreeMap<u64, TimedOutRequest>>>;

/// Server events a streaming client queues for its consumer (see
/// [`StreamingBmuxClient::event_receiver`]).
pub const EVENT_QUEUE_CAPACITY: usize = 1024;

/// Events a streaming client reads past a full queue while it awaits replies; past these its
/// consumer is taken to have stopped receiving, and the connection is closed.
pub const EVENT_OVERFLOW_LIMIT: usize = 16 * 1024;

/// Late replies remembered for timed-out requests (for their log line); older ones are
/// forgotten.
const TIMED_OUT_REMEMBERED: usize = 256;

/// What a streaming client's reader hands replies and events to.
struct ReaderQueues {
    pending: PendingMap,
    request_started: Arc<switchy_async::sync::Notify>,
    timed_out: TimedOutMap,
    event_tx: switchy_async::sync::mpsc::BoundedSender<ServerEvent>,
}

/// Hand a reply to the request awaiting it (a late or one-way reply is only logged).
async fn deliver_response(pending: &PendingMap, timed_out: &TimedOutMap, envelope: &Envelope) {
    let response_tx = pending.lock().await.remove(&envelope.request_id);
    if let Some(tx) = response_tx {
        match decode::<Response>(&envelope.payload) {
            Ok(response) => {
                let _ = tx.send(Ok(response));
            }
            Err(e) => {
                let _ = tx.send(Err(ClientError::Serialization(e)));
            }
        }
        return;
    }
    let timed_out_response = timed_out.lock().await.remove(&envelope.request_id);
    if let Some(timed_out) = timed_out_response {
        warn!(
            request_id = envelope.request_id,
            request = timed_out.request,
            request_detail = timed_out.detail,
            timed_out_elapsed_ms = timed_out.elapsed_ms,
            "streaming client received late response after timeout"
        );
    } else {
        // Expected when the caller used send_one_way() and the server predates
        // `core.no_reply.v1`: it still answers, but nobody waits. Log at trace to avoid noise.
        trace!(
            request_id = envelope.request_id,
            "streaming client received response for unknown request id"
        );
    }
}

/// What one turn of a streaming client's reader did.
enum ReaderTurn {
    /// Read an envelope (or failed to), handing the reader back.
    Read(
        StreamingClientReader,
        std::result::Result<Envelope, IpcTransportError>,
    ),
    /// Forwarded a held event, or was woken: look again.
    Again,
}

/// Read one envelope from `reader`, handing it back with the result.
async fn read_one_envelope(
    mut reader: StreamingClientReader,
) -> (
    StreamingClientReader,
    std::result::Result<Envelope, IpcTransportError>,
) {
    let result = reader.recv_envelope().await;
    (reader, result)
}

/// Hand `held` events on, in order, while the consumer's queue has room.
fn forward_held_events(
    event_tx: &switchy_async::sync::mpsc::BoundedSender<ServerEvent>,
    held: &mut std::collections::VecDeque<ServerEvent>,
) {
    while let Some(event) = held.pop_front() {
        match event_tx.try_send(event) {
            Ok(()) => {}
            Err(switchy_async::sync::mpsc::error::TrySendError::Full(event)) => {
                held.push_front(event);
                return;
            }
            Err(switchy_async::sync::mpsc::error::TrySendError::Closed(_)) => {
                held.clear();
                return;
            }
        }
    }
}

/// End a streaming connection's reading for `reason`: record it, and fail every request
/// awaiting a reply.
async fn fail_streaming_reader(
    pending: &PendingMap,
    disconnect_reason: &Arc<StdMutex<Option<String>>>,
    transport_failure: &TransportFailure,
    kind: std::io::ErrorKind,
    reason: String,
) {
    store_stream_disconnect_reason(disconnect_reason, reason.clone());
    transport_failure.record(reason.clone());
    let pending_requests = std::mem::take(&mut *pending.lock().await);
    for (_, tx) in pending_requests {
        let io_error = std::io::Error::new(kind, reason.clone());
        let _ = tx.send(Err(ClientError::Transport(IpcTransportError::Io(io_error))));
    }
}

#[derive(Debug, Clone)]
struct TimedOutRequest {
    request: &'static str,
    detail: String,
    elapsed_ms: u128,
}

/// The first transport failure a connection showed: its stream failed, or a
/// request got no reply within the client's timeout.
///
/// One connection's handles share it (a client and the streaming client made
/// from it), so a caller that handed the client to someone else can still tell
/// a lost connection from an application error, even when that error was
/// flattened into text on the way up (typed dispatch does this).
#[derive(Clone, Debug, Default)]
pub struct TransportFailure(Arc<StdMutex<Option<String>>>);

impl TransportFailure {
    /// The first failure recorded, if any.
    #[must_use]
    pub fn reason(&self) -> Option<String> {
        self.0.lock().ok().and_then(|reason| reason.clone())
    }

    fn record(&self, reason: String) {
        store_stream_disconnect_reason(&self.0, reason);
    }

    /// Record `error` when it says the connection itself failed.
    fn observe(&self, error: &ClientError) {
        if matches!(
            error,
            ClientError::Timeout(_) | ClientError::Transport(IpcTransportError::Io(_))
        ) {
            self.record(error.to_string());
        }
    }
}

fn store_stream_disconnect_reason(reason_slot: &Arc<StdMutex<Option<String>>>, reason: String) {
    if let Ok(mut slot) = reason_slot.lock()
        && slot.is_none()
    {
        *slot = Some(reason);
    }
}

fn format_stream_disconnect_reason(error: &IpcTransportError) -> String {
    match error {
        IpcTransportError::Io(io_error) if io_error.kind() == std::io::ErrorKind::UnexpectedEof => {
            format!("stream closed with unexpected EOF: {io_error}")
        }
        IpcTransportError::Io(io_error)
            if io_error.kind() == std::io::ErrorKind::ConnectionReset =>
        {
            format!("stream connection reset by peer: {io_error}")
        }
        IpcTransportError::Io(io_error) => format!("stream I/O failure: {io_error}"),
        IpcTransportError::FrameDecode(decode_error) => {
            format!("stream frame decode failure: {decode_error}")
        }
        IpcTransportError::FrameEncode(encode_error) => {
            format!("stream frame encode failure: {encode_error}")
        }
        IpcTransportError::UnsupportedEndpoint => "stream failed: unsupported endpoint".to_string(),
    }
}

/// Event-driven client that receives server-pushed events without polling.
///
/// After the initial handshake (performed as a regular [`BmuxClient`]), the
/// underlying socket is split into read/write halves. A background reader task
/// demuxes incoming frames: `Response` envelopes are routed by `request_id`,
/// `Event` envelopes are pushed to a channel consumed via [`event_receiver`].
///
/// Call [`enable_event_push`] after construction to enable server-side push
/// delivery.
#[derive(Debug)]
pub struct StreamingBmuxClient {
    checked_service_contracts: bool,
    refused_calls: RefusedCalls,
    transport_origin: Option<TransportOrigin>,
    locality: ConnectionLocality,
    writer: StreamingClientWriter,
    timeout: Duration,
    next_request_id: u64,
    principal_id: Uuid,
    negotiated_protocol: Option<NegotiatedProtocol>,
    pending: PendingMap,
    /// Wakes the reader when a request is registered: it reads replies again even while its
    /// consumer leaves the event queue full.
    request_started: Arc<switchy_async::sync::Notify>,
    timed_out: TimedOutMap,
    event_rx: switchy_async::sync::mpsc::BoundedReceiver<ServerEvent>,
    disconnect_reason: Arc<StdMutex<Option<String>>>,
    transport_failure: TransportFailure,
    /// Reads the connection; it holds the read half, so it is ended with the client.
    reader_task: ClientTask<()>,
}

impl Drop for StreamingBmuxClient {
    fn drop(&mut self) {
        // The writer half closes with the client; ending the reader releases the read half, so
        // the connection closes now rather than when the server next writes or hangs up.
        self.reader_task.abort();
    }
}

#[derive(Debug)]
enum StreamingClientWriter {
    Local(IpcStreamWriter),
    Bridge(ErasedIpcStreamWriter),
}

impl StreamingClientWriter {
    async fn send_envelope(
        &mut self,
        envelope: &Envelope,
    ) -> std::result::Result<(), IpcTransportError> {
        match self {
            Self::Local(writer) => writer.send_envelope(envelope).await,
            Self::Bridge(writer) => writer.send_envelope(envelope).await,
        }
    }
}

#[derive(Debug)]
enum StreamingClientReader {
    Local(IpcStreamReader),
    Bridge(ErasedIpcStreamReader),
}

impl StreamingClientReader {
    async fn recv_envelope(&mut self) -> std::result::Result<Envelope, IpcTransportError> {
        match self {
            Self::Local(reader) => reader.recv_envelope().await,
            Self::Bridge(reader) => reader.recv_envelope().await,
        }
    }
}

impl StreamingBmuxClient {
    /// Set the response deadline for subsequent requests, and return the one before, as
    /// [`BmuxClient::set_request_timeout`] does.
    pub const fn set_request_timeout(&mut self, timeout: Duration) -> Duration {
        let previous = self.timeout;
        self.timeout = timeout;
        previous
    }

    /// Upgrade an existing [`BmuxClient`] (already handshaken) into a streaming
    /// client. The `BmuxClient` is consumed; its socket is split and a reader
    /// task is spawned on the current tokio runtime.
    ///
    /// Supports both local IPC sockets and bridge streams.
    ///
    /// # Errors
    ///
    /// Returns an error if request/response frame processing cannot be
    /// initialized for the provided client stream.
    pub fn from_client(client: BmuxClient) -> Result<Self> {
        let BmuxClient {
            stream,
            timeout,
            next_request_id,
            principal_id,
            negotiated_protocol,
            checked_service_contracts,
            refused_calls,
            transport_origin,
            locality,
            transport_failure,
        } = client;

        // Both halves keep the frame compression the handshake agreed on.
        let (reader, writer) = match stream {
            ClientStream::Local(local_stream) => {
                let (reader, writer) = local_stream.into_split();
                (
                    StreamingClientReader::Local(reader),
                    StreamingClientWriter::Local(writer),
                )
            }
            ClientStream::Bridge(bridge_stream) => {
                let (reader, writer) = bridge_stream.into_split();
                (
                    StreamingClientReader::Bridge(reader),
                    StreamingClientWriter::Bridge(writer),
                )
            }
        };

        let pending: PendingMap = Arc::new(switchy_async::sync::Mutex::new(BTreeMap::new()));
        let timed_out: TimedOutMap = Arc::new(switchy_async::sync::Mutex::new(BTreeMap::new()));
        let (event_tx, event_rx) = switchy_async::sync::mpsc::channel(EVENT_QUEUE_CAPACITY);
        let disconnect_reason = Arc::new(StdMutex::new(None));
        let request_started = Arc::new(switchy_async::sync::Notify::new());

        let reader_pending = Arc::clone(&pending);
        let reader_request_started = Arc::clone(&request_started);
        let reader_timed_out = Arc::clone(&timed_out);
        let reader_disconnect_reason = Arc::clone(&disconnect_reason);
        let reader_failure = transport_failure.clone();
        let reader_task = spawn_task(async move {
            Self::reader_loop(
                reader,
                ReaderQueues {
                    pending: reader_pending,
                    request_started: reader_request_started,
                    timed_out: reader_timed_out,
                    event_tx,
                },
                reader_disconnect_reason,
                reader_failure,
            )
            .await;
        });

        Ok(Self {
            checked_service_contracts,
            refused_calls,
            transport_origin,
            locality,
            writer,
            timeout,
            next_request_id,
            principal_id,
            negotiated_protocol,
            pending,
            request_started,
            timed_out,
            event_rx,
            disconnect_reason,
            transport_failure,
            reader_task,
        })
    }

    #[must_use]
    pub const fn negotiated_protocol(&self) -> Option<&NegotiatedProtocol> {
        self.negotiated_protocol.as_ref()
    }

    /// The transport connector and target that opened this client, if any.
    #[must_use]
    pub const fn transport_origin(&self) -> Option<&TransportOrigin> {
        self.transport_origin.as_ref()
    }

    /// This connection's transport failure record.
    #[must_use]
    pub fn transport_failure(&self) -> TransportFailure {
        self.transport_failure.clone()
    }

    fn admit(&mut self, request: &Request) -> Result<()> {
        self.refused_calls
            .admit(self.checked_service_contracts, request)
    }

    /// Where this connection's server is.
    #[must_use]
    pub const fn locality(&self) -> ConnectionLocality {
        self.locality
    }

    /// Whether this client reached its server without a transport connector.
    #[must_use]
    pub const fn is_local_transport(&self) -> bool {
        self.transport_origin.is_none()
    }

    /// Background reader loop that demuxes incoming envelopes.
    async fn reader_loop(
        reader: StreamingClientReader,
        queues: ReaderQueues,
        disconnect_reason: Arc<StdMutex<Option<String>>>,
        transport_failure: TransportFailure,
    ) {
        let ReaderQueues {
            pending,
            request_started,
            timed_out,
            event_tx,
        } = queues;
        // Events read while the consumer's queue was full, in order.
        let mut held = std::collections::VecDeque::new();
        // The read in progress owns the reader, so it is kept across turns of the loop: set
        // aside, never dropped, while reading waits.
        let mut reading = Box::pin(read_one_envelope(reader));
        loop {
            forward_held_events(&event_tx, &mut held);
            // While events wait for room and no request awaits a reply, stop reading (the
            // server holds or drops what it would send) until the consumer makes room or asks
            // something. Held events go on as room is made, while reading too.
            let read = held.is_empty() || !pending.lock().await.is_empty();
            let turn = switchy_async::select! {
                (returned, result) = &mut reading, if read => ReaderTurn::Read(returned, result),
                permit = event_tx.reserve(), if !held.is_empty() => {
                    if let Ok(permit) = permit {
                        if let Some(event) = held.pop_front() {
                            permit.send(event);
                        }
                    } else {
                        held.clear();
                    }
                    ReaderTurn::Again
                }
                () = request_started.notified(), if !read => ReaderTurn::Again,
            };
            let ReaderTurn::Read(returned, result) = turn else {
                continue;
            };
            reading = Box::pin(read_one_envelope(returned));
            let envelope = match result {
                Ok(envelope) => envelope,
                Err(error) => {
                    let reason = format_stream_disconnect_reason(&error);
                    let kind = match &error {
                        IpcTransportError::Io(io_error) => io_error.kind(),
                        _ => std::io::ErrorKind::BrokenPipe,
                    };
                    fail_streaming_reader(
                        &pending,
                        &disconnect_reason,
                        &transport_failure,
                        kind,
                        reason,
                    )
                    .await;
                    return;
                }
            };

            match envelope.kind {
                EnvelopeKind::Response => {
                    deliver_response(&pending, &timed_out, &envelope).await;
                }
                EnvelopeKind::Event => match decode::<ServerEvent>(&envelope.payload) {
                    Ok(event) => {
                        if held.is_empty() {
                            if let Err(switchy_async::sync::mpsc::error::TrySendError::Full(
                                event,
                            )) = event_tx.try_send(event)
                            {
                                held.push_back(event);
                            }
                        } else {
                            held.push_back(event);
                        }
                        if held.len() > EVENT_OVERFLOW_LIMIT {
                            fail_streaming_reader(
                                &pending,
                                &disconnect_reason,
                                &transport_failure,
                                std::io::ErrorKind::OutOfMemory,
                                format!(
                                    "server events overflowed: the client stopped receiving them \
                                     ({EVENT_OVERFLOW_LIMIT} held past a full queue of \
                                     {EVENT_QUEUE_CAPACITY})"
                                ),
                            )
                            .await;
                            return;
                        }
                    }
                    Err(e) => {
                        warn!("streaming client failed to decode event: {e:#}");
                    }
                },
                EnvelopeKind::Request => {
                    warn!("streaming client received unexpected request envelope");
                }
            }
        }
    }

    /// Borrow the event receiver for use in `switchy_async::select!`. It holds at most
    /// [`EVENT_QUEUE_CAPACITY`] events: while it is full the client stops reading its
    /// connection (except for replies to requests it awaits), so a consumer that stops receiving
    /// is not buffered without bound.
    pub const fn event_receiver(
        &mut self,
    ) -> &mut switchy_async::sync::mpsc::BoundedReceiver<ServerEvent> {
        &mut self.event_rx
    }

    #[must_use]
    pub fn disconnect_reason(&self) -> Option<String> {
        self.disconnect_reason
            .lock()
            .ok()
            .and_then(|reason| reason.clone())
    }

    /// Return this connection's principal identity.
    #[must_use]
    pub const fn principal_id(&self) -> Uuid {
        self.principal_id
    }

    /// Execute a request and return the full response.
    ///
    /// # Errors
    ///
    /// Returns an error if transport, serialization, or timeout occurs.
    pub async fn request_raw(&mut self, request: Request) -> Result<Response> {
        self.start_request(request).await?.await
    }

    async fn send_pending_request(&mut self, request_id: u64, envelope: &Envelope) -> Result<()> {
        match bmux_plugin_sdk::rt::time::timeout(self.timeout, self.writer.send_envelope(envelope))
            .await
        {
            Ok(Ok(())) => Ok(()),
            result => {
                self.pending.lock().await.remove(&request_id);
                let error = match result {
                    Ok(Err(error)) => ClientError::Transport(error),
                    Err(_) => ClientError::Timeout(self.timeout),
                    Ok(Ok(())) => unreachable!(),
                };
                self.transport_failure.observe(&error);
                Err(error)
            }
        }
    }

    /// Send on this authenticated connection, returning an independently owned reply future.
    ///
    /// # Errors
    /// Returns an error if serialization or sending fails.
    pub async fn start_request(
        &mut self,
        request: Request,
    ) -> Result<impl std::future::Future<Output = Result<Response>> + Send + 'static> {
        self.admit(&request)?;
        let request_id = self.take_request_id();
        let request_kind = request_kind_name(&request);
        let request_detail = request_detail(&request);
        let started_at = switchy_time::Instant::now();
        debug!(
            request_id,
            request = request_kind,
            "streaming_ipc.request.start"
        );

        let encode_started = switchy_time::Instant::now();
        let sent =
            with_negotiated_deadline(self.negotiated_protocol.as_ref(), self.timeout, request);
        let payload = encode(&sent)?;
        let (request, _) = sent.into_deadline_parts();
        let encode_us = encode_started.elapsed().as_micros();
        let envelope = Envelope::new(request_id, EnvelopeKind::Request, payload);

        // Register pending response before sending to avoid races.
        let (tx, rx) = switchy_async::sync::oneshot::channel();
        {
            let mut map = self.pending.lock().await;
            map.insert(request_id, tx);
        }
        self.request_started.notify_one();

        let send_started = switchy_time::Instant::now();
        self.send_pending_request(request_id, &envelope).await?;
        let send_us = send_started.elapsed().as_micros();

        let timeout = self.timeout;
        let pending = Arc::clone(&self.pending);
        let timed_out = Arc::clone(&self.timed_out);
        let transport_failure = self.transport_failure.clone();
        let reply_task = spawn_task(async move {
            let recv_started = switchy_time::Instant::now();
            let response = bmux_plugin_sdk::rt::time::timeout(timeout, rx)
                .await
                .map_err(|_| {
                    transport_failure.record(format!("request timed out after {timeout:?}"));
                    let elapsed_ms = started_at.elapsed().as_millis();
                    warn!(
                        request_id,
                        request = request_kind,
                        request_detail = request_detail.as_str(),
                        timeout_ms = timeout.as_millis(),
                        elapsed_ms,
                        "streaming_ipc.request.timeout"
                    );
                    drop(spawn_task(async move {
                        pending.lock().await.remove(&request_id);
                        let mut remembered = timed_out.lock().await;
                        remembered.insert(
                            request_id,
                            TimedOutRequest {
                                request: request_kind,
                                detail: request_detail,
                                elapsed_ms,
                            },
                        );
                        // A reply that never comes is not remembered for ever.
                        while remembered.len() > TIMED_OUT_REMEMBERED {
                            remembered.pop_first();
                        }
                        drop(remembered);
                    }));
                    ClientError::Timeout(timeout)
                })?
                .map_err(|_| {
                    ClientError::Transport(IpcTransportError::Io(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "reader task dropped before response",
                    )))
                })??;
            let recv_us = recv_started.elapsed().as_micros();

            debug!(
                request_id,
                request = request_kind,
                response = response_kind_name(&response),
                duration_ms = started_at.elapsed().as_millis(),
                "streaming_ipc.request.done"
            );
            emit_ipc_request_timing(
                &request,
                request_id,
                response_kind_name(&response),
                IpcClientTiming {
                    encode: encode_us,
                    send: send_us,
                    frame_encode: 0,
                    socket_write: 0,
                    recv: recv_us,
                    decode: 0,
                    total: started_at.elapsed().as_micros(),
                },
            );
            Ok(response)
        });
        Ok(async move {
            reply_task.await.map_err(|error| {
                ClientError::Transport(IpcTransportError::Io(std::io::Error::other(error)))
            })?
        })
    }

    async fn request(&mut self, request: Request) -> Result<ResponsePayload> {
        let response = self.request_raw(request).await?;
        match response {
            Response::Ok(payload) => Ok(payload),
            Response::Err(error) => Err(ClientError::ServerError {
                code: error.code,
                message: error.message,
            }),
        }
    }

    fn take_request_id(&mut self) -> u64 {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        request_id
    }

    /// Send a request without waiting for a response.
    ///
    /// A server that negotiated [`bmux_ipc::CAPABILITY_NO_REPLY_V1`] is told
    /// so and sends none (and its provider need not wait to confirm the
    /// effect just for the reply); an older server still sends one, which the
    /// client silently discards. Use this for latency-sensitive operations
    /// where the response carries no essential information.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame cannot be written to the transport.
    pub async fn send_one_way(&mut self, request: Request) -> Result<()> {
        self.admit(&request)?;
        let request_id = self.take_request_id();
        let request_kind = request_kind_name(&request);
        trace!(
            request_id,
            request = request_kind,
            "streaming_ipc.one_way.send"
        );
        let request = without_negotiated_reply(self.negotiated_protocol.as_ref(), request);
        let payload = encode(&request)?;
        let envelope = Envelope::new(request_id, EnvelopeKind::Request, payload);
        // Deliberately do NOT register in self.pending — the response (if
        // any) will be silently dropped by the reader task.
        let result = self
            .writer
            .send_envelope(&envelope)
            .await
            .map_err(ClientError::Transport);
        if let Err(error) = &result {
            self.transport_failure.observe(error);
        }
        result
    }

    // ── Event push control ───────────────────────────────────────────────

    /// Enable server-push event delivery on this connection.
    ///
    /// After this call, the server will push `Event` frames asynchronously.
    /// Events are received via [`event_receiver`].
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn enable_event_push(&mut self) -> Result<()> {
        match self.request(Request::EnableEventPush).await? {
            ResponsePayload::EventPushEnabled => Ok(()),
            _ => Err(ClientError::UnexpectedResponse(
                "expected event push enabled",
            )),
        }
    }

    // ── Delegated request methods ────────────────────────────────────────

    /// Ping the server.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn ping(&mut self) -> Result<()> {
        match self.request(Request::Ping).await? {
            ResponsePayload::Pong => Ok(()),
            _ => Err(ClientError::UnexpectedResponse("expected pong")),
        }
    }

    /// Return principal identity information for this client and server control principal.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn whoami_principal(&mut self) -> Result<PrincipalIdentityInfo> {
        match self.request(Request::WhoAmIPrincipal).await? {
            ResponsePayload::PrincipalIdentity {
                principal_id,
                server_control_principal_id,
                force_local_permitted,
            } => Ok(PrincipalIdentityInfo {
                principal_id,
                server_control_principal_id,
                force_local_permitted,
            }),
            _ => Err(ClientError::UnexpectedResponse(
                "expected principal identity",
            )),
        }
    }

    /// Subscribe this client to server lifecycle events.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn subscribe_events(&mut self) -> Result<()> {
        match self.request(Request::SubscribeEvents).await? {
            ResponsePayload::EventsSubscribed => Ok(()),
            _ => Err(ClientError::UnexpectedResponse(
                "expected events subscribed",
            )),
        }
    }

    /// Poll server lifecycle events for this client subscription.
    ///
    /// # Errors
    ///
    /// Returns an error if request or response validation fails.
    pub async fn poll_events(&mut self, max_events: usize) -> Result<Vec<ServerEvent>> {
        match self.request(Request::PollEvents { max_events }).await? {
            ResponsePayload::EventBatch { events } => Ok(events),
            _ => Err(ClientError::UnexpectedResponse(
                "expected event batch response",
            )),
        }
    }

    /// Broker an sshenv device-seal request through an attached client.
    ///
    /// # Errors
    ///
    /// Returns an error if no attached client can satisfy the request.
    pub async fn device_seal_broker(&mut self, payload: Vec<u8>) -> Result<Vec<u8>> {
        match self.request(Request::DeviceSealBroker { payload }).await? {
            ResponsePayload::DeviceSealBrokered { payload } => Ok(payload),
            _ => Err(ClientError::UnexpectedResponse(
                "expected device seal brokered response",
            )),
        }
    }

    /// Respond to a device-seal broker request delivered over event push.
    ///
    /// # Errors
    ///
    /// Returns an error if the response is rejected.
    pub async fn respond_device_seal_broker(
        &mut self,
        request_id: switchy_uuid::Uuid,
        ok: bool,
        payload: Vec<u8>,
        error: Option<String>,
    ) -> Result<()> {
        match self
            .request(Request::DeviceSealBrokerResponse {
                request_id,
                ok,
                payload,
                error,
            })
            .await?
        {
            ResponsePayload::DeviceSealBrokerResponseAccepted => Ok(()),
            _ => Err(ClientError::UnexpectedResponse(
                "expected device seal broker response accepted",
            )),
        }
    }

    /// Invoke a generic service request over IPC.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails transport/protocol validation.
    pub async fn invoke_service_raw(
        &mut self,
        capability: impl Into<String>,
        kind: InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<Vec<u8>> {
        let capability = capability.into();
        let interface_id = interface_id.into();
        let operation = operation.into();
        let payload_len = payload.len();
        let total_timer = PhaseTimer::start();
        let response = self
            .request(Request::InvokeService {
                capability: capability.clone(),
                kind,
                interface_id: interface_id.clone(),
                operation: operation.clone(),
                payload,
            })
            .await?;
        match response {
            ResponsePayload::ServiceInvoked { payload } => {
                emit_phase_timing(
                    PhaseChannel::Service,
                    &service_client_invoke_phase_payload(
                        &capability,
                        kind,
                        &interface_id,
                        &operation,
                        payload_len,
                        payload.len(),
                        total_timer.elapsed_us(),
                    ),
                );
                Ok(payload)
            }
            _ => Err(ClientError::UnexpectedResponse("expected service invoked")),
        }
    }

    /// Invoke a generic service pipeline over IPC.
    ///
    /// # Errors
    ///
    /// Returns an error if a pipeline step fails or the response shape is unexpected.
    pub async fn invoke_service_pipeline_raw(
        &mut self,
        pipeline: ServicePipelineRequest,
    ) -> Result<Vec<ServicePipelineStepResult>> {
        let step_count = pipeline.steps.len();
        let total_timer = PhaseTimer::start();
        match self
            .request(Request::InvokeServicePipeline { pipeline })
            .await?
        {
            ResponsePayload::ServicePipelineInvoked { results } => {
                emit_phase_timing(
                    PhaseChannel::Service,
                    &service_client_pipeline_phase_payload(
                        step_count,
                        results.len(),
                        total_timer.elapsed_us(),
                    ),
                );
                Ok(results)
            }
            _ => Err(ClientError::UnexpectedResponse(
                "expected service pipeline invoked",
            )),
        }
    }

    /// Relay a wire-encoded payload onto the server's plugin event
    /// bus under `kind`. See [`BmuxClient::emit_on_plugin_bus`] for
    /// the full contract.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails transport/protocol
    /// validation or if the server's decoder returns an error.
    pub async fn emit_on_plugin_bus(
        &mut self,
        kind: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<bool> {
        match self
            .request(Request::EmitOnPluginBus {
                kind: kind.into(),
                payload,
            })
            .await?
        {
            ResponsePayload::PluginBusEmitted { emitted } => Ok(emitted),
            _ => Err(ClientError::UnexpectedResponse(
                "expected plugin bus emitted",
            )),
        }
    }

    // Typed recording methods removed from StreamingBmuxClient; callers
    // migrate to typed recording helpers in the CLI/runtime layer.
}

impl TypedDispatchClient for StreamingBmuxClient {
    fn requires_service_contracts(&self) -> bool {
        self.checked_service_contracts
    }

    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl std::future::Future<Output = TypedDispatchClientResult<Vec<u8>>> + Send {
        let interface_owned = interface_id.to_string();
        let op_owned = operation.to_string();
        let cap_owned = capability.to_string();
        async move {
            let iface_for_err = interface_owned.clone();
            let op_for_err = op_owned.clone();
            match self
                .request_raw(Request::InvokeService {
                    capability: cap_owned,
                    kind,
                    interface_id: interface_owned,
                    operation: op_owned,
                    payload,
                })
                .await
                .map_err(|err| map_client_error(&iface_for_err, &op_for_err, err))?
            {
                Response::Ok(ResponsePayload::ServiceInvoked { payload }) => Ok(payload),
                Response::Err(error) => Err(TypedDispatchClientError::server_code(
                    iface_for_err,
                    op_for_err,
                    error.code,
                    format!("{:?}: {}", error.code, error.message),
                )),
                Response::Ok(_) => Err(TypedDispatchClientError::unexpected_response(
                    iface_for_err,
                    op_for_err,
                    "expected service invoked",
                )),
            }
        }
    }
}

fn request_detail(request: &Request) -> String {
    match request {
        Request::InvokeService {
            capability,
            kind,
            interface_id,
            operation,
            ..
        } => format!(
            "capability={capability} kind={kind:?} interface={interface_id} operation={operation}"
        ),
        Request::InvokeServicePipeline { pipeline } => {
            format!("pipeline_steps={}", pipeline.steps.len())
        }
        Request::EmitOnPluginBus { kind, .. } => format!("event_kind={kind}"),
        _ => String::new(),
    }
}

const fn request_kind_name(request: &Request) -> &'static str {
    match request {
        Request::CurrentStreamProvenance => "current_stream_provenance",
        Request::Hello { .. } => "hello",
        Request::Ping => "ping",
        Request::WhoAmIPrincipal => "whoami_principal",
        Request::ServerStatus => "server_status",
        Request::ServerStop => "server_stop",
        Request::InvokeService { .. } => "invoke_service",
        Request::InvokeServiceAsPlugin { .. } => "invoke_service_as_plugin",
        Request::InvokeServicePipeline { .. } => "invoke_service_pipeline",
        Request::EmitOnPluginBus { .. } => "emit_on_plugin_bus",
        Request::SubscribeEvents => "subscribe_events",
        Request::PollEvents { .. } => "poll_events",
        Request::EnableEventPush => "enable_event_push",
        Request::DeviceSealBroker { .. } => "device_seal_broker",
        Request::DeviceSealBrokerResponse { .. } => "device_seal_broker_response",
        Request::WithDeadline { .. } => "with_deadline",
        Request::NoReply { .. } => "no_reply",
    }
}

/// `request` as sent on a connection that waits `timeout` for each reply:
/// with that deadline when the server negotiated
/// [`bmux_ipc::CAPABILITY_REQUEST_DEADLINE_V1`], so it can refuse work nobody
/// will wait for; unchanged for older servers.
fn with_negotiated_deadline(
    negotiated: Option<&NegotiatedProtocol>,
    timeout: Duration,
    request: Request,
) -> Request {
    let supported = negotiated.is_some_and(|negotiated| {
        negotiated
            .capabilities
            .iter()
            .any(|capability| capability == bmux_ipc::CAPABILITY_REQUEST_DEADLINE_V1)
    });
    if supported {
        request.with_deadline(timeout)
    } else {
        request
    }
}

/// `request` as sent on a connection that will not read its reply: marked
/// so when the server negotiated [`bmux_ipc::CAPABILITY_NO_REPLY_V1`] (it then
/// sends no reply), unchanged for older servers.
fn without_negotiated_reply(negotiated: Option<&NegotiatedProtocol>, request: Request) -> Request {
    let supported = negotiated.is_some_and(|negotiated| {
        negotiated
            .capabilities
            .iter()
            .any(|capability| capability == bmux_ipc::CAPABILITY_NO_REPLY_V1)
    });
    if supported {
        request.without_reply()
    } else {
        request
    }
}

fn validate_response_envelope(
    response_envelope: &Envelope,
    request_id: u64,
    request_kind: &str,
    started_at: &switchy_time::Instant,
) -> Result<()> {
    if response_envelope.request_id != request_id {
        warn!(
            request_id,
            request = request_kind,
            actual_request_id = response_envelope.request_id,
            duration_ms = started_at.elapsed().as_millis(),
            "ipc.request.id_mismatch"
        );
        return Err(ClientError::RequestIdMismatch {
            expected: request_id,
            actual: response_envelope.request_id,
        });
    }
    if response_envelope.kind != EnvelopeKind::Response {
        warn!(
            request_id,
            request = request_kind,
            actual_kind = ?response_envelope.kind,
            duration_ms = started_at.elapsed().as_millis(),
            "ipc.request.unexpected_envelope_kind"
        );
        return Err(ClientError::UnexpectedEnvelopeKind {
            expected: EnvelopeKind::Response,
            actual: response_envelope.kind,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct IpcClientTiming {
    encode: u128,
    send: u128,
    frame_encode: u128,
    socket_write: u128,
    recv: u128,
    decode: u128,
    total: u128,
}

fn emit_ipc_request_timing(
    request: &Request,
    request_id: u64,
    response: &'static str,
    timing: IpcClientTiming,
) {
    emit_phase_timing(
        PhaseChannel::Ipc,
        &ipc_client_request_phase_payload(request, request_id, response, timing),
    );
}

fn service_client_invoke_phase_payload(
    capability: &str,
    kind: InvokeServiceKind,
    interface_id: &str,
    operation: &str,
    payload_len: usize,
    response_len: usize,
    total_us: u128,
) -> serde_json::Value {
    PhasePayload::new("service.client_invoke")
        .service_fields(capability, format!("{kind:?}"), interface_id, operation)
        .field("payload_len", payload_len)
        .field("response_len", response_len)
        .field("total_us", total_us)
        .finish()
}

fn service_client_pipeline_phase_payload(
    step_count: usize,
    result_count: usize,
    total_us: u128,
) -> serde_json::Value {
    PhasePayload::new("service_pipeline.client_request")
        .field("step_count", step_count)
        .field("result_count", result_count)
        .field("total_us", total_us)
        .finish()
}

fn ipc_client_request_phase_payload(
    request: &Request,
    request_id: u64,
    response: &'static str,
    timing: IpcClientTiming,
) -> serde_json::Value {
    let mut payload = PhasePayload::new("ipc.client_request")
        .field("request", request_kind_name(request))
        .field("request_id", request_id)
        .field("response", response)
        .field("encode_us", timing.encode)
        .field("request_encode_us", timing.encode)
        .field("send_us", timing.send)
        .field("frame_encode_us", timing.frame_encode)
        .field("socket_write_us", timing.socket_write)
        .field("recv_us", timing.recv)
        .field("response_read_us", timing.recv)
        .field("decode_us", timing.decode)
        .field("response_decode_us", timing.decode)
        .field("total_us", timing.total);
    if let Request::InvokeService {
        capability,
        kind,
        interface_id,
        operation,
        payload: service_payload,
    } = request
    {
        payload = payload
            .service_fields(capability, format!("{kind:?}"), interface_id, operation)
            .field("service_payload_len", service_payload.len());
    } else if let Request::InvokeServicePipeline { pipeline } = request {
        payload = payload.field("pipeline_step_count", pipeline.steps.len());
    }
    payload.finish()
}

const fn response_kind_name(response: &Response) -> &'static str {
    match response {
        Response::Ok(payload) => match payload {
            ResponsePayload::CurrentStreamProvenance { .. } => "current_stream_provenance",
            ResponsePayload::Pong => "pong",
            ResponsePayload::PrincipalIdentity { .. } => "principal_identity",
            ResponsePayload::HelloNegotiated { .. } => "hello_negotiated",
            ResponsePayload::HelloIncompatible { .. } => "hello_incompatible",
            ResponsePayload::ServerStatus { .. } => "server_status",
            ResponsePayload::ServerStopping => "server_stopping",
            ResponsePayload::ServiceInvoked { .. } => "service_invoked",
            ResponsePayload::ServicePipelineInvoked { .. } => "service_pipeline_invoked",
            ResponsePayload::EventsSubscribed => "events_subscribed",
            ResponsePayload::EventBatch { .. } => "event_batch",
            ResponsePayload::EventPushEnabled => "event_push_enabled",
            ResponsePayload::PluginBusEmitted { .. } => "plugin_bus_emitted",
            ResponsePayload::DeviceSealBrokered { .. } => "device_seal_brokered",
            ResponsePayload::DeviceSealBrokerResponseAccepted => {
                "device_seal_broker_response_accepted"
            }
        },
        Response::Err(_) => "error",
    }
}

/// The codec this connection's frames are compressed with, if both ends agreed on one.
fn negotiated_codec(
    negotiated: Option<&NegotiatedProtocol>,
) -> Option<Arc<dyn bmux_ipc::compression::CompressionCodec>> {
    let id = negotiated_frame_codec(&negotiated?.capabilities);
    bmux_ipc::compression::resolve_codec(id).map(Arc::from)
}

/// Open the local endpoint. Inside a dynamic plugin library this process's
/// runtime is the host's, reached through plug-rt: the host connects on the
/// plugin's behalf (the plugin declares `unix-connect` and
/// `named-pipe-connect` host IO). A Unix socket's peer credentials are
/// reported and checked exactly as a direct connection checks them; a named
/// pipe is refused unless the current user owns it, as a direct connection
/// refuses it.
async fn connect_local(endpoint: &IpcEndpoint) -> Result<ClientStream> {
    if !bmux_plugin_sdk::rt::is_dynamic_build() {
        return Ok(ClientStream::Local(
            LocalIpcStream::connect(endpoint).await?,
        ));
    }
    match endpoint {
        #[cfg(unix)]
        IpcEndpoint::UnixSocket(path) => {
            let stream = bmux_plugin_sdk::rt::net::UnixStream::connect(path)
                .await
                .map_err(IpcTransportError::Io)?;
            let peer = stream.peer_uid().map_err(IpcTransportError::Io)?;
            bmux_ipc::transport::verify_peer_uid(
                peer,
                bmux_ipc::transport::IdentityPolicy::EffectiveUser,
            )?;
            Ok(ClientStream::Bridge(ErasedIpcStream::new(Box::new(stream))))
        }
        #[cfg(windows)]
        IpcEndpoint::WindowsNamedPipe(name) => {
            let stream = bmux_plugin_sdk::rt::net::NamedPipeStream::connect(name)
                .await
                .map_err(IpcTransportError::Io)?;
            Ok(ClientStream::Bridge(ErasedIpcStream::new(Box::new(stream))))
        }
        // The other platform's endpoint, refused as a direct connection refuses it.
        _ => Err(ClientError::Transport(
            IpcTransportError::UnsupportedEndpoint,
        )),
    }
}

/// The endpoint a server started with `paths` listens on: its socket, or its
/// named pipe on Windows.
#[must_use]
pub fn endpoint_from_paths(paths: &ConfigPaths) -> IpcEndpoint {
    #[cfg(unix)]
    {
        IpcEndpoint::unix_socket(paths.server_socket())
    }

    #[cfg(windows)]
    {
        IpcEndpoint::windows_named_pipe(paths.server_named_pipe())
    }
}

impl From<PrincipalIdError> for ClientError {
    fn from(error: PrincipalIdError) -> Self {
        match error {
            PrincipalIdError::Read { path, source } => Self::PrincipalIdRead {
                path: path.display().to_string(),
                source,
            },
            PrincipalIdError::Write { path, source } => Self::PrincipalIdWrite {
                path: path.display().to_string(),
                source,
            },
            PrincipalIdError::Invalid { path, value } => Self::PrincipalIdParse {
                path: path.display().to_string(),
                value,
            },
        }
    }
}

/// A client task: on the host runtime, or through plug-rt inside a dynamic
/// plugin, whose image has no runtime of its own (bundled plugin code and
/// hosts run them on the runtime directly).
enum ClientTask<T> {
    Runtime(switchy_async::task::JoinHandle<T>),
    PlugRt(bmux_plugin_sdk::rt::JoinHandle<T>),
}

fn spawn_task<F>(future: F) -> ClientTask<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    if bmux_plugin_sdk::rt::is_dynamic_build() {
        ClientTask::PlugRt(bmux_plugin_sdk::rt::spawn(future))
    } else {
        ClientTask::Runtime(switchy_async::task::spawn(future))
    }
}

impl<T> ClientTask<T> {
    fn abort(&self) {
        match self {
            Self::Runtime(task) => task.abort(),
            Self::PlugRt(task) => task.abort(),
        }
    }
}

impl<T> std::fmt::Debug for ClientTask<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClientTask")
    }
}

impl<T> std::future::Future for ClientTask<T> {
    type Output = std::result::Result<T, String>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.get_mut() {
            Self::Runtime(task) => std::pin::Pin::new(task)
                .poll(cx)
                .map(|result| result.map_err(|error| error.to_string())),
            Self::PlugRt(task) => std::pin::Pin::new(task)
                .poll(cx)
                .map(|result| result.map_err(|error| error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BmuxClient, ClientStream, ConnectionLocality, ConnectionPoolAcquireError,
        ConnectionPoolLimits, EndpointConnectionPool, InvokeServiceKind, RefusedCalls, Request,
        StreamingBmuxClient,
    };
    use bmux_ipc::transport::ErasedIpcStream;
    use std::time::Duration;
    use switchy_uuid::Uuid;

    /// Reads and writes what the handshake agreed on, before and after the client streams.
    #[switchy_async::test]
    async fn a_remote_connection_is_compressed_when_both_ends_allow_it() {
        use bmux_attach_image_protocol::CompressionId;
        use bmux_ipc::compression_policy::{
            CompressionPolicy, compression_capabilities, negotiated_frame_codec,
        };
        use bmux_ipc::{
            Envelope, EnvelopeKind, InvokeServiceKind, ProtocolContract, Request, Response,
            ResponsePayload,
        };

        let on = ConnectionLocality::Remote(CompressionPolicy::default());
        let off = ConnectionLocality::Remote(CompressionPolicy {
            enabled: false,
            ..CompressionPolicy::default()
        });
        for (near, far, expected) in [
            (on, on, CompressionId::Lz4),
            (on, off, CompressionId::None),
            (off, on, CompressionId::None),
            (ConnectionLocality::Local, on, CompressionId::None),
        ] {
            let (stream, peer) = switchy_async::io::duplex(1 << 20);
            let text = b"the same line of text again\n".repeat(5000);
            let answer = text.clone();
            let server = switchy_async::task::spawn(async move {
                let mut peer = ErasedIpcStream::new(Box::new(peer));
                let answered = |request: &Envelope, payload| {
                    let payload = bmux_ipc::encode(&Response::Ok(payload)).unwrap();
                    Envelope::new(request.request_id, EnvelopeKind::Response, payload)
                };
                let hello = peer.recv_envelope().await.unwrap();
                let Request::Hello { contract, .. } = bmux_ipc::decode(&hello.payload).unwrap()
                else {
                    panic!("the first request is hello");
                };
                let mut own = bmux_ipc::default_supported_capabilities();
                own.extend(compression_capabilities(far));
                let negotiated = bmux_ipc::negotiate_protocol(
                    &contract,
                    &ProtocolContract::current(own),
                    bmux_ipc::CORE_PROTOCOL_CAPABILITIES,
                )
                .unwrap();
                let agreed = negotiated_frame_codec(&negotiated.capabilities);
                let reply = ResponsePayload::HelloNegotiated { negotiated };
                peer.send_envelope(&answered(&hello, reply)).await.unwrap();
                if let Some(codec) = bmux_ipc::compression::resolve_codec(agreed) {
                    peer.enable_frame_compression(codec.into());
                    peer.enable_frame_decompression();
                }
                while let Ok(request) = peer.recv_envelope().await {
                    let payload = answer.clone();
                    let reply = answered(&request, ResponsePayload::ServiceInvoked { payload });
                    peer.send_envelope(&reply).await.unwrap();
                }
                agreed
            });
            let mut client = BmuxClient::connect_with_bridge_stream(
                ErasedIpcStream::new(Box::new(stream)),
                Duration::from_secs(10),
                "compression-test",
                Uuid::new_v4(),
                near,
            )
            .await
            .unwrap();
            let query = InvokeServiceKind::Query;
            for _ in 0..2 {
                let read = client.invoke_service_raw("test", query, "test/v1", "text", Vec::new());
                assert_eq!(read.await.unwrap(), text);
            }
            let mut client = StreamingBmuxClient::from_client(client).unwrap();
            assert_eq!(client.locality(), near);
            for _ in 0..2 {
                let read = client.invoke_service_raw("test", query, "test/v1", "text", Vec::new());
                assert_eq!(read.await.unwrap(), text);
            }
            drop(client);
            assert_eq!(server.await.unwrap(), expected);
        }
    }

    mod error_class {
        use super::super::{
            ClientError, ErrorClass, ErrorCode, IpcTransportError, Request,
            TypedDispatchClientError, TypedServiceClientError, TypedTransportFailure,
            map_client_error, with_negotiated_deadline, without_negotiated_reply,
        };
        use std::io::ErrorKind;
        use std::time::Duration;

        fn io(kind: ErrorKind) -> ClientError {
            ClientError::Transport(IpcTransportError::Io(std::io::Error::new(kind, "x")))
        }

        #[test]
        fn requests_carry_the_timeout_as_a_deadline_only_to_servers_that_negotiated_it() {
            let negotiated = |capabilities: Vec<String>| bmux_ipc::NegotiatedProtocol {
                wire_epoch: bmux_ipc::CURRENT_WIRE_EPOCH,
                revision: bmux_ipc::CURRENT_PROTOCOL_REVISION,
                capabilities,
            };
            let timeout = Duration::from_millis(5_000);
            let with_deadline =
                negotiated(vec![bmux_ipc::CAPABILITY_REQUEST_DEADLINE_V1.to_string()]);
            assert_eq!(
                with_negotiated_deadline(Some(&with_deadline), timeout, Request::Ping),
                Request::Ping.with_deadline(timeout)
            );
            // Older servers (and the handshake, before negotiation) get the request unchanged.
            let older = negotiated(Vec::new());
            assert_eq!(
                with_negotiated_deadline(Some(&older), timeout, Request::Ping),
                Request::Ping
            );
            assert_eq!(
                with_negotiated_deadline(None, timeout, Request::Ping),
                Request::Ping
            );
        }

        #[test]
        fn one_way_requests_ask_for_no_reply_only_from_servers_that_negotiated_it() {
            let negotiated = |capabilities: Vec<String>| bmux_ipc::NegotiatedProtocol {
                wire_epoch: bmux_ipc::CURRENT_WIRE_EPOCH,
                revision: bmux_ipc::CURRENT_PROTOCOL_REVISION,
                capabilities,
            };
            let no_reply = negotiated(vec![bmux_ipc::CAPABILITY_NO_REPLY_V1.to_string()]);
            assert_eq!(
                without_negotiated_reply(Some(&no_reply), Request::Ping),
                Request::Ping.without_reply()
            );
            let older = negotiated(Vec::new());
            assert_eq!(
                without_negotiated_reply(Some(&older), Request::Ping),
                Request::Ping
            );
            assert_eq!(without_negotiated_reply(None, Request::Ping), Request::Ping);
        }

        #[test]
        fn a_missing_service_is_told_from_a_refused_one_in_every_error_shape() {
            use bmux_plugin_sdk::{RemoteAccessDenied, RouteAccess};
            for (denied, absent) in [
                (RemoteAccessDenied::Undeclared, true),
                (RemoteAccessDenied::NotGranted(RouteAccess::Input), false),
            ] {
                let error = || ClientError::ServerError {
                    code: ErrorCode::PermissionDenied,
                    message: denied.refusal("iface.op"),
                };
                assert_eq!(error().is_service_absent(), absent, "{denied}");
                let typed =
                    TypedServiceClientError::Dispatch(map_client_error("iface", "op", error()));
                assert_eq!(typed.is_service_absent(), absent, "{typed}");
                assert_eq!(
                    ClientError::from_typed_service_error("op", &typed).is_service_absent(),
                    absent
                );
            }
        }

        #[test]
        fn client_errors_classify_by_kind() {
            assert_eq!(
                ClientError::Timeout(Duration::from_secs(5)).class(),
                ErrorClass::Transient
            );
            for kind in [
                ErrorKind::UnexpectedEof,
                ErrorKind::ConnectionReset,
                ErrorKind::BrokenPipe,
                ErrorKind::ConnectionAborted,
                ErrorKind::Other,
            ] {
                assert_eq!(io(kind).class(), ErrorClass::ConnectionLost, "{kind:?}");
            }
            for (code, class) in [
                (ErrorCode::Timeout, ErrorClass::Transient),
                (ErrorCode::Unavailable, ErrorClass::Transient),
                (ErrorCode::NotFound, ErrorClass::Rejected),
                (ErrorCode::Internal, ErrorClass::Rejected),
                (ErrorCode::ServiceIncompatible, ErrorClass::Rejected),
            ] {
                let error = ClientError::ServerError {
                    code,
                    message: String::new(),
                };
                assert_eq!(error.class(), class, "{code:?}");
            }
            assert_eq!(
                ClientError::UnexpectedResponse("x").class(),
                ErrorClass::Protocol
            );
            assert_eq!(
                ClientError::RequestIdMismatch {
                    expected: 1,
                    actual: 2
                }
                .class(),
                ErrorClass::Protocol
            );
            assert_eq!(
                ClientError::Transport(IpcTransportError::UnsupportedEndpoint).class(),
                ErrorClass::Local
            );
            assert_eq!(
                ClientError::PrincipalIdParse {
                    path: "p".into(),
                    value: "v".into()
                }
                .class(),
                ErrorClass::Local
            );
        }

        /// A client error survives the trip through a typed service call:
        /// out through `map_client_error`, back through `from_typed_*`.
        fn round_trip(error: ClientError) -> ClientError {
            ClientError::from_typed_service_error(
                "some-op",
                &TypedServiceClientError::Dispatch(map_client_error("iface", "op", error)),
            )
        }

        #[test]
        fn typed_round_trip_keeps_timeout() {
            let error = round_trip(ClientError::Timeout(Duration::from_secs(5)));
            assert!(
                matches!(error, ClientError::Timeout(after) if after == Duration::from_secs(5)),
                "{error:?}"
            );
        }

        #[test]
        fn typed_round_trip_keeps_lost_connection_kind_and_context() {
            let error = round_trip(io(ErrorKind::ConnectionReset));
            let ClientError::Transport(IpcTransportError::Io(io_error)) = &error else {
                panic!("expected transport I/O, got {error:?}");
            };
            assert_eq!(io_error.kind(), ErrorKind::ConnectionReset);
            assert!(error.to_string().contains("some-op"), "{error}");
            assert_eq!(error.class(), ErrorClass::ConnectionLost);
        }

        #[test]
        fn typed_round_trip_keeps_server_code_and_message() {
            let error = round_trip(ClientError::ServerError {
                code: ErrorCode::NotFound,
                message: "gone".into(),
            });
            let ClientError::ServerError { code, message } = &error else {
                panic!("expected server error, got {error:?}");
            };
            assert_eq!(*code, ErrorCode::NotFound);
            assert!(
                message.contains("some-op typed dispatch failed"),
                "{message}"
            );
            assert!(message.contains("gone"), "{message}");
        }

        #[test]
        fn typed_round_trip_keeps_protocol_and_local_classes() {
            assert_eq!(
                round_trip(ClientError::UnexpectedResponse("expected service invoked")).class(),
                ErrorClass::Protocol
            );
            assert_eq!(
                round_trip(ClientError::RequestIdMismatch {
                    expected: 1,
                    actual: 2
                })
                .class(),
                ErrorClass::Protocol
            );
            assert_eq!(
                round_trip(ClientError::Transport(
                    IpcTransportError::UnsupportedEndpoint
                ))
                .class(),
                ErrorClass::Local
            );
            assert_eq!(
                ClientError::from_typed_service_error(
                    "op",
                    &TypedServiceClientError::Decode {
                        op: "op".into(),
                        details: "bad".into()
                    }
                )
                .class(),
                ErrorClass::Protocol
            );
        }

        #[test]
        fn host_unavailable_becomes_transient_server_error() {
            let error = ClientError::from_typed_dispatch_error(
                "op",
                &TypedDispatchClientError::transport_failure(
                    "iface",
                    "op",
                    TypedTransportFailure::Unavailable,
                    "full",
                ),
            );
            assert!(matches!(
                error,
                ClientError::ServerError {
                    code: ErrorCode::Unavailable,
                    ..
                }
            ));
            assert_eq!(error.class(), ErrorClass::Transient);
        }
    }

    #[test]
    fn checked_guard_rejects_raw_and_pipeline_bypass() {
        let raw = bmux_ipc::Request::InvokeService {
            capability: "example.read".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "state/v1".into(),
            operation: "get".into(),
            payload: vec![],
        };
        assert!(super::validate_service_representation(false, &raw).is_ok());
        assert!(super::validate_service_representation(true, &raw).is_err());
        let mut checked = raw;
        if let bmux_ipc::Request::InvokeService { payload, .. } = &mut checked {
            *payload = bmux_plugin_sdk::service_contract::encode("state/v1", &[7; 32], b"request")
                .unwrap();
        }
        assert!(super::validate_service_representation(true, &checked).is_ok());
        assert!(super::validate_service_representation(true, &bmux_ipc::Request::Ping).is_ok());
    }

    #[test]
    fn checked_pipeline_admits_encoded_steps_and_rejects_raw_templates_and_route_mismatch() {
        let payload =
            bmux_plugin_sdk::service_contract::encode("state/v1", &[7; 32], b"request").unwrap();
        let mut pipeline = bmux_ipc::ServicePipelineRequest {
            inputs: std::collections::BTreeMap::new(),
            steps: vec![bmux_ipc::ServicePipelineStep {
                capability: "example.read".into(),
                kind: bmux_ipc::InvokeServiceKind::Query,
                interface_id: "state/v1".into(),
                operation: "get".into(),
                payload: bmux_ipc::ServicePipelinePayload::Encoded { payload },
            }],
        };
        let validate = |pipeline: &bmux_ipc::ServicePipelineRequest| {
            super::validate_service_representation(
                true,
                &bmux_ipc::Request::InvokeServicePipeline {
                    pipeline: pipeline.clone(),
                },
            )
        };
        assert!(validate(&pipeline).is_ok());
        pipeline.steps[0].interface_id = "other/v1".into();
        assert!(validate(&pipeline).is_err());
        pipeline.steps[0].interface_id = "state/v1".into();
        pipeline.steps[0].payload = bmux_ipc::ServicePipelinePayload::Encoded {
            payload: b"raw".to_vec(),
        };
        assert!(validate(&pipeline).is_err());
        pipeline.steps[0].payload = bmux_ipc::ServicePipelinePayload::JsonTemplate {
            value: serde_json::json!({}),
            field_order: None,
        };
        assert!(matches!(
            validate(&pipeline),
            Err(super::ClientError::ServerError {
                code: bmux_ipc::ErrorCode::UnsupportedRepresentation,
                ..
            })
        ));
    }

    #[switchy_async::test]
    async fn request_timeout_can_be_scoped_and_restored_without_changing_identity() {
        let (stream, _peer) = switchy_async::io::duplex(8192);
        let principal_id = Uuid::new_v4();
        let mut client = BmuxClient {
            stream: ClientStream::Bridge(ErasedIpcStream::new(Box::new(stream))),
            timeout: Duration::from_millis(500),
            next_request_id: 7,
            principal_id,
            negotiated_protocol: None,
            checked_service_contracts: false,
            refused_calls: RefusedCalls::default(),
            transport_origin: None,
            locality: ConnectionLocality::Local,
            transport_failure: crate::TransportFailure::default(),
        };
        let previous = client.set_request_timeout(Duration::from_secs(30));
        assert_eq!(previous, Duration::from_millis(500));
        assert_eq!(client.timeout, Duration::from_secs(30));
        assert_eq!(
            client.set_request_timeout(previous),
            Duration::from_secs(30)
        );
        assert_eq!(client.timeout, Duration::from_millis(500));
        assert_eq!(client.principal_id(), principal_id);
        assert_eq!(client.next_request_id, 7);
    }

    #[switchy_async::test]
    async fn pooled_client_streaming_upgrade_holds_admission_until_drop() {
        let pool = EndpointConnectionPool::new(ConnectionPoolLimits {
            max_connections: 1,
            max_connections_per_endpoint: 1,
            max_idle_per_endpoint: 1,
        })
        .expect("valid pool limits");
        let principal_id = Uuid::new_v4();
        let stream = pool
            .acquire(
                "synthetic",
                bmux_plugin_sdk::rt::time::Instant::now() + Duration::from_secs(1),
                || async move {
                    let (bridge_stream, _peer_stream) = switchy_async::io::duplex(8 * 1024);
                    Ok::<_, std::convert::Infallible>(BmuxClient {
                        stream: ClientStream::Bridge(ErasedIpcStream::new(Box::new(bridge_stream))),
                        timeout: Duration::from_millis(500),
                        next_request_id: 1,
                        principal_id,
                        negotiated_protocol: None,
                        checked_service_contracts: false,
                        refused_calls: RefusedCalls::default(),
                        transport_origin: None,
                        locality: ConnectionLocality::Local,
                        transport_failure: crate::TransportFailure::default(),
                    })
                },
            )
            .await
            .expect("pooled client")
            .into_streaming()
            .expect("streaming conversion");
        assert_eq!(stream.principal_id(), principal_id);
        assert_eq!(pool.counts(), (1, 1, 0));

        let error = pool
            .acquire(
                "synthetic",
                bmux_plugin_sdk::rt::time::Instant::now() + Duration::from_millis(10),
                || async { unreachable!("saturated pool must not connect") },
            )
            .await
            .expect_err("streaming lease should apply backpressure");
        assert!(matches!(
            error,
            ConnectionPoolAcquireError::<std::convert::Infallible>::AdmissionTimedOut
        ));
        drop(stream);
        assert_eq!(pool.counts(), (0, 0, 0));
    }

    #[test]
    fn each_kind_of_refused_call_is_noted_once() {
        let call = |operation: &str, payload| Request::InvokeService {
            capability: "example.read".into(),
            kind: InvokeServiceKind::Query,
            interface_id: "example/v1".into(),
            operation: operation.into(),
            payload,
        };
        let checked =
            bmux_plugin_sdk::service_contract::encode("example/v1", &[1; 32], &[]).unwrap();
        let mut refused = RefusedCalls::default();
        for operation in ["get", "get", "list"] {
            let request = call(operation, vec![1]);
            assert!(refused.admit(true, &request).is_err());
            assert!(refused.admit(false, &request).is_ok());
        }
        assert!(refused.admit(true, &call("other", checked)).is_ok());
        let noted: Vec<_> = refused
            .0
            .as_ref()
            .unwrap()
            .0
            .iter()
            .map(|(_, operation)| operation.as_str())
            .collect();
        assert_eq!(noted, ["get", "list"]);
    }

    #[switchy_async::test]
    async fn replacement_connection_requires_v2_again_and_streaming_preserves_checked_mode() {
        let make_client = |capability: &str| {
            let (stream, _peer) = switchy_async::io::duplex(8192);
            BmuxClient {
                stream: ClientStream::Bridge(ErasedIpcStream::new(Box::new(stream))),
                timeout: Duration::from_millis(500),
                next_request_id: 1,
                principal_id: Uuid::new_v4(),
                negotiated_protocol: Some(bmux_ipc::NegotiatedProtocol {
                    wire_epoch: 1,
                    revision: 1,
                    capabilities: vec![capability.to_string()],
                }),
                checked_service_contracts: false,
                refused_calls: RefusedCalls::default(),
                transport_origin: None,
                locality: ConnectionLocality::Local,
                transport_failure: crate::TransportFailure::default(),
            }
        };
        let mut initial = make_client(bmux_ipc::CAPABILITY_SERVICE_CONTRACT_V2);
        initial.require_service_contracts().unwrap();
        let streaming = StreamingBmuxClient::from_client(initial).unwrap();
        assert!(bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(&streaming));
        let mut replacement = make_client("core.service_contract.v1");
        assert!(replacement.require_service_contracts().is_err());
        assert!(!bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(&replacement));
        let mut replacement = make_client(bmux_ipc::CAPABILITY_SERVICE_CONTRACT_V2);
        replacement.require_service_contracts().unwrap();
        assert!(bmux_plugin_sdk::TypedDispatchClient::requires_service_contracts(&replacement));
    }

    /// A streaming client over an in-memory connection, and the server's end of it.
    fn streaming_pair() -> (StreamingBmuxClient, ErasedIpcStream) {
        let (bridge_stream, peer_stream) = switchy_async::io::duplex(64 * 1024);
        let client = BmuxClient {
            stream: ClientStream::Bridge(ErasedIpcStream::new(Box::new(bridge_stream))),
            timeout: Duration::from_secs(30),
            next_request_id: 1,
            principal_id: Uuid::new_v4(),
            negotiated_protocol: None,
            checked_service_contracts: false,
            refused_calls: RefusedCalls::default(),
            transport_origin: None,
            locality: ConnectionLocality::Local,
            transport_failure: crate::TransportFailure::default(),
        };
        (
            StreamingBmuxClient::from_client(client).unwrap(),
            ErasedIpcStream::new(Box::new(peer_stream)),
        )
    }

    fn numbered_event(index: usize) -> bmux_ipc::Envelope {
        let event = bmux_ipc::Event::PluginBusEvent {
            kind: index.to_string(),
            payload: Vec::new(),
        };
        bmux_ipc::Envelope::new(
            0,
            bmux_ipc::EnvelopeKind::Event,
            bmux_ipc::encode(&event).unwrap(),
        )
    }

    fn event_number(event: &bmux_ipc::Event) -> usize {
        match event {
            bmux_ipc::Event::PluginBusEvent { kind, .. } => kind.parse().unwrap(),
            other => panic!("unexpected event {other:?}"),
        }
    }

    /// Answer the next request on `server` with a pong.
    async fn answer_one(
        reader: &mut bmux_ipc::transport::ErasedIpcStreamReader,
        writer: &mut bmux_ipc::transport::ErasedIpcStreamWriter,
    ) {
        let request = reader.recv_envelope().await.unwrap();
        let reply = bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::Pong);
        writer
            .send_envelope(&bmux_ipc::Envelope::new(
                request.request_id,
                bmux_ipc::EnvelopeKind::Response,
                bmux_ipc::encode(&reply).unwrap(),
            ))
            .await
            .unwrap();
    }

    /// A consumer that stops receiving events holds at most a full queue of them: the client
    /// stops reading its connection, yet still reads the reply to a request it awaits, and every
    /// event arrives, in order, once the consumer receives again.
    #[cfg_attr(
        feature = "simulator",
        ignore = "it sleeps, and outside a simulation run nothing moves the simulated clock"
    )]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_event_queue_holds_back_events_but_not_replies() {
        let (mut client, server) = streaming_pair();
        let (mut reader, mut writer) = server.into_split();
        let sent = super::EVENT_QUEUE_CAPACITY + 500;
        let server = switchy_async::task::spawn(async move {
            for index in 0..sent {
                writer.send_envelope(&numbered_event(index)).await.unwrap();
            }
            answer_one(&mut reader, &mut writer).await;
            (reader, writer)
        });
        // The queue fills, and the client stops reading what the server sends past it.
        let deadline = switchy_time::Instant::now() + Duration::from_secs(30);
        while client.event_rx.len() < super::EVENT_QUEUE_CAPACITY {
            assert!(
                switchy_time::Instant::now() < deadline,
                "the queue never filled"
            );
            switchy_async::time::sleep(Duration::from_millis(5)).await;
        }
        switchy_async::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !server.is_finished(),
            "the server is held back by the full queue"
        );
        // A request is still answered.
        let reply = switchy_async::time::timeout(
            Duration::from_secs(30),
            client.request_raw(bmux_ipc::Request::Ping),
        )
        .await
        .expect("the reply was read past the full queue")
        .unwrap();
        assert!(matches!(
            reply,
            bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::Pong)
        ));
        let _ends = server.await.unwrap();
        for expected in 0..sent {
            let event = client.event_receiver().recv().await.unwrap();
            assert_eq!(event_number(&event), expected);
        }
    }

    /// Events held past a full queue reach a consumer that makes room while a request is
    /// still awaited, though the server sends nothing more.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_events_reach_the_consumer_while_a_reply_is_awaited() {
        let (mut client, server) = streaming_pair();
        let (mut reader, mut writer) = server.into_split();
        let sent = super::EVENT_QUEUE_CAPACITY + 100;
        let (release_tx, release_rx) = switchy_async::sync::oneshot::channel::<()>();
        let server = switchy_async::task::spawn(async move {
            let request = reader.recv_envelope().await.unwrap();
            for index in 0..sent {
                writer.send_envelope(&numbered_event(index)).await.unwrap();
            }
            // Hold the reply until the consumer received every event.
            let _ = release_rx.await;
            let reply = bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::Pong);
            writer
                .send_envelope(&bmux_ipc::Envelope::new(
                    request.request_id,
                    bmux_ipc::EnvelopeKind::Response,
                    bmux_ipc::encode(&reply).unwrap(),
                ))
                .await
                .unwrap();
            (reader, writer)
        });
        let reply = client
            .start_request(bmux_ipc::Request::Ping)
            .await
            .expect("the request is sent");
        for expected in 0..sent {
            let event = switchy_async::time::timeout(
                Duration::from_secs(30),
                client.event_receiver().recv(),
            )
            .await
            .expect("held events arrive while the reply is awaited")
            .unwrap();
            assert_eq!(event_number(&event), expected);
        }
        release_tx.send(()).unwrap();
        assert!(matches!(
            reply.await.unwrap(),
            bmux_ipc::Response::Ok(bmux_ipc::ResponsePayload::Pong)
        ));
        let _ends = server.await.unwrap();
    }

    /// A consumer that never receives while it keeps awaiting replies is disconnected once the
    /// events read past its full queue reach the limit, rather than held without bound.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn events_overflowing_a_stalled_consumer_close_the_connection() {
        let (mut client, server) = streaming_pair();
        let (mut reader, mut writer) = server.into_split();
        let sent = super::EVENT_QUEUE_CAPACITY + super::EVENT_OVERFLOW_LIMIT + 1;
        let server = switchy_async::task::spawn(async move {
            // The request arrives first: the client reads on while it awaits the reply.
            let request = reader.recv_envelope().await.unwrap();
            for index in 0..sent {
                if writer.send_envelope(&numbered_event(index)).await.is_err() {
                    break;
                }
            }
            request.request_id
        });
        let error = switchy_async::time::timeout(
            Duration::from_secs(60),
            client.request_raw(bmux_ipc::Request::Ping),
        )
        .await
        .expect("the request failed rather than hang")
        .expect_err("the connection closed");
        assert!(error.to_string().contains("overflowed"), "{error}");
        assert!(
            client
                .disconnect_reason()
                .is_some_and(|reason| reason.contains("overflowed"))
        );
        let _ = server.await;
    }

    #[switchy_async::test]
    async fn streaming_client_upgrade_accepts_bridge_stream() {
        let (bridge_stream, _peer_stream) = switchy_async::io::duplex(8 * 1024);
        let principal_id = Uuid::new_v4();
        let client = BmuxClient {
            stream: ClientStream::Bridge(ErasedIpcStream::new(Box::new(bridge_stream))),
            timeout: Duration::from_millis(500),
            next_request_id: 1,
            principal_id,
            negotiated_protocol: None,
            checked_service_contracts: false,
            refused_calls: RefusedCalls::default(),
            transport_origin: None,
            locality: ConnectionLocality::Local,
            transport_failure: crate::TransportFailure::default(),
        };

        let streaming =
            StreamingBmuxClient::from_client(client).expect("bridge stream upgrade should work");
        assert_eq!(streaming.principal_id(), principal_id);
    }
}
