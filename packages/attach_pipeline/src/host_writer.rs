//! The host terminal's writer, on its own thread.
//!
//! A host terminal that reads slowly (a remote session, a busy emulator) makes a blocking write
//! stall whoever writes. The attach client renders on its event loop, so it hands frames to a
//! thread that owns the host instead: bytes written are buffered, and `flush` hands them over in
//! order and returns at once. While the host has not taken everything handed to it, the client
//! renders nothing new; when the thread catches up it is woken and renders once, against what the
//! host now shows, so a slow host is shown the newest screen rather than every frame in between.
//! Before anything else writes to the host directly, `drain` waits until the thread has written
//! everything. A failed write is reported by the next write, flush or drain. A writer whose
//! caller does not wait for the host is held back once a few hand-offs are outstanding, so a
//! host that stops reading cannot make it queue without bound.

use std::io::{self, Write};
use switchy_thread::sync::mpsc;
use switchy_thread::sync::{Arc, Condvar, Mutex, PoisonError};
use switchy_thread::thread::JoinHandle;

/// Hand-offs outstanding before a flush waits for the host.
const MAX_PENDING: usize = 4;

/// Maximum number of empty frame buffers retained for zero-allocation reuse.
const MAX_RECYCLED_BUFFERS: usize = 2;

/// Upper bound on retained capacity for a recycled frame buffer (2 MiB).
///
/// Buffers that temporarily grew larger for an oversized frame are shrunk back
/// to this limit before returning to the reuse pool so steady-state memory does
/// not stay permanently inflated.
const MAX_RECYCLED_CAPACITY: usize = 2 * 1024 * 1024;

/// Writes to the host terminal from a dedicated thread (see the module documentation).
pub struct HostWriter {
    buffer: Vec<u8>,
    sender: Option<mpsc::Sender<Vec<u8>>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
    caught_up: Arc<switchy_async::sync::Notify>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    drained: Condvar,
}

#[derive(Default)]
struct State {
    /// Hand-offs the thread has not finished writing.
    pending: usize,
    error: Option<io::Error>,
}

impl Shared {
    fn state(&self) -> switchy_thread::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct WriterExitGuard {
    shared: Arc<Shared>,
    caught_up: Arc<switchy_async::sync::Notify>,
}

impl Drop for WriterExitGuard {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        if state.pending > 0 {
            state.pending = 0;
            state
                .error
                .get_or_insert_with(|| io::Error::from(io::ErrorKind::BrokenPipe));
            self.shared.drained.notify_all();
            drop(state);
            self.caught_up.notify_one();
        }
    }
}

fn recycle_buffer(mut buf: Vec<u8>, recycle_tx: &mpsc::SyncSender<Vec<u8>>) {
    if buf.capacity() == 0 {
        return;
    }
    buf.clear();
    if buf.capacity() > MAX_RECYCLED_CAPACITY {
        buf.shrink_to(MAX_RECYCLED_CAPACITY);
    }
    // Non-blocking: drop excess buffers once the pool is full or the owner dropped.
    let _ = recycle_tx.try_send(buf);
}

impl HostWriter {
    /// Start a thread that owns `host` and writes what is handed to it.
    ///
    /// # Errors
    /// Returns an error when the thread cannot be started.
    pub fn spawn<W: Write + Send + 'static>(host: W) -> io::Result<Self> {
        Self::spawn_with_thread_init(host, || {})
    }

    /// Start a thread that owns `host`, invoking `on_thread_start` once on the
    /// writer thread (`bmux-host-writer`) before it begins writing frames.
    ///
    /// # Errors
    /// Returns an error when the thread cannot be started.
    pub fn spawn_with_thread_init<W, F>(mut host: W, on_thread_start: F) -> io::Result<Self>
    where
        W: Write + Send + 'static,
        F: FnOnce() + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(MAX_RECYCLED_BUFFERS);
        let shared = Arc::new(Shared::default());
        let caught_up = Arc::new(switchy_async::sync::Notify::new());
        let thread = {
            let shared = Arc::clone(&shared);
            let caught_up = Arc::clone(&caught_up);
            switchy_thread::thread::Builder::new()
                .name("bmux-host-writer".into())
                .spawn(move || {
                    let _exit_guard = WriterExitGuard {
                        shared: Arc::clone(&shared),
                        caught_up: Arc::clone(&caught_up),
                    };
                    on_thread_start();
                    while let Ok(mut bytes) = receiver.recv() {
                        // Everything already handed over goes out in one write.
                        let mut taken = 1;
                        while let Ok(more) = receiver.try_recv() {
                            bytes.extend_from_slice(&more);
                            recycle_buffer(more, &recycle_tx);
                            taken += 1;
                        }
                        let written = host.write_all(&bytes).and_then(|()| host.flush());
                        // Return the buffer before signaling completion so a caller
                        // woken by `drain` or `caught_up` immediately reuses it.
                        recycle_buffer(bytes, &recycle_tx);
                        let mut state = shared.state();
                        state.pending = state.pending.saturating_sub(taken);
                        if let Err(error) = written {
                            state.error.get_or_insert(error);
                        }
                        let notify_caught_up = state.pending == 0;
                        shared.drained.notify_all();
                        drop(state);
                        if notify_caught_up {
                            caught_up.notify_one();
                        }
                    }
                })?
        };
        Ok(Self {
            buffer: Vec::new(),
            sender: Some(sender),
            recycle_rx,
            shared,
            caught_up,
            thread: Some(thread),
        })
    }

    /// Whether the host has not yet taken everything handed to it.
    #[must_use]
    pub fn backlogged(&self) -> bool {
        self.shared.state().pending > 0
    }

    /// Notified when the host has taken everything handed to it.
    #[must_use]
    pub fn caught_up(&self) -> Arc<switchy_async::sync::Notify> {
        Arc::clone(&self.caught_up)
    }

    /// Hand over what is buffered and wait until the host has taken everything.
    ///
    /// # Errors
    /// Returns the first failed write since the last error was reported.
    pub fn drain(&mut self) -> io::Result<()> {
        self.hand_off()?;
        self.wait_until_pending(0)
    }

    fn wait_until_pending(&self, at_most: usize) -> io::Result<()> {
        let mut state = self.shared.state();
        while state.pending > at_most {
            state = self
                .shared
                .drained
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.error.take().map_or(Ok(()), Err)
    }

    fn reported_error(&self) -> io::Result<()> {
        self.shared.state().error.take().map_or(Ok(()), Err)
    }

    fn hand_off(&mut self) -> io::Result<()> {
        self.reported_error()?;
        if self.buffer.is_empty() {
            return Ok(());
        }
        let Some(sender) = self.sender.as_ref() else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        self.shared.state().pending += 1;
        let next = self.recycle_rx.try_recv().unwrap_or_default();
        let bytes = std::mem::replace(&mut self.buffer, next);
        sender.send(bytes).map_err(|_| {
            self.shared.state().pending -= 1;
            io::Error::from(io::ErrorKind::BrokenPipe)
        })?;
        self.wait_until_pending(MAX_PENDING)
    }
}

impl Write for HostWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.reported_error()?;
        if self.buffer.is_empty()
            && self.buffer.capacity() == 0
            && let Ok(spare) = self.recycle_rx.try_recv()
        {
            self.buffer = spare;
        }
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// Hand what is buffered to the thread without waiting for the host.
    fn flush(&mut self) -> io::Result<()> {
        self.hand_off()
    }
}

impl Drop for HostWriter {
    fn drop(&mut self) {
        let _ = self.hand_off();
        // Closing the channel ends the thread once it has written everything.
        self.sender = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::mpsc::{Receiver, SyncSender};

    /// A host that takes one write at a time, when the test lets it, and records what it took.
    struct GatedHost {
        gate: Receiver<()>,
        taken: Arc<Mutex<Vec<u8>>>,
        fail: bool,
    }

    impl Write for GatedHost {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.gate
                .recv()
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
            if self.fail {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            self.taken.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn gated(fail: bool) -> (HostWriter, SyncSender<()>, Arc<Mutex<Vec<u8>>>) {
        let (open, gate) = mpsc::sync_channel(16);
        let taken = Arc::new(Mutex::new(Vec::new()));
        let writer = HostWriter::spawn(GatedHost {
            gate,
            taken: Arc::clone(&taken),
            fail,
        })
        .unwrap();
        (writer, open, taken)
    }

    #[test]
    fn a_flush_returns_before_the_host_takes_the_bytes_and_order_is_kept() {
        let (mut writer, open, taken) = gated(false);
        writer.write_all(b"one ").unwrap();
        writer.flush().unwrap();
        writer.write_all(b"two").unwrap();
        writer.flush().unwrap();
        // Nothing taken yet, and the flushes did not wait.
        assert!(writer.backlogged());
        assert_eq!(*taken.lock().unwrap(), b"");
        open.send(()).unwrap();
        open.send(()).unwrap();
        writer.drain().unwrap();
        assert!(!writer.backlogged());
        assert_eq!(*taken.lock().unwrap(), b"one two");
    }

    #[test]
    fn a_failed_host_write_is_reported_by_the_next_call() {
        let (mut writer, open, _) = gated(true);
        writer.write_all(b"frame").unwrap();
        open.send(()).unwrap();
        assert_eq!(
            writer.drain().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        // Reported once.
        writer.drain().unwrap();
    }

    #[test]
    fn dropping_the_writer_writes_what_is_left() {
        let (mut writer, open, taken) = gated(false);
        writer.write_all(b"restore").unwrap();
        open.send(()).unwrap();
        drop(writer);
        assert_eq!(*taken.lock().unwrap(), b"restore");
    }

    #[test]
    fn catching_up_wakes_a_waiter() {
        use switchy_async::future::FutureExt as _;
        let (mut writer, open, _) = gated(false);
        let caught_up = writer.caught_up();
        writer.write_all(b"frame").unwrap();
        writer.flush().unwrap();
        assert_eq!(caught_up.notified().now_or_never(), None);
        open.send(()).unwrap();
        writer.drain().unwrap();
        // The thread wakes the waiter just after it lets `drain` return, and the wake is kept
        // for a waiter that starts after it.
        bmux_test_support::wait::until("the wake", || {
            // Lets a simulated thread run, which a wait on the real clock does not.
            switchy_thread::thread::yield_now();
            caught_up.notified().now_or_never().is_some()
        });
    }

    #[test]
    fn buffer_capacity_is_recycled_across_frames_with_zero_steady_state_allocations() {
        let mut writer = HostWriter::spawn(io::sink()).unwrap();
        let frame = vec![b'a'; 8192];

        // Sequential frames (normal non-backlogged attach loop): exact same
        // allocation is reused on every frame after the first.
        writer.write_all(&frame).unwrap();
        let first_ptr = writer.buffer.as_ptr();
        let first_cap = writer.buffer.capacity();
        writer.drain().unwrap();

        for _ in 0..20 {
            writer.write_all(&frame).unwrap();
            assert_eq!(
                writer.buffer.as_ptr(),
                first_ptr,
                "sequential frames must reuse the exact recycled Vec allocation"
            );
            assert_eq!(writer.buffer.capacity(), first_cap);
            writer.drain().unwrap();
        }

        // Pipelined double-buffered hand-offs: steady-state ping-pong uses at
        // most MAX_RECYCLED_BUFFERS distinct allocations.
        let (mut writer, open, taken) = gated(false);
        let mut seen_ptrs = std::collections::BTreeSet::new();
        for _ in 0..16 {
            writer.write_all(&frame).unwrap();
            seen_ptrs.insert(writer.buffer.as_ptr() as usize);
            writer.flush().unwrap();
            open.send(()).unwrap();
            writer.drain().unwrap();
        }
        assert!(
            seen_ptrs.len() <= MAX_RECYCLED_BUFFERS,
            "expected at most {MAX_RECYCLED_BUFFERS} allocations, saw {}",
            seen_ptrs.len()
        );
        assert_eq!(taken.lock().unwrap().len(), 16 * frame.len());
    }

    #[test]
    fn oversized_frame_buffer_is_shrunk_before_recycling() {
        let mut writer = HostWriter::spawn(io::sink()).unwrap();
        let huge = vec![b'x'; MAX_RECYCLED_CAPACITY + 1024 * 1024];
        writer.write_all(&huge).unwrap();
        assert!(writer.buffer.capacity() > MAX_RECYCLED_CAPACITY);
        writer.drain().unwrap();

        writer.write_all(b"small").unwrap();
        assert!(
            writer.buffer.capacity() <= MAX_RECYCLED_CAPACITY,
            "oversized recycled buffer should shrink to <= {MAX_RECYCLED_CAPACITY}, got {}",
            writer.buffer.capacity()
        );
        assert!(writer.buffer.capacity() >= 5);
        writer.drain().unwrap();
    }

    #[test]
    fn coalesced_frames_keep_pool_bounded_and_recycle_cleanly() {
        let (mut writer, open, taken) = gated(false);
        for index in 0..4u8 {
            writer.write_all(&[b'a' + index; 256]).unwrap();
            writer.flush().unwrap();
        }
        // First write blocks on gate; releasing once lets the thread write the
        // first frame and coalesce remaining queued frames on the next take.
        open.send(()).unwrap();
        open.send(()).unwrap();
        open.send(()).unwrap();
        open.send(()).unwrap();
        writer.drain().unwrap();
        assert_eq!(taken.lock().unwrap().len(), 4 * 256);

        writer.write_all(&[b'z'; 256]).unwrap();
        assert!(writer.buffer.capacity() >= 256);
        open.send(()).unwrap();
        writer.drain().unwrap();
    }

    #[test]
    fn spawn_with_thread_init_runs_hook_on_writer_thread_before_writes() {
        use switchy_thread::sync::atomic::{AtomicBool, Ordering};

        struct OrderingHost {
            hook_ran: Arc<AtomicBool>,
            saw_hook_before_write: Arc<AtomicBool>,
        }

        impl Write for OrderingHost {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.hook_ran.load(Ordering::Acquire) {
                    self.saw_hook_before_write.store(true, Ordering::Release);
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let hook_ran = Arc::new(AtomicBool::new(false));
        let saw_hook_before_write = Arc::new(AtomicBool::new(false));
        let thread_name = Arc::new(Mutex::new(None));

        let mut writer = HostWriter::spawn_with_thread_init(
            OrderingHost {
                hook_ran: Arc::clone(&hook_ran),
                saw_hook_before_write: Arc::clone(&saw_hook_before_write),
            },
            {
                let hook_ran = Arc::clone(&hook_ran);
                let thread_name = Arc::clone(&thread_name);
                move || {
                    *thread_name.lock().unwrap() = std::thread::current().name().map(str::to_owned);
                    hook_ran.store(true, Ordering::Release);
                }
            },
        )
        .unwrap();

        writer.write_all(b"hello").unwrap();
        writer.drain().unwrap();

        assert!(hook_ran.load(Ordering::Acquire));
        assert!(saw_hook_before_write.load(Ordering::Acquire));
        assert_eq!(
            thread_name.lock().unwrap().as_deref(),
            Some("bmux-host-writer")
        );
    }
}
