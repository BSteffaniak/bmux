//! The thread pool parallel layout runs on ([`bmux_layout::Parallel`]).
//!
//! Each layout's jobs borrow the page's box tree, so they run on `switchy_thread` scoped
//! threads that end before the layout goes on (under `switchy_thread`'s simulator they are
//! simulated threads its scheduler runs). The in-memory `simulator` backend lays out on the
//! calling thread instead (no pool). Layouts come out the same either way.

use std::sync::Arc;

use bmux_layout::{LayoutPool, Parallel};

/// Fewest inline formatting contexts a layout breaks ahead in parallel: fewer cost less
/// than starting the threads.
const MIN_JOBS: usize = 256;

/// Threads a page lays out on by default: a fixed count, not the machine's, so a simulated
/// run schedules the same threads on any machine.
const DEFAULT_THREADS: usize = 4;

/// Runs a layout's jobs on scoped threads, the first on the calling thread.
#[derive(Debug)]
struct ScopedPool {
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

/// The parallel layout for `threads` threads (`None`: [`DEFAULT_THREADS`]); `None` for one
/// thread or with the in-memory simulator backend.
pub fn parallel(threads: Option<usize>) -> Option<Parallel> {
    if cfg!(feature = "simulator") {
        return None;
    }
    let threads = threads.unwrap_or(DEFAULT_THREADS);
    (threads > 1).then(|| Parallel {
        pool: Arc::new(ScopedPool { threads }),
        min_jobs: MIN_JOBS,
    })
}
