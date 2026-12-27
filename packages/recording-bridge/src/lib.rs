//! Host recording events and configuration for a recording plugin in either
//! packaging mode.
//!
//! The host's recording producers (pane output, input, protocol replies,
//! images) write through the producer sink the host offers them as a host
//! port ([`take_producer`]): the host's [`SinkCell`]. A bundled recording
//! plugin installs its sink there in process. A dynamic one cannot hand the
//! host a Rust object, so the host composition offers it a
//! [`RecordingBridge`] as the host port [`SINK_SERVICE`] ([`take_bridge`]),
//! to the recording plugin alone (pane input carries secrets). Through it
//! the plugin:
//!
//! - reads the host-selected recording configuration (opaque bytes the host
//!   composition encoded);
//! - attaches: the bridge installs a forwarding sink in the host's slot and
//!   streams every recorded event to the plugin, in order. A push waits for
//!   the plugin's credit, so a stalled consumer blocks the producer exactly
//!   as a full bundled writer queue does; nothing is dropped;
//! - states its interest (which events its active recordings keep), applied
//!   before the request returns, so the forwarding sink's `accepts` answers
//!   locally and a recording started now sees the very next event;
//! - acknowledges each checked record, which the producer waits for.
//!
//! Every request except the attach stream is answered synchronously while
//! the plugin's open call runs, so the plugin side ([`RemoteBridge`]) needs
//! no executor for them.
//!
//! Producers block on any thread, runtime workers included (the pane
//! runtime's input handlers record on them). So the plugin takes events off
//! the runtime: [`Attached::next_blocking`] parks its own thread until the
//! host pushes, and the host's push wakes it directly. A producer holding
//! every runtime worker can therefore never starve the consumer that would
//! return its credit.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use bmux_plugin_runtime::rt::services::{
    ScopeServices, ServiceOutcome, ServiceStream, StreamEvents, StreamItem,
};
use bmux_recording_protocol::{RecordingEventKind, RecordingPayload as ProtocolRecordingPayload};
use bmux_recording_runtime::{RecordMeta, RecordingSink, RecordingSinkHandle};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::task::{Context, Poll, Waker};
use switchy_thread::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex, RwLock};

type RecordingPayload = ProtocolRecordingPayload<bmux_ipc::Event, bmux_ipc::ErrorCode>;

/// The activation service a host offers the recording plugin.
pub const SINK_SERVICE: &str = "bmux.recording-sink";

/// The plugin a host offers [`SINK_SERVICE`] to.
pub const RECORDING_PLUGIN_ID: &str = "bmux.recording";

/// Events the host may push before the plugin takes one.
pub const ATTACH_WINDOW: u32 = 256;

/// Where the host keeps the recording sink its producers write to.
pub trait SinkSlot: Send + Sync {
    /// Make `sink` the host's recording sink.
    ///
    /// # Errors
    /// A sink is already installed, or the slot is unavailable.
    fn install(&self, sink: RecordingSinkHandle) -> Result<(), String>;

    /// Withdraw the installed sink; handles producers retained stop
    /// recording.
    ///
    /// # Errors
    /// The slot is unavailable.
    fn remove(&self) -> Result<(), String>;
}

/// A slot that holds the sink itself. Offered to producers, it is their
/// sink: it forwards to whatever is installed and withdraws with it, so a
/// handle a producer retained stops recording too.
#[derive(Default)]
pub struct SinkCell(Mutex<Option<RecordingSinkHandle>>);

impl SinkCell {
    /// The installed sink, if any.
    #[must_use]
    pub fn current(&self) -> Option<RecordingSinkHandle> {
        self.0.lock().ok().and_then(|slot| slot.clone())
    }
}

impl SinkSlot for SinkCell {
    fn install(&self, sink: RecordingSinkHandle) -> Result<(), String> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| "recording sink slot poisoned".to_string())?;
        if slot.is_some() {
            return Err("recording sink already installed".into());
        }
        *slot = Some(sink);
        Ok(())
    }

    fn remove(&self) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "recording sink slot poisoned".to_string())?
            .take();
        Ok(())
    }
}

impl RecordingSink for SinkCell {
    fn record(&self, kind: RecordingEventKind, payload: RecordingPayload, meta: RecordMeta) {
        if let Some(sink) = self.current() {
            sink.0.record(kind, payload, meta);
        }
    }

    fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        self.current()
            .is_some_and(|sink| sink.0.accepts(kind, meta))
    }

    fn record_checked(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
    ) -> Result<(), String> {
        self.current()
            .ok_or_else(|| "recording sink withdrawn".to_string())?
            .0
            .record_checked(kind, payload, meta)
    }
}

/// Which events one active recording keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureFilter {
    /// Only events of this session, or every session.
    pub session: Option<switchy_uuid::Uuid>,
    /// The kinds it keeps.
    pub kinds: Vec<RecordingEventKind>,
    /// Whether it keeps pane input.
    pub capture_input: bool,
}

impl CaptureFilter {
    /// Whether an event of `kind` with `meta` is kept.
    #[must_use]
    pub fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        self.session
            .is_none_or(|session| meta.session_id == Some(session))
            && self.kinds.contains(&kind)
            && (!matches!(kind, RecordingEventKind::PaneInputRaw) || self.capture_input)
    }
}

/// One recorded event, as the plugin receives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    /// Position in the attachment's stream, from 1.
    pub seq: u64,
    pub kind: RecordingEventKind,
    pub payload: RecordingPayload,
    pub meta: RecordMeta,
    /// The producer waits for [`RemoteBridge::ack`] with this frame's result.
    pub checked: bool,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Config,
    Attach,
    Interest { filters: Vec<CaptureFilter> },
    Ack { seq: u64, error: Option<String> },
}

mod ports;
pub use ports::{
    BridgeRoute, PRODUCER_SERVICE, bridge_binder, offer_bridge, offer_producer, producer_binder,
    take_bridge, take_producer,
};

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    bmux_codec::to_vec(value).map_err(|error| error.to_string())
}

fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    bmux_codec::from_bytes(bytes).map_err(|error| error.to_string())
}

fn ready(bytes: Vec<u8>) -> ServiceOutcome {
    Box::pin(async move { bytes })
}

/// The host side: configuration and the sink slot one recording plugin
/// activation reaches, in process or as [`SINK_SERVICE`].
#[derive(Clone)]
pub struct RecordingBridge(Arc<Shared>);

struct Shared {
    config: Vec<u8>,
    slot: Arc<dyn SinkSlot>,
    /// The dynamic plugin's attachment, while its stream is open.
    attachment: Mutex<Option<Arc<Attachment>>>,
    /// A bundled plugin installed its sink directly.
    local: AtomicBool,
    next: AtomicU64,
}

impl RecordingBridge {
    /// A bridge serving `config` (the host composition's encoding of the
    /// plugin's configuration) and installing sinks into `slot`.
    #[must_use]
    pub fn new(config: Vec<u8>, slot: Arc<dyn SinkSlot>) -> Self {
        Self(Arc::new(Shared {
            config,
            slot,
            attachment: Mutex::new(None),
            local: AtomicBool::new(false),
            next: AtomicU64::new(1),
        }))
    }

    /// The host-selected recording configuration.
    #[must_use]
    pub fn config(&self) -> &[u8] {
        &self.0.config
    }

    /// A bundled plugin's own sink becomes the host's sink (the in-process
    /// path, unchanged: producers call it directly).
    ///
    /// # Errors
    /// A sink is already installed, locally or by an attachment.
    pub fn install_local(&self, sink: RecordingSinkHandle) -> Result<(), String> {
        let attachment = self
            .0
            .attachment
            .lock()
            .map_err(|_| "recording bridge poisoned".to_string())?;
        if attachment.is_some() || self.0.local.swap(true, Ordering::AcqRel) {
            return Err("recording sink already installed".into());
        }
        drop(attachment);
        self.0.slot.install(sink).inspect_err(|_| {
            self.0.local.store(false, Ordering::Release);
        })
    }

    /// Withdraw a sink [`Self::install_local`] installed.
    ///
    /// # Errors
    /// The slot is unavailable.
    pub fn remove_local(&self) -> Result<(), String> {
        if self.0.local.swap(false, Ordering::AcqRel) {
            self.0.slot.remove()?;
        }
        Ok(())
    }

    /// This bridge as the plug-rt activation service [`SINK_SERVICE`].
    #[must_use]
    pub fn services(&self) -> Arc<dyn ScopeServices> {
        Arc::new(self.clone())
    }

    fn current(&self) -> Option<Arc<Attachment>> {
        self.0.attachment.lock().ok()?.clone()
    }

    fn attach(&self, events: StreamEvents) -> Option<ServiceOutcome> {
        let mut current = self.0.attachment.lock().ok()?;
        if current.is_some() || self.0.local.load(Ordering::Acquire) {
            return None;
        }
        let attachment = Arc::new(Attachment {
            id: self.0.next.fetch_add(1, Ordering::Relaxed),
            events,
            filters: RwLock::new(Vec::new()),
            next_seq: Mutex::new(1),
            acks: Mutex::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
        });
        self.0
            .slot
            .install(RecordingSinkHandle::from_arc(Arc::new(ForwardSink(
                Arc::clone(&attachment),
            ))))
            .ok()?;
        *current = Some(Arc::clone(&attachment));
        drop(current);
        let held = Detach {
            shared: Arc::clone(&self.0),
            attachment,
        };
        // Open until the plugin ends it (cancelling this future) or its
        // scope is released (aborting it); either drops `held`.
        Some(Box::pin(async move {
            let _held = held;
            std::future::pending::<()>().await;
            Vec::new()
        }))
    }

    fn answer(&self, request: Request, events: &StreamEvents) -> Option<ServiceOutcome> {
        let answer = match request {
            Request::Config => self.0.config.clone(),
            Request::Attach => return None,
            Request::Interest { filters } => {
                let attachment = self.current()?;
                *attachment.filters.write().ok()? = filters;
                Vec::new()
            }
            Request::Ack { seq, error } => {
                let attachment = self.current()?;
                let waiter = attachment.acks.lock().ok()?.remove(&seq)?;
                // The producer may have given up (its stream closed).
                let _ = waiter.send(error.map_or(Ok(()), Err));
                Vec::new()
            }
        };
        // Answered while the plugin's open call runs: it reads this frame
        // without waiting.
        events.push(answer).ok()?;
        Some(ready(Vec::new()))
    }
}

impl ScopeServices for RecordingBridge {
    fn provides(&self, name: &str) -> bool {
        name == SINK_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != SINK_SERVICE {
            return None;
        }
        match decode::<Request>(&request).ok()? {
            Request::Attach => self.attach(events),
            request => self.answer(request, &events),
        }
    }
}

/// One dynamic plugin's open event stream.
struct Attachment {
    id: u64,
    events: StreamEvents,
    filters: RwLock<Vec<CaptureFilter>>,
    /// Held across a push: frames reach the stream in sequence order.
    next_seq: Mutex<u64>,
    acks: Mutex<BTreeMap<u64, switchy_thread::sync::mpsc::SyncSender<Result<(), String>>>>,
    closed: AtomicBool,
}

impl Attachment {
    fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self
                .filters
                .read()
                .is_ok_and(|filters| filters.iter().any(|filter| filter.accepts(kind, meta)))
    }

    fn detached() -> String {
        "recording sink detached".into()
    }

    /// Push one event, waiting for the plugin's credit.
    fn push(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
        ack: Option<switchy_thread::sync::mpsc::SyncSender<Result<(), String>>>,
    ) -> Result<(), String> {
        let mut next = self
            .next_seq
            .lock()
            .map_err(|_| "recording bridge poisoned".to_string())?;
        let seq = *next;
        let frame = encode(&Frame {
            seq,
            kind,
            payload,
            meta,
            checked: ack.is_some(),
        })?;
        if let Some(ack) = ack {
            let mut acks = self
                .acks
                .lock()
                .map_err(|_| "recording bridge poisoned".to_string())?;
            // Checked under the lock `Detach` clears the waiters under.
            if self.closed.load(Ordering::Acquire) {
                return Err(Self::detached());
            }
            acks.insert(seq, ack);
        }
        if self.events.push_blocking(frame).is_err() {
            if let Ok(mut acks) = self.acks.lock() {
                acks.remove(&seq);
            }
            return Err(Self::detached());
        }
        *next = seq + 1;
        Ok(())
    }
}

/// The host's sink while a dynamic plugin is attached.
struct ForwardSink(Arc<Attachment>);

impl RecordingSink for ForwardSink {
    fn record(&self, kind: RecordingEventKind, payload: RecordingPayload, meta: RecordMeta) {
        if self.0.accepts(kind, meta) {
            // A detached stream has no recording to keep it.
            let _ = self.0.push(kind, payload, meta, None);
        }
    }

    fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        self.0.accepts(kind, meta)
    }

    fn record_checked(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
    ) -> Result<(), String> {
        if self.0.closed.load(Ordering::Acquire) {
            return Err(Attachment::detached());
        }
        let (sender, receiver) = switchy_thread::sync::mpsc::sync_channel(1);
        self.0.push(kind, payload, meta, Some(sender))?;
        receiver.recv().map_err(|_| {
            "recording sink detached before the recording plugin acknowledged this checked \
                 record: the plugin deactivated or its event stream closed with it in flight"
                .to_string()
        })?
    }
}

/// Ends an attachment when its stream ends.
struct Detach {
    shared: Arc<Shared>,
    attachment: Arc<Attachment>,
}

impl Drop for Detach {
    fn drop(&mut self) {
        self.attachment.closed.store(true, Ordering::Release);
        // Blocked producers return; waiting checked records fail.
        self.attachment.events.close();
        if let Ok(mut acks) = self.attachment.acks.lock() {
            acks.clear();
        }
        if let Ok(mut current) = self.shared.attachment.lock()
            && current
                .as_ref()
                .is_some_and(|current| current.id == self.attachment.id)
        {
            current.take();
            let _ = self.shared.slot.remove();
        }
    }
}

/// The plugin side of [`SINK_SERVICE`], for a dynamic plugin's activation
/// in instance scope `scope`.
#[derive(Clone, Copy)]
pub struct RemoteBridge {
    scope: u64,
    /// The plug-rt client this image installed, or one a test adopted.
    client: Option<&'static bmux_plugin_runtime::rt::guest::Client>,
}

impl std::fmt::Debug for RemoteBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteBridge")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

fn now<T>(poll: impl FnOnce(&mut Context<'_>) -> Poll<T>) -> Option<T> {
    match poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

impl RemoteBridge {
    /// The bridge the host offered the activation of instance scope `scope`,
    /// if it offered one (only inside a dynamic plugin).
    #[must_use]
    pub fn for_instance(scope: u64) -> Option<Self> {
        bmux_plugin_runtime::rt::services::scope_service_provided(scope, SINK_SERVICE).then_some(
            Self {
                scope,
                client: None,
            },
        )
    }

    /// The bridge served to `scope` through `client` (a host test drives
    /// the plugin side through the exact plug-rt boundary this way).
    #[must_use]
    pub fn through(
        client: &'static bmux_plugin_runtime::rt::guest::Client,
        scope: u64,
    ) -> Option<Self> {
        client
            .scope_service_provided(scope, SINK_SERVICE)
            .then_some(Self {
                scope,
                client: Some(client),
            })
    }

    fn open(&self, request: &Request, window: u32) -> Result<ServiceStream, String> {
        let request = encode(request)?;
        let call = match self.client {
            Some(client) => {
                Some(client.scope_service_open(self.scope, SINK_SERVICE, &request, window))
            }
            None => bmux_plugin_runtime::rt::services::open_scope_service(
                self.scope,
                SINK_SERVICE,
                &request,
                window,
            ),
        }
        .ok_or_else(|| {
            "the recording sink bridge is reachable only from a dynamic plugin".to_string()
        })?;
        if let Some(refused) = call.refused() {
            return Err(format!(
                "host refused the recording sink request: {refused}"
            ));
        }
        Ok(call)
    }

    fn unary(&self, request: &Request) -> Result<Vec<u8>, String> {
        let mut call = self.open(request, 1)?;
        match now(|cx| call.poll_next(cx)) {
            Some(Ok(StreamItem::Event(answer))) => Ok(answer),
            Some(Ok(StreamItem::Terminal(_))) | None => {
                Err("the recording sink bridge did not answer".into())
            }
            Some(Err(refused)) => Err(format!("recording sink request failed: {refused}")),
        }
    }

    /// The host-selected configuration, as the host composition encoded it.
    ///
    /// # Errors
    /// The host refused or did not answer.
    pub fn config(&self) -> Result<Vec<u8>, String> {
        self.unary(&Request::Config)
    }

    /// Attach: the host's producers now write to this plugin.
    ///
    /// # Errors
    /// The host refused (another sink is installed).
    pub fn attach(&self) -> Result<Attached, String> {
        self.open(&Request::Attach, ATTACH_WINDOW).map(Attached)
    }

    /// Replace the attachment's interest; applied when this returns.
    ///
    /// # Errors
    /// Not attached, or the host refused.
    pub fn interest(&self, filters: Vec<CaptureFilter>) -> Result<(), String> {
        self.unary(&Request::Interest { filters }).map(drop)
    }

    /// Answer the checked frame `seq`.
    ///
    /// # Errors
    /// Not attached, or no producer waits for `seq`.
    pub fn ack(&self, seq: u64, result: Result<(), String>) -> Result<(), String> {
        self.unary(&Request::Ack {
            seq,
            error: result.err(),
        })
        .map(drop)
    }
}

/// An open attachment's event stream. Dropping it detaches.
pub struct Attached(ServiceStream);

impl std::fmt::Debug for Attached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Attached").finish_non_exhaustive()
    }
}

impl Attached {
    fn frame(item: Result<StreamItem, impl std::fmt::Display>) -> Option<Result<Frame, String>> {
        match item {
            Ok(StreamItem::Event(bytes)) => Some(decode(&bytes)),
            Ok(StreamItem::Terminal(_)) | Err(_) => None,
        }
    }

    /// The next event, parking this thread until the host pushes one (the
    /// push wakes it directly, with no runtime involved) or until
    /// `interrupted` holds after an unpark of this thread.
    pub fn next_blocking(&mut self, interrupted: impl Fn() -> bool) -> Next {
        // simulation-safe: see `ThreadWaker`.
        let waker = Waker::from(std::sync::Arc::new(ThreadWaker(std::thread::current())));
        let cx = Context::from_waker(&waker);
        loop {
            match self.0.poll_next(&cx) {
                Poll::Ready(item) => {
                    return Self::frame(item).map_or(Next::Ended, Next::Frame);
                }
                Poll::Pending if interrupted() => return Next::Interrupted,
                // A wake (or an unpark) before parking leaves its token, so
                // none is lost; a spurious return polls again.
                // simulation-safe: see `ThreadWaker`.
                Poll::Pending => std::thread::park(),
            }
        }
    }

    /// The next event if one is already queued.
    pub fn try_next(&mut self) -> Option<Result<Frame, String>> {
        now(|cx| self.0.poll_next(cx)).and_then(Self::frame)
    }
}

/// What [`Attached::next_blocking`] returned.
#[derive(Debug)]
pub enum Next {
    /// An event, in order.
    Frame(Result<Frame, String>),
    /// `interrupted` held; nothing was taken.
    Interrupted,
    /// The host ended the attachment.
    Ended,
}

/// Wakes the thread parked in [`Attached::next_blocking`].
// simulation-safe: only a dynamic library's plugin waits here, and simulations load none.
struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

#[cfg(test)]
mod tests;
