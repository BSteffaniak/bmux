//! What connections go over: TCP, or a socket that has a path. That is a file on Unix, and a named
//! pipe on Windows.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
#[cfg(windows)]
use switchy_async::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
use switchy_async::net::{TcpListener, TcpStream};
#[cfg(unix)]
use switchy_async::net::{UnixListener, UnixStream};

use socket2::SockRef;

use super::sockets::Modes;

#[cfg(windows)]
use super::pipes as paths;
#[cfg(unix)]
use super::socket_files as paths;

pub use paths::is_file;

/// The bytes that the path of a socket may have.
pub const LONGEST_PATH: usize = paths::LONGEST;

/// The two addresses of a connection, its own first. One with a path has none.
pub type Addresses = Option<[SocketAddr; 2]>;

/// A connection.
#[derive(Debug)]
pub enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(windows)]
    Client(NamedPipeClient),
    #[cfg(windows)]
    Server(NamedPipeServer),
}

/// Does the same with each kind.
macro_rules! each {
    ($all:expr, $one:ident => $act:expr) => {
        match $all {
            Stream::Tcp($one) => $act,
            #[cfg(unix)]
            Stream::Unix($one) => $act,
            #[cfg(windows)]
            Stream::Client($one) => $act,
            #[cfg(windows)]
            Stream::Server($one) => $act,
        }
    };
}

impl Stream {
    /// One of a socket from another program, where sockets of the thread for them are made.
    pub fn of(socket: socket2::Socket, is_path: bool) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        #[cfg(unix)]
        if is_path {
            return UnixStream::from_std(socket.into()).map(Self::Unix);
        }
        if is_path {
            return Err(io::ErrorKind::Unsupported.into());
        }
        TcpStream::from_std(socket.into()).map(Self::Tcp)
    }

    /// The same socket once more. Pipes are none.
    pub fn copy(&self) -> io::Result<socket2::Socket> {
        match self {
            Self::Tcp(stream) => SockRef::from(stream).try_clone(),
            #[cfg(unix)]
            Self::Unix(stream) => SockRef::from(stream).try_clone(),
            #[cfg(windows)]
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Its addresses. An error if it is over.
    pub fn addresses(&self) -> io::Result<Addresses> {
        let Self::Tcp(stream) = self else {
            return Ok(None);
        };
        Ok(Some([stream.local_addr()?, stream.peer_addr()?]))
    }

    pub const fn tcp(&self) -> Option<&TcpStream> {
        match self {
            Self::Tcp(stream) => Some(stream),
            #[cfg(any(unix, windows))]
            _ => None,
        }
    }

    /// Whether one side can end while the other goes on. Pipes are closed as a whole.
    pub const fn has_sides(&self) -> bool {
        cfg!(not(windows)) || matches!(self, Self::Tcp(_))
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        room: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let has_sides = this.has_sides();
        let read = each!(this, one => Pin::new(one).poll_read(cx, room));
        match read {
            // So the system says that the other side closed a pipe.
            Poll::Ready(Err(error)) if !has_sides && error.kind() == io::ErrorKind::BrokenPipe => {
                Poll::Ready(Ok(()))
            }
            read => read,
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        each!(self.get_mut(), one => Pin::new(one).poll_write(cx, bytes))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self.get_mut(), one => Pin::new(one).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self.get_mut(), one => Pin::new(one).poll_shutdown(cx))
    }
}

/// What waits for connections.
pub enum Door {
    Tcp {
        listener: TcpListener,
        /// The same, for other programs.
        socket: socket2::Socket,
    },
    #[cfg(unix)]
    Unix {
        /// It goes before the socket: its number is nobody else's for as long.
        #[expect(dead_code, reason = "it removes the file when it goes")]
        made: Option<paths::Made>,
        listener: UnixListener,
    },
    #[cfg(windows)]
    Pipe(paths::Server),
    /// Others have the same.
    Shared(Box<Self>),
}

impl Door {
    /// One of a socket that others have, too, where sockets of the thread for them are made.
    pub fn shared(socket: socket2::Socket, is_path: bool) -> io::Result<Self> {
        #[cfg(unix)]
        if is_path {
            let listener = UnixListener::from_std(socket.into())?;
            return Ok(Self::Shared(Box::new(Self::Unix {
                made: None,
                listener,
            })));
        }
        if is_path {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(Self::Shared(Box::new(Self::tcp(socket)?)))
    }

    fn copy(&self) -> io::Result<socket2::Socket> {
        match self {
            Self::Shared(door) => door.copy(),
            Self::Tcp { socket, .. } => socket.try_clone(),
            #[cfg(unix)]
            Self::Unix { listener, .. } => SockRef::from(listener).try_clone(),
            #[cfg(windows)]
            Self::Pipe(_) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// The socket of `door` for another program, which takes connections as well from then on.
    pub fn share(door: &mut Option<Self>) -> io::Result<socket2::Socket> {
        let open = door.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let socket = open.copy()?;
        *door = door.take().map(|door| match door {
            Self::Shared(_) => door,
            door => Self::Shared(Box::new(door)),
        });
        Ok(socket)
    }

    pub const fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }

    /// One of a port, where sockets of the thread for them are made.
    pub fn tcp(socket: socket2::Socket) -> io::Result<Self> {
        // (On Windows, that it does not block is only true of the one that was told so.)
        let copy = socket.try_clone()?;
        let listener = TcpListener::from_std(socket.into())?;
        Ok(Self::Tcp {
            listener,
            socket: copy,
        })
    }

    pub fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Stream>> {
        match self {
            Self::Tcp { listener, .. } => listener
                .poll_accept(cx)
                .map_ok(|(stream, _)| Stream::Tcp(stream)),
            #[cfg(unix)]
            Self::Unix { listener, .. } => listener
                .poll_accept(cx)
                .map_ok(|(stream, _)| Stream::Unix(stream)),
            #[cfg(windows)]
            Self::Pipe(door) => door.poll_accept(cx).map_ok(Stream::Server),
            Self::Shared(door) => door.poll_accept(cx),
        }
    }

    /// Its address, unless it has a path.
    pub fn address(&self) -> io::Result<Option<SocketAddr>> {
        match self {
            Self::Tcp { listener, .. } => listener.local_addr().map(Some),
            Self::Shared(door) => door.address(),
            #[cfg(any(unix, windows))]
            _ => Ok(None),
        }
    }

    /// Listens at `path`, where sockets of the thread for them are made. `None` if `path` should
    /// have no links (`is_checked`), and has some by now.
    pub fn at(
        path: &Path,
        backlog: i32,
        modes: Modes,
        is_checked: bool,
    ) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            let found = paths::listen(path, backlog, modes, is_checked)?;
            found
                .map(|(socket, made)| {
                    let listener = UnixListener::from_std(socket.into())?;
                    Ok(Self::Unix { made, listener })
                })
                .transpose()
        }
        #[cfg(windows)]
        {
            let _ = (backlog, is_checked);
            paths::Server::new(path, modes).map(|server| Some(Self::Pipe(server)))
        }
    }
}

/// How to get to a socket that has a path, once that was checked.
pub struct Way(#[cfg(unix)] socket2::Socket, #[cfg(windows)] String);

impl Way {
    /// The way to `path`. `None` if `path` should have no links (`is_checked`), and has some by now.
    pub fn new(path: &Path, is_checked: bool) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        return Ok(paths::connect(path, is_checked)?.map(Self));
        #[cfg(windows)]
        {
            let _ = is_checked;
            paths::named(path).map(|name| Some(Self(name)))
        }
    }

    #[cfg_attr(unix, allow(clippy::unused_async))] // Pipes may have to wait.
    pub async fn connect(self) -> io::Result<Stream> {
        #[cfg(unix)]
        return UnixStream::from_std(self.0.into()).map(Stream::Unix);
        #[cfg(windows)]
        return paths::connect(self.0).await.map(Stream::Client);
    }
}
