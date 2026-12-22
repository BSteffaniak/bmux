//! The thread pool parallel layout runs on ([`bmux_layout::Parallel`]).
//!
//! Each layout's jobs borrow the page's box tree, so they run on scoped threads that end
//! before the layout goes on (`switchy_thread` has no scoped spawn; this is the one place
//! the engine starts threads of its own). The simulator lays out on the calling thread
//! instead (no pool), keeping its schedule deterministic; layouts come out the same either
//! way.

use std::sync::Arc;

use bmux_layout::{LayoutPool, Parallel};

/// Fewest inline formatting contexts a layout breaks ahead in parallel: fewer cost less
/// than starting the threads.
const MIN_JOBS: usize = 256;

/// Most threads a page lays out on by default.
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
        std::thread::scope(|scope| {
            for job in jobs {
                scope.spawn(job);
            }
            first();
        });
    }
}

/// The parallel layout for `threads` threads (`None`: the default, as many as the machine
/// runs at once up to [`DEFAULT_THREADS`]); `None` for one thread or under the simulator.
pub fn parallel(threads: Option<usize>) -> Option<Parallel> {
    if cfg!(feature = "simulator") {
        return None;
    }
    let threads = threads.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(DEFAULT_THREADS)
    });
    (threads > 1).then(|| Parallel {
        pool: Arc::new(ScopedPool { threads }),
        min_jobs: MIN_JOBS,
    })
}
