//! A small persistent worker pool: jobs run in the order given, urgent ones
//! first, until the pool is dropped.

use std::collections::VecDeque;
use switchy_thread::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use switchy_thread::thread::{Builder, JoinHandle};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    urgent: VecDeque<Job>,
    normal: VecDeque<Job>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        // Jobs never run under the lock, so a poisoned queue is still whole.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next job, urgent ones first; `None` once the pool closed.
    fn next(&self) -> Option<Job> {
        let mut queue = self.lock();
        loop {
            if queue.closed {
                return None;
            }
            if let Some(job) = queue.urgent.pop_front() {
                return Some(job);
            }
            if let Some(job) = queue.normal.pop_front() {
                return Some(job);
            }
            queue = self
                .changed
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Threads that [`AnimationEncoder`](super::AnimationEncoder)s compress frames
/// on, for as long as the pool lives. Whoever draws the frames may run its own
/// work here too ([`Self::map`]), so one pool bounds both.
///
/// Dropping the pool discards jobs not yet started and waits for running ones.
pub struct WorkerPool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    /// A pool of `threads` workers, each calling `on_start` first (to lower its
    /// own priority, say). Workers the system refuses to start are left out.
    #[must_use]
    pub fn new(threads: usize, on_start: Option<fn()>) -> Self {
        let shared = Arc::new(Shared::default());
        let workers = (0..threads)
            .map_while(|index| {
                let shared = Arc::clone(&shared);
                Builder::new()
                    .name(format!("gif-worker-{index}"))
                    .spawn(move || {
                        if let Some(on_start) = on_start {
                            on_start();
                        }
                        while let Some(job) = shared.next() {
                            // A panicking job drops what it would have answered
                            // through, which its owner sees; the worker goes on.
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                        }
                    })
                    .ok()
            })
            .collect();
        Self { shared, workers }
    }

    /// Threads running; may be fewer than asked for, even none.
    #[must_use]
    pub const fn threads(&self) -> usize {
        self.workers.len()
    }

    /// Run `job` after the jobs submitted before it have started.
    pub(super) fn submit(&self, job: impl FnOnce() + Send + 'static) {
        self.shared.lock().normal.push_back(Box::new(job));
        self.shared.changed.notify_one();
    }

    /// `work` applied to every item, on the workers and the calling thread, the
    /// results in the items' order. Goes ahead of frames waiting to be
    /// compressed.
    ///
    /// # Panics
    /// Panics if `work` did, on whichever thread.
    pub fn map<T, R>(&self, items: Vec<T>, work: impl Fn(T) -> R + Send + Sync + 'static) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
    {
        let count = items.len();
        // The calling thread takes a share, so one item never changes threads.
        let helpers = self.threads().min(count.saturating_sub(1));
        if helpers == 0 {
            return items.into_iter().map(work).collect();
        }
        let items = Arc::new(Mutex::new(items.into_iter().enumerate()));
        let work = Arc::new(work);
        let (done, results) = mpsc::channel();
        let drain = move |done: &mpsc::Sender<(usize, R)>| {
            loop {
                let next = items.lock().unwrap_or_else(PoisonError::into_inner).next();
                let Some((index, item)) = next else {
                    break;
                };
                // The receiver outlives every sender unless the caller panicked.
                let _ = done.send((index, work(item)));
            }
        };
        {
            let mut queue = self.shared.lock();
            for _ in 0..helpers {
                let (drain, done) = (drain.clone(), done.clone());
                queue.urgent.push_back(Box::new(move || drain(&done)));
            }
        }
        self.shared.changed.notify_all();
        drain(&done);
        drop((drain, done));
        let mut ordered: Vec<Option<R>> = (0..count).map(|_| None).collect();
        let mut missing = count;
        while missing > 0 {
            let (index, result) = results.recv().expect("a pool worker panicked");
            ordered[index] = Some(result);
            missing -= 1;
        }
        ordered
            .into_iter()
            .map(|result| result.expect("every item answered"))
            .collect()
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.lock();
            queue.closed = true;
        }
        self.shared.changed.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        let discarded = {
            let mut queue = self.shared.lock();
            (
                core::mem::take(&mut queue.urgent),
                core::mem::take(&mut queue.normal),
            )
        };
        drop(discarded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn map_keeps_order_for_every_thread_count() {
        for threads in [0, 1, 2, 7, 16] {
            let pool = WorkerPool::new(threads, None);
            assert_eq!(pool.threads(), threads);
            for count in [0, 1, 2, 5, 100] {
                let items: Vec<usize> = (0..count).collect();
                let expected: Vec<usize> = items.iter().map(|item| item * 3).collect();
                assert_eq!(pool.map(items, |item| item * 3), expected);
            }
        }
    }

    #[test]
    fn every_worker_runs_the_start_hook_before_any_job() {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        fn started() {
            STARTED.fetch_add(1, Ordering::SeqCst);
        }
        let pool = WorkerPool::new(3, Some(started));
        let (sender, receiver) = mpsc::channel();
        pool.submit(move || sender.send(STARTED.load(Ordering::SeqCst)).unwrap());
        assert!(receiver.recv().unwrap() > 0);
        drop(pool);
        assert_eq!(STARTED.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn dropping_the_pool_discards_waiting_jobs_and_joins_running_ones() {
        let pool = WorkerPool::new(1, None);
        let ran = Arc::new(AtomicUsize::new(0));
        let (started, running) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let first = Arc::clone(&ran);
        pool.submit(move || {
            started.send(()).unwrap();
            // Released, or its sender dropped.
            let _ = released.recv();
            first.fetch_add(1, Ordering::SeqCst);
        });
        running.recv().unwrap();
        for _ in 0..10 {
            let later = Arc::clone(&ran);
            pool.submit(move || {
                later.fetch_add(100, Ordering::SeqCst);
            });
        }
        pool.shared.lock().closed = true;
        drop(release);
        drop(pool);
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert_eq!(Arc::strong_count(&ran), 1, "waiting jobs were dropped");
    }

    #[test]
    fn a_panicking_job_does_not_take_its_worker_along() {
        let pool = WorkerPool::new(1, None);
        pool.submit(|| panic!("expected by this test"));
        assert_eq!(pool.map(vec![1, 2, 3], |item| item + 1), [2, 3, 4]);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.map(vec![1, 2, 3], |item| {
                assert!(item != 2, "expected by this test");
                item
            })
        }));
        assert!(panicked.is_err());
        assert_eq!(pool.map(vec![1, 2, 3], |item| item + 1), [2, 3, 4]);
    }
}
