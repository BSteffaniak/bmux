//! A dynamic recording plugin's end of the host recording bridge.
//!
//! A bundled activation installs its sink in the host's state, so the host's
//! producers call it directly. A dynamic one attaches to the bridge the host
//! offered it ([`bmux_recording_bridge::SINK_SERVICE`]) and feeds every event
//! the host streams into the same sink, in order (the sink blocks on a full
//! writer queue, which stalls the host's producer through the bridge's
//! credit, as the bundled queue would).
//!
//! The consumer is one job on the blocking pool that parks until the host
//! pushes ([`Attached::next_blocking`]): host producers may block runtime
//! workers while they wait for credit, so taking events must never need one.
//!
//! The runtimes report what their active recordings keep before a recording
//! starts ([`InterestReporter`]), so the host forwards the very next event.
//! [`HostCapture::flush`] waits until every event the host finished pushing
//! reached the runtimes, which stopping or finalizing a recording does first:
//! a push the host completed is either taken by the consumer or still queued
//! on the stream, so once the consumer finds the stream empty after the flush
//! began, everything pushed before it was fed. The stream never holds more
//! than its window, so it was also fed once the consumer took that many events:
//! under steady output the stream may never be empty. Deactivation stops the
//! consumer and drains what is left on its own operation
//! ([`HostCapture::drain`]).
use bmux_plugin_sdk::rt;
use bmux_recording_bridge::{ATTACH_WINDOW, Attached, CaptureFilter, Frame, Next, RemoteBridge};
use bmux_recording_runtime::RecordingSinkHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The manual runtime's interest slot.
pub(crate) const MANUAL: usize = 0;
/// The rolling runtime's interest slot.
pub(crate) const ROLLING: usize = 1;

/// The union of the runtimes' interest, as the host applies it.
struct InterestBoard {
    remote: RemoteBridge,
    slots: Mutex<[Option<CaptureFilter>; 2]>,
}

/// One runtime's interest slot.
#[derive(Clone)]
pub(crate) struct InterestReporter {
    board: Arc<InterestBoard>,
    slot: usize,
}

impl std::fmt::Debug for InterestReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterestReporter")
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}

impl InterestReporter {
    /// Replace this runtime's interest; the host applied it when this
    /// returns.
    pub(crate) fn set(&self, filter: Option<CaptureFilter>) -> Result<(), String> {
        let mut slots = self
            .board
            .slots
            .lock()
            .map_err(|_| "recording interest poisoned".to_string())?;
        slots[self.slot] = filter;
        // Sent under the lock: updates reach the host in order.
        self.board
            .remote
            .interest(slots.iter().flatten().cloned().collect())
    }
}

/// What the consumer and its callers share.
struct Shared {
    /// Flushes requested so far.
    requested: AtomicU64,
    /// Requests the consumer answered, having fed every event pushed before them.
    drained: AtomicU64,
    /// The consumer stopped for good (the host ended the stream).
    ended: AtomicBool,
    /// Deactivation wants the stream back.
    stopping: AtomicBool,
    /// The consumer's thread, unparked for a flush or a stop.
    consumer: Mutex<Option<std::thread::Thread>>,
    /// Wakes flush waiters.
    progress: switchy_async::sync::Notify,
}

impl Shared {
    fn wake_consumer(&self) {
        if let Ok(consumer) = self.consumer.lock()
            && let Some(thread) = consumer.as_ref()
        {
            thread.unpark();
        }
    }
}

/// The stream a stopped consumer hands back.
type Returned = Option<Attached>;

/// The activation's attachment to the host bridge.
pub(crate) struct HostCapture {
    remote: RemoteBridge,
    board: Arc<InterestBoard>,
    shared: Arc<Shared>,
    sink: Mutex<Option<RecordingSinkHandle>>,
    consumer: Mutex<Option<rt::JoinHandle<Returned>>>,
    /// The stream deactivation took back, held until detached.
    returned: Mutex<Option<Attached>>,
}

fn locked<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, String> {
    mutex
        .lock()
        .map_err(|_| "recording host capture poisoned".to_string())
}

impl HostCapture {
    pub(crate) fn new(remote: RemoteBridge) -> Arc<Self> {
        Arc::new(Self {
            remote,
            board: Arc::new(InterestBoard {
                remote,
                slots: Mutex::new([None, None]),
            }),
            shared: Arc::new(Shared {
                requested: AtomicU64::new(0),
                drained: AtomicU64::new(0),
                ended: AtomicBool::new(true),
                stopping: AtomicBool::new(false),
                consumer: Mutex::new(None),
                progress: switchy_async::sync::Notify::new(),
            }),
            sink: Mutex::new(None),
            consumer: Mutex::new(None),
            returned: Mutex::new(None),
        })
    }

    pub(crate) fn reporter(&self, slot: usize) -> InterestReporter {
        InterestReporter {
            board: Arc::clone(&self.board),
            slot,
        }
    }

    /// Attach and feed the host's events into `sink` until detached.
    pub(crate) fn attach(&self, sink: RecordingSinkHandle) -> Result<(), String> {
        let mut consumer = locked(&self.consumer)?;
        if consumer.is_some() || locked(&self.returned)?.is_some() {
            return Err("recording sink already attached".into());
        }
        let attached = self.remote.attach()?;
        self.shared.ended.store(false, Ordering::Release);
        self.shared.stopping.store(false, Ordering::Release);
        *locked(&self.sink)? = Some(sink.clone());
        let (remote, shared) = (self.remote, Arc::clone(&self.shared));
        *consumer = Some(rt::spawn_blocking_named(
            "recording-host-capture",
            move || consume(attached, &sink, remote, &shared),
        ));
        Ok(())
    }

    /// Wait until every event the host finished pushing before this call
    /// reached the runtimes.
    pub(crate) async fn flush(&self) -> Result<(), String> {
        if self.shared.ended.load(Ordering::Acquire) {
            return Ok(());
        }
        let request = self.shared.requested.fetch_add(1, Ordering::AcqRel) + 1;
        self.shared.wake_consumer();
        loop {
            let mut notified = std::pin::pin!(self.shared.progress.notified());
            // Registered before checking, so progress cannot slip between.
            notified.as_mut().enable();
            if self.shared.drained.load(Ordering::Acquire) >= request {
                return Ok(());
            }
            if self.shared.ended.load(Ordering::Acquire) {
                return Err("the recording host capture ended before it caught up".into());
            }
            notified.await;
        }
    }

    /// Stop the consumer and feed every event already pushed, on the calling
    /// operation (deactivation starts no new work of its own scope). The
    /// stream stays attached until [`Self::detach`].
    pub(crate) async fn drain(&self) -> Result<(), String> {
        let consumer = locked(&self.consumer)?.take();
        let Some(consumer) = consumer else {
            return Ok(());
        };
        self.shared.stopping.store(true, Ordering::Release);
        self.shared.wake_consumer();
        let Ok(Some(mut attached)) = consumer.await else {
            // The host ended the stream: nothing more can arrive.
            return Ok(());
        };
        let sink = locked(&self.sink)?
            .clone()
            .ok_or_else(|| "recording host capture has no sink".to_string())?;
        let remote = self.remote;
        let attached =
            bmux_plugin_sdk::author::blocking("recording-host-capture-drain", move || {
                while let Some(frame) = attached.try_next() {
                    feed(frame, &sink, remote);
                }
                attached
            })
            .await
            .map_err(|error| error.message)?;
        *locked(&self.returned)? = Some(attached);
        Ok(())
    }

    /// Detach: the host withdraws its forwarding sink.
    pub(crate) fn detach(&self) -> Result<(), String> {
        if locked(&self.consumer)?.take().is_some() {
            // The consumer ends with its stream; dropping that detaches.
            self.shared.stopping.store(true, Ordering::Release);
            self.shared.wake_consumer();
        }
        locked(&self.returned)?.take();
        locked(&self.sink)?.take();
        if let Ok(mut slots) = self.board.slots.lock() {
            *slots = [None, None];
        }
        self.shared.ended.store(true, Ordering::Release);
        self.shared.progress.notify_waiters();
        Ok(())
    }
}

impl Drop for HostCapture {
    fn drop(&mut self) {
        let _ = self.detach();
    }
}

/// Feed one event to `sink`, answering a checked one.
fn feed(frame: Result<Frame, String>, sink: &RecordingSinkHandle, remote: RemoteBridge) {
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => {
            switchy_log::warn!(%error, "undecodable host recording event dropped");
            return;
        }
    };
    if frame.checked {
        let result = sink.0.record_checked(frame.kind, frame.payload, frame.meta);
        if let Err(error) = remote.ack(frame.seq, result) {
            switchy_log::warn!(%error, seq = frame.seq, "recording acknowledgement not delivered");
        }
    } else {
        sink.0.record(frame.kind, frame.payload, frame.meta);
    }
}

/// Feed the attachment's events to `sink` on this blocking-pool thread,
/// answering flushes whenever the stream is empty or a whole window was fed
/// since they came, until the host ends the stream or deactivation stops it
/// (handing the stream back).
fn consume(
    mut attached: Attached,
    sink: &RecordingSinkHandle,
    remote: RemoteBridge,
    shared: &Shared,
) -> Returned {
    if let Ok(mut consumer) = shared.consumer.lock() {
        *consumer = Some(std::thread::current());
    }
    // The flushes being answered, and how many events may still precede them.
    let mut preceding: Option<(u64, u32)> = None;
    let returned = loop {
        if shared.stopping.load(Ordering::Acquire) {
            break Some(attached);
        }
        // Read before looking: a flush requested by now follows every push
        // it waits for, so the stream holds any that were not fed.
        let requested = shared.requested.load(Ordering::Acquire);
        if preceding.is_none() && requested != shared.drained.load(Ordering::Acquire) {
            preceding = Some((requested, ATTACH_WINDOW));
        }
        if let Some(frame) = attached.try_next() {
            feed(frame, sink, remote);
            if let Some((flushes, events)) = &mut preceding {
                *events -= 1;
                if *events == 0 {
                    shared.drained.store(*flushes, Ordering::Release);
                    shared.progress.notify_waiters();
                    preceding = None;
                }
            }
            continue;
        }
        preceding = None;
        // Nothing queued: every push completed before those flushes was fed.
        shared.drained.store(requested, Ordering::Release);
        shared.progress.notify_waiters();
        match attached.next_blocking(|| {
            shared.stopping.load(Ordering::Acquire)
                || shared.requested.load(Ordering::Acquire) != requested
        }) {
            Next::Frame(frame) => feed(frame, sink, remote),
            Next::Interrupted => {}
            Next::Ended => break None,
        }
    };
    if let Ok(mut consumer) = shared.consumer.lock() {
        consumer.take();
    }
    if returned.is_none() {
        shared.ended.store(true, Ordering::Release);
        shared.progress.notify_waiters();
    }
    returned
}
