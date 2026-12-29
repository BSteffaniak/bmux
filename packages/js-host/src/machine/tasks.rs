//! Work with files that was checked, and the threads that do it while the script goes on.
//!
//! Such work runs on other threads, not between two callbacks: a slow disk or a pipe that nobody
//! writes to would hold up every timer. What crosses threads is plain data; no value of the
//! engine can, since [`Task`] wants `Send`.

use std::any::Any;
use std::collections::VecDeque;
use std::io;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// Threads at most, as many as Node has.
const THREADS: usize = 4;

type Act<T> = Box<dyn FnOnce() -> io::Result<T> + Send>;

/// Something to do that was checked, with the paths that the check led to.
pub struct Task<T> {
    act: Act<T>,
    /// It may not be put off.
    at_once: bool,
}

impl<T: Send + 'static> Task<T> {
    /// What acts on a file that is open.
    pub(super) fn on_open(act: impl FnOnce() -> io::Result<T> + Send + 'static) -> Self {
        Self {
            act: Box::new(act),
            at_once: false,
        }
    }

    /// What is done already.
    pub fn ready(result: io::Result<T>) -> Self {
        Self {
            act: Box::new(move || result),
            at_once: true,
        }
    }

    /// What acts on a path. In a `restricted` run it cannot be put off: before it happened, the
    /// script could make a link of a directory in the path, which then leads elsewhere than
    /// where the check found.
    pub(super) fn on_path(
        restricted: bool,
        act: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> Self {
        Self {
            act: Box::new(act),
            at_once: restricted,
        }
    }

    /// What only computes. It needs nothing.
    pub fn computing(act: impl FnOnce() -> io::Result<T> + Send + 'static) -> Self {
        Self {
            act: Box::new(act),
            at_once: false,
        }
    }

    /// Does it on a thread of its own, or here if there can be none.
    pub fn aside(self) -> Aside<T> {
        let act = Arc::new(Mutex::new(Some(self.act)));
        let own = Arc::clone(&act);
        let take = |act: &Mutex<Option<Act<T>>>| {
            let act = act.lock().unwrap_or_else(PoisonError::into_inner).take();
            act.map_or_else(|| Err(io::Error::other("no task")), |act| act())
        };
        let (send, result) = mpsc::channel();
        let sender = send.clone();
        let thread = std::thread::Builder::new()
            .name("bmux-js-compute".to_string())
            // Nobody hears it when the script ended meanwhile.
            .spawn(move || drop(sender.send(take(&own))));
        if thread.is_err() {
            drop(send.send(take(&act)));
        }
        Aside(result)
    }

    /// Does it.
    pub fn now(self) -> io::Result<T> {
        (self.act)()
    }

    /// Does it on another thread, unless it may not be put off. Its result is then among
    /// [`Pool::take`]'s.
    pub fn later(self, pool: &Pool, id: u64) {
        let act = self.act;
        if self.at_once {
            pool.done(id, Box::new(act()));
            return;
        }
        pool.start(
            id,
            Box::new(move || {
                let result = catch_unwind(AssertUnwindSafe(act));
                Box::new(result.unwrap_or_else(|_| Err(io::Error::other("a panic"))))
            }),
        );
    }
}

/// The result of [`Task::aside`], once it is there.
pub struct Aside<T>(mpsc::Receiver<io::Result<T>>);

impl<T> Aside<T> {
    /// Waits for it for `time`; itself, if that was not enough.
    pub fn wait(self, time: Duration) -> Result<io::Result<T>, Self> {
        match self.0.recv_timeout(time) {
            Ok(result) => Ok(result),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(self),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Err(io::Error::other("a panic"))),
        }
    }
}

/// The `io::Result<T>` of a [`Task<T>`].
pub type Outcome = Box<dyn Any + Send>;

type Job = Box<dyn FnOnce() -> Outcome + Send>;

/// Threads that do tasks. They are started when there is something to do.
#[derive(Default)]
pub struct Pool(Arc<Shared>);

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    /// There is a job, or the end.
    added: Condvar,
    /// A job is done.
    finished: Condvar,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<(u64, Job)>,
    done: VecDeque<(u64, Outcome)>,
    threads: usize,
    idle: usize,
    running: usize,
    closed: bool,
    /// How many wait for `Shared::finished`.
    waiting: usize,
}

impl Shared {
    /// Adds what is done. Waking nobody would cost a call of the system, too.
    fn add_done(&self, mut queue: MutexGuard<'_, Queue>, id: u64, outcome: Outcome) {
        queue.done.push_back((id, outcome));
        let is_awaited = queue.waiting > 0;
        drop(queue);
        if is_awaited {
            self.finished.notify_all();
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        // Nothing panics while it holds this.
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The queue, for who waits for `finished` with it.
    fn queue_to_wait(&self) -> MutexGuard<'_, Queue> {
        let mut queue = self.queue();
        queue.waiting += 1;
        queue
    }

    fn work(&self) {
        let mut queue = self.queue();
        loop {
            if let Some((id, job)) = queue.jobs.pop_front() {
                queue.running += 1;
                drop(queue);
                let outcome = job();
                queue = self.queue();
                queue.running -= 1;
                self.add_done(queue, id, outcome);
                queue = self.queue();
            } else if queue.closed {
                queue.threads -= 1;
                return;
            } else {
                queue.idle += 1;
                queue = self
                    .added
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
                queue.idle -= 1;
            }
        }
    }
}

/// See [`Pool::signal`].
pub struct Signal {
    shared: Arc<Shared>,
    id: u64,
}

impl Signal {
    pub fn send(&self) {
        self.shared
            .add_done(self.shared.queue(), self.id, Box::new(()));
    }
}

/// See [`Pool::reply`].
pub struct Reply<T: Send + 'static> {
    shared: Arc<Shared>,
    id: u64,
    result: PhantomData<fn(T)>,
}

impl<T: Send + 'static> Reply<T> {
    pub fn send(mut self, result: io::Result<T>) {
        self.finish(result);
    }

    fn finish(&mut self, result: io::Result<T>) {
        let id = std::mem::replace(&mut self.id, SENT);
        if id != SENT {
            self.shared
                .add_done(self.shared.queue(), id, Box::new(result));
        }
    }
}

/// The `id` of a reply that was sent.
const SENT: u64 = u64::MAX;

impl<T: Send + 'static> Drop for Reply<T> {
    /// Who waits must hear of the end in any case.
    fn drop(&mut self) {
        self.finish(Err(io::Error::from(io::ErrorKind::Interrupted)));
    }
}

impl Pool {
    fn start(&self, id: u64, job: Job) {
        let mut queue = self.0.queue();
        if queue.closed {
            return;
        }
        queue.jobs.push_back((id, job));
        if queue.idle >= queue.jobs.len() || queue.threads == THREADS {
            drop(queue);
            self.0.added.notify_one();
            return;
        }
        queue.threads += 1;
        drop(queue);
        let shared = Arc::clone(&self.0);
        let thread = std::thread::Builder::new()
            .name("bmux-js-files".to_string())
            .spawn(move || shared.work());
        if thread.is_err() {
            let mut queue = self.0.queue();
            queue.threads -= 1;
            // Without any thread it has to happen here.
            let job = (queue.threads == 0).then(|| queue.jobs.pop_back());
            drop(queue);
            if let Some((id, job)) = job.flatten() {
                self.done(id, job());
            }
        }
    }

    /// What tells the event loop something as `id`, from any thread.
    pub fn signal(&self, id: u64) -> Signal {
        Signal {
            shared: Arc::clone(&self.0),
            id,
        }
    }

    /// What finishes work `id` that none of these threads does, once.
    pub fn reply<T: Send + 'static>(&self, id: u64) -> Reply<T> {
        Reply {
            shared: Arc::clone(&self.0),
            id,
            result: PhantomData,
        }
    }

    /// Adds what is done already.
    pub fn done(&self, id: u64, outcome: Outcome) {
        self.0.queue().done.push_back((id, outcome));
    }

    /// The next that is done.
    pub fn take(&self) -> Option<(u64, Outcome)> {
        self.0.queue().done.pop_front()
    }

    /// How many are done and not taken.
    pub fn count_done(&self) -> usize {
        self.0.queue().done.len()
    }

    /// Waits until something is done, for `time` at most. Whether it is.
    pub fn wait(&self, time: Duration) -> bool {
        let finished = &self.0.finished;
        let is_empty = |queue: &mut Queue| queue.done.is_empty();
        let waited = finished.wait_timeout_while(self.0.queue_to_wait(), time, is_empty);
        let (mut queue, _) = waited.unwrap_or_else(PoisonError::into_inner);
        queue.waiting -= 1;
        let is_done = !queue.done.is_empty();
        drop(queue);
        is_done
    }

    /// Ends the threads. What runs may finish within `time`, and what waits too if it still
    /// `starts`; then the rest is left alone.
    pub fn end(&self, starts: bool, time: Duration) {
        let until = Instant::now() + time;
        let mut queue = self.0.queue();
        queue.closed = true;
        let mut left = if starts {
            VecDeque::new()
        } else {
            std::mem::take(&mut queue.jobs)
        };
        self.0.added.notify_all();
        while queue.running > 0 || !queue.jobs.is_empty() {
            let time = until.saturating_duration_since(Instant::now());
            if time.is_zero() {
                left = std::mem::take(&mut queue.jobs);
                break;
            }
            queue.waiting += 1;
            let waited = self.0.finished.wait_timeout(queue, time);
            queue = waited.unwrap_or_else(PoisonError::into_inner).0;
            queue.waiting -= 1;
        }
        drop(queue);
        // Closes files, which can take a while.
        drop(left);
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.end(false, Duration::ZERO);
    }
}

#[cfg(test)]
mod tests {
    use super::{Pool, THREADS, Task};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    const LONG: Duration = Duration::from_secs(20);

    fn result(outcome: super::Outcome) -> std::io::Result<usize> {
        *outcome.downcast().unwrap()
    }

    #[test]
    fn many_tasks_are_done_by_few_threads() {
        let pool = Pool::default();
        for i in 0..1000_usize {
            Task::on_open(move || Ok(i)).later(&pool, i as u64);
        }
        let mut found = 0;
        while found < 1000 {
            assert!(pool.wait(LONG));
            while let Some((id, outcome)) = pool.take() {
                assert_eq!(result(outcome).unwrap() as u64, id);
                found += 1;
            }
        }
        assert!(pool.0.queue().threads <= THREADS);
        assert!(!pool.wait(Duration::ZERO));
    }

    #[test]
    fn a_panic_is_an_error() {
        let pool = Pool::default();
        Task::<usize>::on_open(|| panic!("in a test")).later(&pool, 1);
        assert!(pool.wait(LONG));
        assert!(result(pool.take().unwrap().1).is_err());
    }

    #[test]
    fn a_reply_comes_once_and_always() {
        let pool = Pool::default();
        pool.reply(1).send(Ok(7_usize));
        assert_eq!(result(pool.take().unwrap().1).unwrap(), 7);
        drop(pool.reply::<usize>(2));
        assert!(result(pool.take().unwrap().1).is_err());
        assert!(pool.take().is_none());
    }

    #[test]
    fn restricted_paths_are_not_put_off() {
        let pool = Pool::default();
        let here = std::thread::current().id();
        let there = move || Ok(usize::from(std::thread::current().id() == here));
        Task::on_path(true, there).later(&pool, 1);
        assert_eq!(pool.count_done(), 1);
        assert_eq!(result(pool.take().unwrap().1).unwrap(), 1);
        Task::on_path(false, there).later(&pool, 2);
        assert!(pool.wait(LONG));
        assert_eq!(result(pool.take().unwrap().1).unwrap(), 0);
    }

    #[test]
    fn the_end_waits_only_so_long() {
        for starts in [true, false] {
            let pool = Pool::default();
            let count = Arc::new(AtomicUsize::new(0));
            for i in 0..100 {
                let count = Arc::clone(&count);
                let act = move || {
                    std::thread::sleep(Duration::from_millis(1));
                    Ok(count.fetch_add(1, Ordering::Relaxed))
                };
                Task::on_open(act).later(&pool, i);
            }
            pool.end(starts, LONG);
            assert_eq!(count.load(Ordering::Relaxed) == 100, starts);
        }
        let pool = Pool::default();
        let (stop, stopped) = channel::<()>();
        Task::on_open(move || Ok(usize::from(stopped.recv().is_ok()))).later(&pool, 10);
        let start = Instant::now();
        pool.end(true, Duration::from_millis(50));
        assert!(start.elapsed() < LONG);
        drop(stop);
    }
}
