//! TCP, UDP and Unix-domain sockets on the host runtime, the same API in both
//! packaging modes.
//!
//! Bundled builds wrap Tokio's sockets directly (no copy, no indirection
//! beyond one match). Dynamic builds hold host objects through the plug-rt
//! table: the host owns the socket and polls it with the plugin task's own
//! waker, and reads and writes copy straight between the socket and the
//! caller's buffer. Streams implement Tokio's runtime-agnostic
//! [`AsyncRead`]/[`AsyncWrite`], so `switchy_async::io::{split, copy, AsyncReadExt,
//! AsyncWriteExt}`, codecs and TLS or WebSocket layers work on top unchanged.
//!
//! Every bind and connect is checked against the host IO the plugin declared
//! (`Declarations::host_io`, see [`super::io::HostIo`]); an undeclared use
//! fails with [`std::io::ErrorKind::PermissionDenied`]. Accepted connections
//! belong to their listener's grant.
use super::io::OpenRequest;
use super::remote_io::RemoteObject;
use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Where an operation runs: this process's runtime, or a host table.
#[derive(Clone, Copy)]
pub(crate) enum Route {
    #[cfg(not(bmux_plugin_dylib))]
    Local,
    Remote {
        table: &'static super::abi::PlugRtV1,
        matched: bool,
        scope: u64,
    },
}
impl Route {
    pub(crate) fn current() -> io::Result<Self> {
        #[cfg(bmux_plugin_dylib)]
        {
            super::guest::installed()
                .map(|client| client.io_route(super::scope::current_remote()))
                .ok_or_else(|| io::Error::other(super::guest::NOT_INSTALLED))
        }
        #[cfg(not(bmux_plugin_dylib))]
        {
            Ok(Self::Local)
        }
    }

    pub(crate) async fn open(self, request: &OpenRequest) -> io::Result<RemoteObject> {
        match self {
            Self::Remote {
                table,
                matched,
                scope,
            } => RemoteObject::open_settled(table, matched, scope, request).await,
            #[cfg(not(bmux_plugin_dylib))]
            Self::Local => Err(io::Error::other("local routes do not open host objects")),
        }
    }

    pub(crate) fn open_now(self, request: &OpenRequest) -> io::Result<RemoteObject> {
        match self {
            Self::Remote {
                table,
                matched,
                scope,
            } => match RemoteObject::open(table, matched, scope, request)? {
                (object, true) => Ok(object),
                (_, false) => Err(io::Error::other("host opened a synchronous request lazily")),
            },
            #[cfg(not(bmux_plugin_dylib))]
            Self::Local => Err(io::Error::other("local routes do not open host objects")),
        }
    }
}

/// An address the host resolves when it connects or binds: a socket
/// address, an IP and port, or a `"host:port"` string (resolved by the host).
pub trait HostAddr {
    fn host_addr(&self) -> String;
}
impl HostAddr for SocketAddr {
    fn host_addr(&self) -> String {
        self.to_string()
    }
}
impl HostAddr for (IpAddr, u16) {
    fn host_addr(&self) -> String {
        SocketAddr::from(*self).to_string()
    }
}
impl HostAddr for (Ipv4Addr, u16) {
    fn host_addr(&self) -> String {
        SocketAddr::from(*self).to_string()
    }
}
impl HostAddr for (Ipv6Addr, u16) {
    fn host_addr(&self) -> String {
        SocketAddr::from(*self).to_string()
    }
}
impl HostAddr for (&str, u16) {
    fn host_addr(&self) -> String {
        if self.0.parse::<Ipv6Addr>().is_ok() {
            format!("[{}]:{}", self.0, self.1)
        } else {
            format!("{}:{}", self.0, self.1)
        }
    }
}
impl HostAddr for (String, u16) {
    fn host_addr(&self) -> String {
        (self.0.as_str(), self.1).host_addr()
    }
}
impl HostAddr for str {
    fn host_addr(&self) -> String {
        self.to_owned()
    }
}
impl HostAddr for String {
    fn host_addr(&self) -> String {
        self.clone()
    }
}
impl<T: HostAddr + ?Sized> HostAddr for &T {
    fn host_addr(&self) -> String {
        (**self).host_addr()
    }
}

fn parse_addr(text: Option<String>) -> io::Result<SocketAddr> {
    text.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "address unavailable"))?
        .parse()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

// ---- TCP --------------------------------------------------------------------

enum Stream {
    #[cfg(not(bmux_plugin_dylib))]
    Tcp(switchy_async::net::TcpStream),
    #[cfg(all(unix, not(bmux_plugin_dylib)))]
    Unix(switchy_async::net::UnixStream),
    Remote(RemoteObject),
}

macro_rules! stream_io {
    ($ty:ident) => {
        impl AsyncRead for $ty {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                match &mut self.get_mut().inner {
                    #[cfg(not(bmux_plugin_dylib))]
                    Stream::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
                    #[cfg(all(unix, not(bmux_plugin_dylib)))]
                    Stream::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
                    Stream::Remote(object) => object.poll_read(cx, buf),
                }
            }
        }
        impl AsyncWrite for $ty {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                data: &[u8],
            ) -> Poll<io::Result<usize>> {
                match &mut self.get_mut().inner {
                    #[cfg(not(bmux_plugin_dylib))]
                    Stream::Tcp(stream) => Pin::new(stream).poll_write(cx, data),
                    #[cfg(all(unix, not(bmux_plugin_dylib)))]
                    Stream::Unix(stream) => Pin::new(stream).poll_write(cx, data),
                    Stream::Remote(object) => object.poll_write(cx, data),
                }
            }
            fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                match &mut self.get_mut().inner {
                    #[cfg(not(bmux_plugin_dylib))]
                    Stream::Tcp(stream) => Pin::new(stream).poll_flush(cx),
                    #[cfg(all(unix, not(bmux_plugin_dylib)))]
                    Stream::Unix(stream) => Pin::new(stream).poll_flush(cx),
                    Stream::Remote(object) => object.poll_flush(cx),
                }
            }
            fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                match &mut self.get_mut().inner {
                    #[cfg(not(bmux_plugin_dylib))]
                    Stream::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
                    #[cfg(all(unix, not(bmux_plugin_dylib)))]
                    Stream::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
                    Stream::Remote(object) => object.poll_shutdown(cx),
                }
            }
        }
        impl fmt::Debug for $ty {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .debug_struct(stringify!($ty))
                    .finish_non_exhaustive()
            }
        }
    };
}

/// A TCP connection.
pub struct TcpStream {
    inner: Stream,
}
stream_io!(TcpStream);

impl TcpStream {
    /// Connect to `addr` (resolved by the host). Needs [`super::io::HostIo::TcpConnect`].
    ///
    /// # Errors
    /// Undeclared use, resolution or connection failures.
    pub async fn connect(addr: impl HostAddr) -> io::Result<Self> {
        Self::connect_via(Route::current()?, &addr.host_addr()).await
    }

    /// [`super::linked::net::connect`]: the image's own runtime when bundled,
    /// the host (checked against the declared host IO) when dynamic.
    pub(crate) async fn connect_linked(addr: &str) -> io::Result<Self> {
        #[cfg(not(bmux_plugin_dylib))]
        {
            Ok(Self {
                inner: Stream::Tcp(switchy_async::net::TcpStream::connect(addr).await?),
            })
        }
        #[cfg(bmux_plugin_dylib)]
        {
            Self::connect_via(Route::current()?, addr).await
        }
    }

    pub(crate) async fn connect_via(route: Route, addr: &str) -> io::Result<Self> {
        let inner = match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::TcpConnect)?;
                Stream::Tcp(switchy_async::net::TcpStream::connect(addr).await?)
            }
            Route::Remote { .. } => Stream::Remote(
                route
                    .open(&OpenRequest::TcpConnect {
                        addr: addr.to_owned(),
                    })
                    .await?,
            ),
        };
        Ok(Self { inner })
    }

    /// # Errors
    /// The socket is closed.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Stream::Tcp(stream) => stream.local_addr(),
            #[cfg(all(unix, not(bmux_plugin_dylib)))]
            Stream::Unix(_) => Err(io::Error::other("not a TCP stream")),
            Stream::Remote(object) => parse_addr(object.info()?.local),
        }
    }

    /// # Errors
    /// The socket is closed or not connected.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Stream::Tcp(stream) => stream.peer_addr(),
            #[cfg(all(unix, not(bmux_plugin_dylib)))]
            Stream::Unix(_) => Err(io::Error::other("not a TCP stream")),
            Stream::Remote(object) => parse_addr(object.info()?.peer),
        }
    }
}

enum Listener {
    #[cfg(not(bmux_plugin_dylib))]
    Tcp(switchy_async::net::TcpListener),
    #[cfg(all(unix, not(bmux_plugin_dylib)))]
    Unix(switchy_async::net::UnixListener),
    Remote(RemoteObject),
}

/// A TCP listener.
pub struct TcpListener {
    inner: Listener,
}
impl fmt::Debug for TcpListener {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TcpListener")
            .finish_non_exhaustive()
    }
}

impl TcpListener {
    /// Bind `addr` (resolved by the host). Needs [`super::io::HostIo::TcpListen`].
    ///
    /// # Errors
    /// Undeclared use, resolution or bind failures.
    pub async fn bind(addr: impl HostAddr) -> io::Result<Self> {
        Self::bind_via(Route::current()?, &addr.host_addr()).await
    }

    /// [`super::linked::net::bind`]: the image's own runtime when bundled,
    /// the host (checked against the declared host IO) when dynamic.
    pub(crate) async fn bind_linked(addr: &str) -> io::Result<Self> {
        #[cfg(not(bmux_plugin_dylib))]
        {
            Ok(Self {
                inner: Listener::Tcp(switchy_async::net::TcpListener::bind(addr).await?),
            })
        }
        #[cfg(bmux_plugin_dylib)]
        {
            Self::bind_via(Route::current()?, addr).await
        }
    }

    pub(crate) async fn bind_via(route: Route, addr: &str) -> io::Result<Self> {
        let inner = match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::TcpListen)?;
                Listener::Tcp(switchy_async::net::TcpListener::bind(addr).await?)
            }
            Route::Remote { .. } => Listener::Remote(
                route
                    .open(&OpenRequest::TcpBind {
                        addr: addr.to_owned(),
                    })
                    .await?,
            ),
        };
        Ok(Self { inner })
    }

    /// Accept one connection.
    ///
    /// # Errors
    /// Accept failures.
    pub async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        std::future::poll_fn(|cx| self.poll_accept(cx)).await
    }

    /// Poll for one connection; the waker is woken when one arrives.
    ///
    /// # Errors
    /// Accept failures.
    pub fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<(TcpStream, SocketAddr)>> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Listener::Tcp(listener) => listener.poll_accept(cx).map_ok(|(stream, peer)| {
                (
                    TcpStream {
                        inner: Stream::Tcp(stream),
                    },
                    peer,
                )
            }),
            #[cfg(all(unix, not(bmux_plugin_dylib)))]
            Listener::Unix(_) => Poll::Ready(Err(io::Error::other("not a TCP listener"))),
            Listener::Remote(object) => object.poll_accept(cx).map(|accepted| {
                let stream = accepted?;
                let peer = parse_addr(stream.info()?.peer)?;
                Ok((
                    TcpStream {
                        inner: Stream::Remote(stream),
                    },
                    peer,
                ))
            }),
        }
    }

    /// # Errors
    /// The listener is closed.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Listener::Tcp(listener) => listener.local_addr(),
            #[cfg(all(unix, not(bmux_plugin_dylib)))]
            Listener::Unix(_) => Err(io::Error::other("not a TCP listener")),
            Listener::Remote(object) => parse_addr(object.info()?.local),
        }
    }
}

// ---- UDP --------------------------------------------------------------------

/// Bytes ahead of each datagram an unconnected host socket reads or writes:
/// the peer's address as text, its length first, then padding. Connected
/// sockets carry bare datagrams.
pub(crate) const PEER_HEADER: usize = 64;

/// Write `peer` into the first [`PEER_HEADER`] bytes of `frame`.
pub(crate) fn put_peer(frame: &mut [u8], peer: SocketAddr) {
    let text = peer.to_string();
    let length = text.len().min(PEER_HEADER - 1);
    frame[0] = u8::try_from(length).unwrap_or(0);
    frame[1..=length].copy_from_slice(&text.as_bytes()[..length]);
    frame[length + 1..PEER_HEADER].fill(0);
}

/// The peer a frame's [`PEER_HEADER`] names.
pub(crate) fn peer_of(frame: &[u8]) -> io::Result<SocketAddr> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid datagram peer header");
    let length = usize::from(*frame.first().ok_or_else(invalid)?);
    let text = frame.get(1..=length).ok_or_else(invalid)?;
    std::str::from_utf8(text)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(invalid)
}

/// The largest datagram UDP carries.
const MAX_DATAGRAM: usize = 65_535;

enum Socket {
    #[cfg(not(bmux_plugin_dylib))]
    Local(switchy_async::net::UdpSocket),
    Remote(RemoteObject),
}

/// A UDP socket: bound ([`Self::bind`]) to receive from and send to anyone,
/// or connected ([`Self::connect`]) to exchange datagrams with one peer.
///
/// Every method takes `&self`, so one task can receive while another sends.
pub struct UdpSocket {
    inner: Socket,
}
impl fmt::Debug for UdpSocket {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("UdpSocket").finish_non_exhaustive()
    }
}

impl UdpSocket {
    /// Bind `addr` (resolved by the host). Needs [`super::io::HostIo::Udp`].
    ///
    /// # Errors
    /// Undeclared use, resolution or bind failures.
    pub async fn bind(addr: impl HostAddr) -> io::Result<Self> {
        Self::bind_via(Route::current()?, addr.host_addr()).await
    }

    pub(crate) async fn bind_via(route: Route, addr: String) -> io::Result<Self> {
        let inner = match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::Udp)?;
                Socket::Local(switchy_async::net::UdpSocket::bind(addr.as_str()).await?)
            }
            Route::Remote { .. } => {
                Socket::Remote(route.open(&OpenRequest::UdpBind { addr }).await?)
            }
        };
        Ok(Self { inner })
    }

    /// A socket on an ephemeral port of `addr`'s family, connected to
    /// `addr`: it sends there and receives only from there. Needs
    /// [`super::io::HostIo::Udp`].
    ///
    /// # Errors
    /// Undeclared use, bind or connect failures.
    pub async fn connect(addr: SocketAddr) -> io::Result<Self> {
        Self::connect_via(Route::current()?, addr).await
    }

    pub(crate) async fn connect_via(route: Route, addr: SocketAddr) -> io::Result<Self> {
        let inner = match route {
            #[cfg(not(bmux_plugin_dylib))]
            Route::Local => {
                super::io::check_local(super::io::HostIo::Udp)?;
                Socket::Local(connect_native(addr).await?)
            }
            Route::Remote { .. } => {
                Socket::Remote(route.open(&OpenRequest::UdpConnect { addr }).await?)
            }
        };
        Ok(Self { inner })
    }

    /// Send `data` as one datagram to the connected peer.
    ///
    /// # Errors
    /// The socket is not connected, or the send failed.
    pub async fn send(&self, data: &[u8]) -> io::Result<usize> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Socket::Local(socket) => socket.send(data).await,
            Socket::Remote(object) => std::future::poll_fn(|cx| object.poll_write(cx, data)).await,
        }
    }

    /// Receive one datagram from the connected peer into `buf`, returning its
    /// length; a longer datagram is cut to `buf`.
    ///
    /// # Errors
    /// The socket is not connected, or the receive failed.
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Socket::Local(socket) => socket.recv(buf).await,
            Socket::Remote(object) => {
                let mut whole = vec![0; MAX_DATAGRAM];
                let mut read = ReadBuf::new(&mut whole);
                std::future::poll_fn(|cx| object.poll_read(cx, &mut read)).await?;
                let length = read.filled().len().min(buf.len());
                buf[..length].copy_from_slice(&read.filled()[..length]);
                Ok(length)
            }
        }
    }

    /// Send `data` as one datagram to `target`.
    ///
    /// # Errors
    /// The socket is connected, or the send failed.
    pub async fn send_to(&self, data: &[u8], target: SocketAddr) -> io::Result<usize> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Socket::Local(socket) => socket.send_to(data, target).await,
            Socket::Remote(object) => {
                let mut frame = vec![0; PEER_HEADER + data.len()];
                put_peer(&mut frame, target);
                frame[PEER_HEADER..].copy_from_slice(data);
                std::future::poll_fn(|cx| object.poll_write(cx, &frame)).await?;
                Ok(data.len())
            }
        }
    }

    /// Receive one datagram into `buf`, returning its length and sender; a
    /// longer datagram is cut to `buf`.
    ///
    /// # Errors
    /// The socket is connected, or the receive failed.
    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Socket::Local(socket) => socket.recv_from(buf).await,
            Socket::Remote(object) => {
                let mut whole = vec![0; PEER_HEADER + MAX_DATAGRAM];
                let mut read = ReadBuf::new(&mut whole);
                std::future::poll_fn(|cx| object.poll_read(cx, &mut read)).await?;
                let frame = read.filled();
                let peer = peer_of(frame)?;
                let payload = frame.get(PEER_HEADER..).unwrap_or_default();
                let length = payload.len().min(buf.len());
                buf[..length].copy_from_slice(&payload[..length]);
                Ok((length, peer))
            }
        }
    }

    /// # Errors
    /// The socket is closed.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Socket::Local(socket) => socket.local_addr(),
            Socket::Remote(object) => parse_addr(object.info()?.local),
        }
    }

    /// # Errors
    /// The socket is closed or not connected.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        match &self.inner {
            #[cfg(not(bmux_plugin_dylib))]
            Socket::Local(socket) => socket.peer_addr(),
            Socket::Remote(object) => parse_addr(object.info()?.peer),
        }
    }
}

/// A native socket on an ephemeral port of `addr`'s family, connected to it.
pub(crate) async fn connect_native(addr: SocketAddr) -> io::Result<switchy_async::net::UdpSocket> {
    let any: IpAddr = if addr.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let socket = switchy_async::net::UdpSocket::bind(SocketAddr::new(any, 0)).await?;
    socket.connect(addr).await?;
    Ok(socket)
}

// ---- Unix domain -------------------------------------------------------------

#[cfg(unix)]
pub use unix::{UnixListener, UnixStream};

#[cfg(unix)]
mod unix {
    use super::{
        AsyncRead, AsyncWrite, Listener, OpenRequest, Pin, ReadBuf, Route, Stream, fmt, io,
    };
    use std::{
        path::{Path, PathBuf},
        task::{Context, Poll},
    };

    #[cfg(not(bmux_plugin_dylib))]
    fn path_of(addr: &switchy_async::net::unix::SocketAddr) -> Option<PathBuf> {
        addr.as_pathname().map(Path::to_path_buf)
    }

    /// A Unix-domain stream connection.
    pub struct UnixStream {
        pub(super) inner: Stream,
    }
    stream_io!(UnixStream);

    impl UnixStream {
        /// Connect to the socket at `path`, of any length (see [`bmux_socket_path::address`]).
        /// Needs [`crate::rt::io::HostIo::UnixConnect`].
        ///
        /// # Errors
        /// Undeclared use or connection failures.
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            Self::connect_via(Route::current()?, path.as_ref()).await
        }

        pub(crate) async fn connect_via(route: Route, path: &Path) -> io::Result<Self> {
            let inner = match route {
                #[cfg(not(bmux_plugin_dylib))]
                Route::Local => {
                    crate::rt::io::check_local(crate::rt::io::HostIo::UnixConnect)?;
                    Stream::Unix(
                        switchy_async::net::UnixStream::connect(bmux_socket_path::address(path)?)
                            .await?,
                    )
                }
                Route::Remote { .. } => Stream::Remote(
                    route
                        .open(&OpenRequest::UnixConnect {
                            path: path.as_os_str().to_owned(),
                        })
                        .await?,
                ),
            };
            Ok(Self { inner })
        }

        /// The bound address, `None` for an unnamed socket. For a path past the platform's
        /// socket address limit this is its alias (see [`bmux_socket_path::address`]).
        ///
        /// # Errors
        /// The socket is closed.
        pub fn local_addr(&self) -> io::Result<Option<PathBuf>> {
            match &self.inner {
                #[cfg(not(bmux_plugin_dylib))]
                Stream::Unix(stream) => stream.local_addr().map(|addr| path_of(&addr)),
                #[cfg(not(bmux_plugin_dylib))]
                Stream::Tcp(_) => Err(io::Error::other("not a Unix stream")),
                Stream::Remote(object) => Ok(object.info()?.local_path.map(PathBuf::from)),
            }
        }

        /// The effective user id of the peer process, as the host observed
        /// it when the connection was made.
        ///
        /// # Errors
        /// The socket is closed or the platform reports no peer credentials.
        pub fn peer_uid(&self) -> io::Result<u32> {
            match &self.inner {
                #[cfg(not(bmux_plugin_dylib))]
                Stream::Unix(stream) => stream.peer_cred().map(|credentials| credentials.uid()),
                #[cfg(not(bmux_plugin_dylib))]
                Stream::Tcp(_) => Err(io::Error::other("not a Unix stream")),
                Stream::Remote(object) => object.info()?.peer_uid.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the host reported no peer credentials",
                    )
                }),
            }
        }

        /// The peer's address, `None` for an unnamed peer: its alias when its path is
        /// past the platform's socket address limit.
        ///
        /// # Errors
        /// The socket is closed.
        pub fn peer_addr(&self) -> io::Result<Option<PathBuf>> {
            match &self.inner {
                #[cfg(not(bmux_plugin_dylib))]
                Stream::Unix(stream) => stream.peer_addr().map(|addr| path_of(&addr)),
                #[cfg(not(bmux_plugin_dylib))]
                Stream::Tcp(_) => Err(io::Error::other("not a Unix stream")),
                Stream::Remote(object) => Ok(object.info()?.peer_path.map(PathBuf::from)),
            }
        }
    }

    /// A Unix-domain stream listener.
    pub struct UnixListener {
        inner: Listener,
    }
    impl fmt::Debug for UnixListener {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("UnixListener")
                .finish_non_exhaustive()
        }
    }

    impl UnixListener {
        /// Bind the socket at `path`, of any length (see [`bmux_socket_path::address`]).
        /// Needs [`crate::rt::io::HostIo::UnixListen`].
        ///
        /// # Errors
        /// Undeclared use or bind failures.
        pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            Self::bind_via(Route::current()?, path.as_ref())
        }

        pub(crate) fn bind_via(route: Route, path: &Path) -> io::Result<Self> {
            let inner = match route {
                #[cfg(not(bmux_plugin_dylib))]
                Route::Local => {
                    crate::rt::io::check_local(crate::rt::io::HostIo::UnixListen)?;
                    Listener::Unix(switchy_async::net::UnixListener::bind(
                        bmux_socket_path::address(path)?,
                    )?)
                }
                Route::Remote { .. } => {
                    Listener::Remote(route.open_now(&OpenRequest::UnixBind {
                        path: path.as_os_str().to_owned(),
                    })?)
                }
            };
            Ok(Self { inner })
        }

        /// Accept one connection and its peer path, if named.
        ///
        /// # Errors
        /// Accept failures.
        pub async fn accept(&self) -> io::Result<(UnixStream, Option<PathBuf>)> {
            std::future::poll_fn(|cx| self.poll_accept(cx)).await
        }

        /// Poll for one connection; the waker is woken when one arrives.
        ///
        /// # Errors
        /// Accept failures.
        pub fn poll_accept(
            &self,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<(UnixStream, Option<PathBuf>)>> {
            match &self.inner {
                #[cfg(not(bmux_plugin_dylib))]
                Listener::Unix(listener) => listener.poll_accept(cx).map_ok(|(stream, peer)| {
                    (
                        UnixStream {
                            inner: Stream::Unix(stream),
                        },
                        path_of(&peer),
                    )
                }),
                #[cfg(not(bmux_plugin_dylib))]
                Listener::Tcp(_) => Poll::Ready(Err(io::Error::other("not a Unix listener"))),
                Listener::Remote(object) => object.poll_accept(cx).map(|accepted| {
                    let stream = accepted?;
                    let peer = stream.info()?.peer_path.map(PathBuf::from);
                    Ok((
                        UnixStream {
                            inner: Stream::Remote(stream),
                        },
                        peer,
                    ))
                }),
            }
        }

        /// The bound address: the path's alias when it is past the platform's socket
        /// address limit (see [`bmux_socket_path::address`]).
        ///
        /// # Errors
        /// The listener is closed.
        pub fn local_addr(&self) -> io::Result<Option<PathBuf>> {
            match &self.inner {
                #[cfg(not(bmux_plugin_dylib))]
                Listener::Unix(listener) => listener.local_addr().map(|addr| path_of(&addr)),
                #[cfg(not(bmux_plugin_dylib))]
                Listener::Tcp(_) => Err(io::Error::other("not a Unix listener")),
                Listener::Remote(object) => Ok(object.info()?.local_path.map(PathBuf::from)),
            }
        }
    }
}
