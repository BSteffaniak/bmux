//! The terminal device of standard output, opened anew.

use std::io::{self, Write};

/// Terminal output owner opened independently from stdin/stdout.
///
/// Uses nonblocking writes and at most 10ms poll waits, so cancellation never
/// waits for a terminal consumer to drain. Dropping does not flush. The descriptor is a separate open of stdout's terminal device, so its
/// nonblocking flag never affects stdout, stdin, or other processes sharing
/// the terminal.
pub struct TtyOutput(pub(super) std::fs::File);

/// The Linux name of [`TtyOutput`].
#[cfg(target_os = "linux")]
pub type LinuxTerminalOutput = TtyOutput;

impl TtyOutput {
    /// Reopen the actual stdout tty with independent nonblocking flags.
    ///
    /// Does not use `/dev/tty`, which can differ from redirected stdout.
    /// # Errors
    /// Returns `Unsupported` for non-tty stdout or identity mismatch; otherwise
    /// returns the reopen/metadata error. No shared descriptor flags change.
    pub fn open() -> io::Result<Self> {
        Self::reopen_tty(libc::STDOUT_FILENO)
    }

    pub(super) fn reopen_tty(fd: std::os::fd::RawFd) -> io::Result<Self> {
        use std::os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, OpenOptionsExt},
        };
        // SAFETY: isatty only inspects the supplied descriptor.
        if unsafe { libc::isatty(fd) } != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "stdout is not a tty",
            ));
        }
        // Opening /proc/self/fd/N cannot fail to name the device; finding its name elsewhere can.
        #[cfg(target_os = "linux")]
        let path = Self::device_path(fd);
        #[cfg(not(target_os = "linux"))]
        let path = Self::device_path(fd)?;
        let source = Self::identity(fd)?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&path)?;
        let reopened = file.metadata()?;
        // SAFETY: file owns a live descriptor for this entire call.
        if unsafe { libc::isatty(file.as_raw_fd()) } != 1
            || source != (reopened.dev(), reopened.ino(), reopened.rdev())
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "stdout tty identity changed",
            ));
        }
        Ok(Self(file))
    }

    /// A path that opens the terminal device behind `fd` anew.
    #[cfg(target_os = "linux")]
    fn device_path(fd: std::os::fd::RawFd) -> std::path::PathBuf {
        format!("/proc/self/fd/{fd}").into()
    }

    /// A path that opens the terminal device behind `fd` anew.
    #[cfg(not(target_os = "linux"))]
    fn device_path(fd: std::os::fd::RawFd) -> io::Result<std::path::PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let mut name = [0 as libc::c_char; 256];
        // SAFETY: the buffer and its length describe writable memory owned here.
        let result = unsafe { libc::ttyname_r(fd, name.as_mut_ptr(), name.len()) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        // SAFETY: a successful ttyname_r wrote a NUL-terminated path into the buffer.
        let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
        Ok(std::ffi::OsStr::from_bytes(name.to_bytes()).into())
    }

    /// Device, inode, and represented device of the file behind `fd`.
    fn identity(fd: std::os::fd::RawFd) -> io::Result<(u64, u64, u64)> {
        // SAFETY: zeroed stat is a valid out-parameter for fstat.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat writes into the owned stat for a caller-provided descriptor.
        if unsafe { libc::fstat(fd, &raw mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(
            clippy::unnecessary_cast,
            clippy::cast_sign_loss,
            reason = "stat field widths and signedness differ between platforms"
        )]
        Ok((stat.st_dev as u64, stat.st_ino as u64, stat.st_rdev as u64))
    }

    /// Deliver a complete terminal transaction with bounded cancellation latency.
    /// Successful writes deliver to the kernel terminal queue; no `tcdrain` is
    /// performed. Like `File::flush`, flushing a tty has no userspace buffer.
    /// Partial output on failure requires a full repaint before reuse.
    /// # Errors
    /// Returns write/poll errors or `Interrupted` when cancellation is requested.
    pub fn deliver(
        &mut self,
        bytes: &[u8],
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "presentation cancelled",
                ));
            }
            let chunk = remaining.len().min(4096);
            match self.0.write(&remaining[..chunk]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "terminal write returned zero",
                    ));
                }
                Ok(count) => remaining = &remaining[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut fd = libc::pollfd {
                        fd: self.0.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: fd points to one initialized pollfd and remains owned by self.
                    let result = unsafe { libc::poll(&raw mut fd, 1, 10) };
                    if result < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "presentation cancelled",
            ));
        }
        self.0.flush()
    }
}
