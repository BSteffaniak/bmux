//! Being told when a process exits or runs another program, instead of
//! looking for it: kqueue `EVFILT_PROC` on macOS (exit and exec), a pidfd on
//! Linux (exit only).
use crate::platform::ProcessEvent;
#[cfg(test)]
use switchy_thread::sync::Arc;

/// Run `event` once, when process `pid` next exits or (where the kernel
/// tells) runs another program. A process already watched keeps its watch.
/// Returns whether the process is watched; `false` where the kernel offers
/// no watch or the process is gone.
#[cfg(target_os = "macos")]
pub(crate) fn watch_process(pid: u32, event: ProcessEvent) -> bool {
    kqueue::Watcher::shared().is_some_and(|watcher| watcher.watch(pid, event))
}

#[cfg(target_os = "macos")]
mod kqueue {
    use super::ProcessEvent;
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock, PoisonError};

    /// One kqueue and the thread that waits on it, for the whole process.
    pub(super) struct Watcher {
        queue: libc::c_int,
        events: Mutex<BTreeMap<u32, ProcessEvent>>,
    }

    impl Watcher {
        pub(super) fn shared() -> Option<&'static Self> {
            static WATCHER: OnceLock<Option<&'static Watcher>> = OnceLock::new();
            *WATCHER.get_or_init(|| {
                // SAFETY: creates a kernel queue; a negative result is an error.
                let queue = unsafe { libc::kqueue() };
                if queue < 0 {
                    return None;
                }
                let watcher: &'static Self = Box::leak(Box::new(Self {
                    queue,
                    events: Mutex::new(BTreeMap::new()),
                }));
                std::thread::Builder::new()
                    .name("bmux-process-watch".into())
                    .spawn(move || watcher.run())
                    .ok()?;
                Some(watcher)
            })
        }

        pub(super) fn watch(&self, pid: u32, event: ProcessEvent) -> bool {
            let Ok(ident) = libc::uintptr_t::try_from(pid) else {
                return false;
            };
            let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            if events.contains_key(&pid) {
                return true;
            }
            let change = libc::kevent {
                ident,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT | libc::NOTE_EXEC,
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
            events.insert(pid, event);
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
                    let event = self
                        .events
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&pid);
                    if let Some(event) = event {
                        event();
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
    use std::collections::BTreeSet;
    use std::sync::{Mutex, PoisonError};
    static WATCHED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let mut watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
    if watched.contains(&pid) {
        return true;
    }
    // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor
    // or -1; it has no memory arguments.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
    let Ok(fd) = libc::c_int::try_from(fd) else {
        return false;
    };
    if fd < 0 {
        return false;
    }
    // One waiting thread per watched process: a pidfd turns readable when
    // its process exits.
    let spawned = std::thread::Builder::new()
        .name("bmux-process-watch".into())
        .spawn(move || {
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                // SAFETY: waits on the one descriptor this thread owns.
                let result = unsafe { libc::poll(&raw mut poll, 1, -1) };
                if result >= 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                {
                    break;
                }
            }
            // SAFETY: closes the descriptor this thread owns.
            unsafe { libc::close(fd) };
            WATCHED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&pid);
            event();
        });
    if spawned.is_err() {
        // SAFETY: closes the descriptor no thread took.
        unsafe { libc::close(fd) };
        return false;
    }
    watched.insert(pid);
    true
}

/// No process watch on this system: foreground changes are seen by looking.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn watch_process(_pid: u32, _event: ProcessEvent) -> bool {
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
