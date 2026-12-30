//! Named pipes of Windows, which `net` uses as sockets with a path.

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use switchy_async::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use switchy_async::net_runtime::time::sleep;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};
use windows_sys::Win32::Networking::WinSock::{WSAEACCES, WSAEADDRINUSE};

use super::sockets::Modes;

/// The bytes that the name of a pipe may have.
pub const LONGEST: usize = 1024;
/// How long a server has for the next connection, as in Node, and how often that is tried.
const PATIENCE: (Duration, Duration) = (Duration::from_secs(30), Duration::from_millis(10));

/// Pipes are in no directory that could say who may reach them.
pub const fn is_file(_: &Path) -> bool {
    false
}

/// The name of the pipe that `path` is, as the system has it. `None` for all others: files, and
/// pipes of other computers.
fn name(path: &Path) -> Option<String> {
    let name = path.to_str()?.replace('/', "\\");
    let own = [r"\\.\pipe\", r"\\?\pipe\"].into_iter().find_map(|root| {
        let (start, own) = name.split_at_checked(root.len())?;
        start.eq_ignore_ascii_case(root).then_some(own)
    })?;
    // (Windows would leave the pipes by `..`.)
    let is_plain = !own.is_empty() && own.split('\\').all(|part| part != ".." && part != ".");
    is_plain.then_some(name)
}

/// The pipe that `path` names, if it is one.
pub fn named(path: &Path) -> io::Result<String> {
    name(path).ok_or_else(|| io::ErrorKind::NotFound.into())
}

fn is(error: &io::Error, number: u32) -> bool {
    error.raw_os_error() == Some(number.cast_signed())
}

/// Connects to the pipe `name`, once its server has time.
pub async fn connect(name: String) -> io::Result<NamedPipeClient> {
    let start = Instant::now();
    loop {
        match ClientOptions::new().open(&name) {
            Err(error) if is(&error, ERROR_PIPE_BUSY) && start.elapsed() < PATIENCE.0 => {
                sleep(PATIENCE.1).await;
            }
            result => return result,
        }
    }
}

/// An end of the pipe `name` for one client. Only this user may connect.
fn end_of(name: &OsStr, is_first: bool) -> io::Result<NamedPipeServer> {
    bmux_named_pipe::with_private_attributes(|attributes| {
        // SAFETY: `attributes` points to a valid `SECURITY_ATTRIBUTES` until this returns.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(is_first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, attributes)
        }
    })
}

type Next = Pin<Box<dyn Future<Output = io::Result<NamedPipeServer>> + Send>>;

/// What waits for clients of a pipe.
pub struct Server {
    name: String,
    /// The end that the next client gets.
    next: Next,
}

fn waiting(end: NamedPipeServer) -> Next {
    Box::pin(async move { end.connect().await.map(|()| end) })
}

impl Server {
    /// Has to be called where sockets of the thread for them are made.
    pub fn new(path: &Path, modes: Modes) -> io::Result<Self> {
        if modes.readable || modes.writable {
            return Err(io::ErrorKind::Unsupported.into());
        }
        // (As in Node, names of files are refused.)
        let name = name(path).ok_or_else(|| io::Error::from_raw_os_error(WSAEACCES))?;
        let end = end_of(name.as_ref(), true).map_err(|error| {
            // There is one of that name.
            if is(&error, ERROR_ACCESS_DENIED) || is(&error, ERROR_PIPE_BUSY) {
                return io::Error::from_raw_os_error(WSAEADDRINUSE);
            }
            error
        })?;
        Ok(Self {
            name,
            next: waiting(end),
        })
    }

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<NamedPipeServer>> {
        let result = std::task::ready!(self.next.as_mut().poll(cx));
        // There is always one that waits, so that the name stays this server's.
        self.next = if let Ok(end) = end_of(self.name.as_ref(), false) {
            waiting(end)
        } else {
            let name = self.name.clone();
            Box::pin(async move {
                sleep(PATIENCE.1).await;
                let end = end_of(name.as_ref(), false)?;
                end.connect().await.map(|()| end)
            })
        };
        Poll::Ready(result)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::name;

    #[test]
    fn only_pipes_of_this_computer_are_named() {
        for good in [
            r"\\.\pipe\a",
            r"\\?\PIPE\a\b",
            "//./pipe/a",
            r"\\.\pipe\a..b",
        ] {
            assert!(name(Path::new(good)).is_some(), "{good}");
        }
        for bad in [
            r"C:\a",
            "a",
            r"\\.\pipe\",
            r"\\.\pipe\..\C:\a",
            r"\\.\pipe\a\..\..\C:\a",
            r"\\.\C:\a",
            r"\\server\pipe\a",
        ] {
            assert_eq!(name(Path::new(bad)), None, "{bad}");
        }
    }
}
