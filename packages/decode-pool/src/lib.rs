//! Decoding in the background for a loop that draws frames and must not wait.
//!
//! Each frame, the loop [takes](DecodePool::take) the results that are ready and tells the pool
//! everything it still [wants](DecodePool::want). It draws what it has in place of the rest, and
//! the pool's callback wakes it once a result is ready.
//!
//! ```
//! use bmux_decode_pool::{DecodePool, Limits, Request};
//! use std::sync::mpsc;
//!
//! let (woken, wakes) = mpsc::channel();
//! let pool = DecodePool::new(
//!     Limits::default(),
//!     |bytes: Vec<u8>, _cancel: &_| bytes.len(),
//!     move || woken.send(()).unwrap(),
//! );
//! let image = Request { key: "logo", content: 1, source: vec![0; 9], bytes: 9 };
//! assert!(pool.want([image]).is_empty());
//! wakes.recv().unwrap();
//! assert_eq!(pool.take()[0].result, Ok(9));
//! ```

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_thread::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use switchy_thread::thread::{Builder, JoinHandle};

/// How much a pool does at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Most threads, each started when there is work for it. At least one.
    pub threads: usize,
    /// Most requests waiting for a thread. At least one.
    pub queue: usize,
    /// Most [`Request::bytes`] of running decodes and of results not taken yet. A decode waits
    /// for room; one that could never fit is refused.
    pub bytes: usize,
}

impl Default for Limits {
    /// Two threads, 64 waiting requests and 128 MiB: two images of 4096x4096 RGBA pixels.
    fn default() -> Self {
        Self {
            threads: 2,
            queue: 64,
            bytes: 128 << 20,
        }
    }
}

/// A decode the current frame lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<K, C, S> {
    /// The image, whatever it shows.
    pub key: K,
    /// What the image shows: another value is other content. Compared often, so a number or a
    /// digest rather than the encoded bytes.
    pub content: C,
    /// Given to the decode function.
    pub source: S,
    /// The memory the decode and its result take.
    pub bytes: usize,
}

/// A decode that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished<K, C, T> {
    pub key: K,
    /// What was decoded. Older than the last wanted content if that came while this ran.
    pub content: C,
    /// What the decode function returned.
    pub result: Result<T, Panicked>,
}

/// The decode function panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panicked;

/// Why a request was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The queue is full. It holds wanted requests, so a wake follows: ask again then.
    QueueFull,
    /// More than [`Limits::bytes`]: asking again is of no use.
    TooLarge,
    /// The system gave the pool no thread.
    NoThread,
}

/// Tells a running decode that its result is not wanted any more.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// Whether to give up. What the decode function then returns is dropped.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

struct Running<K, C> {
    id: u64,
    key: K,
    content: C,
    cancel: Cancel,
}

/// A result and the bytes it holds.
type Held<K, C, T> = (Finished<K, C, T>, usize);

struct State<K, C, S, T> {
    limits: Limits,
    /// In the order they were last asked for.
    queue: VecDeque<Request<K, C, S>>,
    running: Vec<Running<K, C>>,
    /// Results not taken yet, at most one per key.
    finished: Vec<Held<K, C, T>>,
    /// Bytes of everything running and finished.
    held: usize,
    next_id: u64,
    threads: usize,
    closed: bool,
}

impl<K: PartialEq, C: PartialEq, S, T> State<K, C, S, T> {
    /// Whether a decode whose result will be delivered runs for `key`.
    fn runs(&self, key: &K) -> bool {
        self.running
            .iter()
            .any(|running| running.key == *key && !running.cancel.is_cancelled())
    }

    /// Whether `request` needs no other decode than those running or finished.
    fn answered(&self, request: &Request<K, C, S>) -> bool {
        self.running.iter().any(|running| {
            running.key == request.key
                && running.content == request.content
                && !running.cancel.is_cancelled()
        }) || self
            .finished
            .iter()
            .any(|(done, _)| done.key == request.key && done.content == request.content)
    }

    /// The next request, if there is room for it. A key's decodes run one after the other, so
    /// that they finish in order. Others do not overtake the next one for its size, which
    /// would keep a large one waiting for ever.
    fn next(&mut self) -> Option<Request<K, C, S>> {
        let next = (0..self.queue.len()).find(|&at| !self.runs(&self.queue[at].key))?;
        if self.queue[next].bytes > self.limits.bytes - self.held {
            return None;
        }
        self.queue.remove(next)
    }
}

type Decode<S, T> = dyn Fn(S, &Cancel) -> T + Send + Sync;

struct Shared<K, C, S, T> {
    state: Mutex<State<K, C, S, T>>,
    /// Signalled when a request may have become runnable, or the pool closed.
    changed: Condvar,
    decode: Box<Decode<S, T>>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl<K, C, S, T> Shared<K, C, S, T> {
    /// No user code runs under the lock but comparisons and clones of keys and contents, and
    /// the state is consistent before each, so a poisoned lock is still good.
    fn lock(&self) -> MutexGuard<'_, State<K, C, S, T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Free results nobody will take, then the room they had. Not under the lock: large
    /// buffers take a while.
    fn discard(&self, results: impl IntoIterator<Item = Held<K, C, T>>) {
        let mut freed = 0;
        for (done, bytes) in results {
            drop(done);
            freed += bytes;
        }
        if freed > 0 {
            self.lock().held -= freed;
            self.changed.notify_all();
        }
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        for running in &state.running {
            running.cancel.cancel();
        }
        let queue = std::mem::take(&mut state.queue);
        drop(state);
        drop(queue);
        self.changed.notify_all();
    }
}

/// Counts a thread out however it ends, so that another may be started.
struct Thread<K, C, S, T>(Arc<Shared<K, C, S, T>>);

impl<K, C, S, T> Drop for Thread<K, C, S, T> {
    fn drop(&mut self) {
        self.0.lock().threads -= 1;
    }
}

/// Threads decoding what a frame lacks. See the [crate documentation](crate).
///
/// Dropping the pool cancels everything and does not wait: a decode under way ends in its own
/// time, and the wake callback may run once more per thread. [`shutdown`](Self::shutdown) waits.
pub struct DecodePool<K, C, S, T> {
    shared: Arc<Shared<K, C, S, T>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl<K, C, S, T> DecodePool<K, C, S, T>
where
    K: Clone + PartialEq + Send + 'static,
    C: Clone + PartialEq + Send + 'static,
    S: Send + 'static,
    T: Send + 'static,
{
    /// A pool that decodes with `decode` and calls `wake` after each result it has ready. Both
    /// run on the pool's threads. `wake` should only ask for a frame, as an event loop's proxy
    /// does. No thread starts before there is work.
    #[must_use]
    pub fn new(
        limits: Limits,
        decode: impl Fn(S, &Cancel) -> T + Send + Sync + 'static,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let limits = Limits {
            threads: limits.threads.max(1),
            queue: limits.queue.max(1),
            ..limits
        };
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    limits,
                    queue: VecDeque::new(),
                    running: Vec::new(),
                    finished: Vec::new(),
                    held: 0,
                    next_id: 0,
                    threads: 0,
                    closed: false,
                }),
                changed: Condvar::new(),
                decode: Box::new(decode),
                wake: Box::new(wake),
            }),
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Everything the current frame lacks, the most urgent first: this replaces what was
    /// wanted before. Images left out are dropped from the queue, cancelled if they are being
    /// decoded, and their results discarded. For an image given twice the later one counts.
    ///
    /// Leave out what [`take`](Self::take) delivered, failures too: they would be decoded
    /// again.
    ///
    /// Returns the requests that were not taken.
    pub fn want(&self, requests: impl IntoIterator<Item = Request<K, C, S>>) -> Vec<(K, Refusal)> {
        let mut wanted: Vec<Request<K, C, S>> = Vec::new();
        for request in requests {
            match wanted.iter_mut().find(|known| known.key == request.key) {
                Some(known) => *known = request,
                None => wanted.push(request),
            }
        }
        let mut refused = Vec::new();
        let mut state = self.shared.lock();
        for running in &state.running {
            if !wanted.iter().any(|request| request.key == running.key) {
                running.cancel.cancel();
            }
        }
        let (kept, discarded): (Vec<_>, Vec<_>) = std::mem::take(&mut state.finished)
            .into_iter()
            .partition(|(done, _)| wanted.iter().any(|request| request.key == done.key));
        state.finished = kept;
        let mut queue = VecDeque::new();
        for request in wanted {
            if state.answered(&request) {
                continue;
            }
            if request.bytes > state.limits.bytes {
                refused.push((request.key, Refusal::TooLarge));
            } else if queue.len() == state.limits.queue {
                refused.push((request.key, Refusal::QueueFull));
            } else {
                queue.push_back(request);
            }
        }
        state.queue = queue;
        self.start_threads(&mut state);
        if state.threads == 0 {
            let unserved = std::mem::take(&mut state.queue);
            refused.extend(
                unserved
                    .into_iter()
                    .map(|request| (request.key, Refusal::NoThread)),
            );
        }
        drop(state);
        self.shared.changed.notify_all();
        self.shared.discard(discarded);
        refused
    }

    /// Whether [`take`](Self::take) has something to give.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.shared.lock().finished.is_empty()
    }

    /// The results that are ready, in the order they finished. They are the caller's from here
    /// on, and further decodes get their room.
    #[must_use]
    pub fn take(&self) -> Vec<Finished<K, C, T>> {
        let mut state = self.shared.lock();
        let finished = std::mem::take(&mut state.finished);
        state.held -= finished.iter().map(|(_, bytes)| bytes).sum::<usize>();
        drop(state);
        if !finished.is_empty() {
            self.shared.changed.notify_all();
        }
        finished.into_iter().map(|(done, _)| done).collect()
    }

    /// Cancel everything and wait for the threads to end. The wake callback does not run after
    /// this returns.
    pub fn shutdown(self) {
        self.shared.close();
        let threads = std::mem::take(&mut *self.handles());
        for thread in threads {
            // A panic of the wake callback was reported when it happened.
            let _ = thread.join();
        }
    }

    fn handles(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A thread for each queued request that no free one is there for, within the limit.
    fn start_threads(&self, state: &mut State<K, C, S, T>) {
        while state.threads < state.limits.threads
            && state.threads - state.running.len() < state.queue.len()
        {
            state.threads += 1;
            let shared = Arc::clone(&self.shared);
            let started = Builder::new()
                .name("decode-pool".to_owned())
                .spawn(move || work(&Thread(shared).0));
            match started {
                Ok(handle) => {
                    let mut handles = self.handles();
                    handles.retain(|handle| !handle.is_finished());
                    handles.push(handle);
                }
                Err(_) => {
                    state.threads -= 1;
                    return;
                }
            }
        }
    }
}

impl<K, C, S, T> Drop for DecodePool<K, C, S, T> {
    fn drop(&mut self) {
        self.shared.close();
    }
}

fn work<K, C, S, T>(shared: &Shared<K, C, S, T>)
where
    K: Clone + PartialEq,
    C: Clone + PartialEq,
{
    let mut state = shared.lock();
    loop {
        if state.closed {
            return;
        }
        let Some(request) = state.next() else {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let Request {
            key,
            content,
            source,
            bytes,
        } = request;
        let (id, cancel) = (state.next_id, Cancel::default());
        state.next_id += 1;
        state.held += bytes;
        state.running.push(Running {
            id,
            key: key.clone(),
            content: content.clone(),
            cancel: cancel.clone(),
        });
        drop(state);

        // Nothing the function shares with others is used after a panic but by itself.
        let result = catch_unwind(AssertUnwindSafe(|| (shared.decode)(source, &cancel)));
        let done = Finished {
            key,
            content,
            result: result.map_err(|_| Panicked),
        };

        state = shared.lock();
        state.running.retain(|running| running.id != id);
        let wanted = !cancel.is_cancelled();
        let discarded = if wanted {
            let older = state
                .finished
                .iter()
                .position(|(older, _)| older.key == done.key)
                .map(|at| state.finished.remove(at));
            state.finished.push((done, bytes));
            older
        } else {
            Some((done, bytes))
        };
        drop(state);
        // If it is now this key's turn, this thread takes it: no other need be told.
        shared.discard(discarded);
        if wanted {
            (shared.wake)();
        }
        state = shared.lock();
    }
}
