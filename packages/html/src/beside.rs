//! Scripts compiled, and stylesheets parsed, beside the pages that will use them.
//!
//! A script or stylesheet that loads beside its page ([`crate::ahead`]) is prepared when its
//! download ends, on threads that all documents of the process share, before the page is told
//! that it is there. The page then takes the code from the process's code cache, and the sheet
//! from [`crate::native::sheets`], instead of parsing while nothing else of it runs.
//!
//! Threads start when there is something to do, and end when there is nothing more: a process
//! that loads no page has none. All functions of a script are compiled, about twice the size of
//! its source, which counts against the bound of the code cache.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Most threads at a time: a fixed count, not the machine's, so that a simulated run
/// schedules the same threads on any machine.
const MAX_THREADS: usize = 4;
/// The stack of a thread; what it does not use is only reserved.
const STACK_BYTES: usize = 32 * 1024 * 1024;
/// What of it the parser and compiler of scripts may use, the same as on a page's thread.
#[cfg(feature = "bmux_js")]
const SCRIPT_STACK_BYTES: usize = 8 * 1024 * 1024;
/// How much may wait for a thread. Pages do the rest themselves.
const MAX_WAITING: usize = 64;

type Job = Box<dyn FnOnce() + Send>;

struct Queue {
    waiting: VecDeque<Job>,
    threads: usize,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    waiting: VecDeque::new(),
    threads: 0,
});

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Compiles the script `source` named `name` into the process's code cache on another thread,
/// then calls `done` (there, or here when there is no room for it).
#[cfg(feature = "bmux_js")]
pub fn compile(
    source: String,
    name: String,
    is_module: bool,
    done: impl FnOnce() + Send + 'static,
) {
    let compile = move || bmux_web_api::bmux_js::compile_ahead(&source, &name, is_module);
    run(compile, done, false);
}

/// Parses the stylesheet `source` for [`crate::native::sheets`] on another thread, before any
/// script, then calls `done` as [`compile`] does.
pub fn parse(source: String, done: impl FnOnce() + Send + 'static) {
    run(
        move || crate::native::sheets::parse_ahead(&source),
        done,
        true,
    );
}

fn run(work: impl FnOnce() + Send + 'static, done: impl FnOnce() + Send + 'static, is_first: bool) {
    let mut queue = queue();
    if queue.waiting.len() >= MAX_WAITING {
        drop(queue);
        done();
        return;
    }
    let job: Job = Box::new(move || {
        // (The page is told in any case: it waits for this.)
        let _ = catch_unwind(AssertUnwindSafe(work));
        done();
    });
    if is_first {
        queue.waiting.push_front(job);
    } else {
        queue.waiting.push_back(job);
    }
    let starts = queue.threads < MAX_THREADS;
    queue.threads += usize::from(starts);
    drop(queue);
    if starts {
        let thread = switchy_thread::thread::Builder::new()
            .name("bmux-html-beside".to_string())
            .stack_size(STACK_BYTES)
            .spawn(|| {
                #[cfg(feature = "bmux_js")]
                bmux_web_api::bmux_js::set_thread_stack(SCRIPT_STACK_BYTES);
                drain();
            });
        if thread.is_err() {
            // (It may be the only one that does what waits.)
            drain();
        }
    }
}

/// Does what waits until nothing does.
fn drain() {
    loop {
        let mut queue = queue();
        let Some(job) = queue.waiting.pop_front() else {
            queue.threads -= 1;
            return;
        };
        drop(queue);
        let _ = catch_unwind(AssertUnwindSafe(job));
    }
}

#[cfg(all(test, feature = "bmux_js"))]
mod tests {
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use bmux_web_api::bmux_js::code_cache_bytes;

    use super::*;

    /// More than may wait, with some that do not compile: each page is told, and what compiles
    /// is in the cache by then.
    #[test]
    fn every_script_is_told_and_those_that_compile_are_kept() {
        const SCRIPTS: usize = 3 * MAX_WAITING;
        let before = code_cache_bytes();
        let (told, tells) = channel();
        for at in 0..SCRIPTS {
            let told = told.clone();
            let end = if at % 8 == 0 { "}" } else { "" };
            let source = format!("function f{at}() {{ return '{}'; }}{end}", "x".repeat(400));
            compile(source, format!("{at}.js"), false, move || {
                told.send((at, code_cache_bytes())).unwrap();
            });
        }
        let mut all: Vec<_> = (0..SCRIPTS)
            .map(|_| tells.recv_timeout(Duration::from_mins(1)).unwrap())
            .collect();
        assert!(all.iter().any(|(_, bytes)| *bytes > before));
        all.sort_unstable();
        all.dedup_by_key(|(at, _)| *at);
        assert_eq!(all.len(), SCRIPTS);
    }
}
