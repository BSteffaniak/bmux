//! Asynchronous access to the process-wide input reader.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use switchy_async::stream::Stream;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_thread::sync::mpsc::{self, SyncSender};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::Event;
use super::reader::{self, Filter, InternalEvent, Waker};

/// A stream of input events from the process-wide reader.
///
/// Polling checks for an event without blocking. When none is ready, a helper
/// thread waits on the reader and wakes the task once input arrives, so
/// [`super::poll`] and [`super::read`] stay usable between polls. Dropping the
/// stream interrupts that wait.
pub struct EventStream {
    reader_waker: Option<Waker>,
    shutdown: Arc<AtomicBool>,
    wait: InputWait,
}

/// The helper thread that waits for input, one wait at a time.
struct InputWait {
    state: Arc<WaitState>,
    requests: SyncSender<()>,
}

#[derive(Default)]
struct WaitState {
    pending: AtomicBool,
    /// Of the last poll that found nothing. A wait outlives the poll that
    /// started it, which may have been a look at the stream that wakes nobody.
    waker: Mutex<Option<std::task::Waker>>,
}

impl InputWait {
    /// `wait` returns once input may be ready.
    fn new(wait: impl Fn() + Send + 'static) -> Self {
        let (requests, receiver) = mpsc::sync_channel::<()>(1);
        let state = Arc::new(WaitState::default());
        let shared = Arc::clone(&state);
        switchy_thread::thread::Builder::new()
            .name("bmux-terminal-events".to_owned())
            .spawn(move || {
                while receiver.recv() == Ok(()) {
                    wait();
                    // In this order: a poll that still sees the wait pending has
                    // stored its waker by now, and any other starts a new wait.
                    shared.pending.store(false, Ordering::SeqCst);
                    let waker = shared.lock_waker().take();
                    if let Some(waker) = waker {
                        waker.wake();
                    }
                }
            })
            .expect("spawn terminal event stream thread");
        Self { state, requests }
    }

    /// Wake `waker`, instead of any earlier one, once input arrives. Whether
    /// this started a wait.
    fn wake_on_input(&self, waker: &std::task::Waker) -> bool {
        self.state.lock_waker().replace(waker.clone());
        let started = !self.state.pending.swap(true, Ordering::SeqCst);
        if started {
            let _ = self.requests.send(());
        }
        started
    }
}

impl WaitState {
    fn lock_waker(&self) -> MutexGuard<'_, Option<std::task::Waker>> {
        self.waker.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for EventStream {
    fn default() -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        Self {
            reader_waker: reader::global_waker(),
            shutdown,
            wait: InputWait::new(move || {
                while !matches!(reader::poll_internal(None, Filter::Event), Ok(true)) {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                }
            }),
        }
    }
}

impl EventStream {
    /// Create a stream over the process-wide reader.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventStream").finish_non_exhaustive()
    }
}

impl Stream for EventStream {
    type Item = io::Result<Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match reader::poll_internal(Some(Duration::ZERO), Filter::Event) {
            Ok(true) => match reader::read_internal(Filter::Event) {
                Ok(InternalEvent::Event(event)) => Poll::Ready(Some(Ok(event))),
                Ok(_) => unreachable!("the event filter only accepts user-facing events"),
                Err(error) => Poll::Ready(Some(Err(error))),
            },
            Ok(false) => {
                self.wait.wake_on_input(cx.waker());
                Poll::Pending
            }
            Err(error) => Poll::Ready(Some(Err(error))),
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(waker) = &self.reader_waker {
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Woken(SyncSender<()>);

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn input_wakes_the_last_poll_not_the_one_that_started_the_wait() {
        let (arrive, input) = mpsc::channel::<()>();
        let wait = InputWait::new(move || {
            let _ = input.recv();
        });
        // A look at the stream that nobody waits on, as `now_or_never` does.
        assert!(wait.wake_on_input(std::task::Waker::noop()));

        let (woken, wakes) = mpsc::sync_channel(4);
        let task = std::task::Waker::from(Arc::new(Woken(woken)));
        assert!(!wait.wake_on_input(&task), "one wait serves both");
        arrive.send(()).unwrap();
        wakes
            .recv_timeout(Duration::from_secs(30))
            .expect("input woke the task");
    }
}
