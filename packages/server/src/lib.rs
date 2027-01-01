#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Server component for bmux terminal multiplexer.

use bmux_attach_token_state::{AttachGrant, AttachTokenValidationError};
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::{Context, Result};
use bmux_ipc::compression::resolve_codec;
use bmux_ipc::compression_policy::{
    CompressionPolicy, ConnectionLocality, compression_capabilities, negotiated_frame_codec,
};
use bmux_ipc::transport::{ErasedIpcStream, IpcTransportError, LocalIpcListener};
use bmux_ipc::{
    CORE_PROTOCOL_CAPABILITIES, Envelope, EnvelopeKind, ErrorCode, ErrorResponse, Event,
    IpcEndpoint, ProtocolContract, Request, Response, ResponsePayload, ServicePipelinePayload,
    ServicePipelineRequest, ServicePipelineStepResult, decode, default_supported_capabilities,
    encode, negotiate_protocol,
};
use bmux_perf_telemetry::{
    PhaseChannel, PhasePayload, PhaseTimer, emit as emit_phase_timing, flush as flush_phase_timing,
};
use bmux_plugin::stream_admission::{
    StreamAdmissionBinding, StreamIngress, StreamIngressError, StreamIngressHandle,
};
use bmux_plugin_sdk::RouteAccess;
use bmux_plugin_sdk::{WireEventSink, WireEventSinkError};
use bmux_recording_protocol::{RecordingEventKind, RecordingRollingStartOptions};
use bmux_session_models::{ClientId, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
// simulation-safe: only names the type; every instant is read with `switchy_time`
use std::time::Instant;
use std::time::{Duration, UNIX_EPOCH};
use switchy_async::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use switchy_log::{Instrument as _, debug, error, info, warn};
use switchy_thread::sync::{Arc, Mutex};
use switchy_time::instant_now;
use switchy_uuid::Uuid;

use bmux_performance_state::{
    PerformanceCaptureSettings, PerformanceEventRateLimiter, PerformanceRecordingLevel,
    PerformanceSettingsReader, PerformanceSettingsStore,
};
use bmux_recording_runtime::RollingRecordingSettings;

mod host_events;
mod performance_settings_port;
mod repeated_errors;
mod request_scope;
pub use host_events::{HostEvent, HostEvents};

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ATTACH_TOKEN_TTL: Duration = Duration::from_secs(10);

const EVENT_PUSH_CHANNEL_CAPACITY: usize = 256;
const CONTROL_FRAME_CHANNEL_CAPACITY: usize = 32;
const BULK_FRAME_CHANNEL_CAPACITY: usize = 16;
/// How many control frames in a row a connection's writer sends before a
/// waiting bulk frame gets a turn (see `write_queued_frames`).
const CONTROL_FRAMES_PER_BULK_TURN: usize = 8;

const RETAINED_RECIPIENT_LIMIT: usize = 4096;
const RETAINED_KIND_LIMIT: usize = 64;
const RETAINED_KIND_BYTES: usize = 256;
const RETAINED_PAYLOAD_BYTES: usize = 256 * 1024;
const RETAINED_TOTAL_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct RetainedWireEvents {
    recipients: Mutex<BTreeMap<Uuid, RetainedRecipient>>,
    /// Plugin sources the push task pulls from for a recipient after a wake.
    pull_sources: Mutex<Vec<(String, bmux_plugin_sdk::WirePullSource)>>,
}

#[derive(Default)]
struct RetainedRecipient {
    values: BTreeMap<String, (Vec<u8>, bool)>,
    bytes: usize,
    ready: Arc<switchy_async::sync::Notify>,
    /// A pull source asked to be read for this recipient.
    woken: bool,
    /// Pull sources (by kind) holding data back for this recipient.
    held_back: std::collections::BTreeSet<String>,
    /// Told whether any source holds back (the recipient's transport).
    hold_back: Option<bmux_ipc::transport::HoldBackReporter>,
}

fn retained_error(message: &str) -> WireEventSinkError {
    WireEventSinkError::PublishFailed(message.into())
}

impl RetainedWireEvents {
    fn register(
        self: &Arc<Self>,
        recipient: Uuid,
        hold_back: Option<bmux_ipc::transport::HoldBackReporter>,
    ) -> Result<RetainedRegistration> {
        let mut recipients = self
            .recipients
            .lock()
            .map_err(|_| retained_error("poisoned retention lock"))?;
        bmux_error::ensure!(
            recipients.len() < RETAINED_RECIPIENT_LIMIT,
            "retained recipient limit exceeded"
        );
        bmux_error::ensure!(
            !recipients.contains_key(&recipient),
            "recipient already registered"
        );
        let entry = RetainedRecipient {
            hold_back,
            ..RetainedRecipient::default()
        };
        let ready = Arc::clone(&entry.ready);
        recipients.insert(recipient, entry);
        drop(recipients);
        Ok(RetainedRegistration {
            retention: Arc::clone(self),
            recipient,
            ready,
        })
    }

    fn publish(
        &self,
        recipient: Uuid,
        kind: String,
        payload: Vec<u8>,
    ) -> std::result::Result<(), WireEventSinkError> {
        if kind.len() > RETAINED_KIND_BYTES || payload.len() > RETAINED_PAYLOAD_BYTES {
            return Err(retained_error("retained kind or payload limit exceeded"));
        }
        let mut recipients = self
            .recipients
            .lock()
            .map_err(|_| retained_error("poisoned retention lock"))?;
        let entry = recipients
            .get_mut(&recipient)
            .ok_or_else(WireEventSinkError::recipient_disconnected)?;
        let old_bytes = entry
            .values
            .get(&kind)
            .map_or(0, |(value, _)| kind.len() + value.len());
        let bytes = entry.bytes - old_bytes + kind.len() + payload.len();
        if bytes > RETAINED_TOTAL_BYTES
            || (old_bytes == 0
                && entry.values.len() >= RETAINED_KIND_LIMIT
                && !entry.values.contains_key(&kind))
        {
            return Err(retained_error("retained recipient capacity exceeded"));
        }
        entry.bytes = bytes;
        entry.values.insert(kind, (payload, true));
        entry.ready.notify_one();
        drop(recipients);
        Ok(())
    }

    fn clear(&self, recipient: Uuid, kind: &str) -> std::result::Result<(), WireEventSinkError> {
        let mut recipients = self
            .recipients
            .lock()
            .map_err(|_| retained_error("poisoned retention lock"))?;
        let entry = recipients
            .get_mut(&recipient)
            .ok_or_else(WireEventSinkError::recipient_disconnected)?;
        if let Some((payload, _)) = entry.values.remove(kind) {
            entry.bytes -= kind.len() + payload.len();
        }
        drop(recipients);
        Ok(())
    }

    fn wake(&self, recipient: Uuid) -> std::result::Result<(), WireEventSinkError> {
        let mut recipients = self
            .recipients
            .lock()
            .map_err(|_| retained_error("poisoned retention lock"))?;
        let entry = recipients
            .get_mut(&recipient)
            .ok_or_else(WireEventSinkError::recipient_disconnected)?;
        entry.woken = true;
        entry.ready.notify_one();
        drop(recipients);
        Ok(())
    }

    /// The pull source of `kind` holds data back for `recipient` (or no
    /// longer does): tell the recipient's transport when that changes
    /// whether any source holds back.
    fn hold_back(
        &self,
        recipient: Uuid,
        kind: &str,
        held: bool,
    ) -> std::result::Result<(), WireEventSinkError> {
        let mut recipients = self
            .recipients
            .lock()
            .map_err(|_| retained_error("poisoned retention lock"))?;
        let entry = recipients
            .get_mut(&recipient)
            .ok_or_else(WireEventSinkError::recipient_disconnected)?;
        let before = !entry.held_back.is_empty();
        if held {
            if !entry.held_back.contains(kind) {
                if kind.len() > RETAINED_KIND_BYTES || entry.held_back.len() >= RETAINED_KIND_LIMIT
                {
                    return Err(retained_error("hold-back kind limit exceeded"));
                }
                entry.held_back.insert(kind.to_owned());
            }
        } else {
            entry.held_back.remove(kind);
        }
        let after = !entry.held_back.is_empty();
        let reporter = entry.hold_back.clone().filter(|_| before != after);
        drop(recipients);
        if let Some(reporter) = reporter {
            reporter(after);
        }
        Ok(())
    }

    /// Whether the recipient was woken since last asked, clearing it.
    fn take_wake(&self, recipient: Uuid) -> bool {
        self.recipients
            .lock()
            .ok()
            .and_then(|mut recipients| {
                recipients
                    .get_mut(&recipient)
                    .map(|entry| std::mem::take(&mut entry.woken))
            })
            .unwrap_or(false)
    }

    fn pull_sources(&self) -> Vec<(String, bmux_plugin_sdk::WirePullSource)> {
        self.pull_sources
            .lock()
            .map_or_else(|_| Vec::new(), |sources| sources.clone())
    }

    fn take_pending(&self, recipient: Uuid) -> Option<Event> {
        let mut recipients = self.recipients.lock().ok()?;
        let entry = recipients.get_mut(&recipient)?;
        let (kind, (payload, pending)) =
            entry.values.iter_mut().find(|(_, (_, pending))| *pending)?;
        *pending = false;
        let event = Event::PluginBusEvent {
            kind: kind.clone(),
            payload: payload.clone(),
        };
        drop(recipients);
        Some(event)
    }
}

/// Owns the live routing identity; cancellation retires retained values too.
struct RetainedRegistration {
    retention: Arc<RetainedWireEvents>,
    recipient: Uuid,
    ready: Arc<switchy_async::sync::Notify>,
}

impl Drop for RetainedRegistration {
    fn drop(&mut self) {
        if let Ok(mut recipients) = self.retention.recipients.lock() {
            recipients.remove(&self.recipient);
        }
    }
}

/// Main server implementation.
#[derive(Clone)]
pub struct BmuxServer {
    endpoint: IpcEndpoint,
    ipc_security: bmux_ipc::transport::UnixSecurityPolicy,
    state: Arc<ServerState>,
    shutdown_tx: watch::Sender<bool>,
}

struct ServerState {
    local_terminal_bound: std::sync::OnceLock<()>, // simulation-safe: the server's own, set once
    stream_provenance: bmux_plugin::stream_admission::StreamProvenanceRegistry,
    /// BPDL access classes declared for each routed service endpoint.
    route_access: Mutex<BTreeMap<ServiceEndpoint, DeclaredAccess>>,
    /// Interfaces and operations already logged as refused for their contract.
    refused_calls: Mutex<BTreeSet<(String, String)>>,
    /// Access classes plugins declare for their commands, by (plugin id,
    /// command name). The CLI bridge's `run_plugin` route takes the class of
    /// the command it runs.
    command_access: Mutex<BTreeMap<(String, String), RouteAccess>>,
    /// Connection limit shared by local and admitted streams. Acquired before
    /// a handler task exists, so a full server fails closed.
    transport_admission: Arc<switchy_async::sync::Semaphore>,
    /// Admitted streams handed in through the registered [`StreamIngressHandle`],
    /// taken by the accept loop when it starts.
    admitted_ingress: Mutex<Option<mpsc::UnboundedReceiver<AdmittedConnection>>>,
    /// Where admitted streams are handed in; offered to every activation.
    stream_ingress: StreamIngressHandle,
    /// Steps plugins run once every plugin is active, before the server
    /// reports itself ready.
    startup: bmux_plugin_runtime::startup::StartupRegistry,
    /// Steps plugins run in the shutdown phase each names.
    shutdown: bmux_plugin_runtime::shutdown::ShutdownRegistry,
    /// The shutdown progress this server publishes, which plugins advance
    /// through their activations' shutdown progress port.
    shutdown_progress: bmux_plugin_runtime::shutdown_progress::ShutdownProgress,
    /// The activation registrations of this server's plugins.
    registrations: bmux_plugin::ActivationRegistrationRegistry,
    /// The host's root plugin event bus. Plugins only ever receive scoped
    /// views of it through their activation capabilities.
    plugin_events: Arc<bmux_plugin::EventBus>,
    /// The extension points this server declares (its own and those its
    /// host program adds), and plugins' contributions to them.
    extension_points: Arc<bmux_plugin::ExtensionPoints>,
    /// The authorizers of requests on admitted streams
    /// (`bmux.host.remote-access/v1`).
    remote_access: bmux_plugin::host_remote_access::RemoteAccess,
    /// What plugins do as client connections start and end
    /// (`bmux.host.connections/v1`).
    connections: bmux_plugin::host_connections::Connections,
    attach_tokens: Arc<Mutex<AttachTokenManager>>,
    performance_settings: PerformanceSettingsStore,
    operation_lock: AsyncMutex<()>,
    event_hub: Mutex<EventHub>,
    /// Broadcast channel for pushing events to streaming clients.
    event_broadcast: switchy_async::sync::broadcast::Sender<Event>,
    /// The events for the program this server runs in.
    host_channel: host_events::HostChannel,
    event_push_clients: AsyncMutex<BTreeSet<ClientId>>,
    retained_wire_events: Arc<RetainedWireEvents>,
    client_principals: Arc<Mutex<BTreeMap<ClientId, Uuid>>>,
    /// The capabilities each connection negotiated, offered to plugins.
    client_capabilities: Arc<Mutex<BTreeMap<ClientId, Arc<[String]>>>>,
    /// What this server compresses on admitted streams.
    compression: CompressionPolicy,
    server_control_principal_id: Uuid,
    handshake_timeout: Duration,
    service_registry: Mutex<ServiceRegistry>,
    /// Service `(interface_id, operation)` routes promoted to the per-connection
    /// express ordered lane. An operation of `"*"` promotes every command
    /// operation on that interface.
    express_routes: switchy_thread::sync::RwLock<BTreeMap<String, BTreeSet<String>>>,
    service_resolver: Mutex<Option<Arc<ServiceResolverHandler>>>,
    /// The plugin bus kinds forwarded to streaming clients.
    plugin_forwarders: Mutex<Vec<PluginForwarder>>,
    #[cfg(feature = "device-seal")]
    device_seal_pending: AsyncMutex<BTreeMap<Uuid, DeviceSealPending>>,
}

#[cfg(feature = "device-seal")]
struct DeviceSealPending {
    target_client_id: ClientId,
    response_tx: oneshot::Sender<Vec<u8>>,
}

type PluginStateReplayer = Arc<dyn Fn() -> Option<Event> + Send + Sync>;

/// One plugin bus kind's way to streaming clients: at most one per kind, so
/// forwarding a kind again (its plugin was replaced) never sends it twice.
struct PluginForwarder {
    kind: String,
    /// Reads a state kind's retained value for clients that attach later.
    replay: Option<PluginStateReplayer>,
    task: switchy_async::task::JoinHandle<()>,
}

impl ServerState {
    /// What reads each forwarded state kind's retained value.
    fn state_replayers(&self) -> Vec<PluginStateReplayer> {
        self.plugin_forwarders.lock().map_or_else(
            |_| Vec::new(),
            |kept| kept.iter().filter_map(|kept| kept.replay.clone()).collect(),
        )
    }

    fn is_express_route(&self, interface_id: &str, operation: &str) -> bool {
        self.express_routes.read().is_ok_and(|routes| {
            !routes.is_empty()
                && routes
                    .get(interface_id)
                    .is_some_and(|ops| ops.contains(operation) || ops.contains("*"))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ServiceRoute {
    pub capability: String,
    pub kind: bmux_ipc::InvokeServiceKind,
    pub interface_id: String,
    pub operation: String,
}

/// A routed service endpoint: every operation of one interface.
type ServiceEndpoint = (String, bmux_ipc::InvokeServiceKind, String);

/// Where `service` is routed; `None` for an event service, which is not
/// invocable.
fn service_endpoint(service: &bmux_plugin_sdk::PluginService) -> Option<ServiceEndpoint> {
    let kind = match service.kind {
        bmux_plugin_sdk::ServiceKind::Query => bmux_ipc::InvokeServiceKind::Query,
        bmux_plugin_sdk::ServiceKind::Command => bmux_ipc::InvokeServiceKind::Command,
        bmux_plugin_sdk::ServiceKind::Event => return None,
    };
    Some((
        service.capability.as_str().to_string(),
        kind,
        service.interface_id.clone(),
    ))
}

/// Declared BPDL access classes of one service endpoint.
#[derive(Debug, Clone, Default)]
struct DeclaredAccess {
    interface: Option<RouteAccess>,
    operations: BTreeMap<String, RouteAccess>,
}

impl DeclaredAccess {
    fn for_operation(&self, operation: &str) -> Option<RouteAccess> {
        self.operations.get(operation).copied().or(self.interface)
    }
}

/// One admitted stream waiting for the accept loop, already charged against
/// the connection limit.
struct AdmittedConnection {
    stream: ErasedIpcStream,
    binding: Arc<StreamAdmissionBinding>,
    slot: ConnectionSlot,
}

/// One charged connection slot; dropping it frees the slot. Unlike a held
/// semaphore permit it is plain data, so queued connections carry no guard.
struct ConnectionSlot(Arc<switchy_async::sync::Semaphore>);

impl ConnectionSlot {
    fn try_acquire(admission: &Arc<switchy_async::sync::Semaphore>) -> Option<Self> {
        admission.try_acquire().ok()?.forget();
        Some(Self(Arc::clone(admission)))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

/// The server's [`StreamIngress`]: charges the connection limit synchronously
/// and queues the stream for the accept loop.
struct ServerStreamIngress {
    admission: Arc<switchy_async::sync::Semaphore>,
    queue: mpsc::UnboundedSender<AdmittedConnection>,
    shutdown: watch::Receiver<bool>,
}

impl StreamIngress for ServerStreamIngress {
    fn accept(
        &self,
        stream: ErasedIpcStream,
        binding: Arc<StreamAdmissionBinding>,
    ) -> std::result::Result<(), StreamIngressError> {
        if *self.shutdown.borrow() {
            return Err(StreamIngressError::Unavailable);
        }
        if binding.is_revoked() {
            return Err(StreamIngressError::Revoked);
        }
        let slot =
            ConnectionSlot::try_acquire(&self.admission).ok_or(StreamIngressError::AtCapacity)?;
        self.queue
            .send(AdmittedConnection {
                stream,
                binding,
                slot,
            })
            .map_err(|_| StreamIngressError::Unavailable)
    }
}

/// Maximum concurrent connections, local and admitted together.
const MAX_CONNECTIONS: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct ServiceInvokeOutput {
    pub payload: Vec<u8>,
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl From<Vec<u8>> for ServiceInvokeOutput {
    fn from(payload: Vec<u8>) -> Self {
        Self {
            payload,
            metadata: BTreeMap::new(),
        }
    }
}

type ServiceInvokeFuture = Pin<Box<dyn Future<Output = Result<ServiceInvokeOutput>> + Send>>;
type ServiceInvokeHandler =
    dyn Fn(ServiceRoute, ServiceInvokeContext, Vec<u8>) -> ServiceInvokeFuture + Send + Sync;
type ServiceResolverHandler = dyn Fn(ServiceRoute, Vec<u8>) -> ServiceInvokeFuture + Send + Sync;
/// A request-scoped streaming operation: event frames go to the sink in
/// order, synchronously, before the single terminal response.
type ServiceStreamHandler = dyn Fn(
        ServiceRoute,
        ServiceInvokeContext,
        Vec<u8>,
        bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> ServiceInvokeFuture
    + Send
    + Sync;

#[derive(Default)]
struct ServiceRegistry {
    handlers: BTreeMap<ServiceRoute, Arc<ServiceInvokeHandler>>,
    checked_handlers: std::collections::BTreeSet<ServiceRoute>,
    /// Streaming handlers; checked BPDL boundaries only.
    stream_handlers: BTreeMap<ServiceRoute, Arc<ServiceStreamHandler>>,
}

#[derive(Debug)]
struct ServiceCompatibilityError(&'static str);

impl std::fmt::Display for ServiceCompatibilityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ServiceCompatibilityError {}

fn service_invocation_error_code(error: &bmux_error::Error) -> ErrorCode {
    if error.downcast_ref::<ServiceCompatibilityError>().is_some() {
        return ErrorCode::ServiceIncompatible;
    }
    match error.downcast_ref::<bmux_plugin_sdk::PluginError>() {
        Some(bmux_plugin_sdk::PluginError::ServiceProtocol { .. }) => {
            ErrorCode::ServiceIncompatible
        }
        // The host gave up waiting; the request itself was not wrong.
        Some(bmux_plugin_sdk::PluginError::HostTimeout { .. }) => ErrorCode::Timeout,
        Some(bmux_plugin_sdk::PluginError::HostUnavailable { .. }) => ErrorCode::Unavailable,
        _ => ErrorCode::Internal,
    }
}

/// Kinds of refused calls the log names; their names come from clients.
const MAX_LOGGED_REFUSALS: usize = 256;

/// Log a call that was refused because it does not fit its provider's contract, once for each
/// interface and operation. Its caller may take that for an optional service that is missing.
fn log_refused_call(
    state: &ServerState,
    interface: &str,
    operation: &str,
    error: &bmux_error::Error,
) {
    if service_invocation_error_code(error) != ErrorCode::ServiceIncompatible {
        return;
    }
    let Ok(mut refused) = state.refused_calls.lock() else {
        return;
    };
    if refused.len() < MAX_LOGGED_REFUSALS
        && refused.insert((interface.to_owned(), operation.to_owned()))
    {
        drop(refused);
        warn!(interface, operation, error = %format!("{error:#}"), "service call refused");
    }
}

/// The operation name a route registers to handle every operation of its interface.
const WILDCARD_OPERATION: &str = "*";

impl ServiceRegistry {
    /// The streaming handler for `route` (exact operation, else the
    /// interface's wildcard). Streams cross checked BPDL boundaries only.
    fn stream_handler(
        &self,
        route: &ServiceRoute,
        payload: &[u8],
    ) -> Result<Arc<ServiceStreamHandler>> {
        if !bmux_plugin_sdk::service_contract::is_checked(payload)
            || bmux_plugin_sdk::service_contract::interface_id_for(&route.interface_id, payload)
                .is_err()
        {
            return Err(ServiceCompatibilityError(
                "streaming service calls need a checked frame for the routed interface",
            )
            .into());
        }
        self.stream_handlers
            .get(route)
            .or_else(|| {
                let wildcard = ServiceRoute {
                    operation: WILDCARD_OPERATION.to_owned(),
                    ..route.clone()
                };
                self.stream_handlers.get(&wildcard)
            })
            .cloned()
            .ok_or_else(|| {
                bmux_error::err!(
                    "no streaming provider for service capability='{}' interface='{}' operation='{}'",
                    route.capability,
                    route.interface_id,
                    route.operation
                )
            })
    }

    /// The invocation of `route` (its exact operation, else the interface's
    /// wildcard), or the route and payload back when nothing handles it. The
    /// route moves into its handler: finding it allocates nothing beyond the
    /// wildcard operation's name.
    fn dispatch(
        &self,
        mut route: ServiceRoute,
        context: ServiceInvokeContext,
        payload: Vec<u8>,
    ) -> std::result::Result<ServiceInvokeFuture, (ServiceRoute, Vec<u8>)> {
        let checked = bmux_plugin_sdk::service_contract::is_checked(&payload);
        if checked
            && bmux_plugin_sdk::service_contract::interface_id_for(&route.interface_id, &payload)
                .is_err()
        {
            return Ok(Box::pin(async {
                Err(
                    ServiceCompatibilityError("checked frame does not match routed interface")
                        .into(),
                )
            }));
        }
        if let Some(handler) = self.handlers.get(&route) {
            if checked && !self.checked_handlers.contains(&route) {
                return Ok(Box::pin(async {
                    Err(ServiceCompatibilityError(
                        "service handler has no checked BPDL contract boundary",
                    )
                    .into())
                }));
            }
            return Ok(handler(route, context, payload));
        }
        // Look the wildcard up under the route itself, its operation swapped
        // out for the lookup and back.
        let operation = std::mem::replace(&mut route.operation, WILDCARD_OPERATION.to_owned());
        let wildcard = self
            .handlers
            .get(&route)
            .map(|handler| (Arc::clone(handler), self.checked_handlers.contains(&route)));
        route.operation = operation;
        match wildcard {
            Some((_, false)) if checked => Ok(Box::pin(async {
                Err(ServiceCompatibilityError(
                    "service handler has no checked BPDL contract boundary",
                )
                .into())
            })),
            Some((handler, _)) => Ok(handler(route, context, payload)),
            None => Err((route, payload)),
        }
    }
}

#[derive(Clone)]
pub struct ServiceInvokeContext {
    host_dispatch_context: Option<Arc<dyn std::any::Any + Send + Sync>>,
    host_internal: bool,
    state: Arc<ServerState>,
    shutdown_tx: watch::Sender<bool>,
    client_id: ClientId,
    client_principal_id: Uuid,
    /// Plugin a host authenticated as the originator of this invocation.
    /// `None` for host-originated calls (CLI, attach, server internals).
    caller_plugin_id: Option<Arc<str>>,
    /// The client request this invocation serves: its deadline, and the
    /// nested calls it waits on. Captured when the context is built.
    scope: request_scope::RequestScope,
}

impl ServiceInvokeContext {
    /// When the client request this invocation serves stops waiting for its
    /// reply, if the client said. Host waits nested in the invocation should
    /// not outlast it.
    #[must_use]
    pub const fn request_deadline(&self) -> Option<Instant> {
        self.scope.deadline()
    }

    /// Whether the client of the request this invocation serves reads its
    /// reply. `false` only for the invocation a client sent as
    /// [`Request::NoReply`] itself: a provider may then skip work whose only
    /// purpose is the reply (waiting to confirm an effect it already queued),
    /// as long as the effect itself is unchanged. Calls nested in it are
    /// always answered.
    #[must_use]
    pub const fn reply_expected(&self) -> bool {
        self.scope.reply_expected()
    }

    /// This context serving a request with `deadline` (for hosts that run
    /// work on a client's behalf outside its connection, and for tests).
    #[must_use]
    pub fn with_request_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.scope = self.scope.with_deadline(deadline);
        self
    }

    /// Retain opaque Rust-local host context without changing transport authority.
    /// This value is never decoded from or serialized into a request.
    #[must_use]
    pub fn with_host_dispatch_context(
        mut self,
        context: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        self.host_dispatch_context = Some(context);
        self
    }

    /// Read a selected host context. A present value of the wrong type is an
    /// error, never permission to fall back to a fresh root authority.
    /// # Errors
    /// Returns an error if the retained host context has a different Rust type.
    pub fn host_dispatch_context<T: std::any::Any + Send + Sync>(&self) -> Result<Option<Arc<T>>> {
        self.host_dispatch_context
            .clone()
            .map(|context| {
                context
                    .downcast::<T>()
                    .map_err(|_| bmux_error::err!("host dispatch context type mismatch"))
            })
            .transpose()
    }

    /// Connected-client id on whose behalf this service invocation is
    /// dispatched. Plugin handlers use this to know which client made
    /// a request without a separate `WhoAmI` round-trip.
    #[must_use]
    pub const fn client_id(&self) -> ClientId {
        self.client_id
    }

    /// Connected client this invocation acts for, or `None` when the host
    /// issued the context itself. A host-internal context's client id is a
    /// synthetic per-context identity, never a connected client.
    #[must_use]
    pub const fn connected_client_id(&self) -> Option<ClientId> {
        if self.host_internal {
            None
        } else {
            Some(self.client_id)
        }
    }

    /// Plugin a host authenticated as the originator of this invocation, or
    /// `None` when the host itself originated it.
    ///
    /// Set only from host-derived identity: a host's bound plugin context or
    /// a [`Request::InvokeServiceAsPlugin`] accepted from a local stream.
    #[must_use]
    pub fn caller_plugin_id(&self) -> Option<&str> {
        self.caller_plugin_id.as_deref()
    }

    /// Attribute service invocations dispatched through this context to a
    /// plugin the host process authenticated. Host-only: the host derives
    /// `plugin_id` from a registration it issued, never from plugin input.
    #[must_use]
    pub fn with_caller_plugin_id(&self, plugin_id: &str) -> Self {
        Self {
            caller_plugin_id: Some(Arc::from(plugin_id)),
            ..self.clone()
        }
    }
}

impl ServiceInvokeContext {
    /// Observe the exact selected tuple after checking retained transport access.
    /// This does not invoke a provider or grant authority for a later request.
    /// Opaque fallback resolvers cannot establish authoritative absence.
    ///
    /// # Errors
    /// Returns an error for invalid routing metadata, unsupported service kinds,
    /// denied or invalid retained transport access, unavailable registry locks,
    /// or an opaque fallback resolver that prevents an authoritative answer.
    /// These failures are never reported as provider absence.
    pub fn selected_service_availability(
        &self,
        key: &bmux_plugin_sdk::typed_dispatch::ServiceAvailabilityKey,
    ) -> Result<bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability> {
        use bmux_plugin_sdk::typed_dispatch::SelectedServiceAvailability;
        key.validate()?;
        let kind = match key.kind {
            bmux_plugin_sdk::ServiceKind::Query => bmux_ipc::InvokeServiceKind::Query,
            bmux_plugin_sdk::ServiceKind::Command => bmux_ipc::InvokeServiceKind::Command,
            bmux_plugin_sdk::ServiceKind::Event => {
                bmux_error::bail!("event availability unsupported")
            }
        };
        let matches = |route: &ServiceRoute| {
            route.capability == key.capability
                && route.kind == kind
                && route.interface_id == key.interface_id
        };
        if !self.host_internal {
            // Denial is decided before observing registry presence.
            check_stream_origin(&self.state, self.client_id.0)?;
        }
        let registry = self
            .state
            .service_registry
            .lock()
            .map_err(|_| bmux_error::err!("service registry unavailable"))?;
        if registry.handlers.keys().any(matches) {
            return Ok(SelectedServiceAvailability::Present);
        }
        drop(registry);
        bmux_error::ensure!(
            self.state
                .service_resolver
                .lock()
                .map_err(|_| bmux_error::err!("service resolver unavailable"))?
                .is_none(),
            "opaque service resolver cannot establish selected availability"
        );
        Ok(SelectedServiceAvailability::Absent)
    }

    /// Resolve the current stream provenance directly from host state without
    /// request encoding or async dispatch.
    ///
    /// Host-internal contexts always report [`bmux_ipc::StreamProvenance::HostInternal`].
    /// Connected streams reflect the live host provenance registry, including
    /// revocation and disconnect invalidation.
    #[must_use]
    pub fn current_stream_provenance(&self) -> bmux_ipc::StreamProvenance {
        if self.host_internal {
            return bmux_ipc::StreamProvenance::HostInternal;
        }
        lookup_stream_provenance(&self.state.stream_provenance, self.client_id.0)
    }

    /// Answer the stream-metadata kernel request (current stream provenance),
    /// which never reaches service dispatch.
    /// `None` when the request is not a stream-metadata request.
    fn execute_stream_metadata_request(&self, request: &Request) -> Option<Response> {
        if matches!(request, Request::CurrentStreamProvenance) {
            return Some(Response::Ok(ResponsePayload::CurrentStreamProvenance {
                provenance: self.current_stream_provenance(),
            }));
        }
        None
    }

    /// Run a nested kernel request inside the client request this context
    /// serves: it inherits that request's deadline, and is recorded as a call
    /// the request waits on until it finishes.
    ///
    /// # Errors
    /// Returns an error if stream origin validation or request dispatch fails.
    pub async fn execute_request(&self, request: Request) -> Result<Response> {
        let _nested = self.scope.enter_nested(nested_call_label(&request));
        self.scope
            .nested()
            .run(self.execute_request_in_scope(request))
            .await
    }

    async fn execute_request_in_scope(&self, request: Request) -> Result<Response> {
        if let Some(response) = self.execute_stream_metadata_request(&request) {
            return Ok(response);
        }
        let request = match request {
            Request::InvokeService {
                capability,
                kind,
                interface_id,
                operation,
                payload,
            } if self.host_dispatch_context.is_some() => {
                let route = ServiceRoute {
                    capability,
                    kind,
                    interface_id,
                    operation,
                };
                if !self.host_internal {
                    check_stream_origin(&self.state, self.client_id.0)?;
                }
                let invocation = self
                    .state
                    .service_registry
                    .lock()
                    .map_err(|_| bmux_error::err!("service registry unavailable"))?
                    .dispatch(route, self.clone(), payload)
                    .ok()
                    .context("bound in-process selected service unavailable")?;
                return Ok(Response::Ok(ResponsePayload::ServiceInvoked {
                    payload: invocation.await?.payload,
                }));
            }
            request => request,
        };
        if self.host_internal {
            // Preserve host-internal origin across foundational facade calls;
            // no synthetic local Hello or metadata principal is involved.
            if let Request::InvokeService {
                capability,
                kind,
                interface_id,
                operation,
                payload,
            } = request
            {
                let route = ServiceRoute {
                    capability,
                    kind,
                    interface_id,
                    operation,
                };
                let invocation = self
                    .state
                    .service_registry
                    .lock()
                    .map_err(|_| bmux_error::err!("service registry unavailable"))?
                    .dispatch(route, self.clone(), payload)
                    .ok()
                    .context("host internal service unavailable")?;
                return Ok(Response::Ok(ResponsePayload::ServiceInvoked {
                    payload: invocation.await?.payload,
                }));
            }
            bmux_error::bail!("unsupported host internal kernel request");
        }
        // Every nested kernel dispatch retains and revalidates the host origin.
        if !self.host_internal
            && matches!(
                self.state.stream_provenance.lookup(self.client_id.0),
                bmux_plugin::stream_admission::StreamProvenance::Invalid
            )
        {
            bmux_error::bail!("invalid stream provenance");
        }
        if let Some(response) = self.execute_attributed_service_request(&request).await {
            return Ok(response);
        }
        dispatch_request(
            &self.state,
            &self.shutdown_tx,
            self.client_id,
            self.client_principal_id,
            request,
        )
        .await
    }

    /// Dispatch an `InvokeService` request under this context's plugin
    /// attribution. `None` when the context has no attribution or the
    /// request is not a service invocation.
    async fn execute_attributed_service_request(&self, request: &Request) -> Option<Response> {
        let (
            Some(caller_plugin_id),
            Request::InvokeService {
                capability,
                kind,
                interface_id,
                operation,
                payload,
            },
        ) = (self.caller_plugin_id.as_ref(), request)
        else {
            return None;
        };
        let route = ServiceRoute {
            capability: capability.clone(),
            kind: *kind,
            interface_id: interface_id.clone(),
            operation: operation.clone(),
        };
        Some(service_output_response(
            invoke_service_output_as(
                &self.state,
                &self.shutdown_tx,
                self.client_id,
                self.client_principal_id,
                route,
                payload.clone(),
                Some(Arc::clone(caller_plugin_id)),
            )
            .await,
        ))
    }

    /// Execute a raw request payload.
    ///
    /// # Errors
    /// Returns an error if decoding, handling, or encoding fails.
    pub async fn execute_raw(&self, request_payload: Vec<u8>) -> Result<Vec<u8>> {
        let request: Request =
            decode(&request_payload).context("failed decoding kernel bridge request payload")?;
        let response = self.execute_request(request).await?;
        encode(&response).context("failed encoding kernel bridge response payload")
    }

    /// Invoke one request-scoped streaming service operation through this
    /// context: the provider's event frames reach `events` in order before
    /// the terminal response payload is returned. Origin checks and plugin
    /// attribution are the unary `InvokeService` path's; the call is a
    /// nested call of the request this context serves. Dropping the future
    /// abandons the stream (the provider is cancelled).
    ///
    /// # Errors
    /// Invalid stream origin, no streaming provider for the route, a frame
    /// that is not checked for the routed interface, or the provider's
    /// failure.
    pub async fn invoke_service_stream(
        &self,
        route: ServiceRoute,
        payload: Vec<u8>,
        events: bmux_plugin_sdk::ServiceEventSinkHandle,
    ) -> Result<Vec<u8>> {
        let _nested = self
            .scope
            .enter_nested(format!("stream {}.{}", route.interface_id, route.operation));
        if !self.host_internal {
            check_stream_origin(&self.state, self.client_id.0)?;
        }
        let handler = self
            .state
            .service_registry
            .lock()
            .map_err(|_| bmux_error::err!("service registry unavailable"))?
            .stream_handler(&route, &payload)?;
        let interface_id = route.interface_id.clone();
        let operation = route.operation.clone();
        let invocation = handler(route, self.clone(), payload, events);
        let output = self
            .scope
            .nested()
            .run(request_scope::watch_invocation(
                &interface_id,
                &operation,
                invocation,
            ))
            .await?;
        Ok(output.payload)
    }
}

/// Every dispatch acting for a connection requires that connection's origin to
/// still be valid: unknown, closed and revoked streams are denied. Access
/// classes of admitted streams are checked once, where their requests enter
/// (see [`authorize_admitted_request`]); calls a plugin makes while serving
/// such a request are the plugin's own and are not re-classified.
fn check_stream_origin(state: &ServerState, id: Uuid) -> Result<()> {
    use bmux_plugin::stream_admission::StreamProvenance;
    match state.stream_provenance.lookup(id) {
        StreamProvenance::Local | StreamProvenance::Admitted(_) => Ok(()),
        StreamProvenance::Invalid => bmux_error::bail!("invalid stream origin"),
    }
}

/// The fixed access class of a kernel request on an admitted stream, or
/// `None` for service invocations, whose routes declare their own classes.
#[must_use]
pub const fn kernel_request_access(request: &Request) -> Option<RouteAccess> {
    match request {
        Request::Hello { .. }
        | Request::Ping
        | Request::WhoAmIPrincipal
        | Request::ServerStatus
        | Request::SubscribeEvents
        | Request::PollEvents { .. }
        | Request::EnableEventPush => Some(RouteAccess::Observe),
        Request::EmitOnPluginBus { .. } => Some(RouteAccess::Input),
        // Stopping the server, brokering the host's device seal and the
        // host-only kernel bridge are never reachable remotely. A
        // connection's deadline is unwrapped before its request is
        // authorized; a nested one is invalid (and never runs).
        Request::ServerStop
        | Request::DeviceSealBroker { .. }
        | Request::DeviceSealBrokerResponse { .. }
        | Request::CurrentStreamProvenance
        | Request::WithDeadline { .. }
        | Request::NoReply { .. } => Some(RouteAccess::OwnerLocal),
        Request::InvokeService { .. }
        | Request::InvokeServiceAsPlugin { .. }
        | Request::InvokeServicePipeline { .. } => None,
    }
}

/// Whether a route is the CLI bridge's `run_plugin`, which runs a plugin
/// command on the host and so takes that command's declared class.
fn is_plugin_command_bridge(
    capability: &str,
    kind: bmux_ipc::InvokeServiceKind,
    interface_id: &str,
    operation: &str,
) -> bool {
    capability == bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY
        && kind == bmux_ipc::InvokeServiceKind::Command
        && interface_id == bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1
        && operation == bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1
}

/// The class of the plugin command a `run_plugin` payload names, or `None`
/// (denied remotely) when the payload does not decode or the command
/// declares no class.
fn plugin_command_access(state: &ServerState, payload: &[u8]) -> Option<RouteAccess> {
    let payload = if bmux_plugin_sdk::service_contract::is_checked(payload) {
        bmux_plugin_sdk::service_contract::decode_for(
            bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1,
            bmux_plugin_sdk::cli_bridge::cli_command::SERVICE_CONTRACT,
            payload,
        )
        .ok()?
    } else {
        payload
    };
    let request: bmux_plugin_sdk::PluginCliCommandRequest =
        bmux_plugin_sdk::decode_service_message(payload).ok()?;
    state
        .command_access
        .lock()
        .ok()?
        .get(&(request.plugin_id, request.command_name))
        .copied()
}

fn declared_route_access(
    state: &ServerState,
    capability: &str,
    kind: bmux_ipc::InvokeServiceKind,
    interface_id: &str,
    operation: &str,
    payload: Option<&[u8]>,
) -> Option<RouteAccess> {
    if is_plugin_command_bridge(capability, kind, interface_id, operation) {
        // A templated pipeline payload names no command before it runs.
        return payload.and_then(|payload| plugin_command_access(state, payload));
    }
    state
        .route_access
        .lock()
        .ok()?
        .get(&(capability.to_string(), kind, interface_id.to_string()))
        .and_then(|declared| declared.for_operation(operation))
}

/// Authorize one request read from an admitted stream, before any effect.
/// Every route of a pipeline is checked before its first stage runs.
///
/// # Errors
/// Returns a caller-facing denial.
async fn authorize_admitted_request(
    state: &ServerState,
    binding: &StreamAdmissionBinding,
    request: &Request,
) -> std::result::Result<(), String> {
    let route = |capability: &str, kind, interface_id: &str, operation: &str, payload| {
        (
            declared_route_access(state, capability, kind, interface_id, operation, payload),
            format!("{interface_id}.{operation}"),
        )
    };
    let routes: Vec<(Option<RouteAccess>, String)> = match request {
        Request::InvokeService {
            capability,
            kind,
            interface_id,
            operation,
            payload,
        }
        | Request::InvokeServiceAsPlugin {
            capability,
            kind,
            interface_id,
            operation,
            payload,
            ..
        } => vec![route(
            capability,
            *kind,
            interface_id,
            operation,
            Some(payload),
        )],
        Request::InvokeServicePipeline { pipeline } => {
            // A template names its payload only once it is resolved, so its
            // route cannot be checked up front, and resolving it can copy an
            // input many times over. No remote client sends one: checked
            // clients refuse them and production pipelines send encoded steps.
            if pipeline.steps.iter().any(|step| {
                matches!(
                    step.payload,
                    bmux_ipc::ServicePipelinePayload::JsonTemplate { .. }
                )
            }) {
                return Err(
                    "templated pipeline steps are not accepted from remote connections".to_owned(),
                );
            }
            pipeline
                .steps
                .iter()
                .map(|step| {
                    let payload = match &step.payload {
                        bmux_ipc::ServicePipelinePayload::Encoded { payload } => {
                            Some(payload.as_slice())
                        }
                        bmux_ipc::ServicePipelinePayload::JsonTemplate { .. } => None,
                    };
                    route(
                        &step.capability,
                        step.kind,
                        &step.interface_id,
                        &step.operation,
                        payload,
                    )
                })
                .collect()
        }
        other => vec![(
            kernel_request_access(other),
            request_kind_name(other).to_string(),
        )],
    };
    let subject = binding.subject_id();
    for (access, name) in routes {
        state
            .remote_access
            .authorize(subject, access)
            .await
            .map_err(|denied| denied.refusal(&name))?;
    }
    Ok(())
}

async fn invoke_service_output(
    state: &Arc<ServerState>,
    shutdown_tx: &watch::Sender<bool>,
    client_id: ClientId,
    client_principal_id: Uuid,
    route: ServiceRoute,
    payload: Vec<u8>,
) -> Result<ServiceInvokeOutput> {
    invoke_service_output_as(
        state,
        shutdown_tx,
        client_id,
        client_principal_id,
        route,
        payload,
        None,
    )
    .await
}

fn service_output_response(result: Result<ServiceInvokeOutput>) -> Response {
    match result {
        Ok(output) => Response::Ok(ResponsePayload::ServiceInvoked {
            payload: output.payload,
        }),
        Err(error) => Response::Err(ErrorResponse {
            code: service_invocation_error_code(&error),
            message: format!("service invocation failed: {error:#}"),
        }),
    }
}

/// Whom a call is from that names its plugin ([`Request::InvokeServiceAsPlugin`]).
///
/// The name holds on same-user local streams, which are inside the host trust
/// boundary. On any other it only says that the call is a plugin's, not a
/// person's (see [`bmux_plugin_sdk::remote_caller`]), and is never taken for
/// a plugin of this host.
fn accepted_caller_plugin_attribution(
    state: &ServerState,
    client_id: ClientId,
    caller_plugin_id: &str,
) -> Option<Arc<str>> {
    let caller_plugin_id = caller_plugin_id.trim();
    if matches!(
        state.stream_provenance.lookup(client_id.0),
        bmux_plugin::stream_admission::StreamProvenance::Local
    ) {
        return (!caller_plugin_id.is_empty()).then(|| Arc::from(caller_plugin_id));
    }
    let named = bmux_plugin::PluginId::new(caller_plugin_id);
    let named = named.as_ref().map_or("", bmux_plugin::PluginId::as_str);
    Some(bmux_plugin_sdk::remote_caller(named).into())
}

async fn invoke_service_output_as(
    state: &Arc<ServerState>,
    shutdown_tx: &watch::Sender<bool>,
    client_id: ClientId,
    client_principal_id: Uuid,
    route: ServiceRoute,
    payload: Vec<u8>,
    caller_plugin_id: Option<Arc<str>>,
) -> Result<ServiceInvokeOutput> {
    check_stream_origin(state, client_id.0)?;
    let timing_enabled = PhaseChannel::Service.enabled();
    let total_timer = timing_enabled.then(PhaseTimer::start);
    let capability = route.capability.clone();
    let kind = route.kind;
    let interface_id = route.interface_id.clone();
    let operation = route.operation.clone();
    let invoke_context = ServiceInvokeContext {
        host_dispatch_context: None,
        host_internal: false,
        state: Arc::clone(state),
        shutdown_tx: shutdown_tx.clone(),
        client_id,
        client_principal_id,
        caller_plugin_id,
        scope: request_scope::RequestScope::current(),
    };
    let registry_timer = timing_enabled.then(PhaseTimer::start);
    let dispatch = {
        let registry = state
            .service_registry
            .lock()
            .map_err(|_| bmux_error::err!("service registry lock poisoned"))?;
        registry.dispatch(route, invoke_context, payload)
    };
    let registry_us = registry_timer.map_or(0, |t| t.elapsed_us());
    let resolver_timer = timing_enabled.then(PhaseTimer::start);
    let invocation = match dispatch {
        Ok(invocation) => Some(invocation),
        Err((route, payload)) => {
            if bmux_plugin_sdk::service_contract::is_checked(&payload) {
                return Err(ServiceCompatibilityError(
                    "no checked BPDL provider registered for service route",
                )
                .into());
            }
            let resolver = state
                .service_resolver
                .lock()
                .map_err(|_| bmux_error::err!("service resolver lock poisoned"))?
                .clone();
            resolver.map(|resolver| resolver(route, payload))
        }
    };
    let resolver_us = resolver_timer.map_or(0, |t| t.elapsed_us());

    let Some(invocation) = invocation else {
        return Err(bmux_error::err!(
            "no provider for service capability='{capability}' kind='{kind:?}' interface='{interface_id}' operation='{operation}'"
        ));
    };
    let invocation_timer = timing_enabled.then(PhaseTimer::start);
    let output = request_scope::watch_invocation(&interface_id, &operation, invocation).await?;
    if let Some(total_timer) = total_timer {
        let invocation_us = invocation_timer.map_or(0, |t| t.elapsed_us());
        emit_phase_timing(
            PhaseChannel::Service,
            &PhasePayload::new("service.server_invoke")
                .service_fields(&capability, format!("{kind:?}"), &interface_id, &operation)
                .field("client_id", client_id)
                .field("registry_us", registry_us)
                .field("resolver_us", resolver_us)
                .field("invocation_us", invocation_us)
                .field("response_payload_len", output.payload.len())
                .field("metadata_keys", output.metadata.len())
                .field("total_us", total_timer.elapsed_us())
                .finish(),
        );
    }
    Ok(output)
}

async fn execute_service_pipeline(
    state: &Arc<ServerState>,
    shutdown_tx: &watch::Sender<bool>,
    client_id: ClientId,
    client_principal_id: Uuid,
    pipeline: ServicePipelineRequest,
) -> Result<Vec<ServicePipelineStepResult>> {
    let timing_enabled = PhaseChannel::Service.enabled();
    let total_timer = timing_enabled.then(PhaseTimer::start);
    let step_count = pipeline.steps.len();
    if step_count > MAX_PIPELINE_STEPS {
        return Err(bmux_error::err!(
            "service pipeline has {step_count} steps; at most {MAX_PIPELINE_STEPS} are allowed"
        ));
    }
    let mut results = Vec::with_capacity(pipeline.steps.len());
    let mut metadata_by_step = Vec::with_capacity(pipeline.steps.len());
    for (step_index, step) in pipeline.steps.into_iter().enumerate() {
        let step_timer = timing_enabled.then(PhaseTimer::start);
        let resolve_timer = timing_enabled.then(PhaseTimer::start);
        let payload = resolve_pipeline_payload(&step.payload, &pipeline.inputs, &metadata_by_step)?;
        let payload_resolve_us = resolve_timer.map_or(0, |t| t.elapsed_us());
        let payload_len = payload.len();
        let capability = step.capability;
        let kind = step.kind;
        let interface_id = step.interface_id;
        let operation = step.operation;
        let route = ServiceRoute {
            capability: capability.clone(),
            kind,
            interface_id: interface_id.clone(),
            operation: operation.clone(),
        };
        let invoke_timer = timing_enabled.then(PhaseTimer::start);
        let output = invoke_service_output(
            state,
            shutdown_tx,
            client_id,
            client_principal_id,
            route,
            payload,
        )
        .await?;
        if let Some(step_timer) = step_timer {
            let invoke_us = invoke_timer.map_or(0, |t| t.elapsed_us());
            emit_phase_timing(
                PhaseChannel::Service,
                &PhasePayload::new("service_pipeline.step")
                    .service_fields(&capability, format!("{kind:?}"), &interface_id, &operation)
                    .field("client_id", client_id)
                    .field("step_index", step_index)
                    .field("payload_resolve_us", payload_resolve_us)
                    .field("invoke_us", invoke_us)
                    .field("request_payload_len", payload_len)
                    .field("response_payload_len", output.payload.len())
                    .field("metadata_keys", output.metadata.len())
                    .field("total_us", step_timer.elapsed_us())
                    .finish(),
            );
        }
        metadata_by_step.push(output.metadata.clone());
        results.push(ServicePipelineStepResult {
            payload: output.payload,
            metadata: output.metadata,
        });
    }
    if let Some(total_timer) = total_timer {
        emit_phase_timing(
            PhaseChannel::Service,
            &PhasePayload::new("service_pipeline.execute")
                .field("client_id", client_id)
                .field("step_count", step_count)
                .field("total_us", total_timer.elapsed_us())
                .finish(),
        );
    }
    Ok(results)
}

/// Most steps one service pipeline may carry. Production pipelines send one.
const MAX_PIPELINE_STEPS: usize = 64;

/// Most bytes (estimated as JSON) resolving one templated pipeline payload may
/// produce. Each `$input` or `$metadata` reference copies its value, so without
/// a budget a small template can expand without bound.
const PIPELINE_TEMPLATE_BYTE_BUDGET: usize = bmux_ipc::frame::MAX_FRAME_PAYLOAD_SIZE;

fn resolve_pipeline_payload(
    payload: &ServicePipelinePayload,
    inputs: &BTreeMap<String, serde_json::Value>,
    metadata_by_step: &[BTreeMap<String, serde_json::Value>],
) -> Result<Vec<u8>> {
    match payload {
        ServicePipelinePayload::Encoded { payload } => Ok(payload.clone()),
        ServicePipelinePayload::JsonTemplate { value, field_order } => {
            let mut budget = PIPELINE_TEMPLATE_BYTE_BUDGET;
            let resolved =
                resolve_pipeline_template_value(value, inputs, metadata_by_step, &mut budget)?;
            if let Some(field_order) = field_order {
                let serde_json::Value::Object(map) = &resolved else {
                    return Err(bmux_error::err!(
                        "pipeline field_order requires a JSON object template"
                    ));
                };
                return bmux_codec::to_positional_vec(&PipelineStructTemplate { map, field_order })
                    .context("failed encoding resolved pipeline struct template");
            }
            bmux_codec::to_vec(&resolved).context("failed encoding resolved pipeline template")
        }
    }
}

struct PipelineStructTemplate<'a> {
    map: &'a serde_json::Map<String, serde_json::Value>,
    field_order: &'a [String],
}

impl serde::Serialize for PipelineStructTemplate<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::{Error, SerializeStruct};

        let mut state =
            serializer.serialize_struct("PipelineStructTemplate", self.field_order.len())?;
        for field in self.field_order {
            let value = self
                .map
                .get(field)
                .ok_or_else(|| Error::custom(format!("pipeline field '{field}' is missing")))?;
            state.serialize_field("", value)?;
        }
        state.end()
    }
}

/// Estimated size of `value` written as JSON, saturating.
fn pipeline_json_cost(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => 8,
        serde_json::Value::String(text) => text.len().saturating_add(2),
        serde_json::Value::Array(values) => values.iter().fold(2_usize, |total, value| {
            total.saturating_add(pipeline_json_cost(value))
        }),
        serde_json::Value::Object(map) => map.iter().fold(2_usize, |total, (key, value)| {
            total
                .saturating_add(key.len().saturating_add(3))
                .saturating_add(pipeline_json_cost(value))
        }),
    }
}

/// Charges `cost` against the remaining template budget before anything is copied.
fn charge_pipeline_template(budget: &mut usize, cost: usize) -> Result<()> {
    *budget = budget.checked_sub(cost).ok_or_else(|| {
        bmux_error::err!("pipeline template expands beyond {PIPELINE_TEMPLATE_BYTE_BUDGET} bytes")
    })?;
    Ok(())
}

fn resolve_pipeline_template_value(
    value: &serde_json::Value,
    inputs: &BTreeMap<String, serde_json::Value>,
    metadata_by_step: &[BTreeMap<String, serde_json::Value>],
    budget: &mut usize,
) -> Result<serde_json::Value> {
    match value {
        serde_json::Value::Array(values) => {
            charge_pipeline_template(budget, 2)?;
            values
                .iter()
                .map(|value| {
                    resolve_pipeline_template_value(value, inputs, metadata_by_step, budget)
                })
                .collect::<Result<Vec<_>>>()
                .map(serde_json::Value::Array)
        }
        serde_json::Value::Object(map) => {
            if map.len() == 1 {
                if let Some(reference) = map.get("$metadata") {
                    let reference = reference
                        .as_str()
                        .ok_or_else(|| bmux_error::err!("$metadata reference must be a string"))?;
                    let resolved =
                        resolve_pipeline_metadata_reference(reference, metadata_by_step)?;
                    charge_pipeline_template(budget, pipeline_json_cost(resolved))?;
                    return Ok(resolved.clone());
                }
                if let Some(reference) = map.get("$input") {
                    let reference = reference
                        .as_str()
                        .ok_or_else(|| bmux_error::err!("$input reference must be a string"))?;
                    let resolved = inputs.get(reference).ok_or_else(|| {
                        bmux_error::err!("pipeline input '{reference}' is missing")
                    })?;
                    charge_pipeline_template(budget, pipeline_json_cost(resolved))?;
                    return Ok(resolved.clone());
                }
            }
            charge_pipeline_template(budget, 2)?;
            let resolved = map
                .iter()
                .map(|(key, value)| {
                    charge_pipeline_template(budget, key.len().saturating_add(3))?;
                    resolve_pipeline_template_value(value, inputs, metadata_by_step, budget)
                        .map(|value| (key.clone(), value))
                })
                .collect::<Result<serde_json::Map<_, _>>>()?;
            Ok(serde_json::Value::Object(resolved))
        }
        _ => {
            charge_pipeline_template(budget, pipeline_json_cost(value))?;
            Ok(value.clone())
        }
    }
}

fn resolve_pipeline_metadata_reference<'a>(
    reference: &str,
    metadata_by_step: &'a [BTreeMap<String, serde_json::Value>],
) -> Result<&'a serde_json::Value> {
    let (step_index, key) = reference
        .split_once(':')
        .ok_or_else(|| bmux_error::err!("metadata reference '{reference}' must be STEP:KEY"))?;
    let step_index = step_index
        .parse::<usize>()
        .with_context(|| format!("invalid metadata step index in '{reference}'"))?;
    let metadata = metadata_by_step
        .get(step_index)
        .ok_or_else(|| bmux_error::err!("metadata step {step_index} has not run"))?;
    metadata
        .get(key)
        .ok_or_else(|| bmux_error::err!("metadata key '{key}' missing from step {step_index}"))
}

#[derive(Debug)]
struct EventHub {
    events: Vec<EventRecord>,
    subscribers: BTreeMap<ClientId, usize>,
    max_events: usize,
}

#[derive(Debug, Clone)]
struct EventRecord {
    event: Event,
}

impl EventHub {
    const fn new(max_events: usize) -> Self {
        Self {
            events: Vec::new(),
            subscribers: BTreeMap::new(),
            max_events,
        }
    }

    fn emit(&mut self, event: Event) {
        self.events.push(EventRecord { event });
        if self.events.len() > self.max_events {
            let dropped = self.events.len() - self.max_events;
            self.events.drain(..dropped);
            for cursor in self.subscribers.values_mut() {
                *cursor = cursor.saturating_sub(dropped);
            }
        }
    }

    fn subscribe(&mut self, client_id: ClientId) {
        let start = self.events.len().saturating_sub(32);
        self.subscribers.insert(client_id, start);
    }

    fn unsubscribe(&mut self, client_id: ClientId) {
        self.subscribers.remove(&client_id);
    }

    fn poll(&mut self, client_id: ClientId, max_events: usize) -> Option<Vec<Event>> {
        let cursor = self.subscribers.get_mut(&client_id)?;
        let mut index = *cursor;
        let count = max_events.max(1);
        let mut events = Vec::new();
        while index < self.events.len() && events.len() < count {
            events.push(self.events[index].event.clone());
            index = index.saturating_add(1);
        }
        *cursor = index;
        Some(events)
    }
}

#[derive(Debug)]
struct AttachTokenManager {
    ttl: Duration,
    tokens: BTreeMap<Uuid, AttachTokenEntry>,
}

#[derive(Debug, Clone, Copy)]
struct AttachTokenEntry {
    session_id: SessionId,
    expires_at: Instant,
}

impl AttachTokenManager {
    const fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            tokens: BTreeMap::new(),
        }
    }

    fn issue(&mut self, session_id: SessionId) -> AttachGrant {
        self.prune_expired();

        let attach_token = Uuid::new_v4();
        let expires_at = instant_now() + self.ttl;
        #[allow(clippy::cast_possible_truncation)]
        let expires_at_epoch_ms = epoch_millis_now().saturating_add(self.ttl.as_millis() as u64);
        self.tokens.insert(
            attach_token,
            AttachTokenEntry {
                session_id,
                expires_at,
            },
        );

        AttachGrant {
            context_id: None,
            session_id: session_id.0,
            attach_token,
            expires_at_epoch_ms,
        }
    }

    fn consume(
        &mut self,
        session_id: SessionId,
        attach_token: Uuid,
    ) -> std::result::Result<(), AttachTokenValidationError> {
        let Some(entry) = self.tokens.get(&attach_token).copied() else {
            return Err(AttachTokenValidationError::NotFound);
        };
        if entry.expires_at <= instant_now() {
            self.tokens.remove(&attach_token);
            return Err(AttachTokenValidationError::Expired);
        }
        if entry.session_id != session_id {
            return Err(AttachTokenValidationError::SessionMismatch);
        }

        self.tokens.remove(&attach_token);

        Ok(())
    }

    fn remove_for_session(&mut self, session_id: SessionId) {
        self.tokens
            .retain(|_, entry| entry.session_id != session_id);
    }

    fn clear(&mut self) {
        self.tokens.clear();
    }

    fn prune_expired(&mut self) {
        let now = instant_now();
        self.tokens.retain(|_, entry| entry.expires_at > now);
    }
}

/// The server's attach tokens, offered to every activation as the attach
/// token port ([`BmuxServer::host_port_binder`]).
struct ServerAttachTokens {
    inner: Arc<Mutex<AttachTokenManager>>,
}

impl bmux_attach_token_state::AttachTokens for ServerAttachTokens {
    fn issue(&self, session_id: SessionId) -> AttachGrant {
        self.inner.lock().map_or_else(
            |_| AttachGrant {
                context_id: None,
                session_id: session_id.0,
                attach_token: Uuid::nil(),
                expires_at_epoch_ms: 0,
            },
            |mut guard| guard.issue(session_id),
        )
    }

    fn consume(
        &self,
        session_id: SessionId,
        token: Uuid,
    ) -> std::result::Result<(), AttachTokenValidationError> {
        self.inner
            .lock()
            .map_err(|_| AttachTokenValidationError::NotFound)?
            .consume(session_id, token)
    }

    fn remove_for_session(&self, session_id: SessionId) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.remove_for_session(session_id);
        }
    }
}

#[allow(clippy::cast_possible_truncation)]
fn epoch_millis_now() -> u64 {
    let now = switchy_time::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as u64
}

/// The server's performance capture settings, from the configuration it starts
/// with. The event-push rate limiter reads them; a changed configuration
/// replaces them ([`BmuxServer::configuration_changed`]), and plugins change
/// them through the port [`BmuxServer::host_port_binder`] offers.
fn performance_settings_store(config: &BmuxConfig) -> PerformanceSettingsStore {
    PerformanceSettingsStore::from_config(config)
}

impl BmuxServer {
    /// Take what a running server uses itself of a changed configuration.
    /// Settings that did not change stay as plugins may have set them since.
    pub fn configuration_changed(&self, before: &BmuxConfig, after: &BmuxConfig) {
        use bmux_performance_state::{
            PerformanceSettingsReader as _, PerformanceSettingsWriter as _,
        };
        let store = &self.state.performance_settings;
        let current = store.current();
        let next = current.with_changes(
            &PerformanceCaptureSettings::from_config(before),
            &PerformanceCaptureSettings::from_config(after),
        );
        if next != current {
            store.set(next);
        }
    }

    /// Record the BPDL access classes a provider declares for one routed
    /// service endpoint. Admitted streams reach only routes whose class is
    /// declared and authorized; registering a handler declares nothing.
    ///
    /// # Errors
    /// Returns an error when the declaration is an event service or the
    /// access bookkeeping is unavailable.
    pub fn declare_service_access(&self, service: &bmux_plugin_sdk::PluginService) -> Result<()> {
        let endpoint = service_endpoint(service)
            .ok_or_else(|| bmux_error::err!("event services are not invocable routes"))?;
        self.state
            .route_access
            .lock()
            .map_err(|_| bmux_error::err!("route access bookkeeping unavailable"))?
            .insert(
                endpoint,
                DeclaredAccess {
                    interface: service.access,
                    operations: service.operation_access.clone(),
                },
            );
        Ok(())
    }

    /// Record the access class a plugin declares for one of its commands.
    /// An admitted stream may run a plugin command through the CLI bridge
    /// only when the command declares a class its principal is granted.
    ///
    /// # Errors
    /// Returns an error when the access bookkeeping is unavailable.
    pub fn declare_command_access(
        &self,
        plugin_id: &str,
        command_name: &str,
        access: RouteAccess,
    ) -> Result<()> {
        self.state
            .command_access
            .lock()
            .map_err(|_| bmux_error::err!("command access bookkeeping unavailable"))?
            .insert((plugin_id.to_string(), command_name.to_string()), access);
        Ok(())
    }

    /// Bind an in-process host caller without inventing a local transport identity.
    #[must_use]
    pub fn host_service_context(&self) -> ServiceInvokeContext {
        ServiceInvokeContext {
            host_dispatch_context: None,
            host_internal: true,
            state: Arc::clone(&self.state),
            shutdown_tx: self.shutdown_tx.clone(),
            client_id: ClientId::new(),
            client_principal_id: Uuid::nil(),
            caller_plugin_id: None,
            scope: request_scope::RequestScope::current(),
        }
    }

    /// The steps plugins run once every plugin is active, before this server
    /// reports itself ready ([`bmux_plugin::host_lifecycle::register`]).
    #[must_use]
    pub fn startup_registry(&self) -> bmux_plugin_runtime::startup::StartupRegistry {
        self.state.startup.clone()
    }

    /// The steps plugins run as this server shuts down, by phase.
    #[must_use]
    pub fn shutdown_registry(&self) -> bmux_plugin_runtime::shutdown::ShutdownRegistry {
        self.state.shutdown.clone()
    }

    /// The shutdown progress this server publishes.
    #[must_use]
    pub fn shutdown_progress(&self) -> bmux_plugin_runtime::shutdown_progress::ShutdownProgress {
        self.state.shutdown_progress.clone()
    }

    /// The activation registrations of this server's plugins.
    #[must_use]
    pub fn activation_registrations(&self) -> bmux_plugin::ActivationRegistrationRegistry {
        self.state.registrations.clone()
    }

    /// The server's stream ingress (hosts and tests that admit streams
    /// themselves).
    #[must_use]
    pub fn stream_ingress(&self) -> StreamIngressHandle {
        self.state.stream_ingress.clone()
    }

    /// The host ports this server offers every plugin activation, in either
    /// packaging mode: its wire-event sink, the principals it bound to
    /// connected clients and the capabilities it negotiated with them, its stream ingress, its performance capture
    /// settings, its attach tokens and its shutdown progress.
    #[must_use]
    pub fn host_port_binder(&self) -> Arc<bmux_plugin::ActivationBinder> {
        let state = Arc::clone(&self.state);
        Arc::new(move |_scope, capabilities| {
            let protocol = |error: bmux_plugin_sdk::PluginCommandError| {
                bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                }
            };
            bmux_plugin::wire_events::offer(
                capabilities,
                Arc::new(ServerWireEventSink {
                    state: Arc::clone(&state),
                }),
            )
            .map_err(protocol)?;
            let principals = Arc::clone(&state.client_principals);
            bmux_plugin::connection_principals::offer(
                capabilities,
                Arc::new(move |client| principals.lock().ok()?.get(&ClientId(client)).copied()),
            )
            .map_err(protocol)?;
            let negotiated = Arc::clone(&state.client_capabilities);
            bmux_plugin::connection_capabilities::offer(
                capabilities,
                Arc::new(move |client| negotiated.lock().ok()?.get(&ClientId(client)).cloned()),
            )
            .map_err(protocol)?;
            bmux_plugin::stream_admission::offer(capabilities, state.stream_ingress.clone())
                .map_err(protocol)?;
            bmux_plugin::shutdown_progress_port::offer(
                capabilities,
                state.shutdown_progress.clone(),
            )
            .map_err(protocol)?;
            performance_settings_port::offer(capabilities, &state.performance_settings)
                .map_err(protocol)?;
            bmux_attach_token_state::offer(
                capabilities,
                Arc::new(ServerAttachTokens {
                    inner: Arc::clone(&state.attach_tokens),
                }),
            )
            .map_err(protocol)
        })
    }

    /// The extension points this server declares, which its plugins
    /// contribute to. The host program declares its own on the same set.
    #[must_use]
    pub fn extension_points(&self) -> Arc<bmux_plugin::ExtensionPoints> {
        Arc::clone(&self.state.extension_points)
    }

    /// The host's root plugin event bus.
    ///
    /// Host code subscribes and relays on it directly; plugin activations
    /// receive scoped views through [`bmux_plugin::event_bus_activation_binder`].
    #[must_use]
    pub fn plugin_event_bus(&self) -> Arc<bmux_plugin::EventBus> {
        Arc::clone(&self.state.plugin_events)
    }
    fn new_with_snapshot(
        endpoint: IpcEndpoint,
        snapshot_manager: Option<()>,
        _shell_integration_root: Option<std::path::PathBuf>,
        server_control_principal_id: Uuid,
        compression: CompressionPolicy,
        config: &BmuxConfig,
    ) -> Self {
        // `snapshot_manager` is retained on the API for backward
        // compatibility but is ignored: snapshot persistence belongs to
        // plugins.
        let _ = snapshot_manager;

        let (shutdown_tx, _) = watch::channel(false);

        // The recording plugin owns construction of `RecordingRuntime`
        // instances and registers its own sink / runtime handles /
        // config during its `activate` callback. CLI bootstrap
        // registered `RecordingPluginConfig` before plugin activation
        // so the plugin has the config paths it needs at that time.

        let performance_settings = performance_settings_store(config);

        let (event_broadcast_tx, _) =
            switchy_async::sync::broadcast::channel::<Event>(EVENT_PUSH_CHANNEL_CAPACITY);

        let attach_tokens = Arc::new(Mutex::new(AttachTokenManager::new(ATTACH_TOKEN_TTL)));
        // The server consults its own points; a fresh set declares each once.
        let extension_points = Arc::new(bmux_plugin::ExtensionPoints::new());
        bmux_plugin::host_remote_access::declare(&extension_points)
            .expect("a fresh extension point set declares remote access once");
        let remote_access = bmux_plugin::host_remote_access::RemoteAccess::new(&extension_points)
            .expect("remote access was just declared");
        bmux_plugin::host_connections::declare(&extension_points)
            .expect("a fresh extension point set declares connections once");
        let connections = bmux_plugin::host_connections::Connections::new(&extension_points)
            .expect("connections were just declared");
        let stream_provenance = bmux_plugin::stream_admission::StreamProvenanceRegistry::default();
        let client_principals: Arc<Mutex<BTreeMap<ClientId, Uuid>>> =
            Arc::new(Mutex::new(BTreeMap::new()));

        // Remote transports (plugins) hand authenticated streams to this
        // server through the ingress handle, offered to every activation
        // ([`Self::host_port_binder`]). They share the local connection limit.
        let transport_admission = Arc::new(switchy_async::sync::Semaphore::new(MAX_CONNECTIONS));
        let (ingress_tx, ingress_rx) = mpsc::unbounded_channel();
        let ingress = StreamIngressHandle::new(Arc::new(ServerStreamIngress {
            admission: Arc::clone(&transport_admission),
            queue: ingress_tx,
            shutdown: shutdown_tx.subscribe(),
        }));

        Self {
            endpoint,
            ipc_security: bmux_ipc::transport::UnixSecurityPolicy::strict(),
            state: Arc::new(ServerState {
                local_terminal_bound: std::sync::OnceLock::new(), // simulation-safe: as declared
                attach_tokens,
                performance_settings,
                operation_lock: AsyncMutex::new(()),
                event_hub: Mutex::new(EventHub::new(1024)),
                event_broadcast: event_broadcast_tx,
                host_channel: host_events::HostChannel::default(),
                event_push_clients: AsyncMutex::new(BTreeSet::new()),
                retained_wire_events: Arc::new(RetainedWireEvents::default()),
                route_access: Mutex::default(),
                refused_calls: Mutex::default(),
                command_access: Mutex::default(),
                transport_admission,
                admitted_ingress: Mutex::new(Some(ingress_rx)),
                stream_ingress: ingress,
                stream_provenance,
                startup: bmux_plugin_runtime::startup::StartupRegistry::default(),
                shutdown: bmux_plugin_runtime::shutdown::ShutdownRegistry::default(),
                shutdown_progress:
                    bmux_plugin_runtime::shutdown_progress::ShutdownProgress::default(),
                registrations: bmux_plugin::ActivationRegistrationRegistry::new(),
                plugin_events: Arc::new(bmux_plugin::EventBus::new()),
                extension_points,
                remote_access,
                connections,
                client_principals,
                client_capabilities: Arc::default(),
                compression,
                server_control_principal_id,
                handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
                service_registry: Mutex::new(ServiceRegistry::default()),
                express_routes: switchy_thread::sync::RwLock::new(BTreeMap::new()),
                service_resolver: Mutex::new(None),
                plugin_forwarders: Mutex::new(Vec::new()),
                #[cfg(feature = "device-seal")]
                device_seal_pending: AsyncMutex::new(BTreeMap::new()),
            }),
            shutdown_tx,
        }
    }

    /// Select the generic local transport policy without changing endpoint identity.
    #[must_use]
    pub const fn with_ipc_security(
        mut self,
        policy: bmux_ipc::transport::UnixSecurityPolicy,
    ) -> Self {
        self.ipc_security = policy;
        self
    }

    /// Create a server with an explicit endpoint, and the default configuration's
    /// performance settings. If that configuration is invalid, the server uses built-in
    /// settings and logs an error saying so; [`Self::from_config_paths`] refuses instead.
    #[must_use]
    pub fn new(endpoint: IpcEndpoint) -> Self {
        let config = BmuxConfig::load().unwrap_or_else(|error| {
            error!(
                path = %ConfigPaths::default().config_file().display(),
                %error,
                "the configuration is invalid; this server uses built-in settings instead"
            );
            BmuxConfig::default()
        });
        Self::new_with_snapshot(
            endpoint,
            None,
            None,
            Uuid::new_v4(),
            CompressionPolicy::default(),
            &config,
        )
    }

    /// Create a server with endpoint derived from config paths.
    ///
    /// # Errors
    /// Returns an error if the configuration there is invalid.
    pub fn from_config_paths(paths: &ConfigPaths) -> Result<Self> {
        let config = Self::load_config(paths)?;
        let rolling_defaults = rolling_recording_settings_from_config(&config);
        Self::from_config_paths_with_rolling_options(
            paths,
            config.recording.enabled,
            rolling_defaults.window_secs,
            &rolling_defaults.event_kinds,
        )
    }

    /// Create a server with endpoint derived from config paths and explicit
    /// rolling-recording boot options.
    ///
    /// # Errors
    /// Returns an error if the configuration there is invalid.
    pub fn from_config_paths_with_rolling_options(
        paths: &ConfigPaths,
        rolling_recording_auto_start: bool,
        rolling_window_secs: u64,
        rolling_event_kinds: &[RecordingEventKind],
    ) -> Result<Self> {
        Self::from_config_paths_with_start_options(
            paths,
            rolling_recording_auto_start,
            rolling_window_secs,
            rolling_event_kinds,
            None,
        )
    }

    /// Create a server with endpoint derived from config paths and
    /// optional shell integration override.
    ///
    /// Rolling-recording auto-start and related options are consumed
    /// by the recording plugin during its `activate` callback; server
    /// no longer owns recording-domain startup.
    ///
    /// # Errors
    /// Returns an error if the configuration there is invalid.
    pub fn from_config_paths_with_start_options(
        paths: &ConfigPaths,
        _rolling_recording_auto_start: bool,
        _rolling_window_secs: u64,
        _rolling_event_kinds: &[RecordingEventKind],
        pane_shell_integration_override: Option<bool>,
    ) -> Result<Self> {
        let config = Self::load_config(paths)?;
        Ok(Self::from_loaded_config(
            paths,
            &config,
            pane_shell_integration_override,
        ))
    }

    /// Create a server for a configuration that is loaded already, with the
    /// endpoint derived from `paths`.
    #[must_use]
    pub fn from_loaded_config(
        paths: &ConfigPaths,
        config: &BmuxConfig,
        pane_shell_integration_override: Option<bool>,
    ) -> Self {
        #[cfg(unix)]
        let endpoint = IpcEndpoint::unix_socket(paths.server_socket());

        #[cfg(windows)]
        let endpoint = IpcEndpoint::windows_named_pipe(paths.server_named_pipe());

        // `snapshot_manager` is no longer used by server — the
        // snapshot plugin owns persistence now. The parameter is
        // retained on the API for backward compatibility until
        // callers are migrated; pass `None` here.
        let snapshot_manager: Option<()> = None;
        let server_control_principal_id = bmux_config::principal_id::load_or_create(paths)
            .unwrap_or_else(|error| {
                warn!("failed loading server control principal id: {error}");
                Uuid::new_v4()
            });
        let shell_integration_root = pane_shell_integration_override
            .unwrap_or(config.behavior.pane_shell_integration)
            .then(|| paths.state_dir().join("runtime").join("shell-integration"));
        Self::new_with_snapshot(
            endpoint,
            snapshot_manager,
            shell_integration_root,
            server_control_principal_id,
            config.behavior.compression.policy(),
            config,
        )
        .with_ipc_security(ConfigPaths::local_ipc_policy())
    }

    fn load_config(paths: &ConfigPaths) -> Result<BmuxConfig> {
        let path = paths.config_file();
        BmuxConfig::load_from_path(&path).with_context(|| {
            format!(
                "the server needs a valid configuration, and {} is not",
                path.display()
            )
        })
    }

    /// Create a server using default bmux config paths.
    ///
    /// # Errors
    /// Returns an error if the configuration there is invalid.
    pub fn from_default_paths() -> Result<Self> {
        Self::from_config_paths(&ConfigPaths::default())
    }

    /// Register a generic service invocation handler.
    ///
    /// Handlers are matched by exact `(capability, kind, interface_id, operation)`.
    ///
    /// # Errors
    /// Returns an error if the service registry lock is poisoned.
    pub fn register_service_handler<F, Fut>(
        &self,
        capability: impl Into<String>,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        handler: F,
    ) -> Result<()>
    where
        F: Fn(ServiceRoute, ServiceInvokeContext, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        self.register_service_handler_with_metadata(
            capability,
            kind,
            interface_id,
            operation,
            move |route, context, payload| {
                let future = handler(route, context, payload);
                async move { future.await.map(ServiceInvokeOutput::from) }
            },
        )
    }

    /// Register a generic service invocation handler that can return metadata.
    ///
    /// # Errors
    /// Returns an error if the service registry lock is poisoned.
    pub fn register_service_handler_with_metadata<F, Fut>(
        &self,
        capability: impl Into<String>,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        handler: F,
    ) -> Result<()>
    where
        F: Fn(ServiceRoute, ServiceInvokeContext, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ServiceInvokeOutput>> + Send + 'static,
    {
        self.register_service_handler_boundary(
            ServiceRoute {
                capability: capability.into(),
                kind,
                interface_id: interface_id.into(),
                operation: operation.into(),
            },
            false,
            handler,
        )
    }

    /// Register a handler that forwards checked frames to a provider-side generated
    /// contract validator before any provider code executes. Do not use this for
    /// legacy/manual handlers. Registration and admission policy share one lock.
    ///
    /// # Errors
    /// Returns an error if the service registry lock is poisoned.
    pub fn register_checked_service_handler_with_metadata<F, Fut>(
        &self,
        capability: impl Into<String>,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        handler: F,
    ) -> Result<()>
    where
        F: Fn(ServiceRoute, ServiceInvokeContext, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ServiceInvokeOutput>> + Send + 'static,
    {
        self.register_service_handler_boundary(
            ServiceRoute {
                capability: capability.into(),
                kind,
                interface_id: interface_id.into(),
                operation: operation.into(),
            },
            true,
            handler,
        )
    }

    fn register_service_handler_boundary<F, Fut>(
        &self,
        route: ServiceRoute,
        checked: bool,
        handler: F,
    ) -> Result<()>
    where
        F: Fn(ServiceRoute, ServiceInvokeContext, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ServiceInvokeOutput>> + Send + 'static,
    {
        let wrapped: Arc<ServiceInvokeHandler> =
            Arc::new(move |route, context, payload| Box::pin(handler(route, context, payload)));
        let mut registry = self
            .state
            .service_registry
            .lock()
            .map_err(|_| bmux_error::err!("service registry lock poisoned"))?;
        if checked {
            registry.checked_handlers.insert(route.clone());
        } else {
            registry.checked_handlers.remove(&route);
        }
        registry.handlers.insert(route, wrapped);
        drop(registry);
        Ok(())
    }

    /// Register a request-scoped streaming handler for a checked BPDL route
    /// (`operation` may be `*` for every operation of the interface).
    /// Streams are reached through [`ServiceInvokeContext::invoke_service_stream`].
    ///
    /// # Errors
    /// Returns an error if the service registry lock is poisoned.
    pub fn register_checked_service_stream_handler<F, Fut>(
        &self,
        capability: impl Into<String>,
        kind: bmux_ipc::InvokeServiceKind,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
        handler: F,
    ) -> Result<()>
    where
        F: Fn(
                ServiceRoute,
                ServiceInvokeContext,
                Vec<u8>,
                bmux_plugin_sdk::ServiceEventSinkHandle,
            ) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<ServiceInvokeOutput>> + Send + 'static,
    {
        let wrapped: Arc<ServiceStreamHandler> =
            Arc::new(move |route, context, payload, events| {
                Box::pin(handler(route, context, payload, events))
            });
        self.state
            .service_registry
            .lock()
            .map_err(|_| bmux_error::err!("service registry lock poisoned"))?
            .stream_handlers
            .insert(
                ServiceRoute {
                    capability: capability.into(),
                    kind,
                    interface_id: interface_id.into(),
                    operation: operation.into(),
                },
                wrapped,
            );
        Ok(())
    }

    /// Remove one declared service endpoint: its handlers for every operation
    /// and its declared access. Later requests find no route; requests already
    /// dispatched keep the handler they run on.
    ///
    /// # Errors
    /// Returns an error if the registry or access bookkeeping is unavailable.
    pub fn unregister_service(&self, service: &bmux_plugin_sdk::PluginService) -> Result<()> {
        let Some(endpoint) = service_endpoint(service) else {
            return Ok(());
        };
        let serves = |route: &ServiceRoute| {
            route.capability == endpoint.0
                && route.kind == endpoint.1
                && route.interface_id == endpoint.2
        };
        let mut registry = self
            .state
            .service_registry
            .lock()
            .map_err(|_| bmux_error::err!("service registry lock poisoned"))?;
        registry.handlers.retain(|route, _| !serves(route));
        registry.checked_handlers.retain(|route| !serves(route));
        registry.stream_handlers.retain(|route, _| !serves(route));
        drop(registry);
        self.state
            .route_access
            .lock()
            .map_err(|_| bmux_error::err!("route access bookkeeping unavailable"))?
            .remove(&endpoint);
        Ok(())
    }

    /// Forget the access classes `plugin_id` declared for its commands.
    ///
    /// # Errors
    /// Returns an error when the access bookkeeping is unavailable.
    pub fn withdraw_command_access(&self, plugin_id: &str) -> Result<()> {
        self.state
            .command_access
            .lock()
            .map_err(|_| bmux_error::err!("command access bookkeeping unavailable"))?
            .retain(|(owner, _), _| owner != plugin_id);
        Ok(())
    }

    /// Mark a service `(interface_id, operation)` route as express-ordered.
    ///
    /// Command requests matching an express route execute in strict arrival
    /// order on a dedicated per-connection express lane without waiting behind
    /// slower general ordered commands. Pass `"*"` as `operation` to mark every
    /// command operation on `interface_id` as express-ordered.
    ///
    /// # Errors
    /// Returns an error if the express-route registry lock is poisoned.
    pub fn mark_service_route_express(
        &self,
        interface_id: impl Into<String>,
        operation: impl Into<String>,
    ) -> Result<()> {
        let mut routes = self
            .state
            .express_routes
            .write()
            .map_err(|_| bmux_error::err!("express route registry lock poisoned"))?;
        routes
            .entry(interface_id.into())
            .or_default()
            .insert(operation.into());
        drop(routes);
        Ok(())
    }

    /// Register a generic fallback resolver for service routes that are not
    /// explicitly present in the service registry.
    ///
    /// # Errors
    /// Returns an error if the service resolver lock is poisoned.
    pub fn set_service_resolver<F, Fut>(&self, resolver: F) -> Result<()>
    where
        F: Fn(ServiceRoute, Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>>> + Send + 'static,
    {
        let wrapped: Arc<ServiceResolverHandler> = Arc::new(move |route, payload| {
            let future = resolver(route, payload);
            Box::pin(async move { future.await.map(ServiceInvokeOutput::from) })
        });
        *self
            .state
            .service_resolver
            .lock()
            .map_err(|_| bmux_error::err!("service resolver lock poisoned"))? = Some(wrapped);
        Ok(())
    }

    /// Advertise the host's bound single-terminal transport in local handshakes.
    pub fn advertise_local_terminal(&self) {
        self.state.local_terminal_bound.get_or_init(|| ());
    }

    /// Return the configured endpoint.
    #[must_use]
    pub const fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    /// Request server shutdown.
    pub fn request_shutdown(&self) {
        // Retain shutdown intent even before run() installs its receiver.
        self.shutdown_tx.send_replace(true);
    }

    /// Spawn a forwarder that subscribes to the process-local plugin
    /// event bus for `kind` and broadcasts each emission to every
    /// streaming client as [`Event::PluginBusEvent`].
    ///
    /// Bootstrap invokes this once per plugin declaration that opts
    /// into `forward_to_streaming_clients` in its manifest. The task
    /// holds a [`Weak<ServerState>`] so it terminates cleanly when
    /// the server shuts down.
    ///
    /// # Errors
    ///
    /// Returns an error when the event bus rejects the subscription
    /// request (e.g. no matching channel is registered). Callers may
    /// choose to warn and continue — unregistered channels usually
    /// mean the emitting plugin hasn't activated yet, which is fine
    /// because the bus lets subscribers predate the channel in
    /// `subscribe_waiting` mode. We use the strict `subscribe` here
    /// to surface misconfigurations loudly.
    pub fn spawn_plugin_bus_forwarder<T>(
        &self,
        kind: &bmux_plugin_sdk::PluginEventKind,
    ) -> Result<()>
    where
        T: Clone + bmux_plugin_sdk::EventPayload,
    {
        // Subscribe to the plugin-owned channel with its typed payload.
        // The plugin registers the channel with the typed struct at
        // activation time; consumers (this forwarder included) must
        // pass the matching `T` for the bus to hand out receivers.
        let mut rx = self
            .state
            .plugin_events
            .subscribe::<T>(kind)
            .map_err(|error| {
                bmux_error::err!(
                    "failed subscribing to plugin bus kind {kind:?} for streaming forward: {error}"
                )
            })?;
        let kind_string = kind.as_str().to_string();
        let state = Arc::downgrade(&self.state);
        let task = switchy_async::task::spawn(async move {
            loop {
                let Ok(payload) = rx.recv().await else {
                    return;
                };
                let Some(state) = state.upgrade() else {
                    return;
                };
                let encoded = match serde_json::to_vec(payload.as_ref()) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        switchy_log::warn!(
                            kind = %kind_string,
                            error = %error,
                            "failed encoding plugin bus event payload; dropping",
                        );
                        continue;
                    }
                };
                let event = Event::PluginBusEvent {
                    kind: kind_string.clone(),
                    payload: encoded,
                };
                if let Err(error) = emit_event(&state, event) {
                    switchy_log::warn!(
                        kind = %kind_string,
                        error = %error,
                        "failed emitting forwarded plugin bus event",
                    );
                }
            }
        });
        self.keep_forwarder(kind, None, task)
    }

    /// Spawn a forwarder for a plugin state channel (the `@state
    /// events` variant in BPDL). Mirrors
    /// [`Self::spawn_plugin_bus_forwarder`] but drives off
    /// [`switchy_async::sync::watch::Receiver::changed`] so every snapshot
    /// replacement fans out as an [`Event::PluginBusEvent`].
    ///
    /// Registers a replay hook for the state channel's currently-retained value
    /// so late-connecting streaming clients see the current snapshot when they
    /// enable event push, without waiting for the next mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the event bus rejects the state
    /// subscription (unregistered channel, wrong payload type, or
    /// delivery-mode mismatch — a broadcast channel registered under
    /// this kind would fail here loudly rather than silently misroute).
    pub fn spawn_plugin_bus_state_forwarder<T>(
        &self,
        kind: &bmux_plugin_sdk::PluginEventKind,
    ) -> Result<()>
    where
        T: Clone + bmux_plugin_sdk::EventPayload,
    {
        let (_initial, mut rx) = self
            .state
            .plugin_events
            .subscribe_state::<T>(kind)
            .map_err(|error| {
                bmux_error::err!(
                    "failed subscribing to plugin bus state kind {kind:?} for streaming forward: \
                     {error}"
                )
            })?;
        let kind_string = kind.as_str().to_string();
        let state = Arc::downgrade(&self.state);
        let replay_kind = kind.clone();
        let replay_kind_string = kind_string.clone();
        let replay_bus = Arc::downgrade(&self.state.plugin_events);
        let replay: PluginStateReplayer = Arc::new(move || {
            let (current, _rx) = replay_bus
                .upgrade()?
                .subscribe_state::<T>(&replay_kind)
                .ok()?;
            let encoded = match serde_json::to_vec(current.as_ref()) {
                Ok(bytes) => bytes,
                Err(error) => {
                    switchy_log::warn!(
                        kind = %replay_kind_string,
                        error = %error,
                        "failed encoding retained plugin bus state for client replay",
                    );
                    return None;
                }
            };
            Some(Event::PluginBusEvent {
                kind: replay_kind_string.clone(),
                payload: encoded,
            })
        });

        // Do not emit `_initial` here: this forwarder starts during server
        // bootstrap, before attach clients have connected. Instead, register a
        // replay closure above so each client receives the retained value when
        // it enables event-push delivery, then forward live changes below.

        let task = switchy_async::task::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some(state_ref) = state.upgrade() else {
                    return;
                };
                let snapshot = rx.borrow().clone();
                let encoded = match serde_json::to_vec(snapshot.as_ref()) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        switchy_log::warn!(
                            kind = %kind_string,
                            error = %error,
                            "failed encoding plugin bus state payload; dropping",
                        );
                        continue;
                    }
                };
                let event = Event::PluginBusEvent {
                    kind: kind_string.clone(),
                    payload: encoded,
                };
                if let Err(error) = emit_event(&state_ref, event) {
                    switchy_log::warn!(
                        kind = %kind_string,
                        error = %error,
                        "failed emitting forwarded plugin bus state event",
                    );
                }
            }
        });
        self.keep_forwarder(kind, Some(replay), task)
    }

    /// Forward a plugin's serialized (JSON) state channel to streaming
    /// clients, for kinds the server has no typed specialization for.
    ///
    /// Unlike the typed forwarders, this waits for the channel to be
    /// registered and subscribes again whenever it is re-registered (a
    /// plugin reload replaces the channel), so declaring a forwarded kind is
    /// enough for it to reach clients. State that was never published
    /// (`null`) is not sent. Newly attached clients receive the retained
    /// value through the same replay as typed forwarders.
    ///
    /// # Errors
    /// Never; kept fallible for symmetry with the typed forwarders.
    pub fn spawn_plugin_bus_json_state_forwarder(
        &self,
        kind: &bmux_plugin_sdk::PluginEventKind,
    ) -> Result<()> {
        let kind_string = kind.as_str().to_string();
        let replay_kind = kind.clone();
        let replay_kind_string = kind_string.clone();
        let replay_bus = Arc::downgrade(&self.state.plugin_events);
        let replay: PluginStateReplayer = Arc::new(move || {
            let (current, _rx) = replay_bus
                .upgrade()?
                .subscribe_state::<serde_json::Value>(&replay_kind)
                .ok()?;
            if current.is_null() {
                return None;
            }
            Some(Event::PluginBusEvent {
                kind: replay_kind_string.clone(),
                payload: serde_json::to_vec(current.as_ref()).ok()?,
            })
        });
        let state = Arc::downgrade(&self.state);
        let bus = Arc::downgrade(&self.state.plugin_events);
        let forwarded = kind;
        let kind = kind.clone();
        let task = switchy_async::task::spawn(async move {
            loop {
                let Some(events) = bus.upgrade() else {
                    return;
                };
                let subscription = events
                    .subscribe_state_when_registered::<serde_json::Value>(&kind)
                    .await;
                drop(events);
                let (initial, mut rx) = match subscription {
                    Ok(subscribed) => subscribed,
                    Err(error) => {
                        switchy_log::warn!(
                            kind = %kind_string,
                            error = %error,
                            "plugin bus kind is not a serialized state channel; not forwarding",
                        );
                        return;
                    }
                };
                // What was published before this subscription (a plugin may
                // publish as soon as it registers) is forwarded first; a
                // replaced channel drops its sender, so the loop then ends and
                // the next pass subscribes to the new one.
                let mut snapshot = Some(initial);
                loop {
                    if let Some(value) = snapshot.take()
                        && !value.is_null()
                    {
                        let Some(state_ref) = state.upgrade() else {
                            return;
                        };
                        forward_json_state(&state_ref, &kind_string, &value);
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                    snapshot = Some(rx.borrow_and_update().clone());
                }
            }
        });
        self.keep_forwarder(forwarded, Some(replay), task)
    }

    /// Forward a plugin's stream channel (ordered opaque bytes, such as a
    /// presentation stream's frames) to streaming clients, unparsed and in
    /// order.
    ///
    /// Like the JSON state forwarder it waits for the channel to be
    /// registered and follows a reload's new channel. Nothing is replayed to
    /// clients that attach later: a stream's frames carry their own sequence,
    /// and a client that joins or misses frames asks the publisher to start
    /// again. A forwarder that falls behind skips what it missed and goes on.
    ///
    /// # Errors
    /// Never; kept fallible for symmetry with the other forwarders.
    pub fn spawn_plugin_bus_stream_forwarder(
        &self,
        kind: &bmux_plugin_sdk::PluginEventKind,
    ) -> Result<()> {
        let kind_string = kind.as_str().to_string();
        let state = Arc::downgrade(&self.state);
        let bus = Arc::downgrade(&self.state.plugin_events);
        let forwarded = kind;
        let kind = kind.clone();
        let task = switchy_async::task::spawn(async move {
            loop {
                let Some(events) = bus.upgrade() else {
                    return;
                };
                let subscription = events
                    .subscribe_when_registered::<bmux_plugin_sdk::EventBytes>(&kind)
                    .await;
                drop(events);
                let mut rx = match subscription {
                    Ok(rx) => rx,
                    Err(error) => {
                        switchy_log::warn!(
                            kind = %kind_string,
                            error = %error,
                            "plugin bus kind is not a stream channel; not forwarding",
                        );
                        return;
                    }
                };
                loop {
                    let frame = match rx.recv().await {
                        Ok(frame) => frame,
                        Err(switchy_async::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            switchy_log::warn!(
                                kind = %kind_string,
                                skipped,
                                "stream forwarder fell behind; clients will resync",
                            );
                            continue;
                        }
                        // A reload replaced the channel: follow the new one.
                        Err(switchy_async::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    let Some(state_ref) = state.upgrade() else {
                        return;
                    };
                    let event = Event::PluginBusEvent {
                        kind: kind_string.clone(),
                        payload: frame.0.clone(),
                    };
                    if let Err(error) = emit_event(&state_ref, event) {
                        switchy_log::warn!(kind = %kind_string, %error, "failed forwarding stream frame");
                    }
                }
            }
        });
        self.keep_forwarder(forwarded, None, task)
    }

    /// Keep `kind`'s forwarder, ending the one it replaces.
    fn keep_forwarder(
        &self,
        kind: &bmux_plugin_sdk::PluginEventKind,
        replay: Option<PluginStateReplayer>,
        task: switchy_async::task::JoinHandle<()>,
    ) -> Result<()> {
        let mut forwarders = self
            .state
            .plugin_forwarders
            .lock()
            .map_err(|_| bmux_error::err!("plugin forwarder bookkeeping unavailable"))?;
        let forwarder = PluginForwarder {
            kind: kind.as_str().to_string(),
            replay,
            task,
        };
        if let Some(kept) = forwarders
            .iter_mut()
            .find(|kept| kept.kind == forwarder.kind)
        {
            std::mem::replace(kept, forwarder).task.abort();
        } else {
            forwarders.push(forwarder);
        }
        drop(forwarders);
        Ok(())
    }

    /// Stop forwarding `kind` to streaming clients, now and for clients that
    /// attach later. A kind that is not forwarded is left alone.
    ///
    /// # Errors
    /// Returns an error when the forwarder bookkeeping is unavailable.
    pub fn stop_plugin_bus_forwarder(&self, kind: &bmux_plugin_sdk::PluginEventKind) -> Result<()> {
        self.state
            .plugin_forwarders
            .lock()
            .map_err(|_| bmux_error::err!("plugin forwarder bookkeeping unavailable"))?
            .retain(|kept| {
                let stops = kept.kind == kind.as_str();
                if stops {
                    kept.task.abort();
                }
                !stops
            });
        Ok(())
    }

    /// Run the server accept loop until shutdown is requested.
    ///
    /// # Errors
    ///
    /// Returns an error if binding or accept-loop operations fail.
    pub async fn run(&self) -> Result<()> {
        self.run_impl(None).await
    }

    /// Run with a one-shot readiness notification after initialization and restore.
    /// The notification is not a substitute for an authenticated client handshake.
    ///
    /// # Errors
    /// Returns binding, initialization, and accept-loop failures.
    pub async fn run_with_readiness(
        &self,
        ready: oneshot::Sender<std::result::Result<(), String>>,
    ) -> Result<()> {
        self.run_impl(Some(ready)).await
    }

    async fn run_impl(
        &self,
        mut ready_tx: Option<oneshot::Sender<std::result::Result<(), String>>>,
    ) -> Result<()> {
        let listener = match LocalIpcListener::bind_with_policy(&self.endpoint, self.ipc_security)
            .with_context(|| format!("failed binding server endpoint {:?}", self.endpoint))
        {
            Ok(listener) => listener,
            Err(error) => {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(format!("{error:#}")));
                }
                return Err(error);
            }
        };

        self.run_with_listener(listener, ready_tx).await
    }

    /// Run an already-bound listener through initialization and the accept loop.
    /// The caller can persist bind ownership before initialization begins.
    ///
    /// # Errors
    ///
    /// Returns initialization failures. A failed accept is not one: it is logged, and the server
    /// goes on serving the connections it has.
    #[allow(clippy::too_many_lines)] // Initialization and shutdown share one listener lifetime.
    pub async fn run_with_listener(
        &self,
        listener: LocalIpcListener,
        mut ready_tx: Option<oneshot::Sender<std::result::Result<(), String>>>,
    ) -> Result<()> {
        // Snapshot restore runs after plugin activation so every participant
        // is registered before the orchestrator walks the envelope.

        // Rolling-recording auto-start and hourly prune loop both
        // moved into the recording plugin's `activate` callback;
        // server no longer constructs `RecordingRuntime` or schedules
        // recording-domain background tasks.

        info!("bmux server listening on {:?}", self.endpoint);
        emit_event(&self.state, Event::ServerStarted)?;

        // Every plugin is active: run the startup steps their owners
        // registered (a restore from saved state, for example) before
        // reporting ready. A failed step degrades; it never stops the host.
        for failure in self.state.startup.run().await {
            warn!("startup step failed: {failure}");
        }

        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Ok(()));
        }
        // Admit before spawning: overload must not create an unbounded set of
        // waiting handler tasks, each with its own frame queue and encoder.
        let transport_admission = Arc::clone(&self.state.transport_admission);
        let mut admitted_ingress = self
            .state
            .admitted_ingress
            .lock()
            .map_err(|_| bmux_error::err!("admitted ingress lock poisoned"))?
            .take()
            .context("server accept loop already ran")?;
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut connections = switchy_async::task::JoinSet::new();
        let shutdown_reason = loop {
            if *shutdown_rx.borrow() {
                break "graceful_shutdown_requested";
            }
            switchy_async::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_ok() && *shutdown_rx.borrow() {
                        info!("bmux server shutdown requested");
                        break "graceful_shutdown_requested";
                    }
                    if changed.is_err() {
                        break "shutdown_channel_closed";
                    }
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = result { warn!(%error, "connection task panicked"); }
                }
                Some(admitted) = admitted_ingress.recv() => {
                    let AdmittedConnection { stream, binding, slot } = admitted;
                    let state = Arc::clone(&self.state);
                    let shutdown_tx = self.shutdown_tx.clone();
                    connections.spawn(async move {
                        if let Err(error) = handle_connection(state, shutdown_tx, stream, Some(binding), Arc::new(slot)).await {
                            warn!("admitted connection handler failed: {error:#}");
                        }
                    });
                }
                stream = listener.accept_next(|error| {
                    warn!("bmux server listener accept failed on {:?}: {error:#}", self.endpoint);
                }) => {
                    let Some(slot) = ConnectionSlot::try_acquire(&transport_admission) else {
                        warn!("transport admission exhausted; rejecting connection");
                        continue;
                    };
                    let slot = Arc::new(slot);
                    let state = Arc::clone(&self.state);
                    let shutdown_tx = self.shutdown_tx.clone();
                    connections.spawn(async move {
                        if let Err(error) = handle_connection(state, shutdown_tx, stream.into(), None, slot).await {
                            warn!("connection handler failed: {error:#}");
                        }
                    });
                }
            }
        };

        info!(
            "bmux server listener closing on {:?} (reason: {shutdown_reason})",
            self.endpoint
        );

        let progress = self.state.shutdown_progress.clone();
        if let Err(error) = progress.begin() {
            warn!(%error, "shutdown progress publication failed");
        }
        drop(listener);
        // Queued admitted streams are closed; later ones are refused.
        drop(admitted_ingress);
        info!(
            outstanding = connections.len(),
            "shutdown draining admitted requests"
        );
        while let Some(result) = connections.join_next().await {
            if let Err(error) = progress.advance("admitted request drained") {
                warn!(%error, "shutdown progress publication failed");
            }
            if let Err(error) = result {
                warn!(%error, "connection task failed during shutdown");
            }
        }
        if let Err(error) = progress.advance("admitted requests drained") {
            warn!(%error, "shutdown progress publication failed");
        }
        info!("shutdown admitted requests drained");

        // The host drives only neutral participants. Persistence and resource
        // policy, including ordering, belong to their owning plugins.
        let shutdown_result = self
            .state
            .shutdown
            .run_with_progress(progress.clone())
            .await
            .map_err(bmux_error::Error::msg);
        if let Err(error) = progress.advance("lifecycle participants settled") {
            warn!(%error, "shutdown progress publication failed");
        }
        let _ = emit_event(&self.state, Event::ServerStopping);
        if let Ok(mut attach_tokens) = self.state.attach_tokens.lock() {
            attach_tokens.clear();
        }

        info!("bmux server listener closed on {:?}", self.endpoint);
        flush_phase_timing();

        shutdown_result
    }
}

#[cfg(test)]
#[allow(
    clippy::significant_drop_tightening,
    reason = "Each test holds its server for the whole scenario it drives."
)]
mod admission_tests {
    use super::*;
    use bmux_plugin_sdk::host_points::extension_points::remote_access_v1 as remote_access;

    const CAPABILITY: &str = "example.remote";
    const INTERFACE: &str = "remote-test/v1";

    /// Allows the listed classes for every subject.
    struct Allow(Vec<RouteAccess>);
    impl bmux_plugin::ExtensionInvoker for Allow {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            let request: remote_access::Request =
                bmux_plugin_sdk::decode_service_message(&payload).unwrap();
            let remote_access::Request::Authorize { access, .. } = request;
            let allowed = self
                .0
                .contains(&bmux_plugin::host_remote_access::route_access(access));
            Box::pin(async move { bmux_plugin_sdk::encode_service_message(&allowed) })
        }
    }

    /// Make `allowed` the classes the server's only authorizer grants.
    fn register_authorizer(server: &BmuxServer, allowed: Vec<RouteAccess>) {
        let points = server.extension_points();
        points.withdraw("test.authorizer");
        points
            .contribute(
                "test.authorizer",
                <remote_access::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(&remote_access::Data {
                    id: "test".into(),
                })
                .unwrap(),
                Arc::new(Allow(allowed)),
            )
            .unwrap();
    }

    async fn allowed(
        server: &BmuxServer,
        binding: &StreamAdmissionBinding,
        request: &Request,
    ) -> bool {
        authorize_admitted_request(&server.state, binding, request)
            .await
            .is_ok()
    }

    /// One query interface: `read` (observe, inherited), `write` (input
    /// override), `admin` (owner-local override), `bare` (undeclared on an
    /// interface that declares nothing is tested separately).
    fn server_with_routes(effects: &Arc<std::sync::atomic::AtomicUsize>) -> BmuxServer {
        // A longer step may pass the deadline of a call before the server served it.
        #[cfg(feature = "simulator")]
        switchy_time::simulator::set_step_multiplier(1);
        let server = BmuxServer::new(IpcEndpoint::unix_socket("remote-access-test"));
        for operation in ["read", "write", "admin"] {
            let effects = Arc::clone(effects);
            server
                .register_service_handler(
                    CAPABILITY,
                    bmux_ipc::InvokeServiceKind::Query,
                    INTERFACE,
                    operation,
                    move |_, _, _| {
                        effects.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async { Ok(vec![7]) }
                    },
                )
                .unwrap();
        }
        server
            .register_service_handler(
                CAPABILITY,
                bmux_ipc::InvokeServiceKind::Query,
                "undeclared/v1",
                "read",
                |_, _, _| async { Ok(vec![1]) },
            )
            .unwrap();
        server
            .declare_service_access(&bmux_plugin_sdk::PluginService {
                capability: bmux_plugin_sdk::HostScope::new(CAPABILITY).unwrap(),
                kind: bmux_plugin_sdk::ServiceKind::Query,
                interface_id: INTERFACE.into(),
                concurrency: None,
                reentrant_operations: BTreeSet::new(),
                access: Some(RouteAccess::Observe),
                operation_access: BTreeMap::from([
                    ("write".to_string(), RouteAccess::Input),
                    ("admin".to_string(), RouteAccess::OwnerLocal),
                ]),
            })
            .unwrap();
        server
    }

    fn hello(principal_id: Uuid) -> Request {
        Request::Hello {
            contract: ProtocolContract::current(
                CORE_PROTOCOL_CAPABILITIES
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
            ),
            client_name: "admission-test".into(),
            principal_id,
        }
    }

    fn invoke(interface_id: &str, operation: &str) -> Request {
        Request::InvokeService {
            capability: CAPABILITY.into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: interface_id.into(),
            operation: operation.into(),
            payload: Vec::new(),
        }
    }

    async fn call(peer: &mut ErasedIpcStream, id: u64, request: &Request) -> Response {
        peer.send_envelope(&Envelope::new(
            id,
            EnvelopeKind::Request,
            encode(request).unwrap(),
        ))
        .await
        .unwrap();
        loop {
            let envelope =
                switchy_async::time::timeout(Duration::from_secs(5), peer.recv_envelope())
                    .await
                    .expect("response in time")
                    .unwrap();
            if envelope.kind == EnvelopeKind::Response {
                assert_eq!(envelope.request_id, id);
                return decode(&envelope.payload).unwrap();
            }
        }
    }

    fn denied(response: &Response) -> bool {
        matches!(
            response,
            Response::Err(ErrorResponse {
                code: ErrorCode::PermissionDenied,
                ..
            })
        )
    }

    /// Serve one admitted in-memory stream directly; returns the client end.
    fn connect_admitted(
        server: &BmuxServer,
        binding: Arc<StreamAdmissionBinding>,
    ) -> (ErasedIpcStream, switchy_async::task::JoinHandle<Result<()>>) {
        let (client, host) = switchy_async::io::duplex(1 << 20);
        let permit = ConnectionSlot::try_acquire(&server.state.transport_admission).unwrap();
        let task = switchy_async::task::spawn(handle_connection(
            Arc::clone(&server.state),
            server.shutdown_tx.clone(),
            ErasedIpcStream::new(Box::new(host)),
            Some(binding),
            Arc::new(permit),
        ));
        (ErasedIpcStream::new(Box::new(client)), task)
    }

    async fn admitted_peer(server: &BmuxServer, subject: Uuid) -> ErasedIpcStream {
        let (binding, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (mut peer, _task) = connect_admitted(server, binding);
        assert!(matches!(
            call(&mut peer, 1, &hello(subject)).await,
            Response::Ok(ResponsePayload::HelloNegotiated { .. })
        ));
        peer
    }

    /// Clients of every version read these two texts, because the codes alone do not say that a
    /// service is missing: `bmux_plugin_sdk::is_service_absent`, through which attaching goes on
    /// without the theme, decoration, clipboard, paced frames, bulk history and viewport services.
    /// Changing either text makes released clients fail to attach to this server.
    #[switchy_async::test]
    async fn a_service_nobody_provides_is_reported_in_the_words_clients_look_for() {
        let server = server_with_routes(&Arc::default());
        let subject = Uuid::new_v4();
        let (client, host) = switchy_async::io::duplex(1 << 20);
        let permit = ConnectionSlot::try_acquire(&server.state.transport_admission).unwrap();
        switchy_async::task::spawn(handle_connection(
            Arc::clone(&server.state),
            server.shutdown_tx.clone(),
            ErasedIpcStream::new(Box::new(host)),
            None,
            Arc::new(permit),
        ));
        let mut local = ErasedIpcStream::new(Box::new(client));
        call(&mut local, 1, &hello(subject)).await;
        register_authorizer(&server, RouteAccess::ALL.to_vec());
        let mut remote = admitted_peer(&server, subject).await;

        let nobody = invoke("nobody/v1", "read");
        for (peer, code, message) in [
            (
                &mut local,
                ErrorCode::NotFound,
                format!(
                    "no provider for service capability='{CAPABILITY}' kind='Query' interface='nobody/v1' operation='read'"
                ),
            ),
            (
                &mut remote,
                ErrorCode::PermissionDenied,
                "remote access denied for nobody/v1.read: route declares no access class and is not reachable remotely"
                    .to_string(),
            ),
        ] {
            assert!(bmux_plugin_sdk::is_service_absent(code, &message));
            assert_eq!(
                call(peer, 2, &nobody).await,
                Response::Err(ErrorResponse { code, message })
            );
        }
    }

    #[switchy_async::test]
    async fn admitted_hello_must_name_the_bound_subject() {
        let effects = Arc::default();
        let server = server_with_routes(&effects);
        register_authorizer(&server, vec![RouteAccess::Observe]);
        let subject = Uuid::new_v4();
        let (binding, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (mut peer, task) = connect_admitted(&server, binding);
        peer.send_envelope(&Envelope::new(
            1,
            EnvelopeKind::Request,
            encode(&hello(Uuid::new_v4())).unwrap(),
        ))
        .await
        .unwrap();
        let error = switchy_async::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(
            error.to_string().contains("principal mismatch"),
            "{error:#}"
        );
    }

    #[switchy_async::test]
    async fn admitted_stream_gets_kernel_requests_by_class_and_no_local_terminal() {
        let effects = Arc::default();
        let server = server_with_routes(&effects);
        server.advertise_local_terminal();
        let subject = Uuid::new_v4();
        // Without an authorizer nothing is allowed, not even the handshake.
        let (binding, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (mut refused, task) = connect_admitted(&server, binding);
        assert!(denied(&call(&mut refused, 1, &hello(subject)).await));
        switchy_async::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // A grant without observe does not admit the handshake either.
        register_authorizer(&server, vec![RouteAccess::Input]);
        let (binding, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (mut refused, _task) = connect_admitted(&server, binding);
        assert!(denied(&call(&mut refused, 1, &hello(subject)).await));

        register_authorizer(&server, vec![RouteAccess::Observe]);
        let (binding, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (mut peer, _task) = connect_admitted(&server, binding);
        match call(&mut peer, 1, &hello(subject)).await {
            Response::Ok(ResponsePayload::HelloNegotiated { negotiated }) => assert!(
                !negotiated
                    .capabilities
                    .iter()
                    .any(|capability| capability == bmux_ipc::CAPABILITY_LOCAL_TERMINAL_V1)
            ),
            other => panic!("unexpected hello response: {other:?}"),
        }
        // Grants are read per request: without observe, Ping is refused.
        register_authorizer(&server, vec![RouteAccess::Input]);
        assert!(denied(&call(&mut peer, 2, &Request::Ping).await));

        register_authorizer(&server, RouteAccess::ALL.to_vec());
        assert_eq!(
            call(&mut peer, 3, &Request::Ping).await,
            Response::Ok(ResponsePayload::Pong)
        );
        assert_eq!(
            call(&mut peer, 4, &Request::EnableEventPush).await,
            Response::Ok(ResponsePayload::EventPushEnabled)
        );
        assert!(matches!(
            call(&mut peer, 5, &Request::SubscribeEvents).await,
            Response::Ok(_)
        ));
        // Owner-local whatever the authorizer says: the server keeps running.
        assert!(denied(&call(&mut peer, 6, &Request::ServerStop).await));
        assert!(!*server.shutdown_tx.subscribe().borrow());
        assert!(denied(
            &call(&mut peer, 7, &Request::DeviceSealBroker { payload: vec![] }).await
        ));

        // View-only: observe yes, input (plugin bus emission) no.
        register_authorizer(&server, vec![RouteAccess::Observe]);
        assert_eq!(
            call(&mut peer, 8, &Request::Ping).await,
            Response::Ok(ResponsePayload::Pong)
        );
        assert!(denied(
            &call(
                &mut peer,
                9,
                &Request::EmitOnPluginBus {
                    kind: "example.kind".into(),
                    payload: vec![],
                },
            )
            .await
        ));
    }

    #[test]
    fn kernel_request_classes_are_fixed() {
        assert_eq!(
            kernel_request_access(&Request::Ping),
            Some(RouteAccess::Observe)
        );
        assert_eq!(
            kernel_request_access(&Request::PollEvents { max_events: 1 }),
            Some(RouteAccess::Observe)
        );
        assert_eq!(
            kernel_request_access(&Request::EmitOnPluginBus {
                kind: String::new(),
                payload: vec![],
            }),
            Some(RouteAccess::Input)
        );
        assert_eq!(
            kernel_request_access(&Request::ServerStop),
            Some(RouteAccess::OwnerLocal)
        );
        assert_eq!(kernel_request_access(&invoke(INTERFACE, "read")), None);
    }

    #[switchy_async::test]
    async fn admitted_service_routes_follow_declared_classes() {
        let effects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = server_with_routes(&effects);
        let subject = Uuid::new_v4();
        let ok = Response::Ok(ResponsePayload::ServiceInvoked { payload: vec![7] });
        register_authorizer(&server, vec![RouteAccess::Observe]);
        let mut peer = admitted_peer(&server, subject).await;
        // A grant without observe: even a declared observe route is denied.
        register_authorizer(&server, vec![RouteAccess::Input]);
        assert!(denied(
            &call(&mut peer, 2, &invoke(INTERFACE, "read")).await
        ));

        register_authorizer(&server, vec![RouteAccess::Observe]);
        assert_eq!(call(&mut peer, 3, &invoke(INTERFACE, "read")).await, ok);
        // Per-operation override to input, not granted to view-only.
        assert!(denied(
            &call(&mut peer, 4, &invoke(INTERFACE, "write")).await
        ));
        // A route with no declared class is never reachable remotely.
        assert!(denied(
            &call(&mut peer, 5, &invoke("undeclared/v1", "read")).await
        ));
        // Callers can tell a service nobody provides from one refused to them.
        let absent = |response: Response| match response {
            Response::Err(error) => bmux_plugin_sdk::is_service_absent(error.code, &error.message),
            Response::Ok(_) => false,
        };
        let nobody = call(&mut peer, 12, &invoke("nobody/v1", "read")).await;
        assert!(denied(&nobody) && absent(nobody));
        for (id, operation) in [(13, "write"), (14, "admin")] {
            let refused = call(&mut peer, id, &invoke(INTERFACE, operation)).await;
            assert!(denied(&refused) && !absent(refused), "{operation}");
        }

        register_authorizer(&server, RouteAccess::ALL.to_vec());
        assert_eq!(call(&mut peer, 6, &invoke(INTERFACE, "write")).await, ok);
        // Owner-local even though the authorizer allows everything.
        assert!(denied(
            &call(&mut peer, 7, &invoke(INTERFACE, "admin")).await
        ));
        assert!(denied(
            &call(&mut peer, 8, &invoke("undeclared/v1", "read")).await
        ));
        // Plugin attribution does not change the class check.
        let as_plugin = Request::InvokeServiceAsPlugin {
            caller_plugin_id: "example.plugin".into(),
            capability: CAPABILITY.into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: INTERFACE.into(),
            operation: "admin".into(),
            payload: Vec::new(),
        };
        assert!(denied(&call(&mut peer, 9, &as_plugin).await));

        // Every pipeline stage is checked before the first one runs.
        let before = effects.load(std::sync::atomic::Ordering::SeqCst);
        let step = |operation: &str| bmux_ipc::ServicePipelineStep {
            capability: CAPABILITY.into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: INTERFACE.into(),
            operation: operation.into(),
            payload: bmux_ipc::ServicePipelinePayload::Encoded { payload: vec![] },
        };
        let pipeline = Request::InvokeServicePipeline {
            pipeline: bmux_ipc::ServicePipelineRequest {
                inputs: BTreeMap::new(),
                steps: vec![step("read"), step("admin")],
            },
        };
        assert!(denied(&call(&mut peer, 10, &pipeline).await));
        assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), before);

        // A templated step is refused even on a route the device may observe:
        // resolving it could copy an input without bound before any check.
        let mut templated = step("read");
        templated.payload = bmux_ipc::ServicePipelinePayload::JsonTemplate {
            value: serde_json::json!([{ "$input": "x" }, { "$input": "x" }]),
            // Positional encoding needs the field present to decode.
            field_order: Some(Vec::new()),
        };
        let templated = Request::InvokeServicePipeline {
            pipeline: bmux_ipc::ServicePipelineRequest {
                inputs: BTreeMap::from([("x".to_string(), serde_json::json!("payload"))]),
                steps: vec![templated],
            },
        };
        let response = call(&mut peer, 11, &templated).await;
        assert!(denied(&response), "{response:?}");
        assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), before);
    }

    #[switchy_async::test]
    async fn plugin_commands_run_through_the_cli_bridge_take_their_declared_class() {
        let server = BmuxServer::new(IpcEndpoint::unix_socket("remote-command-test"));
        server
            .declare_command_access("example.tabs", "next-tab", RouteAccess::Input)
            .unwrap();
        let (binding, _revocation) = StreamAdmissionBinding::new(Uuid::new_v4(), Uuid::new_v4());
        let bridge = |operation: &str, command: &str| {
            let request = bmux_plugin_sdk::PluginCliCommandRequest::new(
                "example.tabs".to_string(),
                command.to_string(),
                Vec::new(),
            );
            Request::InvokeService {
                capability: bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY.into(),
                kind: bmux_ipc::InvokeServiceKind::Command,
                interface_id: bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1.into(),
                operation: operation.into(),
                payload: bmux_plugin_sdk::encode_service_message(&request).unwrap(),
            }
        };
        let run = bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PLUGIN_OPERATION_V1;

        register_authorizer(&server, vec![RouteAccess::Observe]);
        assert!(!allowed(&server, &binding, &bridge(run, "next-tab")).await);
        register_authorizer(&server, RouteAccess::ALL.to_vec());
        assert!(allowed(&server, &binding, &bridge(run, "next-tab")).await);
        // A command that declares no class never runs for a remote caller.
        assert!(!allowed(&server, &binding, &bridge(run, "kill-everything")).await);
        // Core CLI paths are never reachable remotely.
        assert!(
            !allowed(
                &server,
                &binding,
                &bridge(
                    bmux_plugin_sdk::CORE_CLI_COMMAND_RUN_PATH_OPERATION_V1,
                    "next-tab"
                )
            )
            .await
        );
        // A templated pipeline payload names no command before it runs.
        let templated = Request::InvokeServicePipeline {
            pipeline: bmux_ipc::ServicePipelineRequest {
                inputs: BTreeMap::new(),
                steps: vec![bmux_ipc::ServicePipelineStep {
                    capability: bmux_plugin_sdk::CORE_CLI_COMMAND_CAPABILITY.into(),
                    kind: bmux_ipc::InvokeServiceKind::Command,
                    interface_id: bmux_plugin_sdk::CORE_CLI_COMMAND_INTERFACE_V1.into(),
                    operation: run.into(),
                    payload: bmux_ipc::ServicePipelinePayload::JsonTemplate {
                        value: serde_json::Value::Null,
                        field_order: None,
                    },
                }],
            },
        };
        assert!(!allowed(&server, &binding, &templated).await);
    }

    #[switchy_async::test]
    async fn local_streams_are_not_class_checked() {
        let effects = Arc::default();
        let server = server_with_routes(&effects);
        let (client, host) = switchy_async::io::duplex(1 << 20);
        let permit = ConnectionSlot::try_acquire(&server.state.transport_admission).unwrap();
        let _task = switchy_async::task::spawn(handle_connection(
            Arc::clone(&server.state),
            server.shutdown_tx.clone(),
            ErasedIpcStream::new(Box::new(host)),
            None,
            Arc::new(permit),
        ));
        let mut peer = ErasedIpcStream::new(Box::new(client));
        assert!(matches!(
            call(&mut peer, 1, &hello(Uuid::new_v4())).await,
            Response::Ok(ResponsePayload::HelloNegotiated { .. })
        ));
        assert_eq!(
            call(&mut peer, 2, &invoke("undeclared/v1", "read")).await,
            Response::Ok(ResponsePayload::ServiceInvoked { payload: vec![1] })
        );
        assert_eq!(
            call(&mut peer, 3, &invoke(INTERFACE, "admin")).await,
            Response::Ok(ResponsePayload::ServiceInvoked { payload: vec![7] })
        );
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn ingress_serves_admitted_streams_until_revoked() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let endpoint = IpcEndpoint::UnixSocket(root.path().join("server.sock"));
        let server = BmuxServer::new(endpoint.clone());
        register_authorizer(&server, vec![RouteAccess::Observe]);
        let listener =
            LocalIpcListener::bind_with_policy(&endpoint, ConfigPaths::local_ipc_policy()).unwrap();
        let running = server.clone();
        let run =
            switchy_async::task::spawn(
                async move { running.run_with_listener(listener, None).await },
            );

        let ingress = server.state.stream_ingress.clone();
        let subject = Uuid::new_v4();
        let (binding, revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (client, host) = switchy_async::io::duplex(1 << 20);
        ingress
            .accept(ErasedIpcStream::new(Box::new(host)), Arc::clone(&binding))
            .unwrap();
        let mut peer = ErasedIpcStream::new(Box::new(client));
        assert!(matches!(
            call(&mut peer, 1, &hello(subject)).await,
            Response::Ok(ResponsePayload::HelloNegotiated { .. })
        ));
        assert_eq!(
            call(&mut peer, 2, &Request::Ping).await,
            Response::Ok(ResponsePayload::Pong)
        );
        assert_eq!(
            call(&mut peer, 3, &Request::EnableEventPush).await,
            Response::Ok(ResponsePayload::EventPushEnabled)
        );
        // Revocation closes the idle connection promptly, without polling.
        revocation.revoke();
        let closed = switchy_async::time::timeout(Duration::from_secs(1), async {
            loop {
                if peer.recv_envelope().await.is_err() {
                    break;
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "revoked stream still open after 1 s");
        // A revoked binding is refused at the door.
        let (client, host) = switchy_async::io::duplex(1024);
        drop(client);
        assert_eq!(
            ingress.accept(ErasedIpcStream::new(Box::new(host)), binding),
            Err(StreamIngressError::Revoked)
        );

        server.request_shutdown();
        switchy_async::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // After shutdown the ingress refuses streams.
        let (fresh, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
        let (_client, host) = switchy_async::io::duplex(1024);
        assert_eq!(
            ingress.accept(ErasedIpcStream::new(Box::new(host)), fresh),
            Err(StreamIngressError::Unavailable)
        );
    }

    /// An admitted stream may lead to another machine, so its frames are compressed once both
    /// ends agreed; plugins see what was agreed for as long as the client is connected.
    #[switchy_async::test]
    async fn admitted_streams_negotiate_compression_and_local_ones_do_not() {
        let effects = Arc::default();
        let server = server_with_routes(&effects);
        register_authorizer(&server, vec![RouteAccess::Observe]);
        for admitted in [true, false] {
            let subject = Uuid::new_v4();
            let (binding, _revocation) = StreamAdmissionBinding::new(subject, Uuid::new_v4());
            let (client, host) = switchy_async::io::duplex(1 << 20);
            let permit = ConnectionSlot::try_acquire(&server.state.transport_admission).unwrap();
            let task = switchy_async::task::spawn(handle_connection(
                Arc::clone(&server.state),
                server.shutdown_tx.clone(),
                ErasedIpcStream::new(Box::new(host)),
                admitted.then_some(binding),
                Arc::new(permit),
            ));
            let mut peer = ErasedIpcStream::new(Box::new(client));
            let mut capabilities = default_supported_capabilities();
            capabilities.extend(compression_capabilities(ConnectionLocality::Remote(
                CompressionPolicy::default(),
            )));
            let request = Request::Hello {
                contract: ProtocolContract::current(capabilities),
                client_name: "test".into(),
                principal_id: subject,
            };
            let Response::Ok(ResponsePayload::HelloNegotiated { negotiated }) =
                call(&mut peer, 1, &request).await
            else {
                panic!("the handshake succeeds");
            };
            let codec = resolve_codec(negotiated_frame_codec(&negotiated.capabilities));
            assert_eq!(codec.is_some(), admitted && cfg!(feature = "compression"));
            if let Some(codec) = codec {
                peer.enable_frame_compression(codec.into());
                peer.enable_frame_decompression();
            }
            assert_eq!(
                call(&mut peer, 2, &Request::Ping).await,
                Response::Ok(ResponsePayload::Pong)
            );
            let known = || {
                let clients = server.state.client_capabilities.lock().unwrap();
                clients.values().cloned().collect::<Vec<_>>()
            };
            assert_eq!(known(), [Arc::from(negotiated.capabilities)]);
            drop(peer);
            let _ = task.await.unwrap();
            assert_eq!(known(), Vec::<Arc<[String]>>::new());
        }
    }

    #[test]
    fn full_server_refuses_admitted_streams() {
        let server = BmuxServer::new(IpcEndpoint::unix_socket("full-server-test"));
        let ingress = server.state.stream_ingress.clone();
        let _held = Arc::clone(&server.state.transport_admission)
            .try_acquire_many_owned(u32::try_from(MAX_CONNECTIONS).unwrap())
            .unwrap();
        let (binding, _revocation) = StreamAdmissionBinding::new(Uuid::new_v4(), Uuid::new_v4());
        let (_client, host) = switchy_async::io::duplex(1024);
        assert_eq!(
            ingress.accept(ErasedIpcStream::new(Box::new(host)), binding),
            Err(StreamIngressError::AtCapacity)
        );
    }

    #[test]
    fn provenance_snapshot_reports_the_binding_until_revoked() {
        let registry = bmux_plugin::stream_admission::StreamProvenanceRegistry::default();
        let subject = Uuid::new_v4();
        let connection = Uuid::new_v4();
        let (binding, revocation) = StreamAdmissionBinding::new(subject, connection);
        let id = Uuid::new_v4();
        let _guard = registry.record(id, Some(binding)).unwrap();
        assert_eq!(
            current_stream_provenance(&registry, id),
            Response::Ok(ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::Admitted {
                    subject_id: subject,
                    connection_id: connection,
                },
            })
        );
        revocation.revoke();
        assert_eq!(
            current_stream_provenance(&registry, id),
            Response::Ok(ResponsePayload::CurrentStreamProvenance {
                provenance: bmux_ipc::StreamProvenance::Invalid,
            })
        );
    }
}

fn lookup_stream_provenance(
    registry: &bmux_plugin::stream_admission::StreamProvenanceRegistry,
    host_stream_id: Uuid,
) -> bmux_ipc::StreamProvenance {
    use bmux_plugin::stream_admission::StreamProvenance as HostProvenance;
    match registry.lookup(host_stream_id) {
        HostProvenance::Local => bmux_ipc::StreamProvenance::Local,
        HostProvenance::Admitted(binding) => bmux_ipc::StreamProvenance::Admitted {
            subject_id: binding.subject_id(),
            connection_id: binding.connection_id(),
        },
        HostProvenance::Invalid => bmux_ipc::StreamProvenance::Invalid,
    }
}

#[cfg(test)]
fn current_stream_provenance(
    registry: &bmux_plugin::stream_admission::StreamProvenanceRegistry,
    host_stream_id: Uuid,
) -> Response {
    Response::Ok(ResponsePayload::CurrentStreamProvenance {
        provenance: lookup_stream_provenance(registry, host_stream_id),
    })
}

/// The principal a connection acts as: the claimed `Hello` principal on a
/// local stream; on an admitted stream it must equal the binding's subject.
fn stream_principal(admitted: Option<&StreamAdmissionBinding>, claimed: Uuid) -> Result<Uuid> {
    if let Some(binding) = admitted {
        bmux_error::ensure!(!binding.is_revoked(), "admitted stream revoked");
        let subject = binding.subject_id();
        bmux_error::ensure!(claimed == subject, "admitted stream principal mismatch");
        Ok(subject)
    } else {
        Ok(claimed)
    }
}

/// Resolves when `binding` is revoked; never for local streams.
async fn wait_revoked(binding: Option<Arc<StreamAdmissionBinding>>) {
    match binding {
        Some(binding) => binding.revoked().await,
        None => std::future::pending().await,
    }
}

// Keep the serial handshake and connection cleanup visible in one state machine.
#[allow(clippy::too_many_lines)]
async fn handle_connection(
    state: Arc<ServerState>,
    shutdown_tx: watch::Sender<bool>,
    mut stream: ErasedIpcStream,
    admitted: Option<Arc<StreamAdmissionBinding>>,
    admission: Arc<ConnectionSlot>,
) -> Result<()> {
    let client_id = ClientId::new();
    let client_principal_id: Uuid;
    let supports_service_contract_v2: bool;
    let negotiated_capabilities: Arc<[String]>;
    let frame_codec: Option<std::sync::Arc<dyn bmux_ipc::compression::CompressionCodec>>;

    // ── Handshake (serial, before split) ─────────────────────────────────

    // An admitted stream's identity comes only from its in-process binding,
    // pinned for the whole connection; nothing on the wire can install one.
    let mut revoked = std::pin::pin!(wait_revoked(admitted.clone()));
    let first_envelope = switchy_async::select! {
        biased;
        () = &mut revoked => return Ok(()),
        envelope = switchy_async::time::timeout(state.handshake_timeout, stream.recv_envelope()) => {
            envelope.context("handshake timed out")??
        }
    };
    let handshake = parse_request(&first_envelope)?;
    // Even the handshake needs the subject's observe grant.
    if let Some(binding) = &admitted
        && let Err(message) = authorize_admitted_request(&state, binding, &handshake).await
    {
        send_error(
            &mut stream,
            first_envelope.request_id,
            ErrorCode::PermissionDenied,
            message,
        )
        .await?;
        return Ok(());
    }
    if let Request::Hello {
        contract,
        client_name,
        principal_id,
    } = handshake
    {
        let mut capabilities = default_supported_capabilities();
        // The host's local terminal is never offered to an admitted stream.
        if admitted.is_none() && state.local_terminal_bound.get().is_some() {
            capabilities.push(bmux_ipc::CAPABILITY_LOCAL_TERMINAL_V1.to_owned());
        }
        // An admitted stream may come from another machine; a local one never does.
        capabilities.extend(compression_capabilities(if admitted.is_some() {
            ConnectionLocality::Remote(state.compression)
        } else {
            ConnectionLocality::Local
        }));
        let server_contract = ProtocolContract::current(capabilities);
        match negotiate_protocol(&contract, &server_contract, CORE_PROTOCOL_CAPABILITIES) {
            Ok(negotiated) => {
                supports_service_contract_v2 = negotiated
                    .capabilities
                    .iter()
                    .any(|capability| capability == bmux_ipc::CAPABILITY_SERVICE_CONTRACT_V2);
                client_principal_id = stream_principal(admitted.as_deref(), principal_id)?;
                debug!(
                    "accepted client handshake: {client_name} revision={} caps={}",
                    negotiated.revision,
                    negotiated.capabilities.join(",")
                );
                // Resolve frame compression codec from negotiated capabilities.
                frame_codec =
                    resolve_codec(negotiated_frame_codec(&negotiated.capabilities)).map(Arc::from);
                negotiated_capabilities = negotiated.capabilities.as_slice().into();
                send_ok(
                    &mut stream,
                    first_envelope.request_id,
                    ResponsePayload::HelloNegotiated { negotiated },
                )
                .await?;
            }
            Err(reason) => {
                send_ok(
                    &mut stream,
                    first_envelope.request_id,
                    ResponsePayload::HelloIncompatible { reason },
                )
                .await?;
                return Ok(());
            }
        }
    } else {
        send_error(
            &mut stream,
            first_envelope.request_id,
            ErrorCode::InvalidRequest,
            "first request must be hello".to_string(),
        )
        .await?;
        return Ok(());
    }

    let _provenance = state
        .stream_provenance
        .record(client_id.0, admitted.clone())?;
    {
        let mut principals = state
            .client_principals
            .lock()
            .map_err(|_| bmux_error::err!("client principal map lock poisoned"))?;
        principals.insert(client_id, client_principal_id);
    }
    state
        .client_capabilities
        .lock()
        .map_err(|_| bmux_error::err!("client capability map lock poisoned"))?
        .insert(client_id, negotiated_capabilities);
    // Plugins learn of the connection before it runs any request.
    state
        .connections
        .connected(client_id.0, client_principal_id)
        .await;

    // Register only after the handshake has authenticated this connection.
    // Its transport is told while a pull source holds data back for it.
    let retained_registration = state
        .retained_wire_events
        .register(client_id.0, stream.hold_back())?;

    // ── Split stream for concurrent read/write ───────────────────────────

    let (mut reader, writer) = stream.into_split();

    // Enable frame compression if negotiated.
    if frame_codec.is_some() {
        reader.enable_frame_compression();
        // The writer is used via write_raw_frame with pre-encoded frames,
        // so we don't set a codec on it — compression happens at the
        // encode_frame_compressed call site in send_response_via_channel.
    }

    // Channel-based writer with two QoS lanes: control frames (RPC responses,
    // errors, retained-state replays, urgent lifecycle events) are drained
    // strictly ahead of bulk frames (streamed events and pull sources).
    // Encoded frames have an IPC size ceiling. Bound both queues as well:
    // a stalled writer must not retain an unbounded stream of encoded output.
    let (control_tx, control_rx) = mpsc::channel::<Vec<u8>>(CONTROL_FRAME_CHANNEL_CAPACITY);
    let (bulk_tx, bulk_rx) = mpsc::channel::<Vec<u8>>(BULK_FRAME_CHANNEL_CAPACITY);
    let writer_admission = Arc::clone(&admission);
    let (writer_done_tx, mut writer_done_rx) = oneshot::channel();
    let mut connection_shutdown = shutdown_tx.subscribe();
    let mut writer_shutdown = shutdown_tx.subscribe();
    let writer_task = switchy_async::task::spawn(async move {
        // A cancelled handler must not release admission while its writer lives.
        let stall = Duration::from_secs(5);
        write_queued_frames(writer, control_rx, bulk_rx, stall, &mut writer_shutdown).await;
        drop(writer_admission);
        let _ = writer_done_tx.send(());
    });

    let _writer_abort = AbortOnDrop(writer_task.abort_handle());
    let mut push_abort = None;
    let mut event_push_task: Option<switchy_async::task::JoinHandle<()>> = None;

    // ── Request loop ─────────────────────────────────────────────────────
    //
    // Requests of one connection run in the order they arrive, except where
    // their declared `RequestOrdering` lets them run alongside others (see
    // `ConnectionLanes`): one slow command no longer holds up every query or
    // express command the client sends after it.

    let request_server = RequestServer {
        state: Arc::clone(&state),
        shutdown_tx: shutdown_tx.clone(),
        client_id,
        client_principal_id,
        frame_tx: control_tx.clone(),
        frame_codec: frame_codec.clone(),
        supports_service_contract_v2,
        errors: Arc::default(),
    };
    let mut lanes = ConnectionLanes::default();
    // Reads run in a task of their own, so the next request is read while the
    // loop waits for the requests it runs.
    let (envelope_tx, mut envelope_rx) = mpsc::channel(1);
    let reader_task = switchy_async::task::spawn(read_request_envelopes(reader, envelope_tx));
    let _reader_abort = AbortOnDrop(reader_task.abort_handle());
    let mut lease_revoked = false;

    let request_result: Result<()> = async {
    loop {
        if *connection_shutdown.borrow() {
            break;
        }
        let received = switchy_async::select! {
            biased;
            () = &mut revoked => {
                lease_revoked = true;
                break;
            }
            Some(finished) = lanes.in_flight.join_next(), if !lanes.in_flight.is_empty() => {
                finished_request(finished)?;
                continue;
            }
            received = envelope_rx.recv(), if lanes.has_room() => match received {
                Some(received) => received,
                None => break,
            },
            _ = &mut writer_done_rx => break,
            changed = connection_shutdown.changed() => {
                if changed.is_err() || *connection_shutdown.borrow() {
                    break;
                }
                continue;
            }
        };
        let (envelope, request_read_timing) = match received {
            Ok(result) => result,
            Err(IpcTransportError::Io(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(error) => return Err(error).context("failed receiving request envelope"),
        };
        let received_at = instant_now();

        let request_decode_started = switchy_time::Instant::now();
        let request = match parse_request(&envelope) {
            Ok(request) => request,
            Err(error) => {
                send_error_via_channel(
                    &control_tx,
                    envelope.request_id,
                    ErrorCode::InvalidRequest,
                    format!("failed parsing request: {error:#}"),
                    &mut connection_shutdown,
                    Duration::from_secs(5),
                    frame_codec.as_deref(),
                ).await?;
                continue;
            }
        };
        // A request its client will not read a reply to is run like any
        // other, and nothing (not even an error) is sent back for it.
        let (request, reply_expected) = request.into_reply_parts();
        let (request, budget) = request.into_deadline_parts();
        mark_request_latency("server.request_received", envelope.request_id, &request);
        let deadline = budget.map(|budget| received_at + budget);
        let request_decode_us = request_decode_started.elapsed().as_micros();
        // Admitted streams get the full protocol, each request checked against
        // its access class before any effect. `InvokeServiceAsPlugin` is
        // classed by its route; its plugin is one of another machine (see
        // `accepted_caller_plugin_attribution`).
        if let Some(binding) = &admitted
            && let Err(message) = authorize_admitted_request(&state, binding, &request).await
        {
            if !reply_expected {
                warn!(%client_id, request_id = envelope.request_id, %message, "no-reply request refused");
                continue;
            }
            send_error_via_channel(
                &control_tx,
                envelope.request_id,
                ErrorCode::PermissionDenied,
                message,
                &mut connection_shutdown,
                Duration::from_secs(5),
                frame_codec.as_deref(),
            ).await?;
            continue;
        }

        // Track whether this request enables event push delivery.
        let is_enable_push = matches!(request, Request::EnableEventPush);

        // Revalidate after reading, immediately before request dispatch. This
        // never downgrades an admitted stream to the ordinary local path.
        if admitted.as_ref().is_some_and(|binding| binding.is_revoked()) {
            lease_revoked = true;
            break;
        }
        let ordering = request.ordering_with_express(
            &|_capability, _kind, interface_id, operation| {
                state.is_express_route(interface_id, operation)
            },
        );
        let job = request_server.clone().serve(ReceivedRequest {
            request_id: envelope.request_id,
            request,
            deadline,
            reply_expected,
            read_timing: request_read_timing,
            decode_us: request_decode_us,
        });
        match ordering {
            bmux_ipc::RequestOrdering::Exclusive => {
                switchy_async::select! {
                    biased;
                    () = &mut revoked => {
                        lease_revoked = true;
                        break;
                    }
                    drained = lanes.drain() => drained?,
                }
                switchy_async::select! {
                    biased;
                    () = &mut revoked => {
                        lease_revoked = true;
                        break;
                    }
                    served = job => served?,
                }
            }
            bmux_ipc::RequestOrdering::ExpressOrdered => lanes.spawn_express_ordered(job),
            bmux_ipc::RequestOrdering::Ordered => lanes.spawn_ordered(job),
            bmux_ipc::RequestOrdering::Concurrent => lanes.spawn_concurrent(job),
        }


        // After responding to EnableEventPush, spawn the event push task.
        // It receives events from the broadcast channel and forwards them
        // as serialized frames through the bulk writer channel (with urgent
        // lifecycle/broker events routed to the control channel).
        //
        if is_enable_push && event_push_task.is_none() {
            state.event_push_clients.lock().await.insert(client_id);
            debug!(%client_id, "event_push.client_registered");
            // Subscribe before replaying retained state, so nothing published
            // during the replay is lost to this client (it arrives after it).
            let mut event_rx = state.event_broadcast.subscribe();
            switchy_async::time::timeout(
                std::time::Duration::from_secs(5),
                replay_retained_plugin_state_to_client(
                    &state,
                    &control_tx,
                    frame_codec.as_deref(),
                ),
            ).await.context("writer stalled during retained-state replay")?;
            let retained_ready = Arc::clone(&retained_registration.ready);
            let push_control_tx = control_tx.clone();
            let push_bulk_tx = bulk_tx.clone();
            let push_frame_codec = frame_codec.clone();
            let push_state = Arc::clone(&state);
            let push_client_id = client_id;
            let push_admitted = admitted.is_some();
            event_push_task = Some(switchy_async::task::spawn(async move {
                let push_perf_settings_store = push_state.performance_settings.clone();
                let mut push_perf_settings = push_perf_settings_store.current();
                let mut push_perf_rate_limiter =
                    PerformanceEventRateLimiter::new(push_perf_settings);
                let mut push_perf_window = Duration::from_millis(push_perf_settings.window_ms);
                let mut push_window_started_at = switchy_time::Instant::now();
                let mut push_window_sent_events = 0_u64;
                let mut push_window_sent_bytes = 0_u64;
                let mut push_window_lagged_events = 0_u64;
                let mut push_window_lagged_receives = 0_u64;
                loop {
                    let latest_push_perf_settings = push_perf_settings_store.current();
                    if latest_push_perf_settings != push_perf_settings {
                        push_perf_settings = latest_push_perf_settings;
                        push_perf_rate_limiter =
                            PerformanceEventRateLimiter::new(push_perf_settings);
                        push_perf_window = Duration::from_millis(push_perf_settings.window_ms);
                        push_window_started_at = switchy_time::Instant::now();
                        push_window_sent_events = 0;
                        push_window_sent_bytes = 0;
                        push_window_lagged_events = 0;
                        push_window_lagged_receives = 0;
                    }

                    let received = switchy_async::select! {
                        event = event_rx.recv() => event,
                        () = retained_ready.notified() => {
                            // Reserve before selecting the latest value: a slow writer
                            // must not build a second queue of obsolete retained values.
                            let Ok(permit) = push_bulk_tx.reserve().await else {
                                return;
                            };
                            if let Some(event) = push_state.retained_wire_events.take_pending(push_client_id.0) {
                                if let Some(frame) = encode_event_frame(&event, push_frame_codec.as_deref()) {
                                    permit.send(frame);
                                }
                                retained_ready.notify_one();
                            } else if push_state.retained_wire_events.take_wake(push_client_id.0) {
                                // Read at send time: with room to queue a message, pull what the
                                // sources have for this client now.
                                let mut permit = Some(permit);
                                for (kind, source) in push_state.retained_wire_events.pull_sources() {
                                    let Some(payload) = source(push_client_id.0) else {
                                        continue;
                                    };
                                    let event = Event::PluginBusEvent { kind, payload };
                                    let Some(frame) = encode_event_frame(&event, push_frame_codec.as_deref()) else {
                                        continue;
                                    };
                                    let permit = match permit.take() {
                                        Some(permit) => permit,
                                        None => match push_bulk_tx.reserve().await {
                                            Ok(permit) => permit,
                                            Err(_) => return,
                                        },
                                    };
                                    permit.send(frame);
                                }
                            }
                            continue;
                        }
                    };
                    match received {
                        // The host's device-seal broker exchange stays on local
                        // streams, and only its target client sees it.
                        Ok(Event::DeviceSealBrokerRequest {
                            target_client_id, ..
                        }) if push_admitted || target_client_id != push_client_id.0 => {}
                        Ok(event) => {
                            let urgent = matches!(
                                event,
                                Event::ServerStopping | Event::DeviceSealBrokerRequest { .. }
                            );
                            let Some(frame) =
                                encode_event_frame(&event, push_frame_codec.as_deref())
                            else {
                                continue;
                            };
                            let frame_len = frame.len();
                            let target_tx = if urgent {
                                &push_control_tx
                            } else {
                                &push_bulk_tx
                            };
                            if target_tx.send(frame).await.is_err() {
                                return; // writer dropped (client disconnected)
                            }
                            if push_perf_settings.enabled() {
                                push_window_sent_events = push_window_sent_events.saturating_add(1);
                                push_window_sent_bytes = push_window_sent_bytes
                                    .saturating_add(u64::try_from(frame_len).unwrap_or(u64::MAX));

                                let elapsed = push_window_started_at.elapsed();
                                if push_perf_settings
                                    .level_at_least(PerformanceRecordingLevel::Basic)
                                    && elapsed >= push_perf_window
                                    && (push_window_sent_events > 0
                                        || push_window_lagged_events > 0
                                        || push_window_lagged_receives > 0)
                                {
                                    let elapsed_ms =
                                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                                    let mut payload = serde_json::json!({
                                        "window_elapsed_ms": elapsed_ms,
                                        "events_pushed": push_window_sent_events,
                                        "bytes_pushed": push_window_sent_bytes,
                                        "lagged_events": push_window_lagged_events,
                                    });
                                    if push_perf_settings
                                        .level_at_least(PerformanceRecordingLevel::Detailed)
                                        && let Some(object) = payload.as_object_mut()
                                    {
                                        object.insert(
                                            "lagged_receives".to_string(),
                                            serde_json::Value::from(push_window_lagged_receives),
                                        );
                                    }
                                    if push_perf_settings
                                        .level_at_least(PerformanceRecordingLevel::Trace)
                                        && let Some(object) = payload.as_object_mut()
                                    {
                                        object.insert(
                                            "frame_compression_enabled".to_string(),
                                            serde_json::Value::from(push_frame_codec.is_some()),
                                        );
                                        object.insert(
                                            "event_push_channel_capacity".to_string(),
                                            serde_json::Value::from(EVENT_PUSH_CHANNEL_CAPACITY),
                                        );
                                    }

                                    let _ = push_perf_rate_limiter.encode_payload(payload);
                                    push_window_started_at = switchy_time::Instant::now();
                                    push_window_sent_events = 0;
                                    push_window_sent_bytes = 0;
                                    push_window_lagged_events = 0;
                                    push_window_lagged_receives = 0;
                                }
                            }
                        }
                        Err(switchy_async::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("event push task lagged by {n} events for client");
                            if push_perf_settings.enabled() {
                                push_window_lagged_events =
                                    push_window_lagged_events.saturating_add(n);
                                push_window_lagged_receives =
                                    push_window_lagged_receives.saturating_add(1);
                            }

                            let recovery_events = lag_recovery_attach_view_events_for_client(
                                &push_state,
                                push_client_id,
                            );
                            if !recovery_events.is_empty() {
                                warn!(
                                    "event push lag recovery scheduling {} attach view refresh events",
                                    recovery_events.len()
                                );
                            }
                            for recovery_event in recovery_events {
                                let Some(frame) = encode_event_frame(
                                    &recovery_event,
                                    push_frame_codec.as_deref(),
                                ) else {
                                    continue;
                                };
                                let frame_len = frame.len();
                                if push_bulk_tx.send(frame).await.is_err() {
                                    return;
                                }
                                if push_perf_settings.enabled() {
                                    push_window_sent_events =
                                        push_window_sent_events.saturating_add(1);
                                    push_window_sent_bytes = push_window_sent_bytes.saturating_add(
                                        u64::try_from(frame_len).unwrap_or(u64::MAX),
                                    );
                                }
                            }
                        }
                        Err(switchy_async::sync::broadcast::error::RecvError::Closed) => {
                            return; // server shutting down
                        }
                    }
                }
            }));
            push_abort = event_push_task.as_ref().map(|task| AbortOnDrop(task.abort_handle()));
        }
    }
    Ok(())
    }.await;

    // The server is stopping. The client hears it here, before its connection ends, so that
    // it does not start a server again. Without room in the queue it is not told: a client
    // that does not read must not hold back the stop.
    let stopping = *shutdown_tx.subscribe().borrow();
    if stopping
        && !lease_revoked
        && event_push_task.is_some()
        && let Some(frame) = encode_event_frame(&Event::ServerStopping, frame_codec.as_deref())
    {
        let _ = control_tx.try_send(frame);
    }

    // Requests already running finish: they are never cancelled mid-effect.
    // A revoked stream lease is the exception; its requests must not continue.
    if lease_revoked {
        lanes.in_flight.abort_all();
    }
    if let Err(error) = lanes.drain().await {
        debug!(%client_id, "request finished after its connection ended: {error:#}");
    }
    log_unreported_errors(client_id, &request_server.errors);
    drop(request_server);
    drop(retained_registration);
    state.event_push_clients.lock().await.remove(&client_id);

    // Abort the event push task if running.
    drop(push_abort);
    if let Some(task) = event_push_task {
        task.abort();
        let _ = task.await;
    }
    // Drop both frame senders so the writer task exits. A revoked stream gets
    // nothing more: its writer is aborted rather than drained.
    drop(control_tx);
    drop(bulk_tx);
    if admitted
        .as_ref()
        .is_some_and(|binding| binding.is_revoked())
    {
        writer_task.abort();
    }
    // Once the server is stopping, the writer gives up by itself ([`STOPPING_STALL`]).
    finish_writer(writer_task, Duration::from_secs(5)).await;

    state.connections.disconnected(client_id.0).await;
    {
        let mut principals = state
            .client_principals
            .lock()
            .map_err(|_| bmux_error::err!("client principal map lock poisoned"))?;
        principals.remove(&client_id);
    }
    state
        .client_capabilities
        .lock()
        .map_err(|_| bmux_error::err!("client capability map lock poisoned"))?
        .remove(&client_id);
    unsubscribe_events(&state, client_id)?;

    request_result
}

/// Most requests one connection may have running or queued at once. Past it,
/// the connection reads no further request until one finishes.
const MAX_IN_FLIGHT_REQUESTS_PER_CONNECTION: usize = 32;

/// The requests one connection is running, by [`bmux_ipc::RequestOrdering`]:
/// express-ordered and general ordered requests each run one after another in
/// arrival order on independent tails, concurrent ones start at once, and
/// exclusive ones run on the connection's own task once everything else has
/// finished.
#[derive(Default)]
struct ConnectionLanes {
    in_flight: switchy_async::task::JoinSet<Result<()>>,
    /// Closes when the most recently queued express-ordered request has finished.
    express_tail: Option<oneshot::Receiver<()>>,
    /// Closes when the most recently queued ordered request has finished.
    ordered_tail: Option<oneshot::Receiver<()>>,
}

impl ConnectionLanes {
    fn has_room(&self) -> bool {
        self.in_flight.len() < MAX_IN_FLIGHT_REQUESTS_PER_CONNECTION
    }

    fn spawn_express_ordered(&mut self, job: impl Future<Output = Result<()>> + Send + 'static) {
        let previous = self.express_tail.take();
        let (finished, tail) = oneshot::channel::<()>();
        self.express_tail = Some(tail);
        self.in_flight.spawn(async move {
            if let Some(previous) = previous {
                // Closed, never sent: closing is the signal.
                let _ = previous.await;
            }
            let result = job.await;
            drop(finished);
            result
        });
    }

    fn spawn_ordered(&mut self, job: impl Future<Output = Result<()>> + Send + 'static) {
        let previous = self.ordered_tail.take();
        let (finished, tail) = oneshot::channel::<()>();
        self.ordered_tail = Some(tail);
        self.in_flight.spawn(async move {
            if let Some(previous) = previous {
                // Closed, never sent: closing is the signal.
                let _ = previous.await;
            }
            let result = job.await;
            drop(finished);
            result
        });
    }

    fn spawn_concurrent(&mut self, job: impl Future<Output = Result<()>> + Send + 'static) {
        self.in_flight.spawn(job);
    }

    /// Wait for every running and queued request to finish.
    async fn drain(&mut self) -> Result<()> {
        let mut first_error = None;
        while let Some(finished) = self.in_flight.join_next().await {
            if let Err(error) = finished_request(finished) {
                first_error.get_or_insert(error);
            }
        }
        self.express_tail = None;
        self.ordered_tail = None;
        first_error.map_or(Ok(()), Err)
    }
}

/// A request task's outcome: its own error (a response that could not be
/// delivered), or a panic. Either ends the connection, as it did when
/// requests ran on the connection's task.
fn finished_request(finished: Result<Result<()>, switchy_async::task::JoinError>) -> Result<()> {
    match finished {
        Ok(result) => result,
        Err(error) if error.is_cancelled() => Ok(()),
        Err(error) => Err(bmux_error::err!("request task failed: {error}")),
    }
}

async fn read_request_envelopes(
    mut reader: bmux_ipc::transport::ErasedIpcStreamReader,
    envelopes: mpsc::BoundedSender<
        std::result::Result<(Envelope, bmux_ipc::transport::IpcReadTiming), IpcTransportError>,
    >,
) {
    loop {
        let received = if PhaseChannel::Ipc.enabled() {
            reader.recv_envelope_with_timing().await
        } else {
            let received = reader.recv_envelope().await;
            received.map(|envelope| (envelope, bmux_ipc::transport::IpcReadTiming::default()))
        };
        let failed = received.is_err();
        if envelopes.send(received).await.is_err() || failed {
            return;
        }
    }
}

/// One request read from a connection, with what its run needs.
struct ReceivedRequest {
    request_id: u64,
    request: Request,
    /// When the client stops waiting for the reply, if it said.
    deadline: Option<Instant>,
    /// Whether the client reads a reply (see [`Request::NoReply`]).
    reply_expected: bool,
    read_timing: bmux_ipc::transport::IpcReadTiming,
    decode_us: u128,
}

/// What a connection's requests share: who sent them, and where replies go.
#[derive(Clone)]
struct RequestServer {
    state: Arc<ServerState>,
    shutdown_tx: watch::Sender<bool>,
    client_id: ClientId,
    client_principal_id: Uuid,
    frame_tx: mpsc::BoundedSender<Vec<u8>>,
    frame_codec: Option<std::sync::Arc<dyn bmux_ipc::compression::CompressionCodec>>,
    supports_service_contract_v2: bool,
    /// The errors its requests were answered with, for the log.
    errors: Arc<Mutex<repeated_errors::RepeatedErrors>>,
}

impl RequestServer {
    /// Run one request and queue its reply. An error means the reply could
    /// not be delivered (the connection ends).
    #[allow(clippy::too_many_lines)]
    async fn serve(self, received: ReceivedRequest) -> Result<()> {
        let ReceivedRequest {
            request_id,
            request,
            deadline,
            reply_expected,
            read_timing,
            decode_us,
        } = received;
        let client_id = self.client_id;
        // Admitted to its lane and running now.
        mark_request_latency("server.request_started", request_id, &request);
        let ipc_timing = PhaseChannel::Ipc.enabled();
        let request_kind = request_kind_name(&request);
        let (interface_id, operation) = logged_service(&request);
        let service_metadata = ipc_timing.then(|| ipc_service_request_metadata(&request));
        let exclusive = request_requires_exclusive(&request);
        let started_at = switchy_time::Instant::now();
        debug!(
            client_id = %client_id.0,
            request_id,
            request = request_kind,
            exclusive,
            "server.request.start"
        );
        let handle_started = ipc_timing.then(switchy_time::Instant::now);
        // Providers learn that nobody reads the reply only for a single
        // service invocation: a pipeline's steps feed each other.
        let provider_reply_expected = reply_expected
            || !matches!(
                request,
                Request::InvokeService { .. } | Request::InvokeServiceAsPlugin { .. }
            );
        let mut response = if deadline.is_some_and(|deadline| instant_now() >= deadline) {
            // Not started, so it had no effect: safe to refuse.
            Response::Err(ErrorResponse {
                code: ErrorCode::Timeout,
                message: format!(
                    "request deadline passed before {request_kind} started; it was not run"
                ),
            })
        } else {
            request_scope::RequestScope::root(deadline)
                .with_reply_expected(provider_reply_expected)
                .run(dispatch_request(
                    &self.state,
                    &self.shutdown_tx,
                    client_id,
                    self.client_principal_id,
                    request,
                ))
                .await?
        };
        if !self.supports_service_contract_v2
            && let Response::Err(error) = &mut response
            && error.code.requires_service_contract_v2()
        {
            error.code = ErrorCode::Internal;
        }
        let handle_us = handle_started.map_or(0, |t| t.elapsed().as_micros());
        let elapsed_ms = started_at.elapsed().as_millis();
        match &response {
            Response::Ok(payload) => {
                debug!(
                    client_id = %client_id.0,
                    request_id,
                    request = request_kind,
                    response = response_payload_kind_name(payload),
                    elapsed_ms,
                    "server.request.done"
                );
            }
            Response::Err(error) => {
                let answered = repeated_errors::RequestError {
                    request: request_kind,
                    interface_id,
                    operation,
                    code: format!("{:?}", error.code),
                };
                // A client that repeats a failing request does not fill the log.
                let repeated = self
                    .errors
                    .lock()
                    .ok()
                    .and_then(|mut errors| errors.note(&answered, switchy_time::instant_now()));
                if let Some(repeated) = repeated {
                    warn!(
                        client_id = %client_id.0,
                        request_id,
                        request = request_kind,
                        interface_id = %answered.interface_id,
                        operation = %answered.operation,
                        error_code = %answered.code,
                        error_message = %error.message,
                        elapsed_ms,
                        repeated,
                        "server.request.error"
                    );
                } else {
                    debug!(
                        client_id = %client_id.0,
                        request_id,
                        request = request_kind,
                        interface_id = %answered.interface_id,
                        operation = %answered.operation,
                        error_code = %answered.code,
                        error_message = %error.message,
                        elapsed_ms,
                        "server.request.error.repeated"
                    );
                }
            }
        }
        if !reply_expected {
            // Nobody reads it: the outcome was logged above, and that is all.
            return Ok(());
        }
        let response_send_started = ipc_timing.then(switchy_time::Instant::now);
        // ServerStop has already requested shutdown. Its acknowledgement must
        // still be queued (with the same finite capacity deadline), rather than
        // cancelled by the shutdown it initiated.
        let (_ack_shutdown_tx, mut response_shutdown) =
            if matches!(response, Response::Ok(ResponsePayload::ServerStopping)) {
                let (tx, rx) = watch::channel(false);
                (Some(tx), rx)
            } else {
                (None, self.shutdown_tx.subscribe())
            };
        let response_send_timing = match send_response_via_channel(
            &self.frame_tx,
            request_id,
            &response,
            &mut response_shutdown,
            Duration::from_secs(5),
            self.frame_codec.as_deref(),
        )
        .await
        {
            Ok(timing) => timing,
            Err(err) if is_frame_too_large_error(&err) => {
                warn!(
                    client_id = %client_id.0,
                    request_id,
                    "response exceeded frame size limit, sending error to client: {err:#}"
                );
                send_error_via_channel(
                    &self.frame_tx,
                    request_id,
                    ErrorCode::Internal,
                    "response too large".to_string(),
                    &mut self.shutdown_tx.subscribe(),
                    Duration::from_secs(5),
                    self.frame_codec.as_deref(),
                )
                .await?;
                IpcResponseSendTiming::default()
            }
            Err(err) => {
                warn!(client_id = %client_id.0, request_id,
                    error = %err, "response delivery failed; closing connection");
                return Err(err);
            }
        };
        if let Some(service_metadata) = service_metadata {
            let response_send_us = response_send_started.map_or(0, |t| t.elapsed().as_micros());
            emit_phase_timing(
                PhaseChannel::Ipc,
                &server_ipc_request_phase_payload(
                    request_kind,
                    service_metadata,
                    request_id,
                    &response,
                    read_timing.socket_read_us,
                    read_timing.frame_decode_us,
                    decode_us,
                    0,
                    0,
                    handle_us,
                    0,
                    0,
                    response_send_timing.response_encode,
                    response_send_timing.frame_encode,
                    response_send_timing.writer_queue,
                    response_send_us,
                    started_at.elapsed().as_micros(),
                ),
            );
        }
        Ok(())
    }
}

/// How long after the server began to stop its clients may take to read what is queued for them:
/// one that does not read must not hold back the stop. For all their frames together.
const STOPPING_STALL: Duration = Duration::from_secs(1);

/// Returns [`STOPPING_STALL`] after the server began to stop.
async fn stopping_stall_over(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
    switchy_async::time::sleep(STOPPING_STALL).await;
}

/// Write queued frames until both queues close, or the peer reads nothing for `stall`. A slow
/// peer that keeps reading is served, however long a frame takes, until the server stops.
async fn write_queued_frames(
    mut writer: bmux_ipc::transport::ErasedIpcStreamWriter,
    mut control_frames: mpsc::BoundedReceiver<Vec<u8>>,
    mut bulk_frames: mpsc::BoundedReceiver<Vec<u8>>,
    stall: Duration,
    shutdown: &mut watch::Receiver<bool>,
) {
    let stopping_stall = stopping_stall_over(shutdown);
    switchy_async::pin!(stopping_stall);
    // From then on a frame is written only if the peer takes it at once.
    let mut stall_over = false;
    let mut control_open = true;
    let mut bulk_open = true;
    // Control frames go first, but a steady stream of them (replies to a
    // client sending many requests) must not hold back bulk frames (the
    // streamed output a client is waiting to show): after a run of control
    // frames, a waiting bulk frame takes one turn.
    let mut control_run = 0_usize;
    while control_open || bulk_open {
        let bulk_turn = if bulk_open && control_run >= CONTROL_FRAMES_PER_BULK_TURN {
            control_run = 0;
            // Empty or closed: the select below sees which.
            bulk_frames.try_recv().ok().map(|frame| (frame, "bulk"))
        } else {
            None
        };
        let (frame, lane) = if let Some(turn) = bulk_turn {
            turn
        } else {
            switchy_async::select! {
            biased;
            received = control_frames.recv(), if control_open => {
                if let Some(frame) = received {
                    (frame, "control")
                } else {
                    control_open = false;
                    continue;
                }
            }
            received = bulk_frames.recv(), if bulk_open => {
                if let Some(frame) = received {
                    (frame, "bulk")
                } else {
                    bulk_open = false;
                    continue;
                }
            }
            // Here too, so that the time counts from the stop and not from the next frame.
            () = &mut stopping_stall, if !stall_over => {
                stall_over = true;
                continue;
            }
            }
        };
        if lane == "control" {
            control_run += 1;
        } else {
            control_run = 0;
        }
        // Whatever fails may leave a partial frame on the wire. Close the transport
        // and discard both queues; never resume or retry this frame.
        let written = switchy_async::select! {
            biased;
            written = writer.write_raw_frame_unless_stalled(&frame, stall) => written,
            () = async {
                if stall_over {
                    switchy_async::task::yield_now().await;
                } else {
                    stopping_stall.as_mut().await;
                }
            } => {
                warn!("a client did not read while the server stops; closing connection");
                break;
            }
        };
        match written {
            Ok(()) => bmux_perf_telemetry::trace::mark("server.frame_written", |fields| {
                fields.insert("lane".into(), lane.into());
                fields.insert("bytes".into(), frame.len().into());
            }),
            Err(error) => {
                warn!(%error, "transport writer failed; closing connection");
                break;
            }
        }
    }
}

// JoinHandle alone detaches on drop. Keep cancellation ownership even while a
// task is being joined, so dropping the parent future cannot strand its IO.
struct AbortOnDrop(switchy_async::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn finish_writer(
    mut task: switchy_async::task::JoinHandle<()>,
    timeout: std::time::Duration,
) {
    let _abort = AbortOnDrop(task.abort_handle());
    if switchy_async::time::timeout(timeout, &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}

#[cfg(feature = "device-seal")]
async fn select_device_seal_broker_client(state: &Arc<ServerState>) -> Option<ClientId> {
    // Only a local client may broker the host's device seal.
    let event_push_clients = state
        .event_push_clients
        .lock()
        .await
        .iter()
        .copied()
        .filter(|client| {
            matches!(
                state.stream_provenance.lookup(client.0),
                bmux_plugin::stream_admission::StreamProvenance::Local
            )
        })
        .collect::<BTreeSet<_>>();
    let mut selected = None;
    for client in event_push_clients.iter().copied() {
        if state.connections.attached(client.0).await {
            selected = Some(client);
            break;
        }
    }
    if selected.is_none() {
        warn!(
            active_event_push_clients = event_push_clients.len(),
            "device_seal_broker.no_active_attached_client"
        );
    }
    selected
}

fn emit_event(state: &Arc<ServerState>, event: Event) -> Result<()> {
    state.host_channel.offer(&event);
    // A device-seal broker request is addressed to one local client and may
    // carry key material, so it goes only to that client's push stream (the
    // push task drops it for every other client) and never into the polled
    // event hub, where any subscriber could read it.
    if matches!(event, Event::DeviceSealBrokerRequest { .. }) {
        let _ = state.event_broadcast.send(event);
        return Ok(());
    }
    // Broadcast to streaming clients (ignore errors — no receivers is fine).
    let _ = state.event_broadcast.send(event.clone());
    state
        .event_hub
        .lock()
        .map_err(|_| bmux_error::err!("event hub lock poisoned"))?
        .emit(event);
    Ok(())
}

/// Send one forwarded JSON state value to streaming clients.
fn forward_json_state(state: &Arc<ServerState>, kind: &str, value: &serde_json::Value) {
    let Ok(payload) = serde_json::to_vec(value) else {
        return;
    };
    let event = Event::PluginBusEvent {
        kind: kind.to_string(),
        payload,
    };
    if let Err(error) = emit_event(state, event) {
        switchy_log::warn!(%kind, %error, "failed emitting forwarded plugin bus state event");
    }
}

async fn replay_retained_plugin_state_to_client(
    state: &Arc<ServerState>,
    frame_tx: &mpsc::BoundedSender<Vec<u8>>,
    frame_codec: Option<&dyn bmux_ipc::compression::CompressionCodec>,
) {
    for replayer in state.state_replayers() {
        let Some(event) = replayer() else {
            continue;
        };
        let Some(frame) = encode_event_frame(&event, frame_codec) else {
            continue;
        };
        if frame_tx.send(frame).await.is_err() {
            return;
        }
    }
}

/// Concrete `WireEventSink` impl that pipes plugin-published wire
/// events into the server's `emit_event` pipeline (recording fan-out +
/// streaming broadcast + event-hub fan-out). The sink holds an
/// `Arc<ServerState>` so plugins can publish wire events through the
/// registered handle without knowing about `ServerState` at all.
struct ServerWireEventSink {
    state: Arc<ServerState>,
}

impl WireEventSink for ServerWireEventSink {
    fn is_connected(&self, recipient: Uuid) -> Option<bool> {
        let recipients = self.state.retained_wire_events.recipients.lock().ok()?;
        let connected = recipients.contains_key(&recipient);
        drop(recipients);
        Some(connected)
    }
    fn publish(&self, event: Event) -> std::result::Result<(), WireEventSinkError> {
        emit_event(&self.state, event)
            .map_err(|error| WireEventSinkError::PublishFailed(error.to_string()))
    }

    fn publish_retained_to(
        &self,
        recipient: Uuid,
        kind: String,
        payload: Vec<u8>,
    ) -> std::result::Result<(), WireEventSinkError> {
        self.state
            .retained_wire_events
            .publish(recipient, kind, payload)
    }

    fn clear_retained_to(
        &self,
        recipient: Uuid,
        kind: &str,
    ) -> std::result::Result<(), WireEventSinkError> {
        self.state.retained_wire_events.clear(recipient, kind)
    }

    fn register_pull_source(
        &self,
        kind: String,
        source: bmux_plugin_sdk::WirePullSource,
    ) -> std::result::Result<(), WireEventSinkError> {
        if kind.len() > RETAINED_KIND_BYTES {
            return Err(retained_error("pull source kind limit exceeded"));
        }
        self.state
            .retained_wire_events
            .pull_sources
            .lock()
            .map_err(|_| retained_error("poisoned pull source lock"))?
            .push((kind, source));
        Ok(())
    }

    fn wake(&self, recipient: Uuid) -> std::result::Result<(), WireEventSinkError> {
        self.state.retained_wire_events.wake(recipient)
    }

    fn hold_back(
        &self,
        recipient: Uuid,
        kind: &str,
        held: bool,
    ) -> std::result::Result<(), WireEventSinkError> {
        self.state
            .retained_wire_events
            .hold_back(recipient, kind, held)
    }
}

fn encode_event_frame(
    event: &Event,
    frame_codec: Option<&dyn bmux_ipc::compression::CompressionCodec>,
) -> Option<Vec<u8>> {
    let payload = encode(event).ok()?;
    let envelope = Envelope::new(0, EnvelopeKind::Event, payload);
    if frame_codec.is_some() {
        bmux_ipc::frame::encode_frame_compressed(&envelope, frame_codec).ok()
    } else {
        bmux_ipc::frame::encode_frame(&envelope).ok()
    }
}

fn lag_recovery_attach_view_events_for_client(
    state: &Arc<ServerState>,
    client_id: ClientId,
) -> Vec<Event> {
    let _ = (state, client_id);

    // Force attach clients to poll the plugin-owned catalog after a
    // dropped event window. The revision is intentionally neutral here:
    // clients treat `full_resync` as authoritative and fetch the typed
    // snapshot from the control-catalog plugin.
    vec![control_catalog_full_resync_event()]
}

fn control_catalog_full_resync_event() -> Event {
    Event::PluginBusEvent {
        kind: "bmux.control_catalog/control-catalog-events".to_string(),
        payload: serde_json::json!({
            "changed": {
                "revision": 0,
                "scopes": ["sessions", "contexts", "bindings"],
                "full_resync": true,
            },
        })
        .to_string()
        .into_bytes(),
    }
}

fn unsubscribe_events(state: &Arc<ServerState>, client_id: ClientId) -> Result<()> {
    state
        .event_hub
        .lock()
        .map_err(|_| bmux_error::err!("event hub lock poisoned"))?
        .unsubscribe(client_id);
    Ok(())
}

/// Run one request.
#[allow(clippy::too_many_lines)]
async fn dispatch_request(
    state: &Arc<ServerState>,
    shutdown_tx: &watch::Sender<bool>,
    client_id: ClientId,
    client_principal_id: Uuid,
    request: Request,
) -> Result<Response> {
    let _operation_guard = if request_requires_exclusive(&request) {
        Some(state.operation_lock.lock().await)
    } else {
        None
    };

    let response = match request {
        Request::WithDeadline { .. } => Response::Err(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message: "a request deadline is only valid on the outermost request of a connection"
                .to_string(),
        }),
        Request::NoReply { .. } => Response::Err(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message: "a no-reply request is only valid as the outermost request of a connection"
                .to_string(),
        }),
        Request::CurrentStreamProvenance | Request::Hello { .. } => Response::Err(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message: "hello request is only valid during handshake".to_string(),
        }),
        Request::Ping => Response::Ok(ResponsePayload::Pong),
        Request::WhoAmIPrincipal => Response::Ok(ResponsePayload::PrincipalIdentity {
            principal_id: client_principal_id,
            server_control_principal_id: state.server_control_principal_id,
            force_local_permitted: client_principal_id == state.server_control_principal_id,
        }),
        Request::ServerStatus => Response::Ok(ResponsePayload::ServerStatus {
            running: true,
            principal_id: client_principal_id,
            server_control_principal_id: state.server_control_principal_id,
        }),
        Request::ServerStop => {
            let _ = shutdown_tx.send(true);
            flush_phase_timing();
            Response::Ok(ResponsePayload::ServerStopping)
        }
        Request::InvokeServiceAsPlugin {
            caller_plugin_id,
            capability,
            kind,
            interface_id,
            operation,
            payload,
        } => {
            let caller_plugin_id =
                accepted_caller_plugin_attribution(state, client_id, &caller_plugin_id);
            let route = ServiceRoute {
                capability,
                kind,
                interface_id,
                operation,
            };
            service_output_response(
                invoke_service_output_as(
                    state,
                    shutdown_tx,
                    client_id,
                    client_principal_id,
                    route,
                    payload,
                    caller_plugin_id,
                )
                .await,
            )
        }
        Request::InvokeService {
            capability,
            kind,
            interface_id,
            operation,
            payload,
        } => {
            // Diagnostic span per typed-service call. Per-call command
            // telemetry lands at `debug` so hot command routes do not spam
            // synchronous `info` logs on every keystroke; `Query` kind lands
            // at `trace`. Slow invocations (>100ms) still warn unconditionally.
            // Enable with `RUST_LOG=bmux_server::invoke_service=debug` (or `=trace`).
            let span = match kind {
                bmux_ipc::InvokeServiceKind::Command => switchy_log::debug_span!(
                    target: "bmux_server::invoke_service",
                    "invoke_service",
                    capability = %capability,
                    interface = %interface_id,
                    operation = %operation,
                    kind = "command",
                    client_id = ?client_id,
                ),
                bmux_ipc::InvokeServiceKind::Query => switchy_log::trace_span!(
                    target: "bmux_server::invoke_service",
                    "invoke_service",
                    capability = %capability,
                    interface = %interface_id,
                    operation = %operation,
                    kind = "query",
                    client_id = ?client_id,
                ),
            };
            // The dispatch below awaits (and may re-enter `handle_request`), so
            // the span must follow the future: an entered guard held across an
            // await corrupts the subscriber's span stack when tasks interleave.
            async {
                let started_at = switchy_time::Instant::now();
                // Per-call entry log for Command-kind typed dispatches at
                // `debug` so hot commands never pay synchronous `info` log
                // formatting/flushing under default `bmux=info` while still
                // remaining directly countable under `debug`.
                if matches!(kind, bmux_ipc::InvokeServiceKind::Command) {
                    switchy_log::debug!(
                        target: "bmux_server::invoke_service",
                        capability = %capability,
                        interface = %interface_id,
                        operation = %operation,
                        client_id = ?client_id,
                        "invoke command",
                    );
                }
                // Typed service calls don't acquire the global operation
                // lock here: many handlers re-enter `handle_request`
                // through `execute_kernel_request`, which takes the lock
                // at the inner `Request::*` level. A dedicated
                // `OperationLockHandle` will gate pure typed mutations
                // once the legacy IPC surface deletes.
                let route = ServiceRoute {
                    capability: capability.clone(),
                    kind,
                    interface_id: interface_id.clone(),
                    operation: operation.clone(),
                };
                check_stream_origin(state, client_id.0)?;
                let invoke_context = ServiceInvokeContext {
                    host_dispatch_context: None,
                    host_internal: false,
                    state: Arc::clone(state),
                    shutdown_tx: shutdown_tx.clone(),
                    client_id,
                    client_principal_id,
                    caller_plugin_id: None,
                    scope: request_scope::RequestScope::current(),
                };
                let registry_started = switchy_time::Instant::now();
                let dispatch = {
                    let registry = state
                        .service_registry
                        .lock()
                        .map_err(|_| bmux_error::err!("service registry lock poisoned"))?;
                    registry.dispatch(route, invoke_context, payload)
                };
                let registry_us = registry_started.elapsed().as_micros();
                let resolver_started = switchy_time::Instant::now();
                let invocation = match dispatch {
                    Ok(invocation) => Some(invocation),
                    Err((route, payload)) => {
                        let resolver = state
                            .service_resolver
                            .lock()
                            .map_err(|_| bmux_error::err!("service resolver lock poisoned"))?
                            .clone();
                        if bmux_plugin_sdk::service_contract::is_checked(&payload) {
                            // A provider exists, but this fallback cannot validate checked
                            // evidence. Never classify that as optional provider absence.
                            resolver.map(|_| -> ServiceInvokeFuture {
                                Box::pin(async {
                                    Err(ServiceCompatibilityError(
                                        "fallback provider has no checked contract boundary",
                                    )
                                    .into())
                                })
                            })
                        } else {
                            resolver.map(|resolver| resolver(route, payload))
                        }
                    }
                };
                let resolver_us = resolver_started.elapsed().as_micros();

                let invocation_started = switchy_time::Instant::now();
                let response = if let Some(invocation) = invocation {
                    match request_scope::watch_invocation(&interface_id, &operation, invocation)
                        .await
                    {
                        Ok(output) => Response::Ok(ResponsePayload::ServiceInvoked {
                            payload: output.payload,
                        }),
                        Err(error) => {
                            log_refused_call(state, &interface_id, &operation, &error);
                            Response::Err(ErrorResponse {
                                code: service_invocation_error_code(&error),
                                message: format!("service invocation failed: {error:#}"),
                            })
                        }
                    }
                } else {
                    Response::Err(ErrorResponse {
                        code: ErrorCode::NotFound,
                        message: format!(
                            "no provider for service capability='{capability}' kind='{kind:?}' interface='{interface_id}' operation='{operation}'"
                        ),
                    })
                };
                let invocation_us = invocation_started.elapsed().as_micros();
                let elapsed = started_at.elapsed();
                #[allow(clippy::cast_possible_truncation)]
                let elapsed_ms = elapsed.as_millis() as u64;
                #[allow(clippy::cast_possible_truncation)]
                let dispatch_micros = elapsed.as_micros() as u64;
                if elapsed > Duration::from_millis(100) {
                    let level = if elapsed > Duration::from_secs(1) {
                        "severe"
                    } else {
                        "degraded"
                    };
                    switchy_log::warn!(
                        target: "bmux_server::invoke_service",
                        capability = %capability,
                        interface = %interface_id,
                        operation = %operation,
                        kind = ?kind,
                        client_id = ?client_id,
                        elapsed_ms,
                        dispatch_micros,
                        registry_us,
                        resolver_us,
                        invocation_us,
                        level,
                        slowest_nested = %request_scope::RequestScope::current().describe_slowest(),
                        "typed service invocation exceeded latency budget",
                    );
                }
                if matches!(kind, bmux_ipc::InvokeServiceKind::Command) {
                    let outcome_str = match &response {
                        Response::Ok(_) => "ok",
                        Response::Err(err) if err.code == ErrorCode::NotFound => "err:not_found",
                        Response::Err(_) => "err:internal",
                    };
                    switchy_log::debug!(
                        target: "bmux_server::invoke_service",
                        capability = %capability,
                        interface = %interface_id,
                        operation = %operation,
                        client_id = ?client_id,
                        elapsed_ms,
                        dispatch_micros,
                        outcome = outcome_str,
                        "invoke command complete",
                    );
                }
                if PhaseChannel::Service.enabled() {
                    emit_phase_timing(
                        PhaseChannel::Service,
                        &PhasePayload::new("service.server_invoke")
                            .service_fields(
                                capability,
                                format!("{kind:?}"),
                                interface_id,
                                operation,
                            )
                            .field("client_id", client_id)
                            .field("registry_us", registry_us)
                            .field("resolver_us", resolver_us)
                            .field("invocation_us", invocation_us)
                            .field("total_us", elapsed.as_micros())
                            .finish(),
                    );
                }
                Ok::<_, bmux_error::Error>(response)
            }
            .instrument(span)
            .await?
        }
        Request::InvokeServicePipeline { pipeline } => {
            match execute_service_pipeline(
                state,
                shutdown_tx,
                client_id,
                client_principal_id,
                pipeline,
            )
            .await
            {
                Ok(results) => Response::Ok(ResponsePayload::ServicePipelineInvoked { results }),
                Err(error) => Response::Err(ErrorResponse {
                    code: service_invocation_error_code(&error),
                    message: format!("service pipeline failed: {error:#}"),
                }),
            }
        }
        Request::EmitOnPluginBus { kind, payload } => {
            // Relay a wire-encoded payload onto the server's plugin
            // event bus, where the channel decodes it as its payload
            // type; channels not yet registered silently drop the
            // payload (returns `emitted: false`) so
            // early wire traffic from a client doesn't fail loudly.
            let event_kind = bmux_plugin_sdk::PluginEventKind::from_owned(kind);
            match state.plugin_events.emit_from_bytes(&event_kind, &payload) {
                Ok(emitted) => Response::Ok(ResponsePayload::PluginBusEmitted { emitted }),
                Err(error) => Response::Err(ErrorResponse {
                    code: ErrorCode::Internal,
                    message: format!("emit_on_plugin_bus failed: {error}"),
                }),
            }
        }
        Request::SubscribeEvents => {
            state
                .event_hub
                .lock()
                .map_err(|_| bmux_error::err!("event hub lock poisoned"))?
                .subscribe(client_id);
            Response::Ok(ResponsePayload::EventsSubscribed)
        }
        Request::PollEvents { max_events } => {
            let mut hub = state
                .event_hub
                .lock()
                .map_err(|_| bmux_error::err!("event hub lock poisoned"))?;
            hub.poll(client_id, max_events).map_or_else(
                || {
                    Response::Err(ErrorResponse {
                        code: ErrorCode::InvalidRequest,
                        message: "event subscription not found for client".to_string(),
                    })
                },
                |events| Response::Ok(ResponsePayload::EventBatch { events }),
            )
        }
        #[cfg(not(feature = "device-seal"))]
        Request::DeviceSealBroker { .. } | Request::DeviceSealBrokerResponse { .. } => {
            Response::Err(ErrorResponse {
                code: ErrorCode::InvalidRequest,
                message: "device-seal broker is disabled".into(),
            })
        }
        #[cfg(feature = "device-seal")]
        Request::DeviceSealBroker { payload } => {
            let Some(target_client_id) = select_device_seal_broker_client(state).await else {
                return Ok(Response::Err(ErrorResponse {
                    code: ErrorCode::NotFound,
                    message: "no attached bmux client available for device-seal broker".to_string(),
                }));
            };
            let request_id = Uuid::new_v4();
            let (response_tx, response_rx) = oneshot::channel();
            state.device_seal_pending.lock().await.insert(
                request_id,
                DeviceSealPending {
                    target_client_id,
                    response_tx,
                },
            );
            info!(
                %request_id,
                %target_client_id,
                payload_len = payload.len(),
                "device_seal_broker.forwarding"
            );
            emit_event(
                state,
                Event::DeviceSealBrokerRequest {
                    request_id,
                    target_client_id: target_client_id.0,
                    payload,
                },
            )?;
            match switchy_async::time::timeout(Duration::from_secs(30), response_rx).await {
                Ok(Ok(payload)) => Response::Ok(ResponsePayload::DeviceSealBrokered { payload }),
                Ok(Err(_)) => Response::Err(ErrorResponse {
                    code: ErrorCode::Internal,
                    message: "device-seal broker response channel closed".to_string(),
                }),
                Err(_) => {
                    state.device_seal_pending.lock().await.remove(&request_id);
                    Response::Err(ErrorResponse {
                        code: ErrorCode::Timeout,
                        message: "timed out waiting for attached client device-seal broker"
                            .to_string(),
                    })
                }
            }
        }
        #[cfg(feature = "device-seal")]
        Request::DeviceSealBrokerResponse {
            request_id,
            ok,
            payload,
            error,
        } => {
            let mut pending_requests = state.device_seal_pending.lock().await;
            let Some(pending_target_client_id) = pending_requests
                .get(&request_id)
                .map(|pending| pending.target_client_id)
            else {
                return Ok(Response::Err(ErrorResponse {
                    code: ErrorCode::NotFound,
                    message: "device-seal broker request not found".to_string(),
                }));
            };
            if pending_target_client_id != client_id {
                return Ok(Response::Err(ErrorResponse {
                    code: ErrorCode::InvalidRequest,
                    message: "device-seal broker response came from the wrong client".to_string(),
                }));
            }
            let Some(pending) = pending_requests.remove(&request_id) else {
                return Ok(Response::Err(ErrorResponse {
                    code: ErrorCode::NotFound,
                    message: "device-seal broker request not found".to_string(),
                }));
            };
            drop(pending_requests);
            let payload = if ok || !payload.is_empty() {
                payload
            } else {
                error
                    .unwrap_or_else(|| "device-seal broker failed".to_string())
                    .into_bytes()
            };
            let _ = pending.response_tx.send(payload);
            Response::Ok(ResponsePayload::DeviceSealBrokerResponseAccepted)
        }
        // EnableEventPush is handled in handle_connection after the response
        // is sent — the actual push task spawning happens there. Here we just
        // acknowledge the request.
        Request::EnableEventPush => Response::Ok(ResponsePayload::EventPushEnabled),
    };

    // Catalog-changed events are fired by the control-catalog plugin
    // in response to session/context/client events on the event bus.
    // Server no longer emits catalog-changed directly.

    Ok(response)
}

const fn request_requires_exclusive(request: &Request) -> bool {
    matches!(request, Request::ServerStop)
}

/// The interface and operation of a service call as the log names them, empty
/// for any other request. Cut short: the client chooses them.
fn logged_service(request: &Request) -> (String, String) {
    const MAX_BYTES: usize = 128;
    let cut = |name: &str| name[..name.floor_char_boundary(MAX_BYTES)].to_owned();
    match request {
        Request::InvokeService {
            interface_id,
            operation,
            ..
        }
        | Request::InvokeServiceAsPlugin {
            interface_id,
            operation,
            ..
        } => (cut(interface_id), cut(operation)),
        _ => (String::new(), String::new()),
    }
}

/// Log the repeats of a connection's errors since each was last logged, as the
/// connection ends.
fn log_unreported_errors(client_id: ClientId, errors: &Mutex<repeated_errors::RepeatedErrors>) {
    let Ok(mut errors) = errors.lock() else {
        return;
    };
    for (error, repeated) in errors.take_unreported() {
        warn!(
            client_id = %client_id.0,
            request = error.request,
            interface_id = %error.interface_id,
            operation = %error.operation,
            error_code = %error.code,
            repeated,
            "server.request.error"
        );
    }
}

/// How a nested call is named in diagnostics: a service call by its
/// interface and operation, anything else by its request kind.
fn nested_call_label(request: &Request) -> String {
    match request {
        Request::InvokeService {
            interface_id,
            operation,
            ..
        }
        | Request::InvokeServiceAsPlugin {
            interface_id,
            operation,
            ..
        } => format!("{interface_id}.{operation}"),
        other => request_kind_name(other).to_string(),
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
        Request::WithDeadline { .. } => "with_deadline",
        Request::NoReply { .. } => "no_reply",
        Request::EmitOnPluginBus { .. } => "emit_on_plugin_bus",
        Request::PollEvents { .. } => "poll_events",
        Request::EnableEventPush => "enable_event_push",
        Request::SubscribeEvents => "subscribe_events",
        Request::DeviceSealBroker { .. } => "device_seal_broker",
        Request::DeviceSealBrokerResponse { .. } => "device_seal_broker_response",
    }
}

const fn response_kind_name(response: &Response) -> &'static str {
    match response {
        Response::Ok(payload) => response_payload_kind_name(payload),
        Response::Err(_) => "error",
    }
}

/// Mark `latency.<stage>` of one request (see `bmux_perf_telemetry::trace`): its id, its
/// kind and, for a service call, its interface and operation.
fn mark_request_latency(stage: &str, request_id: u64, request: &Request) {
    bmux_perf_telemetry::trace::mark(stage, |fields| {
        fields.insert("request_id".into(), request_id.into());
        fields.insert("request".into(), request_kind_name(request).into());
        if let Request::InvokeService {
            interface_id,
            operation,
            ..
        } = request
        {
            fields.insert("interface_id".into(), interface_id.as_str().into());
            fields.insert("operation".into(), operation.as_str().into());
        }
    });
}

fn ipc_service_request_metadata(request: &Request) -> serde_json::Map<String, serde_json::Value> {
    if let Request::InvokeService {
        capability,
        kind,
        interface_id,
        operation,
        payload,
    } = request
    {
        return PhasePayload::new("unused")
            .service_fields(capability, format!("{kind:?}"), interface_id, operation)
            .field("service_payload_len", payload.len())
            .into_fields()
            .into_iter()
            .filter(|(key, _)| key.as_str() != "phase")
            .collect();
    }
    serde_json::Map::new()
}

#[allow(clippy::too_many_arguments)]
fn server_ipc_request_phase_payload(
    request_kind: &str,
    service_metadata: serde_json::Map<String, serde_json::Value>,
    request_id: u64,
    response: &Response,
    socket_read_us: u128,
    frame_decode_us: u128,
    request_decode_us: u128,
    request_record_encode_us: u128,
    request_record_us: u128,
    handle_us: u128,
    response_record_encode_us: u128,
    response_record_us: u128,
    response_encode_us: u128,
    response_frame_encode_us: u128,
    writer_queue_us: u128,
    response_send_us: u128,
    total_us: u128,
) -> serde_json::Value {
    PhasePayload::new("ipc.server_request")
        .field("request", request_kind)
        .field("request_id", request_id)
        .field("response", response_kind_name(response))
        .field("socket_read_us", socket_read_us)
        .field("frame_decode_us", frame_decode_us)
        .field("request_decode_us", request_decode_us)
        .field("request_record_encode_us", request_record_encode_us)
        .field("request_record_us", request_record_us)
        .field("handle_us", handle_us)
        .field("response_record_encode_us", response_record_encode_us)
        .field("response_record_us", response_record_us)
        .field("response_encode_us", response_encode_us)
        .field("response_frame_encode_us", response_frame_encode_us)
        .field("writer_queue_us", writer_queue_us)
        .field("response_send_us", response_send_us)
        .field("total_us", total_us)
        .extend(service_metadata)
        .finish()
}

fn all_recording_event_kinds() -> Vec<RecordingEventKind> {
    RecordingEventKind::RECORDED.to_vec()
}

fn normalize_recording_event_kinds(event_kinds: &[RecordingEventKind]) -> Vec<RecordingEventKind> {
    let mut normalized = Vec::new();
    for kind in all_recording_event_kinds() {
        if event_kinds.contains(&kind) {
            normalized.push(kind);
        }
    }
    normalized
}

#[allow(clippy::fn_params_excessive_bools)]
fn recording_event_kinds_from_flags(
    capture_input: bool,
    capture_output: bool,
    capture_events: bool,
    capture_protocol_replies: bool,
    capture_images: bool,
) -> Vec<RecordingEventKind> {
    let mut event_kinds = Vec::new();
    if capture_input {
        event_kinds.push(RecordingEventKind::PaneInputRaw);
    }
    if capture_output {
        event_kinds.push(RecordingEventKind::PaneOutputRaw);
    }
    if capture_protocol_replies {
        event_kinds.push(RecordingEventKind::ProtocolReplyRaw);
    }
    if capture_images {
        event_kinds.push(RecordingEventKind::PaneImage);
    }
    if capture_events {
        event_kinds.extend([RecordingEventKind::ServerEvent, RecordingEventKind::Custom]);
    }
    normalize_recording_event_kinds(&event_kinds)
}

const fn recording_event_kind_from_config(
    kind: bmux_config::RecordingEventKindConfig,
) -> RecordingEventKind {
    match kind {
        bmux_config::RecordingEventKindConfig::PaneInputRaw => RecordingEventKind::PaneInputRaw,
        bmux_config::RecordingEventKindConfig::PaneOutputRaw => RecordingEventKind::PaneOutputRaw,
        bmux_config::RecordingEventKindConfig::ProtocolReplyRaw => {
            RecordingEventKind::ProtocolReplyRaw
        }
        bmux_config::RecordingEventKindConfig::PaneImage => RecordingEventKind::PaneImage,
        bmux_config::RecordingEventKindConfig::ServerEvent => RecordingEventKind::ServerEvent,
        bmux_config::RecordingEventKindConfig::RequestStart => RecordingEventKind::RequestStart,
        bmux_config::RecordingEventKindConfig::RequestDone => RecordingEventKind::RequestDone,
        bmux_config::RecordingEventKindConfig::RequestError => RecordingEventKind::RequestError,
        bmux_config::RecordingEventKindConfig::Custom => RecordingEventKind::Custom,
    }
}

pub fn rolling_recording_settings_from_config(config: &BmuxConfig) -> RollingRecordingSettings {
    let event_kinds = if config.recording.rolling_event_kinds.is_empty() {
        recording_event_kinds_from_flags(
            config
                .recording
                .rolling_capture_input
                .unwrap_or(config.recording.capture_input),
            config
                .recording
                .rolling_capture_output
                .unwrap_or(config.recording.capture_output),
            config
                .recording
                .rolling_capture_events
                .unwrap_or(config.recording.capture_events),
            config
                .recording
                .rolling_capture_protocol_replies
                .unwrap_or(false),
            config.recording.rolling_capture_images.unwrap_or(false),
        )
    } else {
        let configured = config
            .recording
            .rolling_event_kinds
            .iter()
            .copied()
            .map(recording_event_kind_from_config)
            .collect::<Vec<_>>();
        if configured.iter().any(|kind| !kind.is_recorded()) {
            warn!(
                "recording.rolling_event_kinds: nothing records request_start, request_done and request_error any more; they are left out"
            );
        }
        normalize_recording_event_kinds(&configured)
    };
    RollingRecordingSettings {
        window_secs: config.recording.rolling_window_secs,
        event_kinds,
    }
}

fn set_event_kind_enabled(
    event_kinds: &mut Vec<RecordingEventKind>,
    kind: RecordingEventKind,
    enabled: bool,
) {
    event_kinds.retain(|current| *current != kind);
    if enabled {
        event_kinds.push(kind);
    }
}

#[must_use]
pub fn apply_rolling_start_options(
    base: &RollingRecordingSettings,
    options: &RecordingRollingStartOptions,
) -> RollingRecordingSettings {
    let event_kinds = options.event_kinds.as_deref().map_or_else(
        || {
            let mut event_kinds = base.event_kinds.clone();
            if let Some(enabled) = options.capture_input {
                set_event_kind_enabled(&mut event_kinds, RecordingEventKind::PaneInputRaw, enabled);
            }
            if let Some(enabled) = options.capture_output {
                set_event_kind_enabled(
                    &mut event_kinds,
                    RecordingEventKind::PaneOutputRaw,
                    enabled,
                );
            }
            if let Some(enabled) = options.capture_protocol_replies {
                set_event_kind_enabled(
                    &mut event_kinds,
                    RecordingEventKind::ProtocolReplyRaw,
                    enabled,
                );
            }
            if let Some(enabled) = options.capture_images {
                set_event_kind_enabled(&mut event_kinds, RecordingEventKind::PaneImage, enabled);
            }
            if let Some(enabled) = options.capture_events {
                for kind in [RecordingEventKind::ServerEvent, RecordingEventKind::Custom] {
                    set_event_kind_enabled(&mut event_kinds, kind, enabled);
                }
            }
            normalize_recording_event_kinds(&event_kinds)
        },
        normalize_recording_event_kinds,
    );

    RollingRecordingSettings {
        window_secs: options.window_secs.unwrap_or(base.window_secs),
        event_kinds,
    }
}

const fn response_payload_kind_name(payload: &ResponsePayload) -> &'static str {
    match payload {
        ResponsePayload::Pong => "pong",
        ResponsePayload::PrincipalIdentity { .. } => "principal_identity",
        ResponsePayload::CurrentStreamProvenance { .. } => "current_stream_provenance",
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
        ResponsePayload::DeviceSealBrokerResponseAccepted => "device_seal_broker_response_accepted",
    }
}

fn parse_request(envelope: &Envelope) -> Result<Request> {
    if envelope.kind != EnvelopeKind::Request {
        bmux_error::bail!("expected request envelope kind")
    }
    decode(&envelope.payload).context("failed to decode request payload")
}

async fn send_ok(
    stream: &mut ErasedIpcStream,
    request_id: u64,
    payload: ResponsePayload,
) -> Result<()> {
    let response = Response::Ok(payload);
    send_response(stream, request_id, response).await
}

async fn send_error(
    stream: &mut ErasedIpcStream,
    request_id: u64,
    code: ErrorCode,
    message: String,
) -> Result<()> {
    let response = Response::Err(ErrorResponse { code, message });
    send_response(stream, request_id, response).await
}

async fn send_response(
    stream: &mut ErasedIpcStream,
    request_id: u64,
    response: Response,
) -> Result<()> {
    let payload = encode(&response).context("failed encoding response payload")?;
    let envelope = Envelope::new(request_id, EnvelopeKind::Response, payload);
    stream
        .send_envelope(&envelope)
        .await
        .context("failed sending response envelope")
}

async fn send_error_via_channel(
    frame_tx: &mpsc::BoundedSender<Vec<u8>>,
    request_id: u64,
    code: ErrorCode,
    message: String,
    shutdown: &mut watch::Receiver<bool>,
    deadline: Duration,
    frame_codec: Option<&dyn bmux_ipc::compression::CompressionCodec>,
) -> Result<()> {
    let response = Response::Err(ErrorResponse { code, message });
    send_response_via_channel(
        frame_tx,
        request_id,
        &response,
        shutdown,
        deadline,
        frame_codec,
    )
    .await
    .map(|_| ())
}

#[derive(Debug, Clone, Copy, Default)]
struct IpcResponseSendTiming {
    response_encode: u128,
    frame_encode: u128,
    writer_queue: u128,
}

async fn send_response_via_channel(
    frame_tx: &mpsc::BoundedSender<Vec<u8>>,
    request_id: u64,
    response: &Response,
    shutdown: &mut watch::Receiver<bool>,
    deadline: Duration,
    frame_codec: Option<&dyn bmux_ipc::compression::CompressionCodec>,
) -> Result<IpcResponseSendTiming> {
    let response_encode_started = switchy_time::Instant::now();
    let payload = encode(response).context("failed encoding response payload")?;
    let response_encode_us = response_encode_started.elapsed().as_micros();
    let envelope = Envelope::new(request_id, EnvelopeKind::Response, payload);
    let frame_encode_started = switchy_time::Instant::now();
    let frame = if frame_codec.is_some() {
        bmux_ipc::frame::encode_frame_compressed(&envelope, frame_codec)
            .context("failed encoding compressed response frame")?
    } else {
        bmux_ipc::frame::encode_frame(&envelope).context("failed encoding response frame")?
    };
    let frame_encode_us = frame_encode_started.elapsed().as_micros();
    let queue_started = switchy_time::Instant::now();
    // Reserve before enqueueing: cancellation/timeout must not publish a frame.
    // A connection has at most MAX_IN_FLIGHT_REQUESTS_PER_CONNECTION response
    // producers, so waiting retains a bounded number of extra frames.
    let permit = switchy_async::select! {
        biased;
        () = async {
            loop {
                if *shutdown.borrow_and_update() {
                    break;
                }
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
        } => bmux_error::bail!("response delivery cancelled by server shutdown"),
        result = switchy_async::time::timeout(deadline, frame_tx.reserve()) => {
            result
                .context("response writer queue capacity deadline exceeded")?
                .map_err(|_| bmux_error::err!("response writer queue closed"))?
        }
    };
    permit.send(frame);
    Ok(IpcResponseSendTiming {
        response_encode: response_encode_us,
        frame_encode: frame_encode_us,
        writer_queue: queue_started.elapsed().as_micros(),
    })
}

/// Returns `true` when `err` was caused by the IPC frame payload exceeding the
/// maximum size.  Used to degrade gracefully instead of tearing down the entire
/// client connection.
fn is_frame_too_large_error(err: &bmux_error::Error) -> bool {
    for cause in err.chain() {
        // Bare from encoding a queued frame, wrapped from sending on a stream.
        let encode = cause
            .downcast_ref::<bmux_ipc::frame::FrameEncodeError>()
            .or_else(|| match cause.downcast_ref::<IpcTransportError>() {
                Some(IpcTransportError::FrameEncode(error)) => Some(error),
                _ => None,
            });
        if let Some(bmux_ipc::frame::FrameEncodeError::PayloadTooLarge { .. }) = encode {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[allow(
    clippy::significant_drop_tightening,
    reason = "Test scaffolding holds guards only for short critical sections; tightening adds churn without runtime benefit."
)]
mod tests {
    use super::*;
    #[cfg(unix)] // Only the Unix lane fixtures hold raw transport streams.
    use bmux_ipc::transport::LocalIpcStream;
    use serde::{Deserialize, Serialize};

    async fn next_plugin_bus_event(
        rx: &mut switchy_async::sync::broadcast::Receiver<Event>,
    ) -> (String, serde_json::Value) {
        loop {
            let event = switchy_async::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("forwarded event")
                .expect("broadcast open");
            if let Event::PluginBusEvent { kind, payload } = event {
                return (
                    kind,
                    serde_json::from_slice(&payload).expect("JSON payload"),
                );
            }
        }
    }

    #[switchy_async::test]
    async fn device_seal_broker_requests_never_reach_the_polled_event_hub() {
        let server = BmuxServer::new(IpcEndpoint::unix_socket("seal-event-test"));
        let observer = ClientId(Uuid::new_v4());
        server.state.event_hub.lock().unwrap().subscribe(observer);
        let mut pushed = server.state.event_broadcast.subscribe();
        let target = Uuid::new_v4();
        emit_event(
            &server.state,
            Event::DeviceSealBrokerRequest {
                request_id: Uuid::new_v4(),
                target_client_id: target,
                payload: b"secret".to_vec(),
            },
        )
        .unwrap();
        let polled = server
            .state
            .event_hub
            .lock()
            .unwrap()
            .poll(observer, 16)
            .expect("subscribed");
        assert!(
            !polled
                .iter()
                .any(|event| matches!(event, Event::DeviceSealBrokerRequest { .. })),
            "a polling client must never see another client's seal request"
        );
        // The push path still carries it; the push task delivers it only to `target`.
        assert!(matches!(
            pushed.try_recv(),
            Ok(Event::DeviceSealBrokerRequest { target_client_id, .. }) if target_client_id == target
        ));
    }

    #[switchy_async::test]
    async fn json_state_forwarder_waits_for_and_follows_re_registered_channels() {
        let server = BmuxServer::new(IpcEndpoint::unix_socket("json-forwarder-test"));
        let kind =
            bmux_plugin_sdk::PluginEventKind::from("example.remote/presentation".to_string());
        let mut events = server.state.event_broadcast.subscribe();
        // Spawned before the plugin registers its channel.
        server.spawn_plugin_bus_json_state_forwarder(&kind).unwrap();
        switchy_async::task::yield_now().await;
        let bus = server.state.plugin_events.clone();
        bus.register_json_state_channel(kind.clone()).unwrap();
        bus.emit_json(&kind, &serde_json::json!({ "revision": 1 }))
            .unwrap();
        assert_eq!(
            next_plugin_bus_event(&mut events).await,
            (
                kind.as_str().to_string(),
                serde_json::json!({ "revision": 1 })
            )
        );
        // A reloaded plugin replaces its channel; the forwarder follows it.
        bus.register_json_state_channel(kind.clone()).unwrap();
        switchy_async::task::yield_now().await;
        bus.emit_json(&kind, &serde_json::json!({ "revision": 2 }))
            .unwrap();
        assert_eq!(
            next_plugin_bus_event(&mut events).await.1,
            serde_json::json!({ "revision": 2 })
        );
        // Clients that attach later receive the retained value.
        let replayed = server
            .state
            .state_replayers()
            .iter()
            .find_map(|replay| replay())
            .expect("replayed");
        assert!(matches!(
            replayed,
            Event::PluginBusEvent { kind: replayed_kind, .. } if replayed_kind == kind.as_str()
        ));
    }

    #[switchy_async::test]
    async fn a_kind_is_forwarded_once_and_can_be_stopped() {
        let server = BmuxServer::new(IpcEndpoint::unix_socket("/tmp/forward-once.sock"));
        let bus = server.plugin_event_bus();
        let kind = bmux_plugin_sdk::PluginEventKind::from_static("example.live/state");
        bus.register_json_state_channel(kind.clone()).unwrap();
        let mut events = server.state.event_broadcast.subscribe();
        // The plugin was replaced: its successor's channel is forwarded anew.
        server.spawn_plugin_bus_json_state_forwarder(&kind).unwrap();
        server.spawn_plugin_bus_json_state_forwarder(&kind).unwrap();
        switchy_async::task::yield_now().await;
        bus.emit_json(&kind, &serde_json::json!({ "revision": 1 }))
            .unwrap();
        next_plugin_bus_event(&mut events).await;
        switchy_async::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err(), "one event per publication");
        assert_eq!(server.state.state_replayers().len(), 1);

        server.stop_plugin_bus_forwarder(&kind).unwrap();
        bus.emit_json(&kind, &serde_json::json!({ "revision": 2 }))
            .unwrap();
        switchy_async::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err(), "a stopped kind is silent");
        assert!(server.state.state_replayers().is_empty());
    }

    #[test]
    fn an_unregistered_service_has_no_route_or_access_left() {
        let server = BmuxServer::new(IpcEndpoint::unix_socket("/tmp/unregister.sock"));
        let service = bmux_plugin_sdk::PluginService {
            capability: bmux_plugin_sdk::HostScope::new("example.live.use").unwrap(),
            kind: bmux_plugin_sdk::ServiceKind::Query,
            interface_id: "live-state/v1".to_string(),
            concurrency: None,
            reentrant_operations: BTreeSet::new(),
            access: Some(RouteAccess::Observe),
            operation_access: BTreeMap::new(),
        };
        let register = |interface: &str| {
            server
                .register_checked_service_handler_with_metadata(
                    "example.live.use",
                    bmux_ipc::InvokeServiceKind::Query,
                    interface,
                    "*",
                    |_, _, payload| async move { Ok(ServiceInvokeOutput::from(payload)) },
                )
                .unwrap();
        };
        register("live-state/v1");
        register("other-state/v1");
        server.declare_service_access(&service).unwrap();
        server
            .declare_command_access("example.live", "edition", RouteAccess::Input)
            .unwrap();

        server.unregister_service(&service).unwrap();
        server.withdraw_command_access("example.live").unwrap();
        let registry = server.state.service_registry.lock().unwrap();
        assert_eq!(registry.handlers.len(), 1, "another service stays");
        assert_eq!(registry.checked_handlers.len(), 1);
        drop(registry);
        assert!(server.state.route_access.lock().unwrap().is_empty());
        assert!(server.state.command_access.lock().unwrap().is_empty());
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn supplied_listener_initialization_failure_does_not_rebind() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let endpoint = IpcEndpoint::UnixSocket(root.path().join("server.sock"));
        let server = BmuxServer::new(endpoint.clone());
        let listener =
            LocalIpcListener::bind_with_policy(&endpoint, ConfigPaths::local_ipc_policy()).unwrap();
        let identity = std::fs::symlink_metadata(root.path().join("server.sock"))
            .unwrap()
            .ino();
        // Poison the first initialization operation to fail before any await.
        let state = Arc::clone(&server.state);
        assert!(
            std::thread::spawn(move || {
                let _guard = state.event_hub.lock().unwrap();
                panic!("injected initialization failure");
            })
            .join()
            .is_err()
        );
        let error = server.run_with_listener(listener, None).await.unwrap_err();
        assert_eq!(error.to_string(), "event hub lock poisoned");
        assert_eq!(
            std::fs::symlink_metadata(root.path().join("server.sock"))
                .unwrap()
                .ino(),
            identity
        );
    }

    #[test]
    fn a_transport_is_told_while_any_source_holds_back() {
        let retention = Arc::new(RetainedWireEvents::default());
        let recipient = Uuid::new_v4();
        let told = Arc::new(Mutex::new(Vec::new()));
        let reporter: bmux_ipc::transport::HoldBackReporter = {
            let told = Arc::clone(&told);
            Arc::new(move |held| told.lock().unwrap().push(held))
        };
        let _registration = retention.register(recipient, Some(reporter)).unwrap();
        retention.hold_back(recipient, "a", true).unwrap();
        retention.hold_back(recipient, "a", true).unwrap();
        retention.hold_back(recipient, "b", true).unwrap();
        retention.hold_back(recipient, "a", false).unwrap();
        retention.hold_back(recipient, "b", false).unwrap();
        retention.hold_back(recipient, "b", false).unwrap();
        // Only changes of whether any source holds back reach it.
        assert_eq!(*told.lock().unwrap(), vec![true, false]);
        assert!(retention.hold_back(Uuid::new_v4(), "a", true).is_err());
    }

    #[switchy_async::test]
    async fn a_wake_reaches_only_its_recipient_once_and_needs_a_connection() {
        let retention = Arc::new(RetainedWireEvents::default());
        let woken = Uuid::new_v4();
        let other = Uuid::new_v4();
        let woken_registration = retention.register(woken, None).unwrap();
        let _other_registration = retention.register(other, None).unwrap();
        retention.wake(woken).unwrap();
        retention.wake(woken).unwrap();
        woken_registration.ready.notified().await;
        assert!(!retention.take_wake(other));
        assert!(retention.take_wake(woken));
        assert!(!retention.take_wake(woken));
        assert!(retention.wake(Uuid::new_v4()).is_err());
        drop(woken_registration);
        assert!(retention.wake(woken).is_err());
    }

    #[switchy_async::test]
    async fn retained_transport_owner_hydration_coalescing_and_isolation() {
        let retention = Arc::new(RetainedWireEvents::default());
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let owner_registration = retention.register(owner, None).unwrap();
        let other_registration = retention.register(other, None).unwrap();
        retention.publish(owner, "opaque".into(), vec![1]).unwrap();
        retention.publish(owner, "opaque".into(), vec![2]).unwrap();
        assert!(retention.take_pending(other).is_none());
        assert!(
            switchy_async::time::timeout(
                Duration::from_millis(10),
                other_registration.ready.notified()
            )
            .await
            .is_err()
        );
        owner_registration.ready.notified().await;
        assert!(
            matches!(retention.take_pending(owner), Some(Event::PluginBusEvent { kind, payload }) if kind == "opaque" && payload == vec![2])
        );
        assert!(retention.take_pending(owner).is_none());
        retention.publish(owner, "opaque".into(), vec![3]).unwrap();
        owner_registration.ready.notified().await;
        assert!(
            matches!(retention.take_pending(owner), Some(Event::PluginBusEvent { payload, .. }) if payload == vec![3])
        );
        retention.publish(owner, "opaque".into(), vec![4]).unwrap();
        retention.clear(owner, "opaque").unwrap();
        assert!(retention.take_pending(owner).is_none());
    }

    #[cfg(unix)]
    async fn retained_transport_request(peer: &mut LocalIpcStream, request: Request) {
        let envelope = Envelope::new(1, EnvelopeKind::Request, encode(&request).unwrap());
        peer.send_envelope(&envelope).await.unwrap();
        let response = peer.recv_envelope().await.unwrap();
        assert_eq!(response.kind, EnvelopeKind::Response);
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    async fn retained_transport_recipient(state: &ServerState, principal: Uuid) -> Uuid {
        switchy_async::time::timeout(Duration::from_secs(2), async {
            loop {
                let found = state
                    .client_principals
                    .lock()
                    .unwrap()
                    .iter()
                    .find_map(|(id, value)| (*value == principal).then_some(id.0));
                if let Some(id) = found
                    && state
                        .retained_wire_events
                        .recipients
                        .lock()
                        .unwrap()
                        .contains_key(&id)
                {
                    break id;
                }
                switchy_async::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    }

    /// Records each `bmux.host.connections/v1` call the server makes.
    #[cfg(all(unix, not(feature = "simulator")))]
    struct ConnectionRecorder(Arc<Mutex<Vec<String>>>);

    #[cfg(all(unix, not(feature = "simulator")))]
    impl bmux_plugin::ExtensionInvoker for ConnectionRecorder {
        fn invoke(
            &self,
            _: &str,
            payload: Vec<u8>,
        ) -> bmux_plugin_sdk::definition::PluginFuture<'static, bmux_plugin_sdk::Result<Vec<u8>>>
        {
            use bmux_plugin_sdk::host_points::extension_points::connections_v1 as point;
            let request: point::Request =
                bmux_plugin_sdk::decode_service_message(&payload).unwrap();
            let (line, reply) = match request {
                point::Request::Connected { client, principal } => (
                    format!("connected:{client}:{principal}"),
                    bmux_plugin_sdk::encode_service_message(&()),
                ),
                point::Request::Disconnected { client } => (
                    format!("disconnected:{client}"),
                    bmux_plugin_sdk::encode_service_message(&()),
                ),
                point::Request::Attached { client } => (
                    format!("attached:{client}"),
                    bmux_plugin_sdk::encode_service_message(&false),
                ),
            };
            self.0.lock().unwrap().push(line);
            Box::pin(async move { reply })
        }
    }

    /// A connection's principal is the one its handshake bound: plugins
    /// learn it once, a later `Hello` on the same connection is refused and
    /// announces nothing, and the connection's end is announced once.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn a_connection_announces_one_principal_and_its_end() {
        use bmux_plugin_sdk::host_points::extension_points::connections_v1 as point;
        let path = private_socket_path();
        let endpoint = IpcEndpoint::unix_socket(path.clone());
        let server = BmuxServer::new(endpoint.clone());
        let calls = Arc::new(Mutex::new(Vec::new()));
        server
            .extension_points()
            .contribute(
                "test.connections",
                <point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID,
                &bmux_plugin_sdk::encode_service_message(&point::Data {
                    connected: true,
                    disconnected: true,
                    attachments: false,
                })
                .unwrap(),
                Arc::new(ConnectionRecorder(Arc::clone(&calls))),
            )
            .unwrap();
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let mut peer = LocalIpcStream::connect(&endpoint).await.unwrap();
        let stream = listener.accept().await.unwrap();
        let pool = Arc::new(switchy_async::sync::Semaphore::new(1));
        let permit = Arc::new(ConnectionSlot::try_acquire(&pool).unwrap());
        let task = switchy_async::task::spawn(handle_connection(
            Arc::clone(&server.state),
            server.shutdown_tx.clone(),
            stream.into(),
            None,
            permit,
        ));
        let hello = |principal_id| Request::Hello {
            contract: ProtocolContract::current(
                CORE_PROTOCOL_CAPABILITIES
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
            ),
            client_name: "connections-test".into(),
            principal_id,
        };
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        retained_transport_request(&mut peer, hello(first)).await;
        let client = retained_transport_recipient(&server.state, first).await;
        assert_eq!(
            *calls.lock().unwrap(),
            [format!("connected:{client}:{first}")]
        );

        let envelope = Envelope::new(2, EnvelopeKind::Request, encode(&hello(second)).unwrap());
        peer.send_envelope(&envelope).await.unwrap();
        let response = peer.recv_envelope().await.unwrap();
        assert!(matches!(
            decode::<Response>(&response.payload).unwrap(),
            Response::Err(ErrorResponse {
                code: ErrorCode::InvalidRequest,
                ..
            })
        ));
        assert_eq!(
            server
                .state
                .client_principals
                .lock()
                .unwrap()
                .get(&ClientId(client)),
            Some(&first)
        );
        assert_eq!(calls.lock().unwrap().len(), 1, "a refused hello announced");

        drop(peer);
        switchy_async::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the connection ends")
            .unwrap()
            .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            [
                format!("connected:{client}:{first}"),
                format!("disconnected:{client}")
            ]
        );
        drop(listener);
        remove_private_socket(&path).unwrap();
    }

    #[test]
    fn shutdown_requested_before_subscription_is_retained() {
        let endpoint = IpcEndpoint::unix_socket(
            std::env::temp_dir().join(format!("bmux-early-shutdown-{}.sock", Uuid::new_v4())),
        );
        let server = BmuxServer::new(endpoint);
        server.request_shutdown();
        assert!(*server.shutdown_tx.subscribe().borrow());
    }

    /// A socket path in a fresh private directory under the test root.
    #[cfg(unix)]
    fn private_socket_path() -> std::path::PathBuf {
        bmux_test_tmp::root()
            .join(format!("bmux-{}", Uuid::new_v4().simple()))
            .join("ipc.sock")
    }

    /// Remove a [`private_socket_path`] socket and the directory it was bound in.
    #[cfg(unix)]
    fn remove_private_socket(path: &std::path::Path) -> std::io::Result<()> {
        std::fs::remove_file(path)?;
        path.parent().map_or(Ok(()), std::fs::remove_dir)
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn retained_transport_push_is_private_and_public_flow_is_preserved() {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::unix_socket(path.clone());
        let server = BmuxServer::new(endpoint.clone());
        let sink = ServerWireEventSink {
            state: server.state.clone(),
        };
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let pool = Arc::new(switchy_async::sync::Semaphore::new(2));
        let mut peers = Vec::new();
        let mut tasks = Vec::new();
        let mut aborts = Vec::new();
        let mut recipients = Vec::new();
        for _ in 0..2 {
            let mut peer = LocalIpcStream::connect(&endpoint).await.unwrap();
            let stream = listener.accept().await.unwrap();
            let permit = Arc::new(ConnectionSlot::try_acquire(&pool).unwrap());
            let (state, stop) = (Arc::clone(&server.state), server.shutdown_tx.clone());
            let task = switchy_async::task::spawn(handle_connection(
                state,
                stop,
                stream.into(),
                None,
                permit,
            ));
            aborts.push(AbortOnDrop(task.abort_handle()));
            tasks.push(task);
            let principal = Uuid::new_v4();
            retained_transport_request(
                &mut peer,
                Request::Hello {
                    contract: ProtocolContract::current(
                        CORE_PROTOCOL_CAPABILITIES
                            .iter()
                            .map(|value| (*value).to_string())
                            .collect(),
                    ),
                    client_name: "retained-transport-test".into(),
                    principal_id: principal,
                },
            )
            .await;
            let recipient = retained_transport_recipient(&server.state, principal).await;
            recipients.push(recipient);
            peers.push(peer);
        }
        sink.publish_retained_to(recipients[0], "opaque".into(), vec![2])
            .unwrap();
        let mut public_rx = server.state.event_broadcast.subscribe();
        sink.publish_retained_to(recipients[0], "opaque".into(), vec![3])
            .unwrap();
        assert!(matches!(
            public_rx.try_recv(),
            Err(switchy_async::sync::broadcast::error::TryRecvError::Empty)
        ));
        for peer in &mut peers {
            retained_transport_request(peer, Request::EnableEventPush).await;
        }
        let event = switchy_async::time::timeout(Duration::from_secs(2), peers[0].recv_envelope())
            .await
            .unwrap()
            .unwrap();
        let event: Event = decode(&event.payload).unwrap();
        assert!(
            matches!(event, Event::PluginBusEvent { kind, payload } if kind == "opaque" && payload == vec![3])
        );
        assert!(
            switchy_async::time::timeout(Duration::from_millis(20), peers[1].recv_envelope())
                .await
                .is_err()
        );
        sink.publish(Event::ServerStarted).unwrap();
        for peer in &mut peers {
            let event = switchy_async::time::timeout(Duration::from_secs(2), peer.recv_envelope())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                decode::<Event>(&event.payload).unwrap(),
                Event::ServerStarted
            ));
        }
        drop(peers);
        for task in tasks {
            switchy_async::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        assert!(
            server
                .state
                .retained_wire_events
                .recipients
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            sink.publish_retained_to(recipients[0], "opaque".into(), vec![4])
                .is_err()
        );
        drop((aborts, listener));
        remove_private_socket(&path).unwrap(); // This fixture owns the socket pathname.
    }

    /// A connected, handshaken raw client of a live connection, and what
    /// the lane test handlers record. `slow` (a command) waits for `release`;
    /// `fast` (a command) and `read` (a query) answer at once; `deadline` (a
    /// query) answers whether its context carries a request deadline; `huge` (a
    /// query) answers more than a frame holds.
    #[cfg(unix)]
    struct LaneFixture {
        peer: LocalIpcStream,
        log: Arc<Mutex<Vec<&'static str>>>,
        release: Arc<switchy_async::sync::Semaphore>,
        _task: AbortOnDrop,
        _listener: LocalIpcListener,
        path: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl Drop for LaneFixture {
        fn drop(&mut self) {
            let _ = remove_private_socket(&self.path);
        }
    }

    #[cfg(unix)]
    fn lane_kind(operation: &str) -> bmux_ipc::InvokeServiceKind {
        if matches!(operation, "read" | "deadline" | "reply" | "huge") {
            bmux_ipc::InvokeServiceKind::Query
        } else {
            bmux_ipc::InvokeServiceKind::Command
        }
    }

    #[cfg(unix)]
    fn lane_request(operation: &str) -> Request {
        Request::InvokeService {
            capability: "test.lanes".into(),
            kind: lane_kind(operation),
            interface_id: "lanes/v1".into(),
            operation: operation.into(),
            payload: Vec::new(),
        }
    }

    #[cfg(unix)]
    async fn lane_fixture() -> LaneFixture {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::unix_socket(path.clone());
        let server = BmuxServer::new(endpoint.clone());
        let log = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(switchy_async::sync::Semaphore::new(0));
        let route = |operation: &'static str| {
            let log = Arc::clone(&log);
            let release = Arc::clone(&release);
            let kind = lane_kind(operation);
            server
                .register_service_handler(
                    "test.lanes",
                    kind,
                    "lanes/v1",
                    operation,
                    move |_, context, _| {
                        let log = Arc::clone(&log);
                        let release = Arc::clone(&release);
                        async move {
                            if operation == "deadline" {
                                return Ok(vec![u8::from(context.request_deadline().is_some())]);
                            }
                            if operation == "huge" {
                                return Ok(vec![0; bmux_ipc::frame::MAX_FRAME_PAYLOAD_SIZE]);
                            }
                            if operation == "reply" {
                                let expected = context.reply_expected();
                                log.lock().unwrap().push(if expected {
                                    "answered"
                                } else {
                                    "unanswered"
                                });
                                return Ok(vec![u8::from(expected)]);
                            }
                            log.lock().unwrap().push(operation);
                            if operation == "slow" {
                                release.acquire().await.unwrap().forget();
                                log.lock().unwrap().push("slow done");
                            }
                            Ok(vec![1])
                        }
                    },
                )
                .unwrap();
        };
        for operation in ["slow", "fast", "read", "deadline", "reply", "huge"] {
            route(operation);
        }
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let mut peer = LocalIpcStream::connect(&endpoint).await.unwrap();
        let stream = listener.accept().await.unwrap();
        let pool = Arc::new(switchy_async::sync::Semaphore::new(1));
        let permit = Arc::new(ConnectionSlot::try_acquire(&pool).unwrap());
        let task = switchy_async::task::spawn(handle_connection(
            Arc::clone(&server.state),
            server.shutdown_tx.clone(),
            stream.into(),
            None,
            permit,
        ));
        retained_transport_request(
            &mut peer,
            Request::Hello {
                contract: ProtocolContract::current(
                    CORE_PROTOCOL_CAPABILITIES
                        .iter()
                        .map(|value| (*value).to_string())
                        .collect(),
                ),
                client_name: "lanes-test".into(),
                principal_id: Uuid::new_v4(),
            },
        )
        .await;
        LaneFixture {
            peer,
            log,
            release,
            _task: AbortOnDrop(task.abort_handle()),
            _listener: listener,
            path,
        }
    }

    #[cfg(unix)]
    impl LaneFixture {
        async fn send(&mut self, request_id: u64, request: &Request) {
            let envelope =
                Envelope::new(request_id, EnvelopeKind::Request, encode(request).unwrap());
            self.peer.send_envelope(&envelope).await.unwrap();
        }

        async fn reply(&mut self) -> (u64, Response) {
            let envelope =
                switchy_async::time::timeout(Duration::from_secs(5), self.peer.recv_envelope())
                    .await
                    .expect("a reply")
                    .unwrap();
            assert_eq!(envelope.kind, EnvelopeKind::Response);
            (envelope.request_id, decode(&envelope.payload).unwrap())
        }

        fn log(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().clone()
        }

        /// Wait until the handler has logged `entry`: requests on different
        /// lanes start concurrently, so a test that asserts their order must
        /// first see the earlier one start.
        async fn started(&self, entry: &str) {
            switchy_async::time::timeout(Duration::from_secs(5), async {
                while !self.log().contains(&entry) {
                    switchy_async::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the request started");
        }
    }

    /// A reply no frame can hold fails its request, not the connection.
    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_too_large_for_a_frame_is_an_error_reply() {
        let mut fixture = lane_fixture().await;
        fixture.send(2, &lane_request("huge")).await;
        let (request_id, response) = fixture.reply().await;
        assert_eq!(request_id, 2);
        assert!(
            matches!(&response, Response::Err(error) if error.message == "response too large"),
            "not an error reply"
        );
        fixture.send(3, &lane_request("read")).await;
        let (request_id, response) = fixture.reply().await;
        assert_eq!(request_id, 3);
        assert!(matches!(response, Response::Ok(_)), "{response:?}");
    }

    /// A request its client will not read is run, its provider is told so,
    /// and nothing comes back for it: not its result, nor an error.
    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_no_reply_request_runs_and_is_never_answered() {
        let mut fixture = lane_fixture().await;
        fixture
            .send(2, &lane_request("reply").without_reply())
            .await;
        fixture.started("unanswered").await;
        fixture
            .send(3, &lane_request("missing").without_reply())
            .await;
        // A nested wrapper is invalid, and still unanswered.
        fixture
            .send(4, &lane_request("reply").without_reply().without_reply())
            .await;
        fixture.send(5, &lane_request("reply")).await;
        let (request_id, response) = fixture.reply().await;
        assert_eq!(request_id, 5, "{response:?}");
        assert_eq!(
            response,
            Response::Ok(ResponsePayload::ServiceInvoked { payload: vec![1] })
        );
        assert_eq!(fixture.log(), ["unanswered", "answered"]);
        // Nothing else is queued for the connection.
        assert!(
            switchy_async::time::timeout(Duration::from_millis(100), fixture.peer.recv_envelope())
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_command_does_not_hold_up_a_query_and_commands_stay_in_order() {
        let mut fixture = lane_fixture().await;
        fixture.send(2, &lane_request("slow")).await;
        fixture.started("slow").await;
        fixture.send(3, &lane_request("fast")).await;
        fixture.send(4, &lane_request("read")).await;
        // The query is answered while the slow command still runs.
        let (request_id, response) = fixture.reply().await;
        assert_eq!(request_id, 4);
        assert!(matches!(response, Response::Ok(_)), "{response:?}");
        // The later command waits for the earlier one.
        assert_eq!(fixture.log(), ["slow", "read"]);
        fixture.release.add_permits(1);
        assert_eq!(fixture.reply().await.0, 2);
        assert_eq!(fixture.reply().await.0, 3);
        assert_eq!(fixture.log(), ["slow", "read", "slow done", "fast"]);
    }

    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn express_routes_run_ahead_of_slow_commands_and_preserve_express_order() {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::unix_socket(path.clone());
        let server = BmuxServer::new(endpoint.clone());
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let release_slow = Arc::new(switchy_async::sync::Semaphore::new(0));
        let release_express = Arc::new(switchy_async::sync::Semaphore::new(0));

        for operation in ["slow", "fast", "express_a", "express_b"] {
            let log = Arc::clone(&log);
            let release_slow = Arc::clone(&release_slow);
            let release_express = Arc::clone(&release_express);
            server
                .register_service_handler(
                    "test.lanes",
                    bmux_ipc::InvokeServiceKind::Command,
                    "lanes/v1",
                    operation,
                    move |_, _, _| {
                        let log = Arc::clone(&log);
                        let release_slow = Arc::clone(&release_slow);
                        let release_express = Arc::clone(&release_express);
                        async move {
                            log.lock().unwrap().push(operation);
                            if operation == "slow" {
                                release_slow.acquire().await.unwrap().forget();
                                log.lock().unwrap().push("slow done");
                            } else if operation == "express_a" {
                                release_express.acquire().await.unwrap().forget();
                                log.lock().unwrap().push("express_a done");
                            }
                            Ok(vec![1])
                        }
                    },
                )
                .unwrap();
        }
        server
            .mark_service_route_express("lanes/v1", "express_a")
            .unwrap();
        server
            .mark_service_route_express("lanes/v1", "express_b")
            .unwrap();

        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let mut peer = LocalIpcStream::connect(&endpoint).await.unwrap();
        let stream = listener.accept().await.unwrap();
        let pool = Arc::new(switchy_async::sync::Semaphore::new(1));
        let permit = Arc::new(ConnectionSlot::try_acquire(&pool).unwrap());
        let task = switchy_async::task::spawn(handle_connection(
            Arc::clone(&server.state),
            server.shutdown_tx.clone(),
            stream.into(),
            None,
            permit,
        ));
        let task_abort = AbortOnDrop(task.abort_handle());
        retained_transport_request(
            &mut peer,
            Request::Hello {
                contract: ProtocolContract::current(
                    CORE_PROTOCOL_CAPABILITIES
                        .iter()
                        .map(|value| (*value).to_string())
                        .collect(),
                ),
                client_name: "express-lanes-test".into(),
                principal_id: Uuid::new_v4(),
            },
        )
        .await;

        let mut fixture = LaneFixture {
            peer,
            log,
            release: release_slow,
            _task: task_abort,
            _listener: listener,
            path,
        };

        // Block the general ordered lane with `slow` and queue `fast` behind it.
        fixture.send(2, &lane_request("slow")).await;
        fixture.started("slow").await;
        fixture.send(3, &lane_request("fast")).await;

        // Send two express commands while `slow` is still blocked.
        fixture.send(4, &lane_request("express_a")).await;
        fixture.started("express_a").await;
        fixture.send(5, &lane_request("express_b")).await;
        // `express_b` waits behind `express_a`, not behind `slow`.
        assert_eq!(fixture.log(), ["slow", "express_a"]);

        // Releasing `express_a` lets both express commands complete before `slow` finishes.
        release_express.add_permits(1);
        assert_eq!(fixture.reply().await.0, 4);
        assert_eq!(fixture.reply().await.0, 5);
        assert_eq!(
            fixture.log(),
            ["slow", "express_a", "express_a done", "express_b"]
        );

        // Now release `slow` so `slow` and `fast` finish in order.
        fixture.release.add_permits(1);
        assert_eq!(fixture.reply().await.0, 2);
        assert_eq!(fixture.reply().await.0, 3);
        assert_eq!(
            fixture.log(),
            [
                "slow",
                "express_a",
                "express_a done",
                "express_b",
                "slow done",
                "fast",
            ]
        );
    }

    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_whose_deadline_passes_before_it_starts_is_refused_unrun() {
        let mut fixture = lane_fixture().await;
        fixture.send(2, &lane_request("slow")).await;
        fixture
            .send(
                3,
                &lane_request("fast").with_deadline(Duration::from_millis(50)),
            )
            .await;
        switchy_async::time::sleep(Duration::from_millis(200)).await;
        fixture.release.add_permits(1);
        assert_eq!(fixture.reply().await.0, 2);
        let (request_id, response) = fixture.reply().await;
        assert_eq!(request_id, 3);
        assert!(
            matches!(&response, Response::Err(error) if error.code == ErrorCode::Timeout),
            "{response:?}"
        );
        assert_eq!(fixture.log(), ["slow", "slow done"]);
        // A deadline that has not passed changes nothing.
        fixture
            .send(
                4,
                &lane_request("fast").with_deadline(Duration::from_secs(5)),
            )
            .await;
        assert!(matches!(fixture.reply().await, (4, Response::Ok(_))));
        assert_eq!(fixture.log(), ["slow", "slow done", "fast"]);
    }

    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handlers_see_the_deadline_only_when_the_client_sends_one() {
        let mut fixture = lane_fixture().await;
        let invoked = |value: u8| {
            Response::Ok(ResponsePayload::ServiceInvoked {
                payload: vec![value],
            })
        };
        // An older client sends no deadline: served exactly as before.
        fixture.send(2, &lane_request("deadline")).await;
        assert_eq!(fixture.reply().await, (2, invoked(0)));
        fixture
            .send(
                3,
                &lane_request("deadline").with_deadline(Duration::from_secs(5)),
            )
            .await;
        assert_eq!(fixture.reply().await, (3, invoked(1)));
        // Only the outermost request may carry one.
        fixture
            .send(
                4,
                &lane_request("deadline")
                    .with_deadline(Duration::from_secs(5))
                    .with_deadline(Duration::from_secs(5)),
            )
            .await;
        assert!(matches!(
            fixture.reply().await,
            (4, Response::Err(error)) if error.code == ErrorCode::InvalidRequest
        ));
    }

    #[cfg(unix)]
    #[test]
    fn retained_transport_liveness_tracks_registration_drop_and_poison() {
        let endpoint = IpcEndpoint::unix_socket(
            std::env::temp_dir().join(format!("bmux-liveness-{}.sock", Uuid::new_v4())),
        );
        let server = BmuxServer::new(endpoint);
        let sink = ServerWireEventSink {
            state: Arc::clone(&server.state),
        };
        let recipient = Uuid::new_v4();
        assert_eq!(sink.is_connected(recipient), Some(false));
        let registration = server
            .state
            .retained_wire_events
            .register(recipient, None)
            .unwrap();
        assert_eq!(sink.is_connected(recipient), Some(true));
        drop(registration);
        assert_eq!(sink.is_connected(recipient), Some(false));
        let retention = &server.state.retained_wire_events;
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = retention.recipients.lock().unwrap();
            panic!("poison isolated retention fixture");
        });
        assert!(poisoned.is_err());
        assert_eq!(sink.is_connected(recipient), None);
    }

    #[test]
    fn retained_transport_retirement_rejects_resurrection() {
        let retention = Arc::new(RetainedWireEvents::default());
        let owner = Uuid::new_v4();
        let registration = retention.register(owner, None).unwrap();
        retention.publish(owner, "opaque".into(), vec![1]).unwrap();
        drop(registration);
        assert!(retention.recipients.lock().unwrap().is_empty());
        assert!(retention.publish(owner, "opaque".into(), vec![2]).is_err());
        assert!(retention.clear(owner, "opaque").is_err());
    }

    #[test]
    fn retained_transport_enforces_limits_and_allows_replacement() {
        let retention = Arc::new(RetainedWireEvents::default());
        let owner = Uuid::new_v4();
        let _registration = retention.register(owner, None).unwrap();
        retention.publish(owner, "opaque".into(), vec![1]).unwrap();
        assert!(
            retention
                .publish(owner, "opaque".into(), vec![0; RETAINED_PAYLOAD_BYTES + 1])
                .is_err()
        );
        assert!(
            retention
                .publish(owner, "x".repeat(RETAINED_KIND_BYTES + 1), vec![])
                .is_err()
        );
        for index in 1..RETAINED_KIND_LIMIT {
            retention.publish(owner, index.to_string(), vec![]).unwrap();
        }
        assert!(retention.publish(owner, "overflow".into(), vec![]).is_err());
        retention.publish(owner, "opaque".into(), vec![2]).unwrap();
        retention.clear(owner, "opaque").unwrap();
        retention
            .publish(owner, "replacement".into(), vec![])
            .unwrap();
    }

    #[switchy_async::test]
    async fn opaque_host_dispatch_context_survives_thread_and_await_without_wire_authority() {
        struct Marker(u64);
        let server = BmuxServer::new(IpcEndpoint::unix_socket(
            std::env::temp_dir().join("bmux-opaque-host-context.sock"),
        ));
        let context = server
            .host_service_context()
            .with_host_dispatch_context(Arc::new(Marker(41)));
        assert!(context.host_dispatch_context::<String>().is_err());
        let moved = switchy_async::task::spawn_blocking(move || context)
            .await
            .unwrap();
        switchy_async::task::yield_now().await;
        assert_eq!(
            moved.host_dispatch_context::<Marker>().unwrap().unwrap().0,
            41
        );
        // A newly authenticated wire entry gets no host context. Neither the
        // request codec nor payload can construct this Rust-local Arc.
        assert!(
            server
                .host_service_context()
                .host_dispatch_context::<Marker>()
                .unwrap()
                .is_none()
        );
        server
            .register_checked_service_handler_with_metadata(
                "example.read",
                bmux_ipc::InvokeServiceKind::Query,
                "example/v1",
                "*",
                |_, context, _| async move {
                    switchy_async::task::yield_now().await;
                    let marker = context
                        .host_dispatch_context::<Marker>()?
                        .context("expected opaque host dependency")?;
                    Ok(ServiceInvokeOutput::from(vec![u8::try_from(marker.0)?]))
                },
            )
            .unwrap();
        let request = Request::InvokeService {
            capability: "example.read".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "example/v1".into(),
            operation: "read".into(),
            payload: vec![],
        };
        let result = moved.execute_raw(encode(&request).unwrap()).await.unwrap();
        assert!(matches!(decode::<Response>(&result).unwrap(),
            Response::Ok(ResponsePayload::ServiceInvoked { payload }) if payload == vec![41]));
    }

    #[test]
    fn selected_availability_reads_exact_registry_and_denial_is_not_absence() {
        use bmux_plugin_sdk::typed_dispatch::{
            SelectedServiceAvailability, ServiceAvailabilityKey,
        };
        let server = BmuxServer::new(IpcEndpoint::unix_socket(
            std::env::temp_dir().join("bmux-availability-unit.sock"),
        ));
        let context = server.host_service_context();
        let key = ServiceAvailabilityKey {
            capability: "example.read".into(),
            kind: bmux_plugin_sdk::ServiceKind::Query,
            interface_id: "example/v1".into(),
        };
        assert_eq!(
            context.selected_service_availability(&key).unwrap(),
            SelectedServiceAvailability::Absent
        );
        server
            .register_checked_service_handler_with_metadata(
                "example.read",
                bmux_ipc::InvokeServiceKind::Query,
                "example/v1",
                "*",
                |_, _, _| async { bmux_error::bail!("availability must not execute provider") },
            )
            .unwrap();
        assert_eq!(
            context.selected_service_availability(&key).unwrap(),
            SelectedServiceAvailability::Present
        );
        let mut other = key.clone();
        other.interface_id = "example/v2".into();
        assert_eq!(
            context.selected_service_availability(&other).unwrap(),
            SelectedServiceAvailability::Absent
        );
        let local_id = ClientId::new();
        let mut external = context;
        external.host_internal = false;
        external.client_id = local_id;
        // An invalid principal/stream cannot distinguish present from absent.
        assert!(external.selected_service_availability(&key).is_err());
        assert!(external.selected_service_availability(&other).is_err());
        let _origin = server
            .state
            .stream_provenance
            .record(local_id.0, None)
            .unwrap();
        assert_eq!(
            external.selected_service_availability(&key).unwrap(),
            SelectedServiceAvailability::Present
        );
    }

    #[test]
    fn service_compatibility_errors_are_structured_not_message_matched() {
        let incompatible = bmux_error::Error::new(ServiceCompatibilityError("provider mismatch"));
        assert_eq!(
            service_invocation_error_code(&incompatible),
            ErrorCode::ServiceIncompatible
        );
        let protocol = bmux_error::Error::new(bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: "mismatch".into(),
        });
        assert_eq!(
            service_invocation_error_code(&protocol),
            ErrorCode::ServiceIncompatible
        );
        let protocol = protocol.context("native provider invocation");
        assert_eq!(
            service_invocation_error_code(&protocol),
            ErrorCode::ServiceIncompatible
        );
        let ordinary_native_failure =
            bmux_error::Error::new(bmux_plugin_sdk::PluginError::NativeServiceInvocation {
                plugin_id: "example.provider".into(),
                status: 3,
            })
            .context("native provider invocation");
        assert_eq!(
            service_invocation_error_code(&ordinary_native_failure),
            ErrorCode::Internal
        );
        let unrelated = bmux_error::err!("service compatibility mismatch NotFound");
        assert_eq!(
            service_invocation_error_code(&unrelated),
            ErrorCode::Internal
        );
    }

    #[test]
    fn host_waits_that_give_up_are_transient_not_internal() {
        let timed_out = bmux_error::Error::new(bmux_plugin_sdk::PluginError::HostTimeout {
            details: "slot wait".into(),
        })
        .context("native provider invocation");
        assert_eq!(
            service_invocation_error_code(&timed_out),
            ErrorCode::Timeout
        );
        let unavailable = bmux_error::Error::new(bmux_plugin_sdk::PluginError::HostUnavailable {
            details: "executor gone".into(),
        });
        assert_eq!(
            service_invocation_error_code(&unavailable),
            ErrorCode::Unavailable
        );
        // A timeout message alone is not a classification.
        let text = bmux_error::err!("timed out waiting");
        assert_eq!(service_invocation_error_code(&text), ErrorCode::Internal);
    }

    #[switchy_async::test]
    async fn plugin_attribution_is_honored_only_from_local_streams() {
        let endpoint =
            IpcEndpoint::unix_socket(std::env::temp_dir().join("bmux-caller-plugin-test.sock"));
        let server = BmuxServer::new(endpoint);
        server
            .register_service_handler(
                "test.whoami",
                bmux_ipc::InvokeServiceKind::Query,
                "whoami/v1",
                "read",
                |_, context, _| async move {
                    Ok(context
                        .caller_plugin_id()
                        .unwrap_or("<host>")
                        .as_bytes()
                        .to_vec())
                },
            )
            .unwrap();
        let attributed = |caller: &str| Request::InvokeServiceAsPlugin {
            caller_plugin_id: caller.into(),
            capability: "test.whoami".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "whoami/v1".into(),
            operation: "read".into(),
            payload: Vec::new(),
        };
        let plain = Request::InvokeService {
            capability: "test.whoami".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "whoami/v1".into(),
            operation: "read".into(),
            payload: Vec::new(),
        };
        let call = |client_id: ClientId, request: Request| {
            let state = Arc::clone(&server.state);
            let shutdown_tx = server.shutdown_tx.clone();
            async move {
                dispatch_request(&state, &shutdown_tx, client_id, Uuid::new_v4(), request)
                    .await
                    .unwrap()
            }
        };
        let invoked = |caller: &str| {
            Response::Ok(ResponsePayload::ServiceInvoked {
                payload: caller.as_bytes().to_vec(),
            })
        };

        let local_id = ClientId::new();
        let _origin = server
            .state
            .stream_provenance
            .record(local_id.0, None)
            .unwrap();
        assert_eq!(
            call(local_id, attributed("example.native")).await,
            invoked("example.native")
        );
        assert_eq!(call(local_id, plain.clone()).await, invoked("<host>"));
        assert_eq!(call(local_id, attributed("  ")).await, invoked("<host>"));

        // Without valid local provenance a name is never one of this host's,
        // and the call never the host's own.
        let unknown = ClientId::new();
        let named = |name| accepted_caller_plugin_attribution(&server.state, unknown, name);
        assert_eq!(named(" x.y ").as_deref(), Some("x.y@remote"));
        for name in ["", " ", "bmux.core", "x@remote", "../x"] {
            assert_eq!(named(name).as_deref(), Some("@remote"), "{name:?}");
        }
        assert!(!matches!(
            call(unknown, attributed("example.native")).await,
            Response::Ok(_)
        ));

        // Host-attributed kernel contexts carry the identity into dispatch.
        let context = ServiceInvokeContext {
            host_internal: false,
            state: Arc::clone(&server.state),
            shutdown_tx: server.shutdown_tx.clone(),
            client_id: local_id,
            client_principal_id: Uuid::new_v4(),
            caller_plugin_id: None,
            scope: request_scope::RequestScope::current(),
            host_dispatch_context: None,
        };
        let raw = encode(&plain).unwrap();
        for (context, expected) in [
            (
                context.with_caller_plugin_id("example.native"),
                "example.native",
            ),
            (context, "<host>"),
        ] {
            assert_eq!(
                decode::<Response>(&context.execute_raw(raw.clone()).await.unwrap()).unwrap(),
                invoked(expected)
            );
        }
    }

    #[switchy_async::test]
    async fn checked_pipeline_validates_actual_provider_before_execution() {
        let endpoint =
            IpcEndpoint::unix_socket(std::env::temp_dir().join("bmux-pipeline-contract-test.sock"));
        let server = BmuxServer::new(endpoint);
        let local_id = ClientId::new();
        let _origin = server
            .state
            .stream_provenance
            .record(local_id.0, None)
            .unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider_calls = Arc::clone(&calls);
        server
            .register_checked_service_handler_with_metadata(
                "example.write",
                bmux_ipc::InvokeServiceKind::Command,
                "example/v1",
                "execute",
                move |route, _, payload| {
                    let calls = Arc::clone(&provider_calls);
                    async move {
                        bmux_plugin_sdk::service_contract::decode_for(
                            &route.interface_id,
                            &[1; 32],
                            &payload,
                        )?;
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(ServiceInvokeOutput::from(
                            bmux_plugin_sdk::service_contract::encode_response(b"done"),
                        ))
                    }
                },
            )
            .unwrap();
        for (hash, succeeds) in [([2; 32], false), ([1; 32], true)] {
            let pipeline = ServicePipelineRequest {
                inputs: BTreeMap::new(),
                steps: vec![bmux_ipc::ServicePipelineStep {
                    capability: "example.write".into(),
                    kind: bmux_ipc::InvokeServiceKind::Command,
                    interface_id: "example/v1".into(),
                    operation: "execute".into(),
                    payload: ServicePipelinePayload::Encoded {
                        payload: bmux_plugin_sdk::service_contract::encode(
                            "example/v1",
                            &hash,
                            b"request",
                        )
                        .unwrap(),
                    },
                }],
            };
            let outcome = execute_service_pipeline(
                &server.state,
                &server.shutdown_tx,
                local_id,
                Uuid::new_v4(),
                pipeline,
            )
            .await;
            assert_eq!(outcome.is_ok(), succeeds);
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(succeeds)
            );
            if let Ok(results) = outcome {
                assert_eq!(
                    bmux_plugin_sdk::service_contract::decode_response(&results[0].payload)
                        .unwrap(),
                    b"done"
                );
            }
        }
    }

    #[switchy_async::test]
    async fn checked_handler_admission_is_bound_to_registered_handler() {
        let endpoint =
            IpcEndpoint::unix_socket(std::env::temp_dir().join("bmux-contract-test.sock"));
        let server = BmuxServer::new(endpoint);
        let local_id = ClientId::new();
        let _origin = server
            .state
            .stream_provenance
            .record(local_id.0, None)
            .unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        server
            .register_service_handler(
                "example.read",
                bmux_ipc::InvokeServiceKind::Query,
                "state/v1",
                "*",
                move |_, _, _| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Ok(vec![]) }
                },
            )
            .unwrap();
        let route = ServiceRoute {
            capability: "example.read".into(),
            kind: bmux_ipc::InvokeServiceKind::Query,
            interface_id: "state/v1".into(),
            operation: "get".into(),
        };
        let payload =
            bmux_plugin_sdk::service_contract::encode("state/v1", &[7; 32], b"request").unwrap();
        let result = invoke_service_output(
            &server.state,
            &server.shutdown_tx,
            local_id,
            Uuid::new_v4(),
            route.clone(),
            payload.clone(),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let counted = Arc::clone(&calls);
        server
            .register_checked_service_handler_with_metadata(
                "example.read",
                bmux_ipc::InvokeServiceKind::Query,
                "state/v1",
                "*",
                move |_, _, _| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Ok(ServiceInvokeOutput::from(vec![])) }
                },
            )
            .unwrap();
        invoke_service_output(
            &server.state,
            &server.shutdown_tx,
            local_id,
            Uuid::new_v4(),
            route,
            payload,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct PipelineTemplateTarget {
        context_id: String,
        can_write: bool,
        cols: u16,
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn nonreading_socket_terminates_writer_and_releases_admission() {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::UnixSocket(path.clone());
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let peer = LocalIpcStream::connect(&endpoint).await.unwrap();
        let stream: ErasedIpcStream = listener.accept().await.unwrap().into();
        let (reader, writer) = stream.into_split();
        let (control_tx, control_rx) = mpsc::channel(16);
        let (_bulk_tx, bulk_rx) = mpsc::channel(16);
        let pool = Arc::new(switchy_async::sync::Semaphore::new(1));
        let permit = Arc::clone(&pool).try_acquire_owned().unwrap();
        // Large valid-sized frames exceed the socket buffer while the peer
        // deliberately performs no reads. Keep senders alive to exclude queue EOF.
        for _ in 0..16 {
            control_tx
                .try_send(vec![0; bmux_ipc::frame::MAX_FRAME_PAYLOAD_SIZE])
                .unwrap();
        }
        let task = switchy_async::task::spawn(async move {
            let (_running, mut shutdown) = watch::channel(false);
            write_queued_frames(
                writer,
                control_rx,
                bulk_rx,
                Duration::from_millis(50),
                &mut shutdown,
            )
            .await;
            drop(permit);
        });
        let _abort = AbortOnDrop(task.abort_handle());
        switchy_async::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(control_tx.is_closed());
        assert_eq!(pool.available_permits(), 1);
        drop((reader, peer, listener));
        assert!(
            path.exists(),
            "generic listener drop preserves endpoint ownership"
        );
        remove_private_socket(&path).unwrap(); // This isolated fixture owns the socket pathname.
    }

    /// Clients that do not read are cut off [`STOPPING_STALL`] after the server began to stop,
    /// however many they are and however much waits for them, also when that is queued later.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn nonreading_sockets_do_not_hold_back_the_stop() {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::UnixSocket(path.clone());
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let (stop, _) = watch::channel(false);
        let mut clients = Vec::new();
        for _ in 0..2 {
            let peer = LocalIpcStream::connect(&endpoint).await.unwrap();
            let stream: ErasedIpcStream = listener.accept().await.unwrap().into();
            let (reader, writer) = stream.into_split();
            let (control_tx, control_rx) = mpsc::channel(16);
            let (bulk_tx, bulk_rx) = mpsc::channel(16);
            let mut shutdown = stop.subscribe();
            let task = switchy_async::task::spawn(async move {
                let stall = Duration::from_mins(5);
                write_queued_frames(writer, control_rx, bulk_rx, stall, &mut shutdown).await;
            });
            clients.push((peer, reader, control_tx, bulk_tx, task));
        }
        let fill = |queue: &mpsc::BoundedSender<Vec<u8>>| {
            while queue
                .try_send(vec![0; bmux_ipc::frame::MAX_FRAME_PAYLOAD_SIZE])
                .is_ok()
            {}
        };
        fill(&clients[0].2);
        fill(&clients[0].3);
        switchy_async::time::sleep(STOPPING_STALL + Duration::from_millis(200)).await;
        assert!(!clients[0].2.is_closed(), "a running server keeps waiting");

        let stopped = switchy_time::instant_now();
        stop.send_replace(true);
        // The second one's frames come late: that starts no new second for it.
        switchy_async::time::sleep(STOPPING_STALL * 3 / 4).await;
        fill(&clients[1].2);
        for (.., task) in &mut clients {
            task.await.unwrap();
        }
        let took = stopped.elapsed();
        assert!(
            took >= STOPPING_STALL && took < STOPPING_STALL * 7 / 4,
            "cut off after {took:?}"
        );
        drop((clients, listener));
        remove_private_socket(&path).unwrap(); // This isolated fixture owns the socket pathname.
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn write_queued_frames_drains_control_ahead_of_bulk() {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::UnixSocket(path.clone());
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let mut peer = LocalIpcStream::connect(&endpoint).await.unwrap();
        let stream: ErasedIpcStream = listener.accept().await.unwrap().into();
        let (_reader, writer) = stream.into_split();
        let (control_tx, control_rx) = mpsc::channel(8);
        let (bulk_tx, bulk_rx) = mpsc::channel(8);

        // Pre-populate bulk frames first, then control frames, before the
        // writer begins draining. Biased selection must drain every control
        // frame before any bulk frame.
        for id in 100..104_u64 {
            let envelope = Envelope::new(id, EnvelopeKind::Event, Vec::new());
            bulk_tx
                .try_send(bmux_ipc::frame::encode_frame(&envelope).unwrap())
                .unwrap();
        }
        for id in 1..5_u64 {
            let envelope = Envelope::new(id, EnvelopeKind::Response, Vec::new());
            control_tx
                .try_send(bmux_ipc::frame::encode_frame(&envelope).unwrap())
                .unwrap();
        }
        // Drop both senders before spawning so the writer exits once both
        // channels have been completely drained.
        drop(control_tx);
        drop(bulk_tx);

        let writer_task = switchy_async::task::spawn(async move {
            let (_running, mut shutdown) = watch::channel(false);
            write_queued_frames(
                writer,
                control_rx,
                bulk_rx,
                Duration::from_secs(2),
                &mut shutdown,
            )
            .await;
        });
        let mut received = Vec::new();
        for _ in 0..8 {
            let envelope =
                switchy_async::time::timeout(Duration::from_secs(2), peer.recv_envelope())
                    .await
                    .expect("expected queued frame")
                    .unwrap();
            received.push((envelope.kind, envelope.request_id));
        }
        switchy_async::time::timeout(Duration::from_secs(2), writer_task)
            .await
            .expect("writer exits cleanly after both senders drop")
            .unwrap();
        assert_eq!(
            received,
            vec![
                (EnvelopeKind::Response, 1),
                (EnvelopeKind::Response, 2),
                (EnvelopeKind::Response, 3),
                (EnvelopeKind::Response, 4),
                (EnvelopeKind::Event, 100),
                (EnvelopeKind::Event, 101),
                (EnvelopeKind::Event, 102),
                (EnvelopeKind::Event, 103),
            ]
        );
        drop((peer, listener));
        remove_private_socket(&path).unwrap();
    }

    /// A long run of control frames lets a waiting bulk frame through after
    /// every [`CONTROL_FRAMES_PER_BULK_TURN`] of them, so streamed output is
    /// never starved by replies.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn write_queued_frames_gives_bulk_a_turn_in_a_long_control_run() {
        let path = private_socket_path();
        let endpoint = IpcEndpoint::UnixSocket(path.clone());
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let mut peer = LocalIpcStream::connect(&endpoint).await.unwrap();
        let stream: ErasedIpcStream = listener.accept().await.unwrap().into();
        let (_reader, writer) = stream.into_split();
        let control_count = CONTROL_FRAMES_PER_BULK_TURN * 2 + 2;
        let (control_tx, control_rx) = mpsc::channel(control_count);
        let (bulk_tx, bulk_rx) = mpsc::channel(4);
        for id in 100..102_u64 {
            let envelope = Envelope::new(id, EnvelopeKind::Event, Vec::new());
            bulk_tx
                .try_send(bmux_ipc::frame::encode_frame(&envelope).unwrap())
                .unwrap();
        }
        for id in 1..=u64::try_from(control_count).unwrap() {
            let envelope = Envelope::new(id, EnvelopeKind::Response, Vec::new());
            control_tx
                .try_send(bmux_ipc::frame::encode_frame(&envelope).unwrap())
                .unwrap();
        }
        drop(control_tx);
        drop(bulk_tx);
        let writer_task = switchy_async::task::spawn(async move {
            let (_running, mut shutdown) = watch::channel(false);
            write_queued_frames(
                writer,
                control_rx,
                bulk_rx,
                Duration::from_secs(2),
                &mut shutdown,
            )
            .await;
        });
        let mut received = Vec::new();
        for _ in 0..control_count + 2 {
            let envelope =
                switchy_async::time::timeout(Duration::from_secs(2), peer.recv_envelope())
                    .await
                    .expect("expected queued frame")
                    .unwrap();
            received.push(envelope.request_id);
        }
        writer_task.await.unwrap();
        let run = CONTROL_FRAMES_PER_BULK_TURN;
        let first_bulk = received.iter().position(|id| *id == 100).unwrap();
        let second_bulk = received.iter().position(|id| *id == 101).unwrap();
        assert_eq!(first_bulk, run, "{received:?}");
        assert_eq!(second_bulk, 2 * run + 1, "{received:?}");
        // Each lane keeps its own order.
        let control: Vec<u64> = received.iter().copied().filter(|id| *id < 100).collect();
        assert!(
            control.windows(2).all(|pair| pair[0] < pair[1]),
            "{received:?}"
        );
        drop((peer, listener));
        remove_private_socket(&path).unwrap();
    }

    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connection_lanes_express_runs_ahead_of_blocked_ordered_and_stays_ordered() {
        let mut lanes = ConnectionLanes::default();
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let (ordered_started_tx, ordered_started_rx) = oneshot::channel();
        let (release_ordered_tx, release_ordered_rx) = oneshot::channel();
        let (express1_started_tx, express1_started_rx) = oneshot::channel();
        let (release_express1_tx, release_express1_rx) = oneshot::channel();
        let (express2_done_tx, express2_done_rx) = oneshot::channel();

        // Spawn a slow general ordered task that blocks until released.
        {
            let events = Arc::clone(&events);
            lanes.spawn_ordered(async move {
                events.lock().unwrap().push("ordered-1-start");
                let _ = ordered_started_tx.send(());
                let _ = release_ordered_rx.await;
                events.lock().unwrap().push("ordered-1-end");
                Ok(())
            });
        }
        // Queue a second general ordered task behind the first.
        {
            let events = Arc::clone(&events);
            lanes.spawn_ordered(async move {
                events.lock().unwrap().push("ordered-2");
                Ok(())
            });
        }
        ordered_started_rx.await.unwrap();

        // Queue two express tasks while ordered-1 is still blocked.
        {
            let events = Arc::clone(&events);
            lanes.spawn_express_ordered(async move {
                events.lock().unwrap().push("express-1-start");
                let _ = express1_started_tx.send(());
                let _ = release_express1_rx.await;
                events.lock().unwrap().push("express-1-end");
                Ok(())
            });
        }
        {
            let events = Arc::clone(&events);
            lanes.spawn_express_ordered(async move {
                events.lock().unwrap().push("express-2");
                let _ = express2_done_tx.send(());
                Ok(())
            });
        }

        // express-1 must start immediately despite ordered-1 being blocked,
        // and express-2 must wait for express-1.
        switchy_async::time::timeout(Duration::from_secs(2), express1_started_rx)
            .await
            .expect("express-1 started")
            .unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec!["ordered-1-start", "express-1-start"]
        );

        // Releasing express-1 lets express-2 run and finish while ordered-1 is
        // still blocked.
        let _ = release_express1_tx.send(());
        switchy_async::time::timeout(Duration::from_secs(2), express2_done_rx)
            .await
            .expect("express-2 finished")
            .unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "ordered-1-start",
                "express-1-start",
                "express-1-end",
                "express-2"
            ]
        );

        // Release ordered-1 and verify drain waits for ordered-2 as well.
        let _ = release_ordered_tx.send(());
        lanes.drain().await.unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "ordered-1-start",
                "express-1-start",
                "express-1-end",
                "express-2",
                "ordered-1-end",
                "ordered-2",
            ]
        );
    }

    #[switchy_async::test]
    async fn cancelling_parent_aborts_owned_task_and_restores_admission() {
        let pool = Arc::new(switchy_async::sync::Semaphore::new(1));
        let permit = Arc::clone(&pool).try_acquire_owned().unwrap();
        let (ready_tx, ready_rx) = switchy_async::sync::oneshot::channel();
        let parent = switchy_async::task::spawn(async move {
            let child = switchy_async::task::spawn(async move {
                std::future::pending::<()>().await;
                drop(permit);
            });
            let _abort = AbortOnDrop(child.abort_handle());
            ready_tx.send(child).unwrap();
            std::future::pending::<()>().await;
        });
        let child = ready_rx.await.unwrap();
        assert_eq!(pool.available_permits(), 0);
        parent.abort();
        assert!(parent.await.unwrap_err().is_cancelled());
        assert!(
            switchy_async::time::timeout(std::time::Duration::from_secs(1), child)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
        assert_eq!(pool.available_permits(), 1);
    }

    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn transport_admission_remains_charged_until_writer_finishes() {
        let pool = Arc::new(switchy_async::sync::Semaphore::new(1));
        let handler = Arc::new(ConnectionSlot::try_acquire(&pool).unwrap());
        let writer = Arc::clone(&handler);
        let task = switchy_async::task::spawn(async move {
            std::future::pending::<()>().await;
            drop(writer);
        });
        drop(handler);
        assert!(Arc::clone(&pool).try_acquire_owned().is_err());
        finish_writer(task, std::time::Duration::from_millis(1)).await;
        assert!(Arc::clone(&pool).try_acquire_owned().is_ok());
    }

    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn stalled_writer_is_aborted_and_releases_owned_frames() {
        let owned = Arc::new(vec![0_u8; 1024]);
        let weak = Arc::downgrade(&owned);
        let task = switchy_async::task::spawn(async move {
            std::future::pending::<()>().await;
            drop(owned);
        });
        finish_writer(task, std::time::Duration::from_millis(1)).await;
        assert!(weak.upgrade().is_none());
    }

    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn response_queue_waits_for_slow_consumer_and_preserves_burst_order() {
        let (tx, mut rx) = mpsc::channel(16);
        let (_shutdown_tx, mut shutdown) = watch::channel(false);
        let response = Response::Err(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message: "test".to_string(),
        });
        for request_id in 0..16 {
            send_response_via_channel(
                &tx,
                request_id,
                &response,
                &mut shutdown,
                Duration::from_secs(1),
                None,
            )
            .await
            .unwrap();
        }
        let pending = send_response_via_channel(
            &tx,
            16,
            &response,
            &mut shutdown,
            Duration::from_secs(1),
            None,
        );
        switchy_async::pin!(pending);
        // Poll the send while full; it must wait rather than disconnect.
        assert!(
            switchy_async::time::timeout(Duration::from_millis(10), &mut pending)
                .await
                .is_err()
        );
        let first = rx.recv().await.unwrap();
        assert_eq!(
            bmux_ipc::frame::decode_frame_exact(&first)
                .unwrap()
                .request_id,
            0
        );
        pending.await.unwrap();
        for request_id in 1..17 {
            let frame = rx.recv().await.unwrap();
            assert_eq!(
                bmux_ipc::frame::decode_frame_exact(&frame)
                    .unwrap()
                    .request_id,
                request_id
            );
        }
    }

    #[cfg(not(feature = "simulator"))]
    #[switchy_async::test]
    async fn response_queue_deadline_cancellation_and_closure_are_distinct() {
        let (tx, mut rx) = mpsc::channel(1);
        let (shutdown_tx, mut shutdown) = watch::channel(false);
        let response = Response::Err(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message: "test".to_string(),
        });
        send_response_via_channel(
            &tx,
            1,
            &response,
            &mut shutdown,
            Duration::from_secs(1),
            None,
        )
        .await
        .unwrap();
        let error = send_response_via_channel(
            &tx,
            2,
            &response,
            &mut shutdown,
            Duration::from_millis(1),
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("capacity deadline exceeded"));
        assert_eq!(rx.len(), 1, "timed out response must not be enqueued");
        shutdown_tx.send(true).unwrap();
        let error = send_response_via_channel(
            &tx,
            3,
            &response,
            &mut shutdown,
            Duration::from_secs(1),
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(rx.len(), 1);
        rx.recv().await.unwrap();
        let error = send_response_via_channel(
            &tx,
            4,
            &response,
            &mut shutdown,
            Duration::from_secs(1),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("cancelled"),
            "shutdown wins even with available capacity"
        );
        shutdown_tx.send(false).unwrap();
        drop(rx);
        let error = send_response_via_channel(
            &tx,
            5,
            &response,
            &mut shutdown,
            Duration::from_secs(1),
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("queue closed"));
    }

    #[test]
    fn pipeline_json_template_field_order_encodes_struct_payload() {
        let payload = ServicePipelinePayload::JsonTemplate {
            value: serde_json::json!({
                "context_id": { "$metadata": "0:context_id" },
                "can_write": true,
                "cols": { "$input": "cols" },
            }),
            field_order: Some(vec![
                "context_id".to_string(),
                "can_write".to_string(),
                "cols".to_string(),
            ]),
        };
        let inputs = BTreeMap::from([("cols".to_string(), serde_json::json!(120))]);
        let metadata = vec![BTreeMap::from([(
            "context_id".to_string(),
            serde_json::json!("ctx-1"),
        )])];

        let encoded = resolve_pipeline_payload(&payload, &inputs, &metadata)
            .expect("pipeline template should encode");
        let decoded: PipelineTemplateTarget = bmux_codec::from_positional_bytes(&encoded)
            .expect("payload should decode as target struct");

        assert_eq!(
            decoded,
            PipelineTemplateTarget {
                context_id: "ctx-1".to_string(),
                can_write: true,
                cols: 120,
            }
        );
    }

    #[test]
    fn pipeline_json_template_expansion_is_bounded() {
        let input = serde_json::Value::String("x".repeat(1 << 20));
        let inputs = BTreeMap::from([("big".to_string(), input)]);
        let references = vec![serde_json::json!({ "$input": "big" }); 64];
        let payload = ServicePipelinePayload::JsonTemplate {
            value: serde_json::Value::Array(references),
            field_order: None,
        };
        let error = resolve_pipeline_payload(&payload, &inputs, &[])
            .expect_err("a template expanding past the budget must fail");
        assert!(error.to_string().contains("expands beyond"), "{error}");

        // A few references to a modest input still resolve.
        let few = ServicePipelinePayload::JsonTemplate {
            value: serde_json::json!([{ "$input": "big" }, { "$input": "big" }]),
            field_order: None,
        };
        resolve_pipeline_payload(&few, &inputs, &[]).expect("within budget");
    }

    #[test]
    fn lag_recovery_control_catalog_event_forces_full_resync() {
        let event = control_catalog_full_resync_event();

        let Event::PluginBusEvent { kind, payload } = event else {
            panic!("expected plugin-bus control catalog event");
        };
        assert_eq!(kind, "bmux.control_catalog/control-catalog-events");
        assert_eq!(
            String::from_utf8(payload).expect("valid json"),
            r#"{"changed":{"full_resync":true,"revision":0,"scopes":["sessions","contexts","bindings"]}}"#,
        );
    }

    #[test]
    fn service_invocation_error_code_finds_typed_failures_behind_context() {
        use bmux_plugin_sdk::PluginError;
        let code =
            |error: bmux_error::Error| service_invocation_error_code(&error.context("invoking"));
        assert_eq!(
            code(bmux_error::Error::new(ServiceCompatibilityError(
                "old provider"
            ))),
            ErrorCode::ServiceIncompatible
        );
        assert_eq!(
            code(bmux_error::Error::new(PluginError::ServiceProtocol {
                details: String::new(),
            })),
            ErrorCode::ServiceIncompatible
        );
        assert_eq!(
            code(bmux_error::Error::new(PluginError::HostTimeout {
                details: String::new(),
            })),
            ErrorCode::Timeout
        );
        assert_eq!(
            code(bmux_error::Error::new(PluginError::HostUnavailable {
                details: String::new(),
            })),
            ErrorCode::Unavailable
        );
        assert_eq!(code(bmux_error::err!("plain")), ErrorCode::Internal);
    }

    #[test]
    fn frame_too_large_is_found_anywhere_in_the_chain() {
        let too_large = || {
            IpcTransportError::FrameEncode(bmux_ipc::frame::FrameEncodeError::PayloadTooLarge {
                actual: 2,
                max: 1,
            })
        };
        assert!(is_frame_too_large_error(&bmux_error::Error::new(
            too_large()
        )));
        assert!(is_frame_too_large_error(
            &bmux_error::Error::new(too_large()).context("sending reply")
        ));
        assert!(!is_frame_too_large_error(&bmux_error::err!("other")));
    }
    #[cfg(not(feature = "simulator"))]
    #[test]
    fn an_invalid_configuration_is_refused_not_replaced_by_defaults() {
        let root = switchy_fs::tempdir().expect("tempdir");
        let paths = ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        assert!(BmuxServer::from_config_paths(&paths).is_ok());
        std::fs::create_dir_all(&paths.config_dir).expect("config directory");
        std::fs::write(paths.config_file(), "[plugins]\ndisabled = \"x\"\n").expect("config");
        let error = BmuxServer::from_config_paths(&paths)
            .err()
            .expect("an invalid configuration is refused");
        assert!(format!("{error:#}").contains("bmux.toml"), "{error:#}");
    }
}
