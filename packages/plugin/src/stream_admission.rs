//! Neutral, host-trusted ingress for already authenticated streams.
//!
//! A transport (for example a plugin's network listener) authenticates its
//! peer itself, creates a [`StreamAdmissionBinding`] naming the principal, and
//! hands the stream to the server through the [`StreamIngressHandle`] the
//! server offered its activation ([`offer`], [`IngressPort`]). The server serves the
//! stream as an ordinary connection whose provenance is
//! [`StreamProvenance::Admitted`]. The transport keeps the [`StreamRevocation`]
//! and calls [`StreamRevocation::revoke`] to end every connection using that
//! binding at once; nothing is polled.
//!
//! Bindings are created only by in-process host code, never from wire data.

use std::collections::BTreeMap;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_thread::sync::{Arc, Mutex};

use bmux_ipc::transport::{ErasedIpcStream, HoldBackReporter};
use switchy_async::sync::Notify;
use switchy_uuid::Uuid;

#[derive(Debug, Default)]
struct RevocationState {
    revoked: AtomicBool,
    notify: Notify,
}

/// Immutable identity of one remote stream, created only by in-process host code.
#[derive(Debug)]
pub struct StreamAdmissionBinding {
    subject_id: Uuid,
    connection_id: Uuid,
    revocation: Arc<RevocationState>,
}

impl StreamAdmissionBinding {
    /// Returns the binding and the only handle that can revoke it.
    ///
    /// `subject_id` is the authenticated principal; `connection_id` names the
    /// transport connection the binding belongs to (several streams of one
    /// connection may share a binding).
    #[must_use]
    pub fn new(subject_id: Uuid, connection_id: Uuid) -> (Arc<Self>, StreamRevocation) {
        let revocation = Arc::new(RevocationState::default());
        (
            Arc::new(Self {
                subject_id,
                connection_id,
                revocation: Arc::clone(&revocation),
            }),
            StreamRevocation { state: revocation },
        )
    }

    /// The authenticated principal this stream acts as.
    #[must_use]
    pub const fn subject_id(&self) -> Uuid {
        self.subject_id
    }

    /// The transport connection this binding was issued for.
    #[must_use]
    pub const fn connection_id(&self) -> Uuid {
        self.connection_id
    }

    /// Whether [`StreamRevocation::revoke`] has been called.
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.revocation.revoked.load(Ordering::Acquire)
    }

    /// Resolves once revoked (immediately if already revoked). Cancel-safe:
    /// dropping the future loses nothing, and a new one observes the same state.
    pub async fn revoked(&self) {
        loop {
            let mut notified = std::pin::pin!(self.revocation.notify.notified());
            // Register before checking so a concurrent revoke cannot be missed.
            notified.as_mut().enable();
            if self.is_revoked() {
                return;
            }
            notified.await;
        }
    }
}

/// Cloneable; revoking is idempotent and wakes every `revoked()` waiter.
#[derive(Debug, Clone)]
pub struct StreamRevocation {
    state: Arc<RevocationState>,
}

impl StreamRevocation {
    /// Revoke the binding. Every connection using it ends; repeated calls do nothing.
    pub fn revoke(&self) {
        if !self.state.revoked.swap(true, Ordering::AcqRel) {
            self.state.notify.notify_waiters();
        }
    }

    /// Whether this revocation has been triggered.
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.state.revoked.load(Ordering::Acquire)
    }
}

/// Why the server refused an admitted stream. The stream is dropped (closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, switchy_error_derive::Error)]
pub enum StreamIngressError {
    /// The server is at its connection limit; it fails closed.
    #[error("server is at its connection limit")]
    AtCapacity,
    /// The server is shutting down or no longer running.
    #[error("server is not accepting connections")]
    Unavailable,
    /// The binding was already revoked.
    #[error("stream binding is revoked")]
    Revoked,
}

/// Server side of [`StreamIngressHandle`]. Implemented by the server only.
pub trait StreamIngress: Send + Sync {
    /// See [`StreamIngressHandle::accept`].
    ///
    /// # Errors
    /// See [`StreamIngressError`].
    fn accept(
        &self,
        stream: ErasedIpcStream,
        binding: Arc<StreamAdmissionBinding>,
    ) -> Result<(), StreamIngressError>;
}

/// The server's ingress, offered to activations ([`offer`]).
#[derive(Clone)]
pub struct StreamIngressHandle {
    ingress: Arc<dyn StreamIngress>,
}

impl std::fmt::Debug for StreamIngressHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamIngressHandle(..)")
    }
}

impl StreamIngressHandle {
    /// Wrap the server's ingress implementation.
    #[must_use]
    pub fn new(ingress: Arc<dyn StreamIngress>) -> Self {
        Self { ingress }
    }

    /// Serve `stream` as one connection whose provenance is `Admitted(binding)`.
    /// The server applies its normal connection limits; a full server fails
    /// closed. The connection ends when the stream ends or the binding is revoked.
    ///
    /// # Errors
    /// Returns an error (and drops the stream) when the server refuses it.
    pub fn accept(
        &self,
        stream: ErasedIpcStream,
        binding: Arc<StreamAdmissionBinding>,
    ) -> Result<(), StreamIngressError> {
        if binding.is_revoked() {
            return Err(StreamIngressError::Revoked);
        }
        self.ingress.accept(stream, binding)
    }
}

/// Provenance bookkeeping failures; they expose no details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, switchy_error_derive::Error)]
#[error("stream provenance rejected")]
pub struct StreamAdmissionError;

/// Positively recorded host provenance. Unknown and revoked streams are invalid.
pub enum StreamProvenance {
    Local,
    Admitted(Arc<StreamAdmissionBinding>),
    Invalid,
}

enum RecordedOrigin {
    Local,
    Admitted(Arc<StreamAdmissionBinding>),
}

/// Neutral host-only origin bookkeeping. Never populate from request metadata.
#[derive(Clone, Default)]
pub struct StreamProvenanceRegistry {
    origins: Arc<Mutex<BTreeMap<Uuid, RecordedOrigin>>>,
}

impl StreamProvenanceRegistry {
    /// Resolve a host-generated stream UUID. A revoked binding is `Invalid`.
    #[must_use]
    pub fn lookup(&self, stream_id: Uuid) -> StreamProvenance {
        let Ok(origins) = self.origins.lock() else {
            return StreamProvenance::Invalid;
        };
        match origins.get(&stream_id) {
            Some(RecordedOrigin::Local) => StreamProvenance::Local,
            Some(RecordedOrigin::Admitted(binding)) if !binding.is_revoked() => {
                StreamProvenance::Admitted(Arc::clone(binding))
            }
            Some(RecordedOrigin::Admitted(_)) | None => StreamProvenance::Invalid,
        }
    }

    /// Host-only: record a connection's origin, never a wire claim.
    /// `None` is permitted only for an ordinary direct local stream.
    ///
    /// # Errors
    /// Rejects duplicate identities, poisoned bookkeeping, or revoked bindings.
    pub fn record(
        &self,
        stream_id: Uuid,
        admitted: Option<Arc<StreamAdmissionBinding>>,
    ) -> Result<StreamProvenanceGuard, StreamAdmissionError> {
        let origin = match admitted {
            Some(binding) if binding.is_revoked() => return Err(StreamAdmissionError),
            Some(binding) => RecordedOrigin::Admitted(binding),
            None => RecordedOrigin::Local,
        };
        let mut origins = self.origins.lock().map_err(|_| StreamAdmissionError)?;
        if origins.contains_key(&stream_id) {
            return Err(StreamAdmissionError);
        }
        origins.insert(stream_id, origin);
        drop(origins);
        Ok(StreamProvenanceGuard {
            registry: self.clone(),
            stream_id,
        })
    }
}

/// Host connection lifetime; removal always makes provenance invalid, not local.
pub struct StreamProvenanceGuard {
    registry: StreamProvenanceRegistry,
    stream_id: Uuid,
}

impl Drop for StreamProvenanceGuard {
    fn drop(&mut self) {
        if let Ok(mut origins) = self.registry.origins.lock() {
            origins.remove(&self.stream_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[switchy_async::test]
    async fn revoke_wakes_every_waiter_and_is_idempotent() {
        let (binding, revocation) =
            StreamAdmissionBinding::new(Uuid::from_u128(1), Uuid::from_u128(2));
        assert_eq!(binding.subject_id(), Uuid::from_u128(1));
        assert_eq!(binding.connection_id(), Uuid::from_u128(2));
        assert!(!binding.is_revoked());
        let waiters = (0..4)
            .map(|_| {
                let binding = Arc::clone(&binding);
                switchy_async::task::spawn(async move { binding.revoked().await })
            })
            .collect::<Vec<_>>();
        switchy_async::task::yield_now().await;
        let clone = revocation.clone();
        revocation.revoke();
        clone.revoke();
        for waiter in waiters {
            switchy_async::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("waiter woken")
                .unwrap();
        }
        assert!(binding.is_revoked());
        // Already revoked: resolves immediately.
        switchy_async::time::timeout(Duration::from_millis(100), binding.revoked())
            .await
            .unwrap();
    }

    #[switchy_async::test]
    async fn revoked_future_is_cancel_safe() {
        let (binding, revocation) = StreamAdmissionBinding::new(Uuid::new_v4(), Uuid::new_v4());
        assert!(
            switchy_async::time::timeout(Duration::from_millis(10), binding.revoked())
                .await
                .is_err()
        );
        revocation.revoke();
        switchy_async::time::timeout(Duration::from_millis(100), binding.revoked())
            .await
            .unwrap();
    }

    #[test]
    fn provenance_registry_tracks_revocation_and_guard_lifetime() {
        let registry = StreamProvenanceRegistry::default();
        let (binding, revocation) = StreamAdmissionBinding::new(Uuid::new_v4(), Uuid::new_v4());
        let local = Uuid::new_v4();
        let admitted = Uuid::new_v4();
        let local_guard = registry.record(local, None).unwrap();
        let admitted_guard = registry
            .record(admitted, Some(Arc::clone(&binding)))
            .unwrap();
        assert!(registry.record(local, None).is_err());
        assert!(matches!(registry.lookup(local), StreamProvenance::Local));
        assert!(matches!(
            registry.lookup(admitted),
            StreamProvenance::Admitted(found) if Arc::ptr_eq(&found, &binding)
        ));
        revocation.revoke();
        assert!(matches!(
            registry.lookup(admitted),
            StreamProvenance::Invalid
        ));
        assert!(
            registry
                .record(Uuid::new_v4(), Some(Arc::clone(&binding)))
                .is_err()
        );
        drop(local_guard);
        drop(admitted_guard);
        assert!(matches!(registry.lookup(local), StreamProvenance::Invalid));
    }
}

// ---- Admission from a plugin activation, in either packaging mode ----------

/// The plug-rt activation service through which a dynamic plugin's
/// activation admits streams: the host binds it when its server accepts
/// admitted streams.
pub const STREAM_ADMISSION_SERVICE: &str = "bmux.stream-admission";

/// Bindings one dynamic activation may hold at once.
const MAX_REMOTE_BINDINGS: usize = 1024;

#[derive(serde::Serialize, serde::Deserialize)]
enum AdmissionRequest {
    /// Hold a binding for `principal` on `connection_id` while this call is
    /// open: cancelling the call revokes it.
    Bind {
        principal: Uuid,
        connection_id: Uuid,
    },
    /// Serve the stream made of the calling scope's host IO objects `read`
    /// and `write` under binding `binding`. With `hold_back`, the call's
    /// later frames are [`HoldBackFrame`]s for the stream's transport.
    Admit {
        binding: u64,
        read: u64,
        write: u64,
        #[serde(default)]
        hold_back: bool,
    },
}

/// Frames a reporting admit call may hold unread: its answer and the hold-back frames after it.
/// The server reports only changes, which the plugin reads at once, so a few suffice; a report
/// that finds no room is dropped (the transport then sees the earlier state until the next).
const HOLD_BACK_WINDOW: u32 = 16;

/// A frame after an admit call's answer: whether the server holds data back
/// for the stream's peer ([`HoldBackReporter`]).
#[derive(serde::Serialize, serde::Deserialize)]
struct HoldBackFrame {
    held: bool,
}

/// The first frame of a bind call.
#[derive(serde::Serialize, serde::Deserialize)]
struct Bound {
    binding: u64,
}

/// Why an admission failed, on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum AdmitRefusal {
    AtCapacity,
    Unavailable,
    Revoked,
}

impl From<StreamIngressError> for AdmitRefusal {
    fn from(error: StreamIngressError) -> Self {
        match error {
            StreamIngressError::AtCapacity => Self::AtCapacity,
            StreamIngressError::Unavailable => Self::Unavailable,
            StreamIngressError::Revoked => Self::Revoked,
        }
    }
}

impl From<AdmitRefusal> for StreamIngressError {
    fn from(refusal: AdmitRefusal) -> Self {
        match refusal {
            AdmitRefusal::AtCapacity => Self::AtCapacity,
            AdmitRefusal::Unavailable => Self::Unavailable,
            AdmitRefusal::Revoked => Self::Revoked,
        }
    }
}

/// Where an activation hands authenticated streams to the server: the
/// server's handle in process (bundled), or the host's
/// [`STREAM_ADMISSION_SERVICE`] (a dynamic plugin).
#[derive(Clone, Debug)]
pub enum IngressPort {
    Local(StreamIngressHandle),
    Remote { scope: u64 },
}

impl IngressPort {
    /// The activation's port: the server's ingress the host offered this
    /// activation (`capabilities`) in process, or the admission service the
    /// host bound the activation's instance scope (entered on this thread)
    /// inside a dynamic plugin. `None` when the server accepts no admitted
    /// streams.
    #[must_use]
    pub fn for_activation(
        capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
    ) -> Option<Self> {
        match crate::host_ports::take::<StreamIngressHandle>(
            capabilities,
            STREAM_ADMISSION_SERVICE,
        )? {
            crate::host_ports::Route::Local(ingress) => Some(Self::Local(ingress)),
            crate::host_ports::Route::Remote { scope } => Some(Self::Remote { scope }),
        }
    }

    /// A binding for `principal` on transport connection `connection_id`,
    /// held until revoked or dropped.
    ///
    /// # Errors
    /// The host serves no admission any more.
    pub async fn bind(
        &self,
        principal: Uuid,
        connection_id: Uuid,
    ) -> Result<AdmissionBinding, StreamIngressError> {
        // The plugin's own view of the binding's revocation, in both modes.
        let (binding, revocation) = StreamAdmissionBinding::new(principal, connection_id);
        let route = match self {
            Self::Local(ingress) => BindingRoute::Local(ingress.clone()),
            Self::Remote { scope } => BindingRoute::Remote(
                remote_bind(*scope, Arc::clone(&binding), revocation.clone()).await?,
            ),
        };
        Ok(AdmissionBinding {
            binding,
            revocation,
            route,
        })
    }
}

enum BindingRoute {
    Local(StreamIngressHandle),
    Remote(RemoteBinding),
}

struct RemoteBinding {
    scope: u64,
    id: u64,
    /// Holds the bind call open; aborting it cancels the call, which revokes
    /// the host's binding.
    holder: bmux_plugin_runtime::rt::JoinHandle<()>,
}

impl Drop for RemoteBinding {
    fn drop(&mut self) {
        self.holder.abort();
    }
}

/// Open a bind call on the host and keep it open in a task of `scope` until
/// `revocation` is revoked; the host ending the call revokes it here too.
async fn remote_bind(
    scope: u64,
    binding: Arc<StreamAdmissionBinding>,
    revocation: StreamRevocation,
) -> Result<RemoteBinding, StreamIngressError> {
    use bmux_plugin_runtime::rt::{self, services::StreamItem};
    let (principal, connection_id) = (binding.subject_id, binding.connection_id);
    let request = serde_json::to_vec(&AdmissionRequest::Bind {
        principal,
        connection_id,
    })
    .map_err(|_| StreamIngressError::Unavailable)?;
    let mut call = rt::services::open_scope_service(scope, STREAM_ADMISSION_SERVICE, &request, 1)
        .ok_or(StreamIngressError::Unavailable)?;
    if call.refused().is_some() {
        return Err(StreamIngressError::Unavailable);
    }
    let id = match call.next().await {
        Ok(StreamItem::Event(frame)) => {
            serde_json::from_slice::<Bound>(&frame)
                .map_err(|_| StreamIngressError::Unavailable)?
                .binding
        }
        _ => return Err(StreamIngressError::Unavailable),
    };
    let _scope = rt::enter_instance(scope);
    let holder = rt::spawn_named("bmux-stream-admission-binding", async move {
        switchy_async::select! {
            () = binding.revoked() => {}
            // The host ended the binding (its scope closed, say).
            _ = call.next() => revocation.revoke(),
        }
        drop(call);
    });
    Ok(RemoteBinding { scope, id, holder })
}

/// One authenticated connection's binding: every stream admitted under it
/// acts as its principal, until it is revoked (or dropped, which revokes it).
pub struct AdmissionBinding {
    binding: Arc<StreamAdmissionBinding>,
    revocation: StreamRevocation,
    route: BindingRoute,
}

impl std::fmt::Debug for AdmissionBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionBinding")
            .field("connection_id", &self.binding.connection_id)
            .finish_non_exhaustive()
    }
}

impl Drop for AdmissionBinding {
    fn drop(&mut self) {
        self.revocation.revoke();
    }
}

impl AdmissionBinding {
    /// The handle that revokes this binding: every connection it admitted ends.
    #[must_use]
    pub fn revocation(&self) -> StreamRevocation {
        self.revocation.clone()
    }

    /// Whether the binding was revoked.
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.binding.is_revoked()
    }

    /// Resolves once revoked.
    pub async fn revoked(&self) {
        self.binding.revoked().await;
    }

    /// Serve `stream` as one server connection acting as this binding's
    /// principal; `hold` is kept until the server releases the stream (a
    /// stream-limit permit, say). Ownership of the stream passes to the
    /// server either way.
    ///
    /// # Errors
    /// The server refused it (at capacity, unavailable) or the binding is
    /// revoked.
    pub async fn admit<H: Send + Unpin + 'static>(
        &self,
        stream: bmux_plugin_runtime::rt::io::HandOff,
        hold: H,
    ) -> Result<(), StreamIngressError> {
        self.admit_reporting(stream, hold, None).await
    }

    /// [`Self::admit`], telling `hold_back` (the stream's transport) whenever
    /// the server starts or stops holding data back for the stream's peer.
    ///
    /// # Errors
    /// As [`Self::admit`].
    pub async fn admit_reporting<H: Send + Unpin + 'static>(
        &self,
        stream: bmux_plugin_runtime::rt::io::HandOff,
        hold: H,
        hold_back: Option<HoldBackReporter>,
    ) -> Result<(), StreamIngressError> {
        use bmux_plugin_runtime::rt::io::HandOff;
        if self.is_revoked() {
            return Err(StreamIngressError::Revoked);
        }
        match (&self.route, stream) {
            (BindingRoute::Local(ingress), HandOff::Local(stream)) => {
                let stream = ErasedIpcStream::new(Box::new(Holding {
                    inner: stream,
                    _hold: hold,
                }));
                ingress.accept(
                    match hold_back {
                        Some(reporter) => stream.with_hold_back(reporter),
                        None => stream,
                    },
                    Arc::clone(&self.binding),
                )
            }
            (BindingRoute::Remote(remote), HandOff::Remote(objects)) => {
                remote_admit(remote, objects, hold, hold_back).await
            }
            // A stream of the other packaging mode cannot be served here.
            _ => Err(StreamIngressError::Unavailable),
        }
    }
}

/// A stream that keeps `_hold` alive until the server drops it.
struct Holding<S, H> {
    inner: S,
    _hold: H,
}

impl<S: switchy_async::io::AsyncRead + Unpin, H: Unpin> switchy_async::io::AsyncRead
    for Holding<S, H>
{
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut switchy_async::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: switchy_async::io::AsyncWrite + Unpin, H: Unpin> switchy_async::io::AsyncWrite
    for Holding<S, H>
{
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn remote_admit<H: Send + 'static>(
    remote: &RemoteBinding,
    objects: bmux_plugin_runtime::rt::io::HostObjects,
    hold: H,
    hold_back: Option<HoldBackReporter>,
) -> Result<(), StreamIngressError> {
    use bmux_plugin_runtime::rt::{self, services::StreamItem};
    let (read, write) = objects.release();
    let request = serde_json::to_vec(&AdmissionRequest::Admit {
        binding: remote.id,
        read,
        write,
        hold_back: hold_back.is_some(),
    })
    .map_err(|_| StreamIngressError::Unavailable)?;
    // Room for the answer and hold-back frames the hold task has not read yet.
    let window = if hold_back.is_some() {
        HOLD_BACK_WINDOW
    } else {
        1
    };
    let mut call =
        rt::services::open_scope_service(remote.scope, STREAM_ADMISSION_SERVICE, &request, window)
            .ok_or(StreamIngressError::Unavailable)?;
    let decode = |bytes: &[u8]| {
        serde_json::from_slice::<Result<(), AdmitRefusal>>(bytes)
            .map_err(|_| StreamIngressError::Unavailable)?
            .map_err(StreamIngressError::from)
    };
    match call.next().await {
        // Admitted: the call ends when the server releases the stream.
        Ok(StreamItem::Event(frame)) => {
            decode(&frame)?;
            let _scope = rt::enter_instance(remote.scope);
            drop(rt::spawn_named("bmux-stream-admission-hold", async move {
                // Hold-back frames until the server releases the stream.
                while let Ok(StreamItem::Event(frame)) = call.next().await {
                    if let (Some(reporter), Ok(frame)) =
                        (&hold_back, serde_json::from_slice::<HoldBackFrame>(&frame))
                    {
                        reporter(frame.held);
                    }
                }
                drop(hold);
            }));
            Ok(())
        }
        Ok(StreamItem::Terminal(outcome)) => decode(&outcome),
        Err(_) => Err(StreamIngressError::Unavailable),
    }
}

/// Offer the server's `ingress` to the activation of `capabilities`: taken
/// in process, served to a dynamic library as [`STREAM_ADMISSION_SERVICE`].
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &bmux_plugin_sdk::definition::ActivationCapabilities,
    ingress: StreamIngressHandle,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    let remote = ingress.clone();
    crate::host_ports::offer_with(
        capabilities,
        STREAM_ADMISSION_SERVICE,
        ingress,
        Box::new(move |plug_rt, handle| {
            Arc::new(HostAdmission {
                plug_rt,
                scope: handle,
                ingress: remote,
                bindings: Arc::default(),
                next: switchy_thread::sync::atomic::AtomicU64::new(1),
            })
        }),
    )
}

/// One dynamic activation's admissions: its bindings, and the streams made of
/// host IO objects its own scope owns.
struct HostAdmission {
    plug_rt: &'static bmux_plugin_runtime::rt::host::PlugRtHost,
    scope: u64,
    ingress: StreamIngressHandle,
    bindings: Arc<Mutex<BTreeMap<u64, Arc<StreamAdmissionBinding>>>>,
    next: switchy_thread::sync::atomic::AtomicU64,
}

/// Revokes and forgets a bind call's binding when the call ends or is
/// cancelled.
struct HeldBinding {
    bindings: Arc<Mutex<BTreeMap<u64, Arc<StreamAdmissionBinding>>>>,
    id: u64,
    revocation: StreamRevocation,
}

impl Drop for HeldBinding {
    fn drop(&mut self) {
        self.revocation.revoke();
        if let Ok(mut bindings) = self.bindings.lock() {
            bindings.remove(&self.id);
        }
    }
}

impl HostAdmission {
    fn bind(
        &self,
        principal: Uuid,
        connection_id: Uuid,
        events: &bmux_plugin_runtime::rt::services::StreamEvents,
    ) -> Option<bmux_plugin_runtime::rt::services::ServiceOutcome> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (binding, revocation) = StreamAdmissionBinding::new(principal, connection_id);
        {
            let mut bindings = self.bindings.lock().ok()?;
            if bindings.len() >= MAX_REMOTE_BINDINGS {
                return None;
            }
            bindings.insert(id, Arc::clone(&binding));
        }
        let held = HeldBinding {
            bindings: Arc::clone(&self.bindings),
            id,
            revocation,
        };
        let frame = serde_json::to_vec(&Bound { binding: id }).ok()?;
        if events.push(frame).is_err() {
            return None;
        }
        Some(Box::pin(async move {
            let _held = held;
            binding.revoked().await;
            Vec::new()
        }))
    }

    /// Serve the stream of `read` and `write` under `binding`; the returned
    /// receiver resolves when the server releases it.
    fn admit(
        &self,
        binding: u64,
        (read, write): (u64, u64),
        hold_back: Option<HoldBackReporter>,
    ) -> Result<switchy_async::sync::oneshot::Receiver<()>, AdmitRefusal> {
        // Only objects of this activation's own scope: anything else is
        // refused before the server sees it.
        let stream = self
            .plug_rt
            .take_duplex(self.scope, read, write)
            .map_err(|_| AdmitRefusal::Unavailable)?;
        let binding = self
            .bindings
            .lock()
            .map_err(|_| AdmitRefusal::Unavailable)?
            .get(&binding)
            .cloned()
            .ok_or(AdmitRefusal::Revoked)?;
        let (released, on_release) = switchy_async::sync::oneshot::channel();
        let stream = ErasedIpcStream::new(Box::new(Holding {
            inner: stream,
            _hold: released,
        }));
        self.ingress
            .accept(
                match hold_back {
                    Some(reporter) => stream.with_hold_back(reporter),
                    None => stream,
                },
                binding,
            )
            .map_err(AdmitRefusal::from)?;
        Ok(on_release)
    }
}

impl bmux_plugin_runtime::rt::services::ScopeServices for HostAdmission {
    fn provides(&self, name: &str) -> bool {
        name == STREAM_ADMISSION_SERVICE
    }

    fn open(
        &self,
        name: &str,
        request: Vec<u8>,
        events: bmux_plugin_runtime::rt::services::StreamEvents,
    ) -> Option<bmux_plugin_runtime::rt::services::ServiceOutcome> {
        if name != STREAM_ADMISSION_SERVICE {
            return None;
        }
        match serde_json::from_slice::<AdmissionRequest>(&request).ok()? {
            AdmissionRequest::Bind {
                principal,
                connection_id,
            } => self.bind(principal, connection_id, &events),
            AdmissionRequest::Admit {
                binding,
                read,
                write,
                hold_back,
            } => {
                let frames = hold_back.then(|| HoldBackFrames::new(events.clone()));
                match self.admit(
                    binding,
                    (read, write),
                    frames.as_ref().map(HoldBackFrames::reporter),
                ) {
                    Ok(on_release) => {
                        events
                            .push(serde_json::to_vec(&Ok::<(), AdmitRefusal>(())).ok()?)
                            .ok()?;
                        if let Some(frames) = &frames {
                            frames.answered();
                        }
                        Some(Box::pin(async move {
                            let _ = on_release.await;
                            Vec::new()
                        }))
                    }
                    Err(refusal) => {
                        let outcome = serde_json::to_vec(&Err::<(), _>(refusal)).ok()?;
                        Some(Box::pin(async move { outcome }))
                    }
                }
            }
        }
    }
}

/// An admit call's hold-back frames: they follow the call's answer, so a
/// report made before it (there should be none: the server reports only
/// once the connection runs) waits for it.
struct HoldBackFrames {
    events: bmux_plugin_runtime::rt::services::StreamEvents,
    /// Whether the answer went out, and the latest report made before it.
    state: Arc<Mutex<(bool, Option<bool>)>>,
}

impl HoldBackFrames {
    fn new(events: bmux_plugin_runtime::rt::services::StreamEvents) -> Self {
        Self {
            events,
            state: Arc::default(),
        }
    }

    fn push(events: &bmux_plugin_runtime::rt::services::StreamEvents, held: bool) {
        if let Ok(frame) = serde_json::to_vec(&HoldBackFrame { held }) {
            let _ = events.push(frame);
        }
    }

    fn reporter(&self) -> HoldBackReporter {
        let (events, state) = (self.events.clone(), Arc::clone(&self.state));
        Arc::new(move |held| {
            let Ok(mut state) = state.lock() else { return };
            if state.0 {
                Self::push(&events, held);
            } else {
                state.1 = Some(held);
            }
        })
    }

    /// The answer went out: send what was reported before it.
    fn answered(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.0 = true;
        if let Some(held) = state.1.take() {
            Self::push(&self.events, held);
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_runtime::rt::guest::Client;
    use bmux_plugin_runtime::rt::host::PlugRtHost;
    use bmux_plugin_runtime::rt::io::{HandOff, HostIo};
    use bmux_plugin_runtime::rt::quic;
    use bmux_plugin_runtime::rt::services::StreamItem;
    use std::time::Duration;
    use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

    type Admitted = (ErasedIpcStream, Arc<StreamAdmissionBinding>);

    struct Server(switchy_async::sync::mpsc::UnboundedSender<Admitted>);

    impl StreamIngress for Server {
        fn accept(
            &self,
            stream: ErasedIpcStream,
            binding: Arc<StreamAdmissionBinding>,
        ) -> Result<(), StreamIngressError> {
            self.0
                .send((stream, binding))
                .map_err(|_| StreamIngressError::Unavailable)
        }
    }

    fn encode(request: &AdmissionRequest) -> Vec<u8> {
        serde_json::to_vec(request).unwrap()
    }

    async fn next(call: &mut bmux_plugin_runtime::rt::services::ServiceStream) -> StreamItem {
        switchy_async::time::timeout(Duration::from_secs(10), call.next())
            .await
            .expect("the host answers")
            .expect("the call is open")
    }

    /// The endpoints and connection a test stream lives on.
    type Kept = (quic::Endpoint, quic::Endpoint, quic::Connection);

    /// A QUIC stream's host objects in `scope`, and the peer's halves.
    async fn host_stream(
        client: &'static Client,
        scope: u64,
    ) -> ((u64, u64), quic::SendStream, quic::RecvStream, Kept) {
        let route = client.host_io(scope);
        let config = |alpns: Vec<Vec<u8>>| quic::EndpointConfig {
            alpns,
            relay: quic::RelayMode::Disabled,
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            ..quic::EndpointConfig::new(quic::SecretKey::generate())
        };
        let server = route
            .quic_bind(&config(vec![b"t/1".to_vec()]))
            .await
            .unwrap();
        let dialer = route.quic_bind(&config(Vec::new())).await.unwrap();
        let mut addr = quic::EndpointAddr::new(server.id());
        for bound in server.bound_sockets() {
            addr = addr.with_ip_addr(bound);
        }
        let accepting = {
            let server = server.clone();
            switchy_async::task::spawn(async move {
                server
                    .accept()
                    .await
                    .unwrap()
                    .unwrap()
                    .accept()
                    .await
                    .unwrap()
            })
        };
        let connection = dialer
            .connect(&addr, b"t/1", quic::TransportLimits::default())
            .await
            .unwrap();
        let accepted = accepting.await.unwrap();
        let (mut send, recv) = connection.open_bi().await.unwrap();
        send.write_all(b"ping").await.unwrap();
        let (peer_send, peer_recv) = accepted.accept_bi().await.unwrap();
        let HandOff::Remote(objects) = quic::hand_off(peer_send, peer_recv).unwrap() else {
            panic!("dynamic streams hand off host objects");
        };
        (objects.release(), send, recv, (server, dialer, connection))
    }

    /// The host's admission service: a held binding admits the scope's own
    /// streams as its principal, never another scope's, and closing the
    /// bind call revokes the binding.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dynamic_activation_admits_its_own_streams_under_a_held_binding() {
        let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.admission");
        let client: &'static Client =
            Box::leak(Box::new(unsafe { Client::adopt(host.table()) }.unwrap()));
        let quic_io = std::iter::once(&HostIo::Quic).collect();
        host.bind_scope(21, BackgroundTasks::new().with_host_io(quic_io));
        host.bind_scope(22, BackgroundTasks::new().with_host_io(quic_io));
        let (sender, mut admitted) = switchy_async::sync::mpsc::unbounded_channel();
        let host_ref: &'static PlugRtHost = host;
        let services = Arc::new(HostAdmission {
            plug_rt: host_ref,
            scope: 21,
            ingress: StreamIngressHandle::new(Arc::new(Server(sender))),
            bindings: Arc::default(),
            next: switchy_thread::sync::atomic::AtomicU64::new(1),
        });
        host.bind_scope_services(21, STREAM_ADMISSION_SERVICE, services);
        assert!(client.scope_service_provided(21, STREAM_ADMISSION_SERVICE));
        assert!(!client.scope_service_provided(22, STREAM_ADMISSION_SERVICE));

        let principal = Uuid::new_v4();
        let connection_id = Uuid::new_v4();
        let mut bind = client.scope_service_open(
            21,
            STREAM_ADMISSION_SERVICE,
            &encode(&AdmissionRequest::Bind {
                principal,
                connection_id,
            }),
            1,
        );
        let StreamItem::Event(frame) = next(&mut bind).await else {
            panic!("a bind call answers with its binding first");
        };
        let binding = serde_json::from_slice::<Bound>(&frame).unwrap().binding;

        // Another scope's stream objects are refused, untaken.
        let ((foreign_read, foreign_write), _foreign_send, _foreign_recv, _foreign) =
            host_stream(client, 22).await;
        let mut refused = client.scope_service_open(
            21,
            STREAM_ADMISSION_SERVICE,
            &encode(&AdmissionRequest::Admit {
                binding,
                read: foreign_read,
                write: foreign_write,
                hold_back: false,
            }),
            1,
        );
        let StreamItem::Terminal(outcome) = next(&mut refused).await else {
            panic!("a refused admission ends at once");
        };
        assert_eq!(
            serde_json::from_slice::<Result<(), AdmitRefusal>>(&outcome).unwrap(),
            Err(AdmitRefusal::Unavailable)
        );
        assert!(host.take_duplex(22, foreign_read, foreign_write).is_ok());

        // Its own stream is served as the binding's principal.
        let ((read, write), _send, mut recv, _kept) = host_stream(client, 21).await;
        let mut admit = client.scope_service_open(
            21,
            STREAM_ADMISSION_SERVICE,
            &encode(&AdmissionRequest::Admit {
                binding,
                read,
                write,
                hold_back: true,
            }),
            HOLD_BACK_WINDOW,
        );
        let StreamItem::Event(frame) = next(&mut admit).await else {
            panic!("an admitted stream is acknowledged");
        };
        assert_eq!(
            serde_json::from_slice::<Result<(), AdmitRefusal>>(&frame).unwrap(),
            Ok(())
        );
        let (stream, served) = admitted.recv().await.unwrap();
        assert_eq!(served.subject_id(), principal);
        assert_eq!(served.connection_id(), connection_id);
        // A binding id is only good for this scope's own calls.
        assert!(host.take_duplex(21, read, write).is_err(), "taken once");
        // The server's hold-back reports follow the answer on the call.
        let reporter = stream.hold_back().expect("a reporting admission");
        reporter(true);
        reporter(false);
        for held in [true, false] {
            let StreamItem::Event(frame) = next(&mut admit).await else {
                panic!("a hold-back frame");
            };
            assert_eq!(
                serde_json::from_slice::<HoldBackFrame>(&frame)
                    .unwrap()
                    .held,
                held
            );
        }

        // Releasing the stream ends the admit call; closing the bind call
        // revokes the binding.
        drop(stream);
        assert!(matches!(next(&mut admit).await, StreamItem::Terminal(_)));
        assert!(!served.is_revoked());
        drop(bind);
        switchy_async::time::timeout(Duration::from_secs(5), served.revoked())
            .await
            .expect("cancelling the bind call revokes the binding");
        let mut rest = [0; 1];
        let _ = recv.read(&mut rest).await;
        host.unbind_scope(21);
        host.unbind_scope(22);
    }
}
