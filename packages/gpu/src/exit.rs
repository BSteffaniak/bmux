//! A process does not end in the middle of a driver's start.
//!
//! Drivers are loaded on threads of their own, which nobody waits for: a program that ends right
//! after it began exits while one of them is still loading. On Linux `exit` then unloads the
//! very libraries that are starting, and NVIDIA's can wait there for ever, for a lock that the
//! start holds, while the start waits for the exit.
//!
//! So `exit` first waits for calls that start a driver, for up to [`LIMIT`], and lets no more
//! begin. Where one takes longer, the process ends at once, without unloading anything.
//!
//! One case remains: `exit` runs handlers newest first, so one that a driver itself registers
//! while it starts runs before this wait, and may meet the same lock. None is known to.
//!
//! Only for Linux with glibc, where this was seen and drivers are loaded this way. Windows ends
//! the other threads before it unloads libraries.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::Duration;

/// How long an exit waits for a driver, which may have hung. Loading them all takes well under a
/// second, on a busy machine a few.
#[cfg(not(test))]
const LIMIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const LIMIT: Duration = Duration::from_millis(1500);

static STARTS: Starts = Starts::new();

/// Makes a call that may load or start a driver.
pub fn starting<T>(call: impl FnOnce() -> T) -> T {
    process::wait_at_exit();
    STARTS.run(call)
}

struct Starts {
    state: Mutex<State>,
    ended: Condvar,
}

struct State {
    /// The threads in such a call, once for each.
    within: Vec<ThreadId>,
    /// The thread that ends the process.
    exiting: Option<ThreadId>,
}

impl Starts {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                within: Vec::new(),
                exiting: None,
            }),
            ended: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run<T>(&self, call: impl FnOnce() -> T) -> T {
        /// Notes the end of the call, a panic included.
        struct Within<'a>(&'a Starts, ThreadId);
        impl Drop for Within<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock();
                if let Some(at) = state.within.iter().position(|thread| *thread == self.1) {
                    state.within.swap_remove(at);
                }
                drop(state);
                self.0.ended.notify_all();
            }
        }

        let thread = std::thread::current().id();
        let mut state = self.lock();
        while state.exiting.is_some_and(|exiting| exiting != thread) {
            // The process is ending: this thread ends with it, and starts nothing before.
            state = self
                .ended
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.within.push(thread);
        drop(state);
        let _within = Within(self, thread);
        call()
    }

    /// Lets no other thread begin such a call, and waits up to `limit` for those begun. Whether
    /// all have ended.
    fn end(&self, limit: Duration) -> bool {
        let thread = std::thread::current().id();
        // From here on no other thread begins one.
        self.lock().exiting = Some(thread);
        // A driver that ends the process itself does so within such a call.
        let others = |state: &mut State| state.within.iter().any(|within| *within != thread);
        let waited = self
            .ended
            .wait_timeout_while(self.lock(), limit, others)
            .unwrap_or_else(PoisonError::into_inner)
            .1;
        !waited.timed_out()
    }
}

mod process {
    use std::ffi::{c_int, c_void};
    use std::sync::Once;

    unsafe extern "C" {
        fn on_exit(handler: extern "C" fn(c_int, *mut c_void), argument: *mut c_void) -> c_int;
        fn _exit(status: c_int) -> !;
    }

    /// Libraries are unloaded after every handler, this one included.
    extern "C" fn wait(status: c_int, _: *mut c_void) {
        if !super::STARTS.end(super::LIMIT) {
            // SAFETY: ends the process, whatever its threads are doing.
            unsafe { _exit(status) }
        }
    }

    pub fn wait_at_exit() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: the handler is a function of this program, takes no argument, and does not
            // unwind. Were there no memory for it, exits would be as they were.
            let _ = unsafe { on_exit(wait, std::ptr::null_mut()) };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::mpsc::{RecvTimeoutError, channel};

    /// A start on a thread of its own that lasts until told, and what tells it.
    fn begun(starts: &Arc<Starts>) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (end, ended) = channel::<()>();
        let (tell, told) = channel();
        let starts = Arc::clone(starts);
        let thread = std::thread::spawn(move || {
            starts.run(|| {
                tell.send(()).unwrap();
                let _ = ended.recv();
            });
        });
        told.recv().unwrap();
        (end, thread)
    }

    #[test]
    fn an_exit_with_no_start_going_on_does_not_wait() {
        let starts = Arc::new(Starts::new());
        let (end, thread) = begun(&starts);
        drop(end);
        thread.join().unwrap();
        // It would wait for ever.
        assert!(starts.end(Duration::MAX));
    }

    #[test]
    fn an_exit_waits_for_a_start_and_no_longer_than_the_limit() {
        let starts = Arc::new(Starts::new());
        let (end, thread) = begun(&starts);
        assert!(!starts.end(Duration::from_millis(10)));
        let waiting = Arc::clone(&starts);
        let exit = std::thread::spawn(move || waiting.end(Duration::from_secs(600)));
        drop(end);
        assert!(exit.join().unwrap());
        thread.join().unwrap();
    }

    #[test]
    fn no_start_begins_once_the_process_ends_but_on_the_thread_that_ends_it() {
        let starts = Arc::new(Starts::new());
        assert!(starts.end(Duration::ZERO));
        assert_eq!(starts.run(|| 1), 1);
        let (tell, told) = channel();
        let late = Arc::clone(&starts);
        // Waits as long as the tests run.
        std::thread::spawn(move || late.run(|| tell.send(())));
        let waited = told.recv_timeout(Duration::from_millis(50));
        assert_eq!(waited, Err(RecvTimeoutError::Timeout));
    }

    #[test]
    fn a_start_that_panics_or_ends_the_process_itself_is_not_waited_for() {
        let starts = Starts::new();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            starts.run(|| panic!("a driver's"));
        }));
        assert!(panicked.is_err());
        assert!(starts.run(|| starts.end(Duration::MAX)));
        assert!(starts.end(Duration::MAX));
    }

    /// Whole processes, as `exit` runs its handlers once.
    mod processes {
        use super::super::*;
        use std::process::Command;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;

        /// What the child is to do; the variable that tells it that it is one.
        const CHILD: &str = "BMUX_GPU_TEST_EXIT_CHILD";
        const STATUS: i32 = 7;

        static STARTING: AtomicBool = AtomicBool::new(false);
        static UNLOADING: AtomicBool = AtomicBool::new(false);

        /// A driver's library as it is unloaded: it needs what a start holds.
        extern "C" fn unload() {
            UNLOADING.store(true, Ordering::SeqCst);
            while STARTING.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            println!("unloaded");
        }

        unsafe extern "C" {
            fn atexit(handler: extern "C" fn()) -> std::ffi::c_int;
        }

        /// A driver that takes `time` to start, and never does once it is being unloaded.
        fn start(time: Duration) {
            STARTING.store(true, Ordering::SeqCst);
            std::thread::sleep(time);
            while UNLOADING.load(Ordering::SeqCst) {
                std::thread::park();
            }
            println!("started");
            STARTING.store(false, Ordering::SeqCst);
        }

        fn child(what: &str) -> ! {
            // SAFETY: a function of this program that does not unwind. Handlers run in reverse,
            // so this one is after ours, as the unloading of libraries is after all.
            assert_eq!(unsafe { atexit(unload) }, 0);
            let time = match what {
                "slow" => Some(Duration::from_millis(300)),
                "hung" => Some(Duration::from_secs(3600)),
                _ => None,
            };
            if let Some(time) = time {
                std::thread::spawn(move || starting(|| start(time)));
                while !STARTING.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
            } else {
                starting(|| start(Duration::ZERO));
            }
            std::process::exit(STATUS);
        }

        /// How a process that did `what` ended: what it wrote, and after how long.
        fn ended(what: &str) -> (String, Duration) {
            let name = "exit::tests::processes::a_process_ends_whatever_a_driver_is_doing";
            let begun = Instant::now();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, what)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(STATUS), "{what}: {output:?}");
            (
                String::from_utf8_lossy(&output.stdout).into_owned(),
                begun.elapsed(),
            )
        }

        /// Without the wait the first two would hang.
        #[test]
        fn a_process_ends_whatever_a_driver_is_doing() {
            if let Ok(what) = std::env::var(CHILD) {
                child(&what);
            }
            let (slow, _) = ended("slow");
            assert!(slow.contains("started\nunloaded"), "{slow}");
            let (hung, time) = ended("hung");
            assert!(!hung.contains("unloaded"), "{hung}");
            assert!(time >= LIMIT, "{time:?}");
            let (done, _) = ended("done");
            assert!(done.contains("started\nunloaded"), "{done}");
        }
    }
}
