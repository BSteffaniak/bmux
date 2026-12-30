//! A script that is watched is a job of its own, as a shell makes them: a group of processes that
//! starts with this one. What watches it stays in the group it was in, and ends the whole script
//! by its group.
//!
//! The terminal belongs to the script while that runs, so that it can read keys and gets Ctrl-C.
//! Between two runs it belongs to the group of what watches.
//!
//! On Windows it is a job of the system, which what watches makes and this process joins. All that
//! it starts is in it, too. There is no terminal to hand over: all of a console hear Ctrl-C.

pub use system::Job;

/// Says that this process is to make a job of the script. On Windows it is the name of the job.
/// (As in `watch-mode.js`.)
pub const VARIABLE: &str = "BMUX_JS_WATCHED_JOB";

#[cfg(unix)]
mod system {
    use std::fs::File;
    use std::io;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use rustix::process::{Pid, Signal, getpgrp, kill_process_group, setpgid};
    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetpgrp, tcsetattr, tcsetpgrp};

    use super::VARIABLE;
    use crate::INTERRUPT;

    #[derive(Clone)]
    pub struct Job(Arc<Shared>);

    struct Shared {
        own: Pid,
        /// The group of what watches.
        around: Pid,
        terminal: Option<File>,
        state: Mutex<State>,
    }

    #[derive(Default)]
    struct State {
        /// How the terminal was before the script had it.
        modes: Option<Termios>,
        is_stopped: bool,
        is_running: bool,
        is_interrupted: bool,
    }

    impl Job {
        /// The signals that it has to hear of: SIGQUIT, SIGCONT and SIGTSTP.
        pub const SIGNALS: [i32; 3] = [
            Signal::QUIT.as_raw(),
            Signal::CONT.as_raw(),
            Signal::TSTP.as_raw(),
        ];

        /// Makes one of this process, if what started it asks for that.
        pub fn asked_for() -> io::Result<Option<Self>> {
            if std::env::var_os(VARIABLE).is_none() {
                return Ok(None);
            }
            let around = getpgrp();
            setpgid(None, None)?;
            Ok(Some(Self(Arc::new(Shared {
                own: getpgrp(),
                around,
                terminal: File::open("/dev/tty").ok(),
                state: Mutex::default(),
            }))))
        }

        fn state(&self) -> MutexGuard<'_, State> {
            self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Runs a `program`, which has the terminal until it ends.
        pub fn run<T>(&self, program: impl FnOnce() -> T) -> T {
            self.state().is_running = true;
            self.take_terminal();
            let result = program();
            self.state().is_running = false;
            self.give_back();
            result
        }

        /// Unless something else has it.
        fn take_terminal(&self) {
            let Shared { own, around, .. } = *self.0;
            if let Some(terminal) = &self.0.terminal
                && tcgetpgrp(terminal) == Ok(around)
            {
                self.state().modes = tcgetattr(terminal).ok();
                without_stopping(|| tcsetpgrp(terminal, own));
            }
        }

        fn give_back(&self) {
            let Shared { own, around, .. } = *self.0;
            if let Some(terminal) = &self.0.terminal
                && tcgetpgrp(terminal) == Ok(own)
            {
                // A program that was ended may have left it as it needed it.
                if let Some(modes) = &self.state().modes {
                    let _ = tcsetattr(terminal, OptionalActions::Now, modes);
                }
                without_stopping(|| tcsetpgrp(terminal, around));
            }
        }

        /// Whether somebody pressed Ctrl-C: then nothing is to run again.
        pub fn is_interrupted(&self) -> bool {
            self.state().is_interrupted
        }

        /// Sees to a signal that came to this process. Returns whether the script has to hear of
        /// it, too.
        pub fn heard(&self, number: i32) -> bool {
            match Signal::from_named_raw(number) {
                _ if number == INTERRUPT => self.state().is_interrupted = true,
                Some(Signal::QUIT) => {
                    self.state().is_interrupted = true;
                    return false;
                }
                // Ctrl-Z stopped the script. The shell of the person only knows of the group
                // around, which would run on.
                Some(Signal::TSTP) => {
                    self.state().is_stopped = true;
                    self.give_back();
                    let _ = kill_process_group(self.0.around, Signal::TSTP);
                    return false;
                }
                Some(Signal::CONT) => {
                    let is_running = self.state().is_running;
                    if is_running {
                        self.take_terminal();
                    }
                    // The next one is from here.
                    if std::mem::take(&mut self.state().is_stopped) {
                        let _ = kill_process_group(self.0.own, Signal::CONT);
                    }
                    return false;
                }
                _ => {}
            }
            true
        }
    }

    /// The system stops a program in the background that gives the terminal to another, unless it
    /// blocks the signal for that.
    fn without_stopping(act: impl FnOnce() -> rustix::io::Result<()>) {
        // SAFETY: the sets are made by `sigemptyset` before anything reads them, both are on this
        // stack, and only the mask of this thread changes, which is as before at the end.
        unsafe {
            let mut blocked = std::mem::zeroed::<libc::sigset_t>();
            let mut before = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&raw mut blocked);
            libc::sigemptyset(&raw mut before);
            libc::sigaddset(&raw mut blocked, libc::SIGTTOU);
            if libc::pthread_sigmask(libc::SIG_BLOCK, &raw const blocked, &raw mut before) != 0 {
                return;
            }
            let _ = act();
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const before, std::ptr::null_mut());
        }
    }
}

#[cfg(not(unix))]
mod system {
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::VARIABLE;
    use crate::INTERRUPT;

    #[derive(Clone, Default)]
    pub struct Job {
        is_interrupted: Arc<AtomicBool>,
    }

    impl Job {
        pub const SIGNALS: [i32; 0] = [];

        /// Joins that of the name that what started this process gave it. Outside of it, nothing
        /// would end the script.
        pub fn asked_for() -> io::Result<Option<Self>> {
            let Some(name) = std::env::var_os(VARIABLE) else {
                return Ok(None);
            };
            bmux_js_install::join_job(&name)?;
            Ok(Some(Self::default()))
        }

        #[allow(clippy::unused_self)] // Elsewhere it has the terminal.
        pub fn run<T>(&self, program: impl FnOnce() -> T) -> T {
            program()
        }

        /// Whether somebody pressed Ctrl-C: then nothing is to run again.
        pub fn is_interrupted(&self) -> bool {
            self.is_interrupted.load(Ordering::Relaxed)
        }

        pub fn heard(&self, number: i32) -> bool {
            if number == INTERRUPT {
                self.is_interrupted.store(true, Ordering::Relaxed);
            }
            true
        }
    }
}
