//! Being told when a process exits or runs another program, instead of
//! looking for it: kqueue `EVFILT_PROC` on macOS (exit and exec), pidfds on
//! Linux (exit only). One thread per kind of watch serves every watched
//! process of this process.
use crate::platform::{ExitEvent, ProcessEvent};
#[cfg(test)]
use switchy_thread::sync::Arc;

/// Run `event` once, when process `pid` next exits or (where the kernel
/// tells) runs another program. A process already watched keeps its watch.
/// Returns whether the process is watched; `false` where the kernel offers
/// no watch or the process is gone.
#[cfg(target_os = "macos")]
pub(crate) fn watch_process(pid: u32, event: ProcessEvent) -> bool {
    kqueue::Watcher::changes()
        .is_some_and(|watcher| watcher.watch(pid, kqueue::Told::Change(event)))
}

/// Run `event` once, when process `pid` (a child not yet reaped) exits.
/// Every exit watch on a process runs. Returns whether the process is
/// watched; `false` where the kernel offers no watch or the process is gone
/// (an exited child included), and `event` is dropped.
#[cfg(target_os = "macos")]
pub(crate) fn watch_exit(pid: u32, event: ExitEvent) -> bool {
    kqueue::Watcher::exits().is_some_and(|watcher| watcher.watch(pid, kqueue::Told::Exit(event)))
}

#[cfg(target_os = "macos")]
mod kqueue {
    use super::{ExitEvent, ProcessEvent};
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock, PoisonError};

    /// What a watch tells.
    pub(super) enum Told {
        /// A change (exit or exec), told to a process's one change watch.
        Change(ProcessEvent),
        /// An exit, told to each of a process's exit watches.
        Exit(ExitEvent),
    }

    /// One kqueue, the thread that waits on it, and what it tells, for the
    /// whole process.
    pub(super) struct Watcher {
        queue: libc::c_int,
        fflags: u32,
        told: Mutex<BTreeMap<u32, Vec<Told>>>,
    }

    impl Watcher {
        /// The watcher of exits and execs.
        pub(super) fn changes() -> Option<&'static Self> {
            static WATCHER: OnceLock<Option<&'static Watcher>> = OnceLock::new();
            *WATCHER.get_or_init(|| Self::start(libc::NOTE_EXIT | libc::NOTE_EXEC))
        }

        /// The watcher of exits only: an exec is not an exit.
        pub(super) fn exits() -> Option<&'static Self> {
            static WATCHER: OnceLock<Option<&'static Watcher>> = OnceLock::new();
            *WATCHER.get_or_init(|| Self::start(libc::NOTE_EXIT))
        }

        fn start(fflags: u32) -> Option<&'static Self> {
            // SAFETY: creates a kernel queue; a negative result is an error.
            let queue = unsafe { libc::kqueue() };
            if queue < 0 {
                return None;
            }
            let watcher: &'static Self = Box::leak(Box::new(Self {
                queue,
                fflags,
                told: Mutex::new(BTreeMap::new()),
            }));
            std::thread::Builder::new()
                .name("bmux-process-watch".into())
                .stack_size(super::WATCH_THREAD_STACK)
                .spawn(move || watcher.run())
                .ok()?;
            Some(watcher)
        }

        pub(super) fn watch(&self, pid: u32, told: Told) -> bool {
            let Ok(ident) = libc::uintptr_t::try_from(pid) else {
                return false;
            };
            let mut watched = self.told.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = watched.get_mut(&pid) {
                // A change watch is kept once; every exit watch runs.
                if matches!(told, Told::Exit(_)) {
                    entry.push(told);
                }
                return true;
            }
            let change = libc::kevent {
                ident,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: self.fflags,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: registers one change and asks for no events back.
            let result = unsafe {
                libc::kevent(
                    self.queue,
                    &raw const change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            // A process that is already gone (ESRCH) is not watched.
            if result < 0 {
                return false;
            }
            watched.insert(pid, vec![told]);
            true
        }

        fn run(&self) {
            let mut fired = [libc::kevent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            }; 16];
            loop {
                let capacity = libc::c_int::try_from(fired.len()).unwrap_or(1);
                // SAFETY: waits for at most `capacity` events into `fired`.
                let count = unsafe {
                    libc::kevent(
                        self.queue,
                        std::ptr::null(),
                        0,
                        fired.as_mut_ptr(),
                        capacity,
                        std::ptr::null(),
                    )
                };
                let Ok(count) = usize::try_from(count) else {
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return;
                };
                for fired in &fired[..count] {
                    let Ok(pid) = u32::try_from(fired.ident) else {
                        continue;
                    };
                    // Each watch fires once: the next look watches again.
                    let told = self
                        .told
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&pid)
                        .unwrap_or_default();
                    for told in told {
                        match told {
                            Told::Change(event) => event(),
                            Told::Exit(event) => event(),
                        }
                    }
                }
            }
        }
    }
}

/// Run `event` once, when process `pid` exits. A process already watched
/// keeps its watch. Returns whether the process is watched; `false` where
/// the kernel offers no pidfd or the process is gone.
#[cfg(target_os = "linux")]
pub(crate) fn watch_process(pid: u32, event: ProcessEvent) -> bool {
    pidfd::Watcher::shared().is_some_and(|watcher| {
        watcher.watch(pid, |watched| {
            watched.change.get_or_insert(event);
        })
    })
}

/// Run `event` once, when process `pid` (a child not yet reaped) exits.
/// Every exit watch on a process runs. Returns whether the process is
/// watched; `false` where the kernel offers no pidfd or the process is gone,
/// and `event` is dropped.
#[cfg(target_os = "linux")]
pub(crate) fn watch_exit(pid: u32, event: ExitEvent) -> bool {
    pidfd::Watcher::shared()
        .is_some_and(|watcher| watcher.watch(pid, |watched| watched.exits.push(event)))
}

#[cfg(target_os = "linux")]
mod pidfd {
    use super::{ExitEvent, ProcessEvent};
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock, PoisonError};

    /// One watched process: its pidfd, which turns readable when it exits, and
    /// what its exit tells.
    pub(super) struct Watched {
        fd: libc::c_int,
        pub(super) change: Option<ProcessEvent>,
        pub(super) exits: Vec<ExitEvent>,
    }

    /// The watched processes and the one thread that polls their pidfds,
    /// woken through an eventfd when another is watched.
    pub(super) struct Watcher {
        wake: libc::c_int,
        watched: Mutex<BTreeMap<u32, Watched>>,
    }

    impl Watcher {
        pub(super) fn shared() -> Option<&'static Self> {
            static WATCHER: OnceLock<Option<&'static Watcher>> = OnceLock::new();
            *WATCHER.get_or_init(|| {
                // SAFETY: creates an eventfd; a negative result is an error.
                let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
                if wake < 0 {
                    return None;
                }
                let watcher: &'static Self = Box::leak(Box::new(Self {
                    wake,
                    watched: Mutex::new(BTreeMap::new()),
                }));
                std::thread::Builder::new()
                    .name("bmux-process-watch".into())
                    .stack_size(super::WATCH_THREAD_STACK)
                    .spawn(move || watcher.run())
                    .ok()?;
                Some(watcher)
            })
        }

        /// Watch `pid` (unless it already is) and add what `tell` adds to its
        /// watch.
        pub(super) fn watch(&self, pid: u32, tell: impl FnOnce(&mut Watched)) -> bool {
            let Ok(raw) = libc::pid_t::try_from(pid) else {
                return false;
            };
            let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = watched.get_mut(&pid) {
                tell(entry);
                return true;
            }
            // SAFETY: pidfd_open takes a pid and flags and returns a new
            // close-on-exec descriptor or -1; it has no memory arguments.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
            let Ok(fd) = libc::c_int::try_from(fd) else {
                return false;
            };
            if fd < 0 {
                return false;
            }
            let mut entry = Watched {
                fd,
                change: None,
                exits: Vec::new(),
            };
            tell(&mut entry);
            watched.insert(pid, entry);
            drop(watched);
            let one = 1_u64;
            // SAFETY: writes the eight bytes of `one` to the eventfd this
            // watcher owns; a full counter (EAGAIN) still leaves it readable.
            let _ = unsafe { libc::write(self.wake, (&raw const one).cast(), 8) };
            true
        }

        fn run(&self) {
            let mut polled = Vec::new();
            let mut pids = Vec::new();
            loop {
                polled.clear();
                pids.clear();
                polled.push(libc::pollfd {
                    fd: self.wake,
                    events: libc::POLLIN,
                    revents: 0,
                });
                for (pid, watched) in self
                    .watched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                {
                    pids.push(*pid);
                    polled.push(libc::pollfd {
                        fd: watched.fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                let count = libc::nfds_t::try_from(polled.len()).unwrap_or(libc::nfds_t::MAX);
                // SAFETY: waits on `count` descriptors in `polled`, each owned
                // by this watcher until this thread closes it.
                let result = unsafe { libc::poll(polled.as_mut_ptr(), count, -1) };
                if result < 0 {
                    if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return;
                }
                if polled[0].revents != 0 {
                    let mut drained = 0_u64;
                    // SAFETY: reads the eventfd's eight-byte counter into
                    // `drained`; it is non-blocking.
                    let _ = unsafe { libc::read(self.wake, (&raw mut drained).cast(), 8) };
                }
                let exited = pids
                    .iter()
                    .zip(&polled[1..])
                    .filter(|(_, poll)| poll.revents != 0)
                    .map(|(pid, _)| *pid)
                    .collect::<Vec<_>>();
                if exited.is_empty() {
                    continue;
                }
                let told = {
                    let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
                    exited
                        .iter()
                        .filter_map(|pid| watched.remove(pid))
                        .collect::<Vec<_>>()
                };
                for watched in told {
                    // SAFETY: closes the pidfd this watcher owned.
                    unsafe { libc::close(watched.fd) };
                    if let Some(event) = watched.change {
                        event();
                    }
                    for event in watched.exits {
                        event();
                    }
                }
            }
        }
    }
}

/// Stack of a watcher thread: it only polls and hands events on.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const WATCH_THREAD_STACK: usize = 256 * 1024;

/// No process watch on this system: foreground changes are seen by looking.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn watch_process(_pid: u32, _event: ProcessEvent) -> bool {
    false
}

/// No process watch on this system: exits are waited for.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn watch_exit(_pid: u32, _event: ExitEvent) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn watched(
        command: &mut std::process::Command,
    ) -> (std::process::Child, std::sync::mpsc::Receiver<()>) {
        let child = command.spawn().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let sender = std::sync::Mutex::new(sender);
        assert!(watch_process(
            child.id(),
            Arc::new(move || {
                let _ = sender.lock().unwrap().send(());
            })
        ));
        (child, receiver)
    }

    /// A watched process's exit is told without anyone looking.
    #[test]
    fn a_watched_exit_is_told() {
        // `sleep` from PATH: not every system has `/bin/sleep` (NixOS).
        let (mut child, told) = watched(std::process::Command::new("sleep").arg("30"));
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        child.kill().unwrap();
        told.recv_timeout(bmux_test_support::wait::HANG_GUARD)
            .expect("the exit was told");
        let _ = child.wait();
        // A process that is gone is not watched.
        assert!(!watch_process(child.id(), Arc::new(|| {})));
    }

    /// Every exit watch on a process runs once, beside its change watch, and
    /// many processes share the one watching thread.
    #[test]
    fn every_exit_watch_runs_once_for_each_of_many_processes() {
        let (sender, told) = std::sync::mpsc::channel::<(u32, &'static str)>();
        let mut children = Vec::new();
        for _ in 0..8 {
            let child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let pid = child.id();
            for which in ["first", "second"] {
                let sender = sender.clone();
                assert!(watch_exit(
                    pid,
                    Box::new(move || {
                        let _ = sender.send((pid, which));
                    })
                ));
            }
            let sender = std::sync::Mutex::new(sender.clone());
            assert!(watch_process(
                pid,
                Arc::new(move || {
                    let _ = sender.lock().unwrap().send((pid, "change"));
                })
            ));
            children.push(child);
        }
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        let mut expected = std::collections::BTreeSet::new();
        for child in &mut children {
            child.kill().unwrap();
            for which in ["first", "second", "change"] {
                expected.insert((child.id(), which));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        while seen.len() < expected.len() {
            let event = told
                .recv_timeout(bmux_test_support::wait::HANG_GUARD)
                .expect("every watch was told");
            assert!(seen.insert(event), "{event:?} was told twice");
        }
        assert_eq!(seen, expected);
        for mut child in children {
            let _ = child.wait();
        }
    }

    /// On macOS, a watched process that runs another program is told too:
    /// what it runs changed although its group did not.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_watched_exec_is_told() {
        use std::io::Write as _;
        let (mut child, told) = watched(
            std::process::Command::new("/bin/sh")
                .args(["-c", "read line; exec sleep 30"])
                .stdin(std::process::Stdio::piped()),
        );
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        told.recv_timeout(bmux_test_support::wait::HANG_GUARD)
            .expect("the exec was told");
        assert_eq!(child.try_wait().unwrap(), None, "it still runs");
        let _ = child.kill();
        let _ = child.wait();
    }
}
