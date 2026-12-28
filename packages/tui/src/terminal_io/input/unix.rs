//! The tty on stdout: its own nonblocking descriptor, waited on with `poll(2)`.

use std::io::{self, Read};
use std::time::Duration;

use super::Waited;
use crate::geometry::Size;

/// Wakes a [`RawInput::wait`](super::RawInput::wait) blocked on another thread, which then returns
/// `Ok(None)` so its owner can check whether to stop.
#[derive(Debug, Clone)]
pub struct InputWaker(std::sync::Arc<std::os::unix::net::UnixStream>);

impl InputWaker {
    /// Interrupt the reader's current or next wait.
    pub fn wake(&self) {
        use std::io::Write;
        // A full pipe already holds a pending wake.
        let _ = (&*self.0).write(&[1]);
    }
}

/// The wake pipe and the `SIGWINCH` registration writing to it.
struct Wake {
    receiver: std::os::unix::net::UnixStream,
    sender: std::sync::Arc<std::os::unix::net::UnixStream>,
    _resize: bmux_terminal::unix::sigwinch::Registration,
}

impl Wake {
    fn new() -> io::Result<Self> {
        let (receiver, sender) = std::os::unix::net::UnixStream::pair()?;
        receiver.set_nonblocking(true)?;
        sender.set_nonblocking(true)?;
        let resize = bmux_terminal::unix::sigwinch::register(std::os::fd::OwnedFd::from(
            sender.try_clone()?,
        ))?;
        Ok(Self {
            receiver,
            sender: std::sync::Arc::new(sender),
            _resize: resize,
        })
    }

    fn drain(&self) {
        let mut bytes = [0u8; 64];
        while matches!((&self.receiver).read(&mut bytes), Ok(count) if count > 0) {}
    }
}

/// The tty, and what wakes its reader.
pub(super) struct Tty {
    file: std::fs::File,
    wake: Wake,
}

impl Tty {
    /// `file`, if it is a nonblocking tty.
    pub(super) fn from_file(file: std::fs::File) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        // SAFETY: descriptor remains live and owned throughout inspection.
        if unsafe { libc::isatty(file.as_raw_fd()) } != 1
            || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "raw reader requires nonblocking tty",
            ));
        }
        Ok(Self {
            file,
            wake: Wake::new()?,
        })
    }

    /// The tty stdout is, opened again.
    pub(super) fn open_stdout() -> io::Result<Self> {
        use std::os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, OpenOptionsExt},
        };
        // SAFETY: isatty only inspects stdout.
        if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "stdout is not tty",
            ));
        }
        // Opening /proc/self/fd/1 cannot fail to name the tty; finding its name elsewhere can.
        #[cfg(target_os = "linux")]
        let path = stdout_tty_path();
        #[cfg(not(target_os = "linux"))]
        let path = stdout_tty_path()?;
        let identity = std::fs::metadata(&path)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&path)?;
        let actual = file.metadata()?;
        if (identity.dev(), identity.ino(), identity.rdev())
            != (actual.dev(), actual.ino(), actual.rdev())
        {
            return Err(io::Error::other("tty identity mismatch"));
        }
        // SAFETY: owned live tty descriptor.
        if unsafe { libc::isatty(file.as_raw_fd()) } != 1 {
            return Err(io::Error::other("not tty"));
        }
        Ok(Self {
            file,
            wake: Wake::new()?,
        })
    }

    pub(super) fn waker(&self) -> InputWaker {
        InputWaker(std::sync::Arc::clone(&self.wake.sender))
    }

    /// Wait for input, which goes to `buffer`, or a wake: at most `timeout`.
    pub(super) fn wait(
        &mut self,
        buffer: &mut [u8],
        timeout: Option<Duration>,
    ) -> io::Result<Waited> {
        use std::os::fd::AsRawFd;
        let timeout = timeout.map_or(-1, |timeout| {
            // Round up: waking early would only wait again.
            i32::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
        });
        let mut fds = [
            libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.receiver.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: both descriptors stay open for the call and `fds`
        // holds exactly the two entries passed.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(Waited::Elapsed);
            }
            return Err(error);
        }
        if fds[0].revents != 0
            && let Some(count) = self.read(buffer)?
        {
            return Ok(Waited::Read(count));
        }
        if fds[1].revents != 0 {
            self.wake.drain();
            return Ok(Waited::Woken);
        }
        Ok(Waited::Elapsed)
    }

    /// Read what the tty has; `None` when nothing is there.
    pub(super) fn read(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        match self.file.read(buffer) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "terminal closed",
            )),
            Ok(count) => Ok(Some(count)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn size(&self) -> io::Result<Size> {
        use std::os::fd::AsRawFd;
        let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: live descriptor and correctly sized output storage.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful ioctl initialized winsize.
        let size = unsafe { size.assume_init() };
        Ok(Size::new(size.ws_col, size.ws_row))
    }

    /// Drop what was typed and not read yet.
    pub(super) fn discard_input(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is live and exclusively owned by this reader.
        if unsafe { libc::tcflush(self.file.as_raw_fd(), libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The filesystem path of the tty on stdout.
#[cfg(target_os = "linux")]
fn stdout_tty_path() -> std::path::PathBuf {
    "/proc/self/fd/1".into()
}

/// The filesystem path of the tty on stdout.
#[cfg(not(target_os = "linux"))]
fn stdout_tty_path() -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut name = [0u8; 256];
    // SAFETY: `name` is writable for the length passed.
    let result =
        unsafe { libc::ttyname_r(libc::STDOUT_FILENO, name.as_mut_ptr().cast(), name.len()) };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&name)
        .map_err(|_| io::Error::other("tty name unterminated"))?;
    Ok(std::ffi::OsStr::from_bytes(name.to_bytes()).into())
}
