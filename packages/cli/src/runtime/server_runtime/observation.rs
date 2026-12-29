//! Watching a process of the operating system, by more than its id.

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use bmux_error::Context;
use bmux_error::Result;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Duration;

/// Retain an OS process observation, not a numeric-PID polling loop. pidfds,
/// kqueue registrations and Windows handles survive numeric PID reuse.
/// No shutdown path sends a signal merely because IPC is unavailable.
pub struct ProcessObservation {
    #[cfg(target_os = "linux")]
    fd: Option<std::os::fd::OwnedFd>,
    #[cfg(target_os = "macos")]
    queue: Option<std::os::fd::OwnedFd>,
    #[cfg(target_os = "macos")]
    exit_seen: switchy_thread::sync::atomic::AtomicBool,
    #[cfg(windows)]
    handle: Option<std::os::windows::io::OwnedHandle>,
}

impl ProcessObservation {
    pub fn open(pid: u32) -> Result<Self> {
        bmux_error::ensure!(pid > 0, "invalid server PID");
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::FromRawFd;
            let mut attempts = 10;
            let fd = loop {
                // SAFETY: pidfd_open accepts an integer PID and zero flags; it does
                // not dereference any pointers. The returned descriptor is owned.
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                if fd >= 0 {
                    break fd;
                }
                let error = std::io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ESRCH) => return Ok(Self { fd: None }),
                    // A process reaped during the call fails with EINVAL, as does a PID
                    // that names only a thread: gone only if no such PID is left. A
                    // zombie is still there, and opens on the next try.
                    Some(libc::EINVAL)
                        if matches!(
                            PathBuf::from(format!("/proc/{pid}")).try_exists(),
                            Ok(false)
                        ) =>
                    {
                        return Ok(Self { fd: None });
                    }
                    Some(libc::EINVAL) if attempts > 1 => {
                        attempts -= 1;
                        switchy_thread::thread::sleep(Duration::from_millis(1));
                    }
                    _ => {
                        return Err(error)
                            .context("cannot safely observe server identity with pidfd");
                    }
                }
            };
            let fd = i32::try_from(fd).context("invalid pidfd descriptor")?;
            // SAFETY: a successful pidfd_open returns a new owned descriptor.
            Ok(Self {
                fd: Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }),
            })
        }
        #[cfg(target_os = "macos")]
        {
            Self::open_macos(pid)
        }
        #[cfg(windows)]
        {
            Self::open_windows(pid)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            bmux_error::bail!(
                "identity-safe local shutdown observation is unavailable on this platform; no signal sent"
            )
        }
    }

    pub fn exited(&self) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let Some(fd) = &self.fd else {
                return Ok(true);
            };
            let mut pollfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pollfd references one initialized descriptor for this
            // call; timeout zero never blocks. pidfd readiness includes zombies.
            let result = unsafe { libc::poll(&raw mut pollfd, 1, 0) };
            if result < 0 {
                return Err(std::io::Error::last_os_error()).context("failed polling server pidfd");
            }
            bmux_error::ensure!(pollfd.revents & libc::POLLNVAL == 0, "invalid server pidfd");
            Ok(pollfd.revents & (libc::POLLIN | libc::POLLHUP) != 0)
        }
        #[cfg(target_os = "macos")]
        {
            self.exited_macos()
        }
        #[cfg(windows)]
        {
            self.exited_windows()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = self;
            bmux_error::bail!(
                "identity-safe local shutdown observation is unavailable on this platform"
            )
        }
    }

    #[cfg(target_os = "macos")]
    fn open_macos(pid: u32) -> Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: kqueue takes no arguments and returns a new owned descriptor.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(std::io::Error::last_os_error()).context("failed creating process kqueue");
        }
        // SAFETY: successful kqueue returned a fresh owned descriptor.
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        let change = libc::kevent {
            ident: usize::try_from(pid).context("invalid server PID")?,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: change is initialized; there is one change, no output buffer,
        // and no wait when no output events are requested. Registration pins
        // this process rather than observing a future reuse of its PID.
        let result = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &raw const change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(Self {
                    queue: None,
                    exit_seen: switchy_thread::sync::atomic::AtomicBool::new(true),
                });
            }
            return Err(error).context("failed registering server process exit observation");
        }
        Ok(Self {
            queue: Some(queue),
            exit_seen: switchy_thread::sync::atomic::AtomicBool::new(false),
        })
    }

    #[cfg(target_os = "macos")]
    fn exited_macos(&self) -> Result<bool> {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering;
        if self.exit_seen.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let Some(queue) = &self.queue else {
            return Ok(true);
        };
        let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: event has space for one kevent, no changes are submitted,
        // and the initialized zero timeout makes this call nonblocking.
        let result = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                std::ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                &raw const timeout,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed polling server process kqueue");
        }
        if result == 0 {
            return Ok(false);
        }
        // SAFETY: kevent returned one initialized event.
        let event = unsafe { event.assume_init() };
        bmux_error::ensure!(
            event.flags & libc::EV_ERROR == 0,
            "server process kqueue returned an error"
        );
        let exited = event.filter == libc::EVFILT_PROC && event.fflags & libc::NOTE_EXIT != 0;
        if exited {
            self.exit_seen.store(true, Ordering::Relaxed);
        }
        Ok(exited)
    }

    #[cfg(windows)]
    fn open_windows(pid: u32) -> Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, GetLastError};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        // SAFETY: request only wait access, no inheritance, for a positive PID.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // SAFETY: immediately read the calling thread's last OS error.
            let error = unsafe { GetLastError() };
            if error == ERROR_INVALID_PARAMETER {
                return Ok(Self { handle: None });
            }
            return Err(std::io::Error::from_raw_os_error(i32::try_from(error)?))
                .context("failed opening server process observation handle");
        }
        // SAFETY: successful OpenProcess returned a new owned handle.
        Ok(Self {
            handle: Some(unsafe { OwnedHandle::from_raw_handle(handle) }),
        })
    }

    #[cfg(windows)]
    fn exited_windows(&self) -> Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let Some(handle) = &self.handle else {
            return Ok(true);
        };
        // SAFETY: owned handle stays alive for this nonblocking wait.
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            WAIT_FAILED => {
                Err(std::io::Error::last_os_error()).context("failed polling server process handle")
            }
            result => bmux_error::bail!("unexpected server process wait result: {result}"),
        }
    }
}
