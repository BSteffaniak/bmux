//! Asynchronous host service calls across the plug-rt boundary.
//!
//! A dynamic plugin's synchronous host route blocks its thread inside the
//! host callback. The asynchronous route instead starts the call as a host
//! task owned by the plugin instance's scope and lets the plugin await its
//! outcome with a real waker: the host wakes the plugin when the outcome is
//! ready, nothing polls on a timer. Dropping the plugin-side future cancels
//! the call (the host future is dropped), and scope teardown aborts calls
//! still in flight.
//!
//! The call is made through one invocation port, which carries its
//! authority; this module only moves the encoded request and outcome. The
//! SDK owns their encoding and the host resolves ports ([`PortServices`]).
//!
//! A streaming call ([`PortServices::stream`]) also carries request-scoped
//! event frames. The plugin grants a credit window: the host queues at most
//! that many undelivered frames ([`StreamEvents`]) and refuses a provider
//! event beyond it, so a stalled consumer surfaces as a failed emit at the
//! provider rather than unbounded memory or a silently dropped event. Each
//! frame the plugin takes returns its credit; the terminal outcome follows
//! the last frame.
use super::abi::{PlugRtV1, RT_PENDING, RT_READY, RT_TOO_SMALL, RtStatus};
use super::waker;
use std::{
    collections::VecDeque,
    fmt,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use switchy_thread::sync::{Arc, Mutex};

/// A host service call's encoded outcome, produced by the host.
pub type ServiceOutcome = Pin<Box<dyn Future<Output = Vec<u8>> + Send>>;

/// Host resolution of invocation ports to asynchronous service calls.
pub trait PortServices: Send + Sync {
    /// Start one call through invocation port `port`. Refusals (closed
    /// port, cancelled invocation, unsupported route) are encoded in the
    /// outcome like any other failure.
    fn call(&self, port: u64, request: Vec<u8>) -> ServiceOutcome;

    /// Start one streaming call through invocation port `port`, delivering
    /// its event frames to `events`. `None` when this host has no
    /// streaming route (the plugin sees `RT_UNSUPPORTED`, never a unary
    /// fallback).
    fn stream(&self, port: u64, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        let _ = (port, request, events);
        None
    }
}

/// Named services the host binds to one plugin scope's activation.
///
/// These carry host capabilities that belong to the activation rather than
/// to one invocation (the frontend prompt and action ports, for example), so
/// a dynamic plugin reaches the same live host objects a bundled plugin is
/// handed in process. A call is opened like a streaming service call: event
/// frames under the plugin's credit window, then one terminal outcome. The
/// binding is released with the scope ([`super::host::PlugRtHost::unbind_scope`]).
pub trait ScopeServices: Send + Sync {
    /// Whether this activation serves `name`.
    fn provides(&self, name: &str) -> bool;

    /// Open one call to service `name`, delivering its event frames to
    /// `events`. `None` when this activation does not serve `name`.
    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome>;
}

/// The most event frames a plugin may leave undelivered on one stream.
pub const MAX_STREAM_WINDOW: u32 = 1024;

/// The most bytes of event frames a stream queues before its consumer has
/// no credit: a frame is admitted while fewer are queued, so at most this
/// plus one frame is held.
pub const MAX_STREAM_WINDOW_BYTES: usize = 1024 * 1024;

/// Why a frame was not queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamRefused {
    /// The consumer holds no credit: `window` frames are undelivered.
    NoCredit { window: usize },
    /// The stream ended (cancelled, finished or its scope closed).
    Closed,
}
impl fmt::Display for StreamRefused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCredit { window } => write!(
                formatter,
                "stream consumer has no credit: {window} event frames undelivered"
            ),
            Self::Closed => formatter.write_str("stream closed"),
        }
    }
}
impl std::error::Error for StreamRefused {}

pub(crate) struct StreamSlot {
    pub(crate) scope: u64,
    window: usize,
    frames: VecDeque<Vec<u8>>,
    /// The bytes of `frames`.
    queued: usize,
    pub(crate) outcome: Option<Vec<u8>>,
    waiter: Option<Waker>,
    /// Host threads blocked in [`StreamEvents::push_blocking`] until a frame
    /// is taken or the stream ends.
    credit_waiters: Vec<std::thread::Thread>,
    /// The provider task awaiting credit ([`StreamEvents::poll_credit`]).
    credit_waker: Option<Waker>,
    closed: bool,
    pub(crate) abort: Option<switchy_async::task::AbortHandle>,
}
impl StreamSlot {
    pub(crate) fn new(scope: u64, window: u32) -> Self {
        Self {
            scope,
            window: usize::try_from(window.clamp(1, MAX_STREAM_WINDOW)).unwrap_or(1),
            frames: VecDeque::new(),
            queued: 0,
            outcome: None,
            waiter: None,
            credit_waiters: Vec::new(),
            credit_waker: None,
            closed: false,
            abort: None,
        }
    }
    /// Wake every host thread and task waiting for credit.
    fn wake_credit_waiters(&mut self) {
        for waiter in self.credit_waiters.drain(..) {
            waiter.unpark();
        }
        if let Some(waker) = self.credit_waker.take() {
            waker.wake();
        }
    }
    /// Whether the consumer holds credit for one more frame: fewer than
    /// `window` frames and [`MAX_STREAM_WINDOW_BYTES`] bytes are queued.
    fn has_credit(&self) -> bool {
        self.frames.len() < self.window && self.queued < MAX_STREAM_WINDOW_BYTES
    }
    fn enqueue(&mut self, frame: Vec<u8>) -> Option<Waker> {
        self.queued += frame.len();
        self.frames.push_back(frame);
        self.waiter.take()
    }
    /// Stop admitting frames and wake the plugin (and blocked pushers).
    pub(crate) fn close(&mut self) -> Option<Waker> {
        self.closed = true;
        self.wake_credit_waiters();
        self.waiter.take()
    }
    pub(crate) fn finish(&mut self, outcome: Vec<u8>) -> Option<Waker> {
        self.outcome = Some(outcome);
        self.close()
    }
    /// The next item for the plugin: a frame, or the terminal outcome once
    /// every frame was taken (`true`).
    pub(crate) fn peek(&self) -> Option<(&[u8], bool)> {
        if let Some(frame) = self.frames.front() {
            return Some((frame, false));
        }
        self.outcome.as_deref().map(|outcome| (outcome, true))
    }
    /// Wake `waker` on the next item.
    pub(crate) fn wait(&mut self, waker: &Waker) {
        self.waiter = Some(waker.clone());
    }
    /// Drop the item [`Self::peek`] returned (its credit returns).
    pub(crate) fn taken(&mut self, terminal: bool) {
        if !terminal {
            if let Some(frame) = self.frames.pop_front() {
                self.queued -= frame.len();
            }
            self.wake_credit_waiters();
        }
    }
    pub(crate) const fn is_closed_without_outcome(&self) -> bool {
        self.closed && self.outcome.is_none()
    }
}

/// The event frames of one streaming call, shared by the host's provider
/// side (which pushes) and the plugin (which takes them).
#[derive(Clone)]
pub struct StreamEvents(pub(crate) Arc<Mutex<StreamSlot>>);
impl fmt::Debug for StreamEvents {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamEvents")
            .finish_non_exhaustive()
    }
}
impl StreamEvents {
    /// Queue one frame for the plugin, waking it.
    ///
    /// # Errors
    /// The consumer's credit window is full, or the stream ended.
    pub fn push(&self, frame: Vec<u8>) -> Result<(), StreamRefused> {
        let waker = {
            let mut slot = self
                .0
                .lock()
                .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
            if slot.closed {
                return Err(StreamRefused::Closed);
            }
            if !slot.has_credit() {
                return Err(StreamRefused::NoCredit {
                    window: slot.window,
                });
            }
            slot.enqueue(frame)
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    /// Whether the consumer holds credit for the next frame: `Pending` while
    /// its window is full, waking `cx` once it takes a frame or the stream
    /// ends. A provider that awaits this before each [`Self::push`] never
    /// sees [`StreamRefused::NoCredit`]: the stream flows at the consumer's
    /// pace, with at most one window queued.
    ///
    /// # Errors
    /// The stream ended ([`StreamRefused::Closed`]).
    pub fn poll_credit(&self, cx: &Context<'_>) -> Poll<Result<(), StreamRefused>> {
        let mut slot = self
            .0
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
        if slot.closed {
            return Poll::Ready(Err(StreamRefused::Closed));
        }
        if slot.has_credit() {
            return Poll::Ready(Ok(()));
        }
        // Registered under the lock `taken` and `close` wake under.
        match &mut slot.credit_waker {
            Some(waker) if waker.will_wake(cx.waker()) => {}
            waker => *waker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }

    /// The frames and bytes queued for the plugin now.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> (usize, usize) {
        let slot = self
            .0
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
        (slot.frames.len(), slot.queued)
    }

    /// End the stream from the provider side: no more frames are admitted,
    /// blocked pushers return [`StreamRefused::Closed`], and the plugin sees
    /// the stream closed once it took the frames already queued.
    pub fn close(&self) {
        let waker = self
            .0
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
            .close();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Queue one frame for the plugin, blocking this host thread while the
    /// consumer holds no credit: a stalled consumer stalls the producer, as
    /// a full bounded queue does, and nothing is dropped.
    ///
    /// It may block a host runtime worker, so a consumer that has to make
    /// progress while every worker is blocked here must take frames off the
    /// runtime (polling from its own thread, woken by the push itself).
    ///
    /// # Errors
    /// The stream ended ([`StreamRefused::Closed`]) before the frame was
    /// queued; the frame is not delivered.
    pub fn push_blocking(&self, frame: Vec<u8>) -> Result<(), StreamRefused> {
        let mut frame = Some(frame);
        loop {
            let waker = {
                let mut slot = self
                    .0
                    .lock()
                    .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
                if slot.closed {
                    return Err(StreamRefused::Closed);
                }
                if slot.has_credit() {
                    frame.take().map(|frame| slot.enqueue(frame))
                } else {
                    // Registered under the slot lock every `taken` and
                    // `close` takes, so their unpark cannot be missed; a
                    // spurious wake re-checks.
                    slot.credit_waiters.push(std::thread::current());
                    None
                }
            };
            match waker {
                Some(waker) => {
                    if let Some(waker) = waker {
                        waker.wake();
                    }
                    return Ok(());
                }
                None => std::thread::park(),
            }
        }
    }
}

/// One item of a plugin-side stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamItem {
    /// An event frame, in emission order.
    Event(Vec<u8>),
    /// The encoded terminal outcome; the stream is finished.
    Terminal(Vec<u8>),
}

/// Plugin-side handle of one streaming host service call. Dropping it before
/// the terminal outcome cancels the call on the host.
pub struct ServiceStream {
    table: &'static PlugRtV1,
    id: Option<u64>,
    matched: bool,
    refused: Option<RtStatus>,
    buffer: Vec<u8>,
}
impl fmt::Debug for ServiceStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServiceStream")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
impl ServiceStream {
    pub(crate) fn start(
        table: &'static PlugRtV1,
        matched: bool,
        scope: u64,
        port: u64,
        request: &[u8],
        window: u32,
    ) -> Self {
        let mut id = 0;
        let status = unsafe {
            (table.service_stream)(
                table.host,
                scope,
                port,
                // simulation-safe: a dynamic library's call to its host
                request.as_ptr(),
                request.len(),
                window,
                &raw mut id,
            )
        };
        let accepted = status == RT_READY;
        Self {
            table,
            id: accepted.then_some(id),
            matched,
            refused: (!accepted).then_some(status),
            buffer: vec![0; 4096],
        }
    }

    pub(crate) fn open_scoped(
        table: &'static PlugRtV1,
        matched: bool,
        scope: u64,
        name: &str,
        request: &[u8],
        window: u32,
    ) -> Self {
        let mut id = 0;
        let status = unsafe {
            (table.scope_service_open)(
                table.host,
                scope,
                super::abi::RtStr::new(name),
                // simulation-safe: a dynamic library's call to its host
                request.as_ptr(),
                request.len(),
                window,
                &raw mut id,
            )
        };
        let accepted = status == RT_READY;
        Self {
            table,
            id: accepted.then_some(id),
            matched,
            refused: (!accepted).then_some(status),
            buffer: vec![0; 4096],
        }
    }

    /// The host's synchronous refusal of this call, if it refused it.
    #[must_use]
    pub const fn refused(&self) -> Option<ServiceCallRefused> {
        match self.refused {
            Some(status) => Some(ServiceCallRefused(status)),
            None => None,
        }
    }

    /// The next frame or the terminal outcome, woken by the host.
    ///
    /// # Errors
    /// The host refused or released the stream.
    pub fn poll_next(&mut self, cx: &Context<'_>) -> Poll<Result<StreamItem, ServiceCallRefused>> {
        if let Some(status) = self.refused {
            return Poll::Ready(Err(ServiceCallRefused(status)));
        }
        let Some(id) = self.id else {
            return Poll::Ready(Err(ServiceCallRefused(super::abi::RT_CLOSED)));
        };
        loop {
            let mut length = 0;
            let mut terminal = 0_u32;
            let table = self.table;
            let buffer = &mut self.buffer;
            let status = waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
                (table.service_stream_poll)(
                    table.host,
                    id,
                    rtcx,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &raw mut length,
                    &raw mut terminal,
                )
            });
            match status {
                RT_READY => {
                    let bytes = self.buffer[..length].to_vec();
                    if terminal == 1 {
                        // The host released the finished stream.
                        self.id = None;
                        return Poll::Ready(Ok(StreamItem::Terminal(bytes)));
                    }
                    return Poll::Ready(Ok(StreamItem::Event(bytes)));
                }
                RT_PENDING => return Poll::Pending,
                RT_TOO_SMALL => self.buffer.resize(length, 0),
                other => {
                    self.id = None;
                    return Poll::Ready(Err(ServiceCallRefused(other)));
                }
            }
        }
    }

    /// Await the next frame or the terminal outcome.
    ///
    /// # Errors
    /// The host refused or released the stream.
    pub async fn next(&mut self) -> Result<StreamItem, ServiceCallRefused> {
        std::future::poll_fn(|cx| self.poll_next(cx)).await
    }
}
impl Drop for ServiceStream {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            unsafe { (self.table.service_stream_cancel)(self.table.host, id) };
        }
    }
}

/// Start a streaming call through `port` in the instance scope entered on
/// this thread, when this image is a dynamic plugin with an installed host
/// table.
#[must_use]
pub fn stream_current(port: u64, request: &[u8], window: u32) -> Option<ServiceStream> {
    if !super::is_dynamic_build() {
        return None;
    }
    let scope = super::scope::current_remote();
    super::guest::installed().map(|client| client.service_stream(scope, port, request, window))
}

/// Whether the activation of instance scope `scope` serves activation
/// service `name`, when this image is a dynamic plugin with an installed
/// host table.
#[must_use]
pub fn scope_service_provided(scope: u64, name: &str) -> bool {
    if !super::is_dynamic_build() || scope == 0 {
        return false;
    }
    super::guest::installed().is_some_and(|client| client.scope_service_provided(scope, name))
}

/// Open one call to activation service `name` of instance scope `scope`,
/// when this image is a dynamic plugin with an installed host table.
#[must_use]
pub fn open_scope_service(
    scope: u64,
    name: &str,
    request: &[u8],
    window: u32,
) -> Option<ServiceStream> {
    if !super::is_dynamic_build() || scope == 0 {
        return None;
    }
    super::guest::installed().map(|client| client.scope_service_open(scope, name, request, window))
}

/// Start a call through `port` in the instance scope entered on this thread,
/// when this image is a dynamic plugin with an installed host table.
#[must_use]
pub fn call_current(port: u64, request: &[u8]) -> Option<ServiceCall> {
    if !super::is_dynamic_build() {
        return None;
    }
    let scope = super::scope::current_remote();
    super::guest::installed().map(|client| client.service_call(scope, port, request))
}

/// Plugin-side future of one asynchronous host service call.
pub struct ServiceCall {
    table: &'static PlugRtV1,
    id: Option<u64>,
    matched: bool,
    refused: Option<RtStatus>,
    buffer: Vec<u8>,
}
impl fmt::Debug for ServiceCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServiceCall")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Why the plug-rt route produced no outcome bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceCallRefused(pub RtStatus);
impl fmt::Display for ServiceCallRefused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "host refused the asynchronous service call (status {})",
            self.0
        )
    }
}
impl std::error::Error for ServiceCallRefused {}

impl ServiceCall {
    pub(crate) fn start(
        table: &'static PlugRtV1,
        matched: bool,
        scope: u64,
        port: u64,
        request: &[u8],
    ) -> Self {
        let mut id = 0;
        let status = unsafe {
            (table.service_call)(
                table.host,
                scope,
                port,
                // simulation-safe: a dynamic library's call to its host
                request.as_ptr(),
                request.len(),
                &raw mut id,
            )
        };
        let accepted = status == RT_READY;
        Self {
            table,
            id: accepted.then_some(id),
            matched,
            refused: (!accepted).then_some(status),
            buffer: vec![0; 4096],
        }
    }
}

impl Future for ServiceCall {
    type Output = Result<Vec<u8>, ServiceCallRefused>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(status) = this.refused {
            return Poll::Ready(Err(ServiceCallRefused(status)));
        }
        let Some(id) = this.id else {
            return Poll::Ready(Err(ServiceCallRefused(super::abi::RT_CLOSED)));
        };
        loop {
            let mut length = 0;
            let table = this.table;
            let buffer = &mut this.buffer;
            let status = waker::with_cx(cx.waker(), this.matched, |rtcx| unsafe {
                (table.service_poll)(
                    table.host,
                    id,
                    rtcx,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &raw mut length,
                )
            });
            match status {
                RT_READY => {
                    // The host released the finished call.
                    this.id = None;
                    return Poll::Ready(Ok(this.buffer[..length].to_vec()));
                }
                RT_PENDING => return Poll::Pending,
                RT_TOO_SMALL => this.buffer.resize(length, 0),
                other => {
                    this.id = None;
                    return Poll::Ready(Err(ServiceCallRefused(other)));
                }
            }
        }
    }
}

impl Drop for ServiceCall {
    fn drop(&mut self) {
        // An unfinished call is cancelled: the host drops its future.
        if let Some(id) = self.id.take() {
            unsafe { (self.table.service_cancel)(self.table.host, id) };
        }
    }
}
