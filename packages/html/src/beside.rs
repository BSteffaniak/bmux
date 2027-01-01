//! Scripts compiled, stylesheets parsed and images decoded beside the pages that will use them.
//!
//! What loads beside its page ([`crate::ahead`]) is prepared when its
//! download ends, on threads that all documents of the process share, before the page is told
//! that it is there. The page then takes the code from the process's code cache, the sheet from
//! [`crate::native::sheets`], and the image from the load itself ([`crate::ahead::Loaded`]),
//! instead of preparing them while nothing else of it runs.
//!
//! Threads start when there is something to do, and end when there is nothing more: a process
//! that loads no page has none. All functions of a script are compiled, about twice the size of
//! its source, which counts against the bound of the code cache.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::native::sheets::{Parts, parse_ahead};

/// Most threads at a time: a fixed count, not the machine's, so that a simulated run
/// schedules the same threads on any machine.
const MAX_THREADS: usize = 4;
/// The stack of a thread; what it does not use is only reserved.
const STACK_BYTES: usize = 32 * 1024 * 1024;
/// What of it the parser and compiler of scripts may use, the same as on a page's thread.
#[cfg(feature = "bmux_js")]
const SCRIPT_STACK_BYTES: usize = 8 * 1024 * 1024;
/// How much of an urgency may wait for a thread. Pages do the rest themselves.
const MAX_WAITING: usize = 64;

type Job = Box<dyn FnOnce() + Send>;

/// What is done first: nothing is shown without stylesheets, and images are shown last.
#[derive(Clone, Copy)]
enum Urgency {
    Style,
    #[cfg(feature = "bmux_js")]
    Script,
    Image,
}

struct Queue {
    /// By urgency.
    waiting: [VecDeque<Job>; 3],
    threads: usize,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    waiting: [const { VecDeque::new() }; 3],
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
    run(compile, done, Urgency::Script);
}

/// Parses the stylesheet `source` for [`crate::native::sheets`] on another thread, before any
/// script, then calls `done` as [`compile`] does.
///
/// A long one is parsed in parts, by as many threads as there are.
pub fn parse(source: String, done: impl FnOnce() + Send + 'static) {
    let parts = match Parts::of(source) {
        Ok(parts) => Arc::new(parts),
        Err(source) => return run(move || parse_ahead(&source), done, Urgency::Style),
    };
    let left = Arc::new(AtomicUsize::new(parts.count()));
    let done = Arc::new(Mutex::new(Some(done)));
    for at in 0..parts.count() {
        let (part, parts) = (parts.clone(), parts.clone());
        let (left, done) = (left.clone(), done.clone());
        let end = move || {
            if left.fetch_sub(1, Ordering::AcqRel) > 1 {
                return;
            }
            let _ = catch_unwind(AssertUnwindSafe(|| parts.join()));
            let done = done.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(done) = done {
                done();
            }
        };
        run(move || part.parse(at), end, Urgency::Style);
    }
}

/// Prepares an image with `image` on another thread, after what is more urgent, then calls
/// `done` as [`compile`] does: with `None` when there is no room for it.
pub fn prepare<T: Send + 'static>(
    image: impl FnOnce() -> Option<T> + Send + 'static,
    done: impl FnOnce(Option<T>) + Send + 'static,
) {
    let prepared = Arc::new(Mutex::new(None));
    let given = Arc::clone(&prepared);
    let work = move || {
        let image = image();
        *given.lock().unwrap_or_else(PoisonError::into_inner) = image;
    };
    let done = move || {
        let image = prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        done(image);
    };
    run(work, done, Urgency::Image);
}

fn run(
    work: impl FnOnce() + Send + 'static,
    done: impl FnOnce() + Send + 'static,
    urgency: Urgency,
) {
    let mut queue = queue();
    if queue.waiting[urgency as usize].len() >= MAX_WAITING {
        drop(queue);
        done();
        return;
    }
    let job: Job = Box::new(move || {
        // (The page is told in any case: it waits for this.)
        let _ = catch_unwind(AssertUnwindSafe(work));
        done();
    });
    queue.waiting[urgency as usize].push_back(job);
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
        let Some(job) = queue.waiting.iter_mut().find_map(VecDeque::pop_front) else {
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
        let _alone = crate::native::sheets::ALONE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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

    /// Each page is told once: with its image, or without the one that failed or had no room.
    #[test]
    fn every_image_is_told() {
        const IMAGES: usize = 3 * MAX_WAITING;
        let (told, tells) = channel();
        for at in 0..IMAGES {
            let told = told.clone();
            let image = move || {
                assert!(at != 1, "an image that cannot be prepared");
                Some(at)
            };
            prepare(image, move |image| told.send((at, image)).unwrap());
        }
        let mut all: Vec<_> = (0..IMAGES)
            .map(|_| tells.recv_timeout(Duration::from_mins(1)).unwrap())
            .collect();
        all.sort_unstable();
        assert!(all.iter().map(|(at, _)| *at).eq(0..IMAGES));
        assert_eq!(all[0].1, Some(0));
        assert_eq!(all[1].1, None);
        assert!(all.iter().all(|(at, image)| image.is_none_or(|i| i == *at)));
    }

    /// The page finds the sheet of a long text when it is told, as if it was parsed at once.
    #[test]
    fn a_long_stylesheet_is_there_when_its_page_is_told() {
        use bmux_css::stylesheet::{Origin, ParseOptions, Stylesheet};
        let _alone = crate::native::sheets::ALONE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let rules = (0..20_000).map(|at| format!(".long{at}{{width:{at}px}}"));
        let text: String = rules.collect();
        assert!(Parts::of(text.clone()).is_ok_and(|parts| parts.count() > 4));
        let (told, tells) = channel();
        parse(text.clone(), move || told.send(()).unwrap());
        tells.recv_timeout(Duration::from_mins(1)).unwrap();
        // (It is known, so there is nothing left to do for it.)
        assert!(Parts::of(text.clone()).is_err());
        let whole = Stylesheet::parse(&text, Origin::Author, &mut ParseOptions::default());
        assert_eq!(*crate::native::sheets::parsed(&text, None).sheet, whole);
    }
}
