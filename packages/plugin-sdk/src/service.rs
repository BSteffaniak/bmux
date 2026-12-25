use crate::{CapabilityId, HostScope, InterfaceId, PluginError, PluginInvocationId, Result};
use bmux_perf_telemetry::{PhaseChannel, PhasePayload, emit as emit_phase_timing};
pub use bmux_plugin_runtime::PluginConcurrencyConfig;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::task::{Context, Poll};
use switchy_thread::sync::{Arc, Mutex};
use switchy_time::Instant;

pub const SERVICE_STREAM_MAGIC_V1: &[u8] = b"BMUXSTR1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceKind {
    Query,
    Command,
    Event,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PluginService {
    pub capability: HostScope,
    pub kind: ServiceKind,
    pub interface_id: String,
    #[serde(default)]
    pub concurrency: Option<PluginConcurrencyConfig>,
    /// Query operations the provider's BPDL contract marks `@reentrant`.
    ///
    /// Only meaningful for [`ServiceKind::Query`] services. Empty (the
    /// default, and omitted from serialized manifests) keeps the host's
    /// same-instance callback re-entry rejection for every operation.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub reentrant_operations: BTreeSet<String>,
    /// Interface-wide BPDL `@access` class. `None` means undeclared, which
    /// admitted (remote) streams may never reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<crate::RouteAccess>,
    /// Per-operation BPDL `@access` overrides of [`Self::access`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub operation_access: BTreeMap<String, crate::RouteAccess>,
}

/// BPDL-generated descriptor for an interface-level service endpoint.
///
/// Unlike [`PluginService`], this is cheap to expose from generated Rust
/// bindings because every field is a typed static identifier. Hosts convert it
/// into a [`PluginService`] when building a plugin declaration.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServiceInterfaceDescriptor {
    pub capability: CapabilityId,
    pub kind: ServiceKind,
    pub interface_id: InterfaceId,
    /// Canonical interface SHA-256 identity (32 bytes); empty means unavailable evidence.
    pub contract: &'static [u8],
    /// BPDL `@reentrant` query operations of this interface.
    pub reentrant_operations: &'static [&'static str],
    /// Interface-wide BPDL `@access` class, if declared.
    pub access: Option<crate::RouteAccess>,
    /// Per-operation BPDL `@access` overrides.
    pub operation_access: &'static [(&'static str, crate::RouteAccess)],
}

/// Type-level plugin contract exported by BPDL-generated API crates.
///
/// Generated author bindings and checked dispatch helpers look up contract
/// evidence through this type, so providers do not manually list BPDL services
/// in manifests or plugin impls.
pub trait PluginContract {
    /// Exact modeled interfaces and generated evidence, separate from routing aliases.
    #[must_use]
    fn service_contract_descriptors()
    -> &'static [crate::typed_dispatch::ModeledServiceContractDescriptor] {
        &[]
    }
    /// Resolve one interface against this actual provider's generated contract.
    /// Unknown interfaces have no evidence and must not dispatch checked calls.
    #[must_use]
    fn service_contract_for(_interface_id: &str) -> Option<&'static [u8]> {
        None
    }

    /// Return service declarations generated from the plugin contract.
    ///
    /// # Errors
    ///
    /// Returns if any generated capability cannot be represented as a host scope.
    fn service_declarations() -> Result<Vec<PluginService>>;
}

/// Explicit marker for plugins that do not have a BPDL contract.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPluginContract;

impl PluginContract for NoPluginContract {
    fn service_declarations() -> Result<Vec<PluginService>> {
        Ok(Vec::new())
    }
}

impl ServiceInterfaceDescriptor {
    /// Convert this generated descriptor into a manifest-compatible service
    /// declaration.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::InvalidCapabilityId`] if the generated capability
    /// cannot be represented as a host scope. This should only happen for
    /// invalid BPDL input or hand-written descriptors.
    pub fn to_plugin_service(&self) -> Result<PluginService> {
        Ok(PluginService {
            capability: HostScope::new(self.capability.as_str())?,
            kind: self.kind,
            interface_id: self.interface_id.as_str().to_string(),
            concurrency: None,
            reentrant_operations: self
                .reentrant_operations
                .iter()
                .map(|operation| (*operation).to_string())
                .collect(),
            access: self.access,
            operation_access: self
                .operation_access
                .iter()
                .map(|(operation, access)| ((*operation).to_string(), *access))
                .collect(),
        })
    }
}

impl PluginService {
    /// Validate that this service definition has a non-empty interface ID.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::InvalidServiceInterfaceId`] if the interface ID
    /// is empty or contains only whitespace.
    pub fn validate(&self, plugin_id: &str) -> Result<()> {
        if self.interface_id.trim().is_empty() {
            return Err(PluginError::InvalidServiceInterfaceId {
                plugin_id: plugin_id.to_string(),
                capability: self.capability.as_str().to_string(),
                kind: self.kind,
            });
        }
        if !self.reentrant_operations.is_empty() && self.kind != ServiceKind::Query {
            return Err(PluginError::InvalidReentrantService {
                plugin_id: plugin_id.to_string(),
                interface_id: self.interface_id.clone(),
                kind: self.kind,
            });
        }
        Ok(())
    }

    /// Whether `other` declares the same routed endpoint, ignoring metadata
    /// such as concurrency overrides and the reentrant operation set.
    #[must_use]
    pub fn same_endpoint(&self, other: &Self) -> bool {
        self.capability == other.capability
            && self.kind == other.kind
            && self.interface_id == other.interface_id
    }

    /// Whether this declaration admits same-instance re-entry for `operation`.
    ///
    /// Only query services can be re-entrant; the operation must be listed in
    /// the BPDL-generated reentrant set.
    #[must_use]
    pub fn is_reentrant_query(&self, operation: &str) -> bool {
        self.kind == ServiceKind::Query && self.reentrant_operations.contains(operation)
    }

    /// The declared access class of `operation`: its BPDL override, else the
    /// interface class. `None` means undeclared.
    #[must_use]
    pub fn access_for(&self, operation: &str) -> Option<crate::RouteAccess> {
        self.operation_access
            .get(operation)
            .copied()
            .or(self.access)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderId {
    Plugin(String),
    Host,
}

impl ProviderId {
    #[must_use]
    pub const fn display_name(&self) -> &str {
        match self {
            Self::Plugin(plugin_id) => plugin_id.as_str(),
            Self::Host => "host",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredService {
    pub capability: HostScope,
    pub kind: ServiceKind,
    pub interface_id: String,
    pub provider: ProviderId,
}

impl RegisteredService {
    #[must_use]
    pub fn key(&self) -> (HostScope, ServiceKind, String) {
        (
            self.capability.clone(),
            self.kind,
            self.interface_id.clone(),
        )
    }
}

pub const CURRENT_SERVICE_PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ServiceProtocolVersion(pub u16);

impl ServiceProtocolVersion {
    #[must_use]
    pub const fn current() -> Self {
        Self(CURRENT_SERVICE_PROTOCOL_VERSION)
    }
}

impl Default for ServiceProtocolVersion {
    fn default() -> Self {
        Self::current()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceEnvelopeKind {
    Request,
    Response,
    Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEnvelope {
    pub version: ServiceProtocolVersion,
    #[serde(default)]
    pub invocation_id: PluginInvocationId,
    pub request_id: u64,
    pub kind: ServiceEnvelopeKind,
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub payload: Vec<u8>,
}

impl ServiceEnvelope {
    #[must_use]
    pub fn new(request_id: u64, kind: ServiceEnvelopeKind, payload: Vec<u8>) -> Self {
        Self::with_invocation_id(PluginInvocationId::new(), request_id, kind, payload)
    }

    #[must_use]
    pub const fn with_invocation_id(
        invocation_id: PluginInvocationId,
        request_id: u64,
        kind: ServiceEnvelopeKind,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            version: ServiceProtocolVersion::current(),
            invocation_id,
            request_id,
            kind,
            payload,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRequest {
    pub caller_plugin_id: String,
    pub service: RegisteredService,
    pub operation: String,
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceError {
    pub code: String,
    pub message: String,
}

impl ServiceError {
    /// Code of a provider that stopped waiting at its caller's deadline
    /// ([`crate::PluginCancellationToken::deadline`]). The work it waited on
    /// may still complete, so callers must not replay it blindly.
    pub const DEADLINE_EXCEEDED: &'static str = "deadline_exceeded";

    /// Whether the provider stopped at its caller's deadline.
    #[must_use]
    pub fn is_deadline_exceeded(&self) -> bool {
        self.code == Self::DEADLINE_EXCEEDED
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceResponse {
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub payload: Vec<u8>,
    pub error: Option<ServiceError>,
}

/// Typed-stable service event frame emitted during a streaming invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEvent {
    pub invocation_id: PluginInvocationId,
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub payload: Vec<u8>,
}

/// Sink for request-scoped service event frames.
///
/// A stream flows under its consumer's credit window: a producer awaits
/// [`Self::poll_ready`] before each [`Self::emit_event`], and a sink that
/// queues frames for a slower consumer stays `Pending` while its window is
/// full, waking the producer when credit returns (or with an error when the
/// stream ends). A sink that handles each frame before `emit_event` returns
/// keeps the default: always ready. Either way nothing is queued without a
/// bound, and nothing is dropped.
pub trait ServiceEventSink: Send + Sync {
    /// Whether the next frame may be emitted: `Ready(Ok)` once the consumer
    /// holds credit for it, `Pending` (waking `cx` later) while it does
    /// not, `Ready(Err)` once the stream can take no more frames.
    ///
    /// # Errors
    ///
    /// Returns the error that ended the stream (a consumer that went away,
    /// a cancelled invocation).
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let _ = cx;
        Poll::Ready(Ok(()))
    }

    /// Emit one event frame for the current service invocation.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::ServiceProtocol`] when the host cannot accept the event.
    fn emit_event(&self, event: ServiceEvent) -> Result<()>;
}

/// Shared service event sink handle.
#[derive(Clone)]
pub struct ServiceEventSinkHandle(Arc<dyn ServiceEventSink>);

impl ServiceEventSinkHandle {
    #[must_use]
    pub fn new<S: ServiceEventSink + 'static>(sink: S) -> Self {
        Self(Arc::new(sink))
    }

    #[must_use]
    pub fn from_arc(sink: Arc<dyn ServiceEventSink>) -> Self {
        Self(sink)
    }

    #[must_use]
    pub fn noop() -> Self {
        Self::new(NoopServiceEventSink)
    }

    /// Whether the next frame may be emitted ([`ServiceEventSink::poll_ready`]).
    ///
    /// # Errors
    ///
    /// Returns the error that ended the stream.
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.0.poll_ready(cx)
    }

    /// Wait until the next frame may be emitted.
    ///
    /// # Errors
    ///
    /// Returns the error that ended the stream.
    pub async fn ready(&self) -> Result<()> {
        std::future::poll_fn(|cx| self.poll_ready(cx)).await
    }

    /// Emit one event frame for the current service invocation.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::ServiceProtocol`] when the host cannot accept the event.
    pub fn emit_event(&self, event: ServiceEvent) -> Result<()> {
        self.0.emit_event(event)
    }
}

impl std::fmt::Debug for ServiceEventSinkHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceEventSinkHandle")
            .finish_non_exhaustive()
    }
}

/// No-op service event sink used by non-streaming fallback paths.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopServiceEventSink;

impl ServiceEventSink for NoopServiceEventSink {
    fn emit_event(&self, _event: ServiceEvent) -> Result<()> {
        Ok(())
    }
}

/// Whether a typed sink may take its next event (see [`TypedServiceEventSink::with_credit`]).
type Readiness = dyn Fn(&mut Context<'_>) -> Poll<Result<()>> + Send + Sync;

/// A typed, fallible sink shared by direct and portable streaming calls.
///
/// A provider awaits [`Self::emit`], which waits for the consumer's credit
/// window and then delivers: a slow consumer suspends the provider rather
/// than failing it, and memory stays within the window. Delivery itself is
/// synchronous: an error ends the stream. Implementations must not silently
/// drop events or queue without a bound. The callback owns application
/// effects; the SDK owns no domain state.
pub struct TypedServiceEventSink<E> {
    deliver: Arc<dyn Fn(E) -> Result<()> + Send + Sync>,
    ready: Option<Arc<Readiness>>,
}

impl<E> Clone for TypedServiceEventSink<E> {
    fn clone(&self) -> Self {
        Self {
            deliver: self.deliver.clone(),
            ready: self.ready.clone(),
        }
    }
}

impl<E> TypedServiceEventSink<E> {
    /// A sink that handles each event as it is delivered: always ready.
    #[must_use]
    pub fn new(deliver: impl Fn(E) -> Result<()> + Send + Sync + 'static) -> Self {
        Self {
            deliver: Arc::new(deliver),
            ready: None,
        }
    }

    /// A sink with a credit window: `ready` says whether the next event may
    /// be delivered (`Pending` registers the waker to wake when it may),
    /// and `deliver` then takes it. A queueing consumer bounds its queue
    /// this way.
    #[must_use]
    pub fn with_credit(
        deliver: impl Fn(E) -> Result<()> + Send + Sync + 'static,
        ready: impl Fn(&mut Context<'_>) -> Poll<Result<()>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            deliver: Arc::new(deliver),
            ready: Some(Arc::new(ready)),
        }
    }

    /// Whether the next event may be delivered now.
    ///
    /// # Errors
    /// Returns the error that ended the stream.
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.ready
            .as_ref()
            .map_or(Poll::Ready(Ok(())), |ready| ready(cx))
    }

    /// Deliver one event once the consumer holds credit for it, suspending
    /// while it does not; propagates consumer rejection to the producer.
    ///
    /// # Errors
    /// Returns the consumer's delivery error, or the error that ended the
    /// stream (cancellation, a consumer that went away) while waiting.
    pub async fn emit(&self, event: E) -> Result<()> {
        std::future::poll_fn(|cx| self.poll_ready(cx)).await?;
        (self.deliver)(event)
    }

    /// Deliver one event now, without waiting for credit: the synchronous
    /// hand-off a consumer's own adapters use once their caller waited.
    ///
    /// # Errors
    /// Returns the consumer's delivery or refusal error.
    pub fn try_emit(&self, event: E) -> Result<()> {
        (self.deliver)(event)
    }
}

/// Request-scoped portable event output and live cancellation.
///
/// Constructed by the host for an admitted invocation, not decoded from plugin
/// payloads. Transport adapters must retain caller/deadline authority separately.
#[derive(Clone, Debug)]
pub struct ServiceStreamContext {
    pub invocation_id: PluginInvocationId,
    pub cancellation: crate::ServiceCancellation,
    pub events: ServiceEventSinkHandle,
}

impl ServiceStreamContext {
    /// Close event admission on terminal return or future drop, and remember any
    /// delivery failure even when a provider incorrectly ignores `emit` errors.
    #[must_use]
    pub fn scoped(self) -> (Self, ServiceStreamCompletion) {
        let state = Arc::new(ServiceStreamState::default());
        let events = ServiceEventSinkHandle::new(ScopedServiceEventSink {
            context: self.clone(),
            state: state.clone(),
        });
        (Self { events, ..self }, ServiceStreamCompletion { state })
    }

    /// Bind typed provider events to this invocation and its live
    /// cancellation: [`TypedServiceEventSink::emit`] waits on the consumer's
    /// credit window, and cancellation ends that wait.
    #[must_use]
    pub fn typed_sink<E: Serialize + 'static>(&self) -> TypedServiceEventSink<E> {
        let ready = {
            let context = self.clone();
            let waiter = self.cancellation.waiter();
            move |cx: &mut Context<'_>| {
                let cancelled = || {
                    Poll::Ready(Err(PluginError::ServiceProtocol {
                        details: "service stream cancelled".to_string(),
                    }))
                };
                if context.cancellation.is_cancelled() {
                    return cancelled();
                }
                match context.events.poll_ready(cx) {
                    // Cancellation wakes the wait too (and is checked again
                    // as it registers, so it is never missed).
                    Poll::Pending if waiter.poll_cancelled(cx).is_ready() => cancelled(),
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Err(error)) => {
                        context.cancellation.cancel();
                        Poll::Ready(Err(error))
                    }
                    Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
                }
            }
        };
        let context = self.clone();
        TypedServiceEventSink::with_credit(
            move |event| {
                if context.cancellation.is_cancelled() {
                    return Err(PluginError::ServiceProtocol {
                        details: "service stream cancelled".to_string(),
                    });
                }
                let result = encode_service_message(&event).and_then(|payload| {
                    context.events.emit_event(ServiceEvent {
                        invocation_id: context.invocation_id.clone(),
                        payload,
                    })
                });
                if result.is_err() {
                    context.cancellation.cancel();
                }
                result
            },
            ready,
        )
    }
}

#[derive(Default)]
struct ServiceStreamState {
    gate: Mutex<()>,
    closed: switchy_thread::sync::atomic::AtomicBool,
    failed: switchy_thread::sync::atomic::AtomicBool,
}

/// Invocation terminal guard. Dropping a cancelled future closes retained sinks.
pub struct ServiceStreamCompletion {
    state: Arc<ServiceStreamState>,
}

impl ServiceStreamCompletion {
    /// Close admission and reject a terminal success after failed event delivery.
    ///
    /// Events refused because the invocation was cancelled are not failures: the provider's
    /// response still stands, and the caller decides what a cancelled call returns.
    ///
    /// # Errors
    /// Returns an explicit stream failure on rejected events or poisoned state.
    pub fn finish(self) -> Result<()> {
        use switchy_thread::sync::atomic::Ordering;
        let _gate = self.state.gate.lock().map_err(|_| stream_failure())?;
        self.state.closed.store(true, Ordering::Release);
        if self.state.failed.load(Ordering::Acquire) {
            return Err(stream_failure());
        }
        Ok(())
    }
}

impl Drop for ServiceStreamCompletion {
    fn drop(&mut self) {
        self.state
            .closed
            .store(true, switchy_thread::sync::atomic::Ordering::Release);
    }
}

struct ScopedServiceEventSink {
    context: ServiceStreamContext,
    state: Arc<ServiceStreamState>,
}

fn stream_failure() -> PluginError {
    PluginError::ServiceProtocol {
        details: "service stream closed or event delivery failed".to_string(),
    }
}

impl ScopedServiceEventSink {
    /// Remember a failed delivery, so a provider ignoring `error` cannot report success.
    ///
    /// A cancelled invocation lost nothing its consumer still waits for: cancellation refuses
    /// events wherever it is noticed first, here, further down the chain or in the typed
    /// sink, and never costs the provider its terminal response (such as a stopped turn's
    /// final usage).
    fn refused(&self, error: PluginError) -> PluginError {
        if !matches!(error, PluginError::InvocationCancelled)
            && !self.context.cancellation.is_cancelled()
        {
            self.state
                .failed
                .store(true, switchy_thread::sync::atomic::Ordering::Release);
        }
        error
    }

    /// Whether the stream still takes events.
    fn admit(&self) -> Result<()> {
        use switchy_thread::sync::atomic::Ordering;
        if self.state.closed.load(Ordering::Acquire) || self.state.failed.load(Ordering::Acquire) {
            return Err(self.refused(stream_failure()));
        }
        if self.context.cancellation.is_cancelled() {
            return Err(PluginError::InvocationCancelled);
        }
        Ok(())
    }
}

impl ServiceEventSink for ScopedServiceEventSink {
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.admit()?;
        self.context
            .events
            .poll_ready(cx)
            .map_err(|error| self.refused(error))
    }

    fn emit_event(&self, event: ServiceEvent) -> Result<()> {
        // No queue, no waiting on another producer, and no recursive callback
        // deadlock. Concurrent producer contention is explicit backpressure.
        let Ok(_gate) = self.state.gate.try_lock() else {
            return Err(self.refused(stream_failure()));
        };
        if event.invocation_id != self.context.invocation_id
            || event.payload.len() > SERVICE_STREAM_MAX_FRAME_BYTES
        {
            return Err(self.refused(stream_failure()));
        }
        self.admit()?;
        self.context
            .events
            .emit_event(event)
            .map_err(|error| self.refused(error))
    }
}

/// Bounded in-memory event sink for host streaming dispatch.
#[derive(Debug, Clone)]
pub struct BoundedServiceEventSink {
    capacity: usize,
    events: Arc<Mutex<Vec<ServiceEvent>>>,
}

impl BoundedServiceEventSink {
    /// Create a bounded sink that accepts at most `capacity` events.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Drain accepted events in emission order.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::ServiceProtocol`] if the internal event queue lock is poisoned.
    pub fn drain(&self) -> Result<Vec<ServiceEvent>> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| PluginError::ServiceProtocol {
                details: "service event queue lock poisoned".to_string(),
            })?;
        Ok(std::mem::take(&mut *events))
    }
}

impl ServiceEventSink for BoundedServiceEventSink {
    fn emit_event(&self, event: ServiceEvent) -> Result<()> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| PluginError::ServiceProtocol {
                details: "service event queue lock poisoned".to_string(),
            })?;
        if events.len() >= self.capacity {
            return Err(PluginError::ServiceProtocol {
                details: format!(
                    "service event queue overflow: capacity {} exceeded",
                    self.capacity
                ),
            });
        }
        events.push(event);
        drop(events);
        Ok(())
    }
}

impl ServiceResponse {
    #[must_use]
    pub const fn ok(payload: Vec<u8>) -> Self {
        Self {
            payload,
            error: None,
        }
    }

    #[must_use]
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            payload: Vec::new(),
            error: Some(ServiceError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }

    /// The provider stopped waiting at its caller's deadline; hosts report
    /// it as a timeout, not as a failure of the request.
    #[must_use]
    pub fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self::error(ServiceError::DEADLINE_EXCEEDED, message)
    }
}

/// Serialize a service message using canonical typed-stable `bmux_codec` bytes.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if serialization fails.
pub fn encode_service_message<T>(message: &T) -> Result<Vec<u8>>
where
    T: Serialize,
{
    let timing_enabled = PhaseChannel::Service.enabled();
    let started_at = timing_enabled.then(Instant::now);
    let result = bmux_codec::to_typed_vec(message).map_err(|error| PluginError::ServiceProtocol {
        details: error.to_string(),
    });
    if let Some(started_at) = started_at {
        emit_service_codec_timing::<T>("typed_service.message_encode", started_at, &result);
    }
    result
}

/// Deserialize a service message from canonical typed-stable `bmux_codec` bytes.
///
/// A typed-stable decode failure is final: there is no fallback to another
/// encoding, so a payload a type refuses (a `@strict` record's unknown field,
/// a missing required field) can never be accepted some other way.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if deserialization fails.
pub fn decode_service_message<T>(payload: &[u8]) -> Result<T>
where
    T: DeserializeOwned,
{
    let timing_enabled = PhaseChannel::Service.enabled();
    let started_at = timing_enabled.then(Instant::now);
    let result =
        bmux_codec::from_typed_bytes(payload).map_err(|error| PluginError::ServiceProtocol {
            details: format!("typed-stable decode failed: {error}"),
        });
    if let Some(started_at) = started_at {
        let total_us = started_at.elapsed().as_micros();
        let payload = PhasePayload::new("typed_service.message_decode")
            .field("type_name", std::any::type_name::<T>())
            .field("input_bytes", payload.len())
            .field("ok", result.is_ok())
            .field("total_us", total_us)
            .finish();
        emit_phase_timing(PhaseChannel::Service, &payload);
    }
    result
}

fn emit_service_codec_timing<T>(phase: &str, started_at: Instant, result: &Result<Vec<u8>>)
where
    T: ?Sized,
{
    let total_us = started_at.elapsed().as_micros();
    let output_bytes = result.as_ref().map_or(0, Vec::len);
    let payload = PhasePayload::new(phase)
        .field("type_name", std::any::type_name::<T>())
        .field("output_bytes", output_bytes)
        .field("ok", result.is_ok())
        .field("total_us", total_us)
        .finish();
    emit_phase_timing(PhaseChannel::Service, &payload);
}

/// Encode a typed message into a service envelope with the given request ID and kind.
///
/// Serializes both the inner message and the outer envelope using the binary codec.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if serialization of the message
/// or the envelope fails.
pub fn encode_service_envelope<T>(
    request_id: u64,
    kind: ServiceEnvelopeKind,
    message: &T,
) -> Result<Vec<u8>>
where
    T: Serialize,
{
    encode_service_envelope_with_invocation_id(PluginInvocationId::new(), request_id, kind, message)
}

/// Encode a typed message into a service envelope with an explicit invocation ID.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if serialization of the message
/// or the envelope fails.
pub fn encode_service_envelope_with_invocation_id<T>(
    invocation_id: PluginInvocationId,
    request_id: u64,
    kind: ServiceEnvelopeKind,
    message: &T,
) -> Result<Vec<u8>>
where
    T: Serialize,
{
    encode_service_message(&ServiceEnvelope::with_invocation_id(
        invocation_id,
        request_id,
        kind,
        encode_service_message(message)?,
    ))
}

/// Decode a service envelope and extract the typed payload.
///
/// Validates the protocol version and envelope kind before deserializing
/// the inner payload.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if the envelope cannot be
/// deserialized, the protocol version is unsupported, the envelope kind
/// does not match `expected_kind`, or the inner payload fails to deserialize.
pub fn decode_service_envelope<T>(
    payload: &[u8],
    expected_kind: ServiceEnvelopeKind,
) -> Result<(u64, T)>
where
    T: DeserializeOwned,
{
    let (_invocation_id, request_id, message) =
        decode_service_envelope_with_invocation_id(payload, expected_kind)?;
    Ok((request_id, message))
}

/// Decode a service envelope and extract its invocation ID and typed payload.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if the envelope cannot be
/// deserialized, the protocol version is unsupported, the envelope kind
/// does not match `expected_kind`, or the inner payload fails to deserialize.
pub fn decode_service_envelope_with_invocation_id<T>(
    payload: &[u8],
    expected_kind: ServiceEnvelopeKind,
) -> Result<(PluginInvocationId, u64, T)>
where
    T: DeserializeOwned,
{
    let envelope = decode_service_message::<ServiceEnvelope>(payload)?;
    if envelope.version != ServiceProtocolVersion::current() {
        return Err(PluginError::ServiceProtocol {
            details: format!(
                "unsupported service protocol version {}; expected {}",
                envelope.version.0,
                ServiceProtocolVersion::current().0,
            ),
        });
    }
    if envelope.kind != expected_kind {
        return Err(PluginError::ServiceProtocol {
            details: format!(
                "unexpected service envelope kind {:?}; expected {:?}",
                envelope.kind, expected_kind,
            ),
        });
    }
    Ok((
        envelope.invocation_id,
        envelope.request_id,
        decode_service_message::<T>(&envelope.payload)?,
    ))
}

/// Encode service stream frames as versioned length-prefixed typed-stable envelopes.
///
/// The stream format is `BMUXSTR1` followed by repeated `u32` big-endian frame
/// lengths and typed-stable [`ServiceEnvelope`] bytes. Each event frame uses
/// [`ServiceEnvelopeKind::Event`]; exactly one final frame should use
/// [`ServiceEnvelopeKind::Response`].
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] if any envelope cannot be encoded or
/// a frame exceeds `u32::MAX` bytes.
pub fn encode_service_stream_envelopes(envelopes: &[ServiceEnvelope]) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    output.extend_from_slice(SERVICE_STREAM_MAGIC_V1);
    for envelope in envelopes {
        let frame = encode_service_message(envelope)?;
        let frame_len = u32::try_from(frame.len()).map_err(|_| PluginError::ServiceProtocol {
            details: "service stream frame too large".to_string(),
        })?;
        output.extend_from_slice(&frame_len.to_be_bytes());
        output.extend_from_slice(&frame);
    }
    Ok(output)
}

/// Maximum encoded streaming response frame size accepted by canonical helpers.
pub const SERVICE_STREAM_MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Decode versioned length-prefixed typed-stable service stream envelopes.
///
/// # Errors
///
/// Returns [`PluginError::ServiceProtocol`] when the stream prefix, frame length,
/// or envelope bytes are invalid.
pub fn decode_service_stream_envelopes(bytes: &[u8]) -> Result<Vec<ServiceEnvelope>> {
    if !bytes.starts_with(SERVICE_STREAM_MAGIC_V1) {
        return Err(PluginError::ServiceProtocol {
            details: "service stream output missing BMUXSTR1 frame prefix".to_string(),
        });
    }

    let mut offset = SERVICE_STREAM_MAGIC_V1.len();
    let mut envelopes = Vec::new();
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        if remaining < 4 {
            return Err(PluginError::ServiceProtocol {
                details: "service stream output truncated frame length".to_string(),
            });
        }
        let mut len_buf = [0_u8; 4];
        len_buf.copy_from_slice(&bytes[offset..offset + 4]);
        offset += 4;
        let frame_len = usize::try_from(u32::from_be_bytes(len_buf)).map_err(|_| {
            PluginError::ServiceProtocol {
                details: "service stream frame length conversion failed".to_string(),
            }
        })?;
        if frame_len > SERVICE_STREAM_MAX_FRAME_BYTES {
            return Err(PluginError::ServiceProtocol {
                details: format!(
                    "service stream frame too large: {frame_len} bytes exceeds {SERVICE_STREAM_MAX_FRAME_BYTES}"
                ),
            });
        }
        if bytes.len() < offset + frame_len {
            return Err(PluginError::ServiceProtocol {
                details: "service stream output truncated frame payload".to_string(),
            });
        }
        envelopes.push(decode_service_message(&bytes[offset..offset + frame_len])?);
        offset += frame_len;
    }
    Ok(envelopes)
}

#[cfg(test)]
mod tests {
    use super::{
        BoundedServiceEventSink, ProviderId, RegisteredService, SERVICE_STREAM_MAGIC_V1,
        SERVICE_STREAM_MAX_FRAME_BYTES, ServiceEnvelope, ServiceEnvelopeKind, ServiceError,
        ServiceEvent, ServiceEventSink, ServiceKind, ServiceRequest, ServiceResponse,
        decode_service_envelope, decode_service_message, decode_service_stream_envelopes,
        encode_service_envelope, encode_service_message, encode_service_stream_envelopes,
    };
    use crate::HostScope;

    fn declared(kind: ServiceKind, reentrant: &[&str]) -> super::PluginService {
        super::PluginService {
            capability: HostScope::new("example.read").unwrap(),
            kind,
            interface_id: "identity/v1".into(),
            concurrency: None,
            reentrant_operations: reentrant.iter().map(|op| (*op).to_string()).collect(),
            access: None,
            operation_access: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn access_classes_parse_from_generated_manifests() {
        let parsed: super::PluginService = bmux_toml::from_str(
            "capability = 'example.read'\nkind = 'query'\ninterface_id = 'state'\naccess = 'observe'\n[operation_access]\nkeys = 'owner-local'\n",
        )
        .unwrap();
        assert_eq!(parsed.access_for("get"), Some(crate::RouteAccess::Observe));
        assert_eq!(
            parsed.access_for("keys"),
            Some(crate::RouteAccess::OwnerLocal)
        );
        let bare = declared(ServiceKind::Query, &[]);
        assert_eq!(bare.access_for("get"), None);
        assert!(!bmux_toml::to_string(&bare).unwrap().contains("access"));
    }

    #[test]
    fn reentrant_operations_are_query_only() {
        let services = [declared(ServiceKind::Query, &["get"])];
        assert!(services[0].is_reentrant_query("get"));
        assert!(!services[0].is_reentrant_query("other"));
        assert!(services[0].validate("example").is_ok());
        assert!(matches!(
            declared(ServiceKind::Command, &["get"]).validate("example"),
            Err(crate::PluginError::InvalidReentrantService { .. })
        ));
        // Absent from serialized manifests unless set; old manifests parse.
        let plain = bmux_toml::to_string(&declared(ServiceKind::Query, &[])).unwrap();
        assert!(!plain.contains("reentrant_operations"));
        let parsed: super::PluginService = bmux_toml::from_str(&plain).unwrap();
        assert!(parsed.reentrant_operations.is_empty());
        let marked = bmux_toml::to_string(&declared(ServiceKind::Query, &["get"])).unwrap();
        let parsed: super::PluginService = bmux_toml::from_str(&marked).unwrap();
        assert!(parsed.is_reentrant_query("get"));
    }

    #[test]
    fn service_message_roundtrip() {
        let response = ServiceResponse::ok(vec![1, 2, 3]);
        let bytes = encode_service_message(&response).expect("service response should encode");
        bmux_codec::from_typed_bytes::<ServiceResponse>(&bytes)
            .expect("service response should use typed-stable encoding");
        let decoded: ServiceResponse =
            decode_service_message(&bytes).expect("service response should decode");
        assert_eq!(decoded, response);
    }

    #[test]
    fn positional_service_messages_are_refused() {
        // A positional frame of a valid response: no fallback reads it.
        let positional = [3, 1, 2, 3, 0];
        assert_eq!(
            bmux_codec::from_positional_bytes::<ServiceResponse>(&positional).unwrap(),
            ServiceResponse::ok(vec![1, 2, 3])
        );
        assert!(decode_service_message::<ServiceResponse>(&positional).is_err());
    }

    #[test]
    fn service_envelope_roundtrip() {
        let request = ServiceRequest {
            caller_plugin_id: "example.native".to_string(),
            service: RegisteredService {
                capability: HostScope::new("bmux.storage.read").expect("capability should parse"),
                kind: ServiceKind::Query,
                interface_id: "storage-state".to_string(),
                provider: ProviderId::Plugin("bmux.storage".to_string()),
            },
            operation: "list".to_string(),
            payload: vec![4, 5, 6],
        };

        let bytes = encode_service_envelope(41, ServiceEnvelopeKind::Request, &request)
            .expect("service envelope should encode");
        let (request_id, decoded): (u64, ServiceRequest) =
            decode_service_envelope(&bytes, ServiceEnvelopeKind::Request)
                .expect("service envelope should decode");
        assert_eq!(request_id, 41);
        assert_eq!(decoded, request);
    }

    // ── Level 1F: Extended plugin service protocol round-trips ───────────────

    #[test]
    fn service_response_error_roundtrip() {
        let response = ServiceResponse::error("NOT_FOUND", "resource not found");
        let bytes = encode_service_message(&response).expect("error response should encode");
        let decoded: ServiceResponse =
            decode_service_message(&bytes).expect("error response should decode");
        assert_eq!(decoded, response);
        assert!(decoded.error.is_some());
        let err = decoded.error.unwrap();
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "resource not found");
    }

    #[test]
    fn service_error_standalone_roundtrip() {
        let error = ServiceError {
            code: "INTERNAL".to_string(),
            message: "something went wrong".to_string(),
        };
        let bytes = encode_service_message(&error).expect("service error should encode");
        let decoded: ServiceError =
            decode_service_message(&bytes).expect("service error should decode");
        assert_eq!(decoded, error);
    }

    #[test]
    fn provider_id_host_roundtrip() {
        let provider = ProviderId::Host;
        let bytes = encode_service_message(&provider).expect("host provider should encode");
        let decoded: ProviderId =
            decode_service_message(&bytes).expect("host provider should decode");
        assert_eq!(decoded, provider);
    }

    #[test]
    fn provider_id_plugin_roundtrip() {
        let provider = ProviderId::Plugin("my-plugin".to_string());
        let bytes = encode_service_message(&provider).expect("plugin provider should encode");
        let decoded: ProviderId =
            decode_service_message(&bytes).expect("plugin provider should decode");
        assert_eq!(decoded, provider);
    }

    #[test]
    fn service_kind_all_variants_roundtrip() {
        for kind in &[ServiceKind::Query, ServiceKind::Command, ServiceKind::Event] {
            let bytes = encode_service_message(kind).expect("service kind should encode");
            let decoded: ServiceKind =
                decode_service_message(&bytes).expect("service kind should decode");
            assert_eq!(&decoded, kind);
        }
    }

    #[test]
    fn service_envelope_kind_all_variants_roundtrip() {
        for kind in &[
            ServiceEnvelopeKind::Request,
            ServiceEnvelopeKind::Response,
            ServiceEnvelopeKind::Event,
        ] {
            let bytes = encode_service_message(kind).expect("envelope kind should encode");
            let decoded: ServiceEnvelopeKind =
                decode_service_message(&bytes).expect("envelope kind should decode");
            assert_eq!(&decoded, kind);
        }
    }

    #[test]
    fn service_envelope_preserves_explicit_invocation_id() {
        let invocation_id = crate::PluginInvocationId::new();
        let response = ServiceResponse::ok(vec![7, 8, 9]);
        let bytes = crate::encode_service_envelope_with_invocation_id(
            invocation_id.clone(),
            99,
            ServiceEnvelopeKind::Response,
            &response,
        )
        .expect("response envelope should encode");
        let (decoded_invocation_id, request_id, decoded): (
            crate::PluginInvocationId,
            u64,
            ServiceResponse,
        ) = crate::decode_service_envelope_with_invocation_id(
            &bytes,
            ServiceEnvelopeKind::Response,
        )
        .expect("response envelope should decode");
        assert_eq!(decoded_invocation_id, invocation_id);
        assert_eq!(request_id, 99);
        assert_eq!(decoded, response);
    }

    #[test]
    fn service_envelope_response_kind_roundtrip() {
        let response = ServiceResponse::ok(vec![7, 8, 9]);
        let bytes = encode_service_envelope(99, ServiceEnvelopeKind::Response, &response)
            .expect("response envelope should encode");
        let (request_id, decoded): (u64, ServiceResponse) =
            decode_service_envelope(&bytes, ServiceEnvelopeKind::Response)
                .expect("response envelope should decode");
        assert_eq!(request_id, 99);
        assert_eq!(decoded, response);
    }

    #[test]
    fn positional_response_envelopes_are_refused() {
        let positional = [1, 99, 1, 5, 3, 7, 8, 9, 0];
        assert!(
            decode_service_envelope::<ServiceResponse>(&positional, ServiceEnvelopeKind::Response)
                .is_err()
        );
    }

    #[test]
    fn service_stream_envelopes_are_length_prefixed_and_ordered() {
        let invocation_id = crate::PluginInvocationId::new();
        let event = ServiceEnvelope::with_invocation_id(
            invocation_id.clone(),
            7,
            ServiceEnvelopeKind::Event,
            encode_service_message(&ServiceEvent {
                invocation_id: invocation_id.clone(),
                payload: vec![1, 2, 3],
            })
            .expect("event should encode"),
        );
        let response = ServiceEnvelope::with_invocation_id(
            invocation_id.clone(),
            7,
            ServiceEnvelopeKind::Response,
            encode_service_message(&ServiceResponse::ok(vec![4, 5, 6]))
                .expect("response should encode"),
        );
        let stream = encode_service_stream_envelopes(&[event.clone(), response.clone()])
            .expect("stream should encode");
        let decoded = decode_service_stream_envelopes(&stream).expect("stream should decode");
        assert_eq!(decoded, vec![event, response]);
        assert!(matches!(decoded[0].kind, ServiceEnvelopeKind::Event));
        assert!(matches!(decoded[1].kind, ServiceEnvelopeKind::Response));
        assert_eq!(decoded[0].invocation_id, invocation_id);
        assert_eq!(decoded[1].invocation_id, invocation_id);
    }

    #[test]
    fn bounded_service_event_sink_preserves_order_and_rejects_overflow() {
        let invocation_id = crate::PluginInvocationId::new();
        let sink = BoundedServiceEventSink::new(2);
        sink.emit_event(ServiceEvent {
            invocation_id: invocation_id.clone(),
            payload: vec![1],
        })
        .expect("first event should fit");
        sink.emit_event(ServiceEvent {
            invocation_id: invocation_id.clone(),
            payload: vec![2],
        })
        .expect("second event should fit");
        let error = sink
            .emit_event(ServiceEvent {
                invocation_id,
                payload: vec![3],
            })
            .expect_err("third event should overflow");
        assert!(error.to_string().contains("service event queue overflow"));
        let drained = sink.drain().expect("events should drain");
        assert_eq!(drained[0].payload, vec![1]);
        assert_eq!(drained[1].payload, vec![2]);
    }

    #[switchy_async::test]
    async fn scoped_stream_rejects_late_mismatched_and_failed_delivery() {
        let invocation_id = crate::PluginInvocationId::new();
        let context = super::ServiceStreamContext {
            invocation_id: invocation_id.clone(),
            cancellation: crate::ServiceCancellation::new(),
            events: super::ServiceEventSinkHandle::new(BoundedServiceEventSink::new(1)),
        };
        let (context, completion) = context.scoped();
        let sink = context.typed_sink::<u32>();
        sink.emit(1).await.unwrap();
        assert!(sink.emit(2).await.is_err());
        assert!(completion.finish().is_err());
        assert!(sink.emit(3).await.is_err());

        let (context, completion) = super::ServiceStreamContext {
            invocation_id,
            cancellation: crate::ServiceCancellation::new(),
            events: super::ServiceEventSinkHandle::new(BoundedServiceEventSink::new(1)),
        }
        .scoped();
        assert!(
            context
                .events
                .emit_event(ServiceEvent {
                    invocation_id: crate::PluginInvocationId::new(),
                    payload: vec![],
                })
                .is_err()
        );
        assert!(completion.finish().is_err());
    }

    #[switchy_async::test]
    async fn scoped_stream_success_and_drop_close_retained_sinks() {
        let (context, completion) = super::ServiceStreamContext {
            invocation_id: crate::PluginInvocationId::new(),
            cancellation: crate::ServiceCancellation::new(),
            events: super::ServiceEventSinkHandle::new(BoundedServiceEventSink::new(2)),
        }
        .scoped();
        let sink = context.typed_sink::<u32>();
        sink.emit(1).await.unwrap();
        completion.finish().unwrap();
        assert!(sink.emit(2).await.is_err());
        let (context, completion) = context.scoped();
        drop(completion);
        assert!(context.typed_sink::<u32>().emit(3).await.is_err());
    }

    /// Cancels the invocation while it is being encoded: after the typed sink checked for
    /// cancellation, before the scoped sink does.
    struct CancelledMidway(crate::ServiceCancellation);
    impl serde::Serialize for CancelledMidway {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.cancel();
            serializer.serialize_u32(1)
        }
    }

    /// A sink nearer the host that notices the cancellation first: it either arrives during
    /// this delivery, or has not reached this side's token yet.
    struct CancelledDownstream(Option<crate::ServiceCancellation>);
    impl ServiceEventSink for CancelledDownstream {
        fn emit_event(&self, _: ServiceEvent) -> crate::Result<()> {
            let Some(cancellation) = &self.0 else {
                return Err(crate::PluginError::InvocationCancelled);
            };
            cancellation.cancel();
            Err(super::stream_failure())
        }
    }

    #[switchy_async::test]
    async fn cancellation_noticed_at_any_point_keeps_the_terminal_response() {
        let scoped = |cancellation: &crate::ServiceCancellation, events| {
            super::ServiceStreamContext {
                invocation_id: crate::PluginInvocationId::new(),
                cancellation: cancellation.clone(),
                events,
            }
            .scoped()
        };
        let cancellation = crate::ServiceCancellation::new();
        let bounded = || super::ServiceEventSinkHandle::new(BoundedServiceEventSink::new(1));

        // Before the typed sink's check.
        cancellation.cancel();
        let (context, completion) = scoped(&cancellation, bounded());
        assert!(context.typed_sink::<u32>().emit(1).await.is_err());
        completion.finish().unwrap();

        // Between the typed sink's check and the scoped sink's.
        let cancellation = crate::ServiceCancellation::new();
        let (context, completion) = scoped(&cancellation, bounded());
        let sink = context.typed_sink::<CancelledMidway>();
        assert!(
            sink.emit(CancelledMidway(cancellation.clone()))
                .await
                .is_err()
        );
        completion.finish().unwrap();

        // Between the typed credit check and the scoped one.
        let (context, completion) = scoped(&cancellation, bounded());
        let ready = std::future::poll_fn(|cx| context.events.poll_ready(cx)).await;
        assert!(ready.is_err());
        completion.finish().unwrap();

        // Further down the chain: during delivery, or before this side's token is reached.
        let cancellation = crate::ServiceCancellation::new();
        for downstream in [
            CancelledDownstream(Some(cancellation.clone())),
            CancelledDownstream(None),
        ] {
            let cancellation = downstream.0.clone().unwrap_or_default();
            let (context, completion) = scoped(
                &cancellation,
                super::ServiceEventSinkHandle::new(downstream),
            );
            assert!(context.typed_sink::<u32>().emit(1).await.is_err());
            completion.finish().unwrap();
        }
    }

    #[test]
    fn service_stream_rejects_oversized_frame_length() {
        let mut stream = Vec::new();
        stream.extend_from_slice(SERVICE_STREAM_MAGIC_V1);
        stream.extend_from_slice(
            &u32::try_from(SERVICE_STREAM_MAX_FRAME_BYTES + 1)
                .expect("limit fits u32")
                .to_be_bytes(),
        );
        let error = decode_service_stream_envelopes(&stream).expect_err("oversized frame fails");
        assert!(error.to_string().contains("service stream frame too large"));
    }

    #[test]
    fn registered_service_with_host_provider_roundtrip() {
        let service = RegisteredService {
            capability: HostScope::new("bmux.storage").expect("capability should parse"),
            kind: ServiceKind::Command,
            interface_id: "storage-command/v1".to_string(),
            provider: ProviderId::Host,
        };
        let bytes = encode_service_message(&service).expect("registered service should encode");
        let decoded: RegisteredService =
            decode_service_message(&bytes).expect("registered service should decode");
        assert_eq!(decoded, service);
    }
}
