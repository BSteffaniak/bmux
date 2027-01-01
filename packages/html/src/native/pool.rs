//! The thread pool parallel layout ([`bmux_layout::Parallel`]) and styling
//! ([`bmux_css::stylist::StylePool`]) run on.
//!
//! The jobs borrow the page's document and box tree, so they run on `switchy_thread` scoped
//! threads that end before the page goes on (under `switchy_thread`'s simulator they are
//! simulated threads its scheduler runs). The in-memory `simulator` backend styles and lays out on
//! the calling thread instead (no pool). Styles and layouts come out the same either way.

use std::sync::Arc;

use bmux_css::stylist::StylePool;
use bmux_layout::{LayoutPool, Parallel};

/// Fewest inline formatting contexts a layout breaks ahead in parallel, and the fewest bytes of
/// text in them: fewer cost less than starting the threads.
const MIN_JOBS: usize = 12;
const MIN_TEXT: usize = 4096;

/// Threads a page lays out on by default: a fixed count, not the machine's, so a simulated
/// run schedules the same threads on any machine.
const DEFAULT_THREADS: usize = 4;

/// Runs jobs on scoped threads, the first on the calling thread.
#[derive(Debug)]
pub struct ScopedPool {
    threads: usize,
}

impl LayoutPool for ScopedPool {
    fn threads(&self) -> usize {
        self.threads
    }

    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
        let mut jobs = jobs.into_iter();
        let Some(first) = jobs.next() else {
            return;
        };
        switchy_thread::thread::scope(|scope| {
            for job in jobs {
                scope.spawn(job);
            }
            first();
        });
    }
}

impl StylePool for ScopedPool {
    fn threads(&self) -> usize {
        self.threads
    }

    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
        LayoutPool::run(self, jobs);
    }
}

/// The pool of `threads` threads (`None`: [`DEFAULT_THREADS`]); `None` for one thread or with the
/// in-memory simulator backend.
pub fn scoped(threads: Option<usize>) -> Option<ScopedPool> {
    let threads = threads.unwrap_or(DEFAULT_THREADS);
    (threads > 1 && !cfg!(feature = "simulator")).then_some(ScopedPool { threads })
}

/// The parallel layout for `threads` threads (`None`: [`DEFAULT_THREADS`]); `None` for one
/// thread or with the in-memory simulator backend.
pub fn parallel(threads: Option<usize>) -> Option<Parallel> {
    scoped(threads).map(|pool| Parallel {
        pool: Arc::new(pool),
        min_jobs: MIN_JOBS,
        min_text: MIN_TEXT,
    })
}
