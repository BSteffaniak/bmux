//! Waker plumbing for scoped operations: observer signals and a deadline timer.
//!
//! Operations are driven by real wakers end to end. [`OperationSignal`] is the
//! observer side: its waker is handed to [`super::LoadedExecution::poll`] and a
//! wake (author future, settlement, cancellation, guest host-wake callback)
//! releases exactly one waiting observer, synchronously or asynchronously.
//! The timer fires wakes at explicit instants only: caller-supplied operation
//! deadlines. Native guests must negotiate `CAP_HOST_WAKE_V1`; nothing is
//! repolled.

use bmux_plugin_runtime::run_shared::RunShared;
use bmux_plugin_sdk::{PluginError, Result};
use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::BinaryHeap,
    task::{Poll, Wake, Waker},
    // simulation-safe: only names the type; every reading is `switchy_time`'s
    time::Instant,
};
use switchy_thread::sync::{Arc, Condvar, Mutex, PoisonError};

#[derive(Default)]
struct SignalState {
    woken: bool,
    task: Option<Waker>,
}

/// A wake-driven observer of one operation. A wake that arrives before the
/// observer waits is retained, so wakes are never lost; spurious wakes only
/// cause one extra poll.
#[derive(Default)]
pub struct OperationSignal {
    state: Mutex<SignalState>,
    changed: Condvar,
}
impl Wake for OperationSignal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        let task = self.state.lock().ok().and_then(|mut state| {
            state.woken = true;
            state.task.take()
        });
        self.changed.notify_all();
        if let Some(task) = task {
            task.wake();
        }
    }
}
impl OperationSignal {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    #[must_use]
    pub fn waker(self: &Arc<Self>) -> Waker {
        Waker::from(Arc::clone(self))
    }
    /// Block the current thread until the next wake. For synchronous callers
    /// that cannot enter an async runtime; no periodic polling occurs.
    ///
    /// # Errors
    /// The signal state was poisoned.
    pub fn wait_blocking(&self) -> Result<()> {
        let state = self.state.lock().map_err(|_| poisoned())?;
        self.changed
            .wait_while(state, |state| !state.woken)
            .map_err(|_| poisoned())?
            .woken = false;
        Ok(())
    }
    /// Wait asynchronously until the next wake.
    ///
    /// # Errors
    /// The signal state was poisoned.
    pub async fn wait(&self) -> Result<()> {
        std::future::poll_fn(|cx| {
            let Ok(mut state) = self.state.lock() else {
                return Poll::Ready(Err(poisoned()));
            };
            if state.woken {
                state.woken = false;
                state.task = None;
                Poll::Ready(Ok(()))
            } else {
                state.task = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

fn poisoned() -> PluginError {
    PluginError::ServiceProtocol {
        details: "operation signal poisoned".into(),
    }
}

// simulation-safe: set for one call, and restored after it
thread_local! {
    /// The observer waker lent to the native `read_wake` running on this thread.
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static READER: RefCell<Option<Waker>> = const { RefCell::new(None) };
}

/// A native `read_wake` in progress on this thread: a host refusal the guest
/// meets during it registers this reader ([`RefusedReaders`]).
pub(super) struct ActiveRead(Option<Waker>);
impl ActiveRead {
    pub(super) fn enter(waker: &Waker) -> Self {
        Self(READER.with(|reader| reader.replace(Some(waker.clone()))))
    }
}
impl Drop for ActiveRead {
    fn drop(&mut self) {
        let previous = self.0.take();
        READER.with(|reader| *reader.borrow_mut() = previous);
    }
}

/// Native readers refused by host state, woken once that state clears.
///
/// A guest retries a refused terminal step (leaving a callback entry while the
/// host still holds dependents of it, unsubscribing a cancellation the host is
/// notifying) only when its operation is read again, and it cannot observe the
/// host state that refused it: a guest's own progress wakes reach only the
/// readers it registered itself. So the host registers the reader that met the
/// refusal and wakes it when the refusing state clears; otherwise a finished
/// operation stays parked in its terminal drain and is never read again.
#[derive(Default)]
pub(super) struct RefusedReaders(Mutex<Vec<Waker>>);
impl RefusedReaders {
    /// Whether `refused` holds. If it does, the native reader running on this
    /// thread is woken by the next [`Self::release`]. Checked under this lock,
    /// so a state change followed by `release` cannot slip between the check
    /// and the registration.
    pub(super) fn refuse_if(&self, refused: impl FnOnce() -> bool) -> bool {
        let mut readers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !refused() {
            return false;
        }
        if let Some(reader) = READER.with(|reader| reader.borrow().clone())
            && !readers.iter().any(|known| known.will_wake(&reader))
        {
            readers.push(reader);
        }
        true
    }
    /// The refusing state cleared: wake every reader it refused.
    pub(super) fn release(&self) {
        let readers = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        for reader in readers {
            reader.wake();
        }
    }
}

struct Timer {
    queue: Mutex<TimerQueue>,
    changed: Condvar,
}
#[derive(Default)]
struct TimerQueue {
    next: u64,
    heap: BinaryHeap<Reverse<(Instant, u64)>>,
    wakers: std::collections::BTreeMap<u64, Waker>,
}

// simulation-safe: one per run
/// The process's timer, whose thread the first use starts and which ends with the process.
static TIMER: RunShared<std::result::Result<Arc<Timer>, String>> = RunShared::new(|| {
    let timer = Arc::new(Timer {
        queue: Mutex::new(TimerQueue::default()),
        changed: Condvar::new(),
    });
    let running = Arc::clone(&timer);
    switchy_thread::thread::Builder::new()
        .name("bmux-plugin-wake-timer".into())
        .spawn(move || running.run())
        .map(|_| timer)
        .map_err(|error| error.to_string())
});

fn timer() -> Result<Arc<Timer>> {
    TIMER
        .with(Clone::clone)
        .map_err(|details| PluginError::ServiceProtocol {
            details: format!("operation wake timer unavailable: {details}"),
        })
}

impl Timer {
    fn run(&self) {
        let Ok(mut queue) = self.queue.lock() else {
            return;
        };
        loop {
            let now = switchy_time::instant_now();
            let mut due = Vec::new();
            while let Some(Reverse((at, id))) = queue.heap.peek().copied()
                && at <= now
            {
                queue.heap.pop();
                if let Some(waker) = queue.wakers.remove(&id) {
                    due.push(waker);
                }
            }
            if !due.is_empty() {
                drop(queue);
                for waker in due {
                    waker.wake();
                }
                let Ok(next) = self.queue.lock() else {
                    return;
                };
                queue = next;
                continue;
            }
            let next = queue.heap.peek().map(|Reverse((at, _))| *at);
            queue = match next {
                None => match self.changed.wait(queue) {
                    Ok(queue) => queue,
                    Err(_) => return,
                },
                Some(at) => match self
                    .changed
                    .wait_timeout(queue, at.saturating_duration_since(now))
                {
                    Ok((queue, _)) => queue,
                    Err(_) => return,
                },
            };
        }
    }
}

/// Wake `waker` once at `at`. Used only for explicit operation deadlines;
/// never as a substitute for a real completion wake.
///
/// # Errors
/// The timer thread cannot be started or its state is poisoned.
pub(super) fn wake_at(at: Instant, waker: Waker) -> Result<()> {
    let timer = timer()?;
    let mut queue = timer.queue.lock().map_err(|_| poisoned())?;
    let id = queue.next;
    queue.next = queue.next.wrapping_add(1);
    queue.heap.push(Reverse((at, id)));
    queue.wakers.insert(id, waker);
    drop(queue);
    timer.changed.notify_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn signal_retains_wake_that_precedes_wait() {
        let signal = OperationSignal::new();
        signal.waker().wake();
        signal.wait_blocking().unwrap();
        let waiter = Arc::clone(&signal);
        let thread = std::thread::spawn(move || waiter.wait_blocking().unwrap());
        signal.waker().wake_by_ref();
        thread.join().unwrap();
    }

    #[switchy_async::test]
    async fn async_signal_completes_from_foreign_thread_wake() {
        let signal = OperationSignal::new();
        let waker = signal.waker();
        let thread = std::thread::spawn(move || waker.wake());
        signal.wait().await.unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn timer_wakes_at_the_requested_instant() {
        let signal = OperationSignal::new();
        let start = Instant::now();
        wake_at(start + Duration::from_millis(5), signal.waker()).unwrap();
        signal.wait_blocking().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(5));
    }
}
