//! Host side of plug-rt IO: sockets, child processes and signal listeners
//! owned by the host's runtime on behalf of a dynamic plugin's scope.
//!
//! Each object is polled only when the plugin polls it, with the plugin
//! task's waker, so readiness wakes the plugin directly and nothing runs in
//! the background. Objects belong to the scope that opened them and are
//! closed when it is unbound. Opens are refused unless the scope's grant
//! ([`BackgroundTasks::host_io`](crate::background::BackgroundTasks::host_io))
//! holds the capability the request needs.
use super::abi::{
    RT_CLOSED, RT_DENIED, RT_INVALID, RT_IO_ERROR, RT_PANICKED, RT_PENDING, RT_READY, RT_TOO_SMALL,
    RtCx, RtIoError, RtStatus,
};
use super::host::{PlugRtHost, host_ref, lock};
use super::io::{ObjectInfo, OpenRequest, SpawnRequest, denied, write_error};
use super::net;
use super::signal::NativeSignal;
use super::waker;
use std::{
    ffi::c_void,
    future::Future,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    task::{Context, Poll},
};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
use switchy_thread::sync::{Arc, Mutex};

type Opening = Pin<Box<dyn Future<Output = io::Result<Object>> + Send>>;

/// A named pipe server instance waiting for its client.
///
/// The connect future lives as long as the wait: dropping Tokio's
/// `NamedPipeServer::connect` future unregisters the waker it parked, so a
/// future rebuilt on every poll would never be woken by the client's arrival.
#[cfg(windows)]
struct PendingPipe {
    server: Arc<switchy_async::net::windows::named_pipe::NamedPipeServer>,
    connecting: Pin<Box<dyn Future<Output = io::Result<()>> + Send>>,
}

#[cfg(windows)]
impl PendingPipe {
    fn new(server: switchy_async::net::windows::named_pipe::NamedPipeServer) -> Self {
        let server = Arc::new(server);
        let connecting = {
            let server = Arc::clone(&server);
            Box::pin(async move { server.connect().await })
        };
        Self { server, connecting }
    }

    /// The connected instance, once the client has arrived.
    fn into_connected(
        self,
    ) -> io::Result<switchy_async::net::windows::named_pipe::NamedPipeServer> {
        drop(self.connecting);
        Arc::try_unwrap(self.server)
            .map_err(|_| io::Error::other("the named pipe's connect future still holds it"))
    }
}

#[cfg(bmux_quic_local)]
#[path = "host_quic.rs"]
mod quic;

/// One host IO object and the scope that owns it.
pub(crate) struct IoEntry {
    pub(crate) scope: u64,
    state: Mutex<State>,
}

enum State {
    Opening(Opening),
    Open(Box<Object>),
}

enum Object {
    Stream(Stream),
    TcpListener(switchy_async::net::TcpListener),
    #[cfg(unix)]
    UnixListener(switchy_async::net::UnixListener),
    /// A named pipe's one server instance until its client is accepted.
    #[cfg(windows)]
    NamedPipeListener(Option<PendingPipe>),
    // A Windows process child dwarfs the stream variants.
    Child(Box<Child>),
    /// The JSON outcome of a settled operation (see `quic_wire::QuicInfo`).
    Settled(Vec<u8>),
    #[cfg(bmux_quic_local)]
    Quic(Box<quic::QuicObject>),
}

struct Child {
    child: super::process::Spawned<switchy_async::os::process::Child>,
    pid: Option<u32>,
    stdin: Option<u64>,
    stdout: Option<u64>,
    stderr: Option<u64>,
}

enum Stream {
    Tcp(switchy_async::net::TcpStream),
    #[cfg(unix)]
    Unix(switchy_async::net::UnixStream),
    /// A named pipe server instance with its client connected.
    #[cfg(windows)]
    NamedPipeServer(switchy_async::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    NamedPipeClient(switchy_async::net::windows::named_pipe::NamedPipeClient),
    Stdin(switchy_async::os::process::ChildStdin),
    Stdout(switchy_async::os::process::ChildStdout),
    Stderr(switchy_async::os::process::ChildStderr),
    #[cfg(bmux_quic_local)]
    QuicSend(Box<quic::Tracked<super::quic_local::backend::SendStream>>),
    #[cfg(bmux_quic_local)]
    QuicRecv(Box<quic::Tracked<super::quic_local::backend::RecvStream>>),
    /// Each delivery reads as one byte; end of stream once closed.
    Signal(NativeSignal),
    /// A connected socket: each read is one datagram, each write sends one.
    Udp(switchy_udp::UdpSocket),
    /// A bound socket: each datagram read or written carries its peer in a
    /// [`net::PEER_HEADER`] ahead of it.
    UdpBound(Box<UdpBound>),
    /// The read half of one end of a host pipe ([`OpenRequest::Pipe`]).
    PipeRead(switchy_async::io::ReadHalf<switchy_async::io::DuplexStream>),
    /// The write half of one end of a host pipe.
    PipeWrite(switchy_async::io::WriteHalf<switchy_async::io::DuplexStream>),
}

/// Bytes a host pipe buffers each way before a writer waits for its reader.
const PIPE_BUFFER: usize = 64 * 1024;

struct UdpBound {
    socket: switchy_udp::UdpSocket,
    /// Where a datagram lands before its header is put in front.
    scratch: Vec<u8>,
}

impl UdpBound {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut scratch = ReadBuf::new(&mut self.scratch);
        let peer = match self.socket.poll_recv_from(cx, &mut scratch) {
            Poll::Ready(Ok(peer)) => peer,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        let payload = scratch.filled();
        if buf.remaining() < net::PEER_HEADER + payload.len() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the read buffer is too small for a datagram and its peer",
            )));
        }
        let mut header = [0; net::PEER_HEADER];
        net::put_peer(&mut header, peer);
        buf.put_slice(&header);
        buf.put_slice(payload);
        Poll::Ready(Ok(()))
    }

    fn poll_write(&self, cx: &mut Context<'_>, frame: &[u8]) -> Poll<io::Result<usize>> {
        let peer = net::peer_of(frame)?;
        let payload = frame.get(net::PEER_HEADER..).unwrap_or_default();
        self.socket
            .poll_send_to(cx, payload, peer)
            .map_ok(|_| frame.len())
    }
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{what} is not supported on this object"),
    )
}

impl Stream {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(windows)]
            Self::NamedPipeServer(pipe) => Pin::new(pipe).poll_read(cx, buf),
            #[cfg(windows)]
            Self::NamedPipeClient(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Stdout(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Self::Stderr(pipe) => Pin::new(pipe).poll_read(cx, buf),
            #[cfg(bmux_quic_local)]
            Self::QuicRecv(half) => {
                let polled = Pin::new(&mut half.stream).poll_read(cx, buf);
                half.track(polled)
            }
            #[cfg(bmux_quic_local)]
            Self::QuicSend(_) => Poll::Ready(Err(unsupported("reading"))),
            Self::Signal(signal) => match signal.poll_recv(cx) {
                Poll::Ready(Some(())) => {
                    if buf.remaining() > 0 {
                        buf.put_slice(&[1]);
                    }
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(None) => Poll::Ready(Ok(())),
                Poll::Pending => Poll::Pending,
            },
            Self::Stdin(_) => Poll::Ready(Err(unsupported("reading"))),
            Self::Udp(socket) => socket.poll_recv(cx, buf),
            Self::UdpBound(socket) => socket.poll_read(cx, buf),
            Self::PipeRead(half) => Pin::new(half).poll_read(cx, buf),
            Self::PipeWrite(_) => Poll::Ready(Err(unsupported("reading"))),
        }
    }
    fn poll_write(&mut self, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, data),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_write(cx, data),
            #[cfg(windows)]
            Self::NamedPipeServer(pipe) => Pin::new(pipe).poll_write(cx, data),
            #[cfg(windows)]
            Self::NamedPipeClient(pipe) => Pin::new(pipe).poll_write(cx, data),
            Self::Stdin(pipe) => Pin::new(pipe).poll_write(cx, data),
            Self::Udp(socket) => socket.poll_send(cx, data),
            Self::UdpBound(socket) => socket.poll_write(cx, data),
            Self::PipeWrite(half) => Pin::new(half).poll_write(cx, data),
            Self::PipeRead(_) => Poll::Ready(Err(unsupported("writing"))),
            #[cfg(bmux_quic_local)]
            Self::QuicSend(half) => {
                let polled = AsyncWrite::poll_write(Pin::new(&mut half.stream), cx, data);
                half.track(polled)
            }
            #[cfg(bmux_quic_local)]
            Self::QuicRecv(_) => Poll::Ready(Err(unsupported("writing"))),
            Self::Stdout(_) | Self::Stderr(_) | Self::Signal(_) => {
                Poll::Ready(Err(unsupported("writing")))
            }
        }
    }
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(windows)]
            Self::NamedPipeServer(pipe) => Pin::new(pipe).poll_flush(cx),
            #[cfg(windows)]
            Self::NamedPipeClient(pipe) => Pin::new(pipe).poll_flush(cx),
            Self::Stdin(pipe) => Pin::new(pipe).poll_flush(cx),
            Self::PipeWrite(half) => Pin::new(half).poll_flush(cx),
            Self::PipeRead(_) => Poll::Ready(Err(unsupported("writing"))),
            // Datagrams leave as they are written.
            Self::Udp(_) | Self::UdpBound(_) => Poll::Ready(Ok(())),
            #[cfg(bmux_quic_local)]
            Self::QuicSend(half) => {
                let polled = Pin::new(&mut half.stream).poll_flush(cx);
                half.track(polled)
            }
            #[cfg(bmux_quic_local)]
            Self::QuicRecv(_) => Poll::Ready(Err(unsupported("writing"))),
            Self::Stdout(_) | Self::Stderr(_) | Self::Signal(_) => {
                Poll::Ready(Err(unsupported("flushing")))
            }
        }
    }
    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(windows)]
            Self::NamedPipeServer(pipe) => Pin::new(pipe).poll_shutdown(cx),
            #[cfg(windows)]
            Self::NamedPipeClient(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Self::Stdin(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Self::PipeWrite(half) => Pin::new(half).poll_shutdown(cx),
            Self::PipeRead(_) => Poll::Ready(Err(unsupported("writing"))),
            Self::Udp(_) | Self::UdpBound(_) => Poll::Ready(Ok(())),
            #[cfg(bmux_quic_local)]
            Self::QuicSend(half) => {
                // A plugin finishes its stream with this, and finishing twice is an error. To
                // shut a simulated stream down twice is none.
                #[cfg(feature = "simulator")]
                let polled = Poll::Ready(switchy_p2p::SendStream::finish(&mut half.stream));
                #[cfg(not(feature = "simulator"))]
                let polled = Pin::new(&mut half.stream).poll_shutdown(cx);
                half.track(polled)
            }
            #[cfg(bmux_quic_local)]
            Self::QuicRecv(_) => Poll::Ready(Err(unsupported("writing"))),
            Self::Stdout(_) | Self::Stderr(_) | Self::Signal(_) => {
                Poll::Ready(Err(unsupported("shutdown")))
            }
        }
    }
}

#[cfg(unix)]
fn unix_path(addr: &switchy_async::net::unix::SocketAddr) -> Option<std::ffi::OsString> {
    addr.as_pathname().map(|path| path.as_os_str().to_owned())
}

impl Object {
    /// The serialized description `io_info` reports.
    fn info_bytes(&self) -> serde_json::Result<Vec<u8>> {
        match self {
            Self::Settled(value) => Ok(value.clone()),
            #[cfg(bmux_quic_local)]
            Self::Quic(object) => serde_json::to_vec(&object.info()),
            _ => serde_json::to_vec(&self.info()),
        }
    }

    fn info(&self) -> ObjectInfo {
        let text = |addr: io::Result<std::net::SocketAddr>| addr.ok().map(|addr| addr.to_string());
        match self {
            Self::Stream(Stream::Tcp(stream)) => ObjectInfo {
                local: text(stream.local_addr()),
                peer: text(stream.peer_addr()),
                ..ObjectInfo::default()
            },
            #[cfg(unix)]
            Self::Stream(Stream::Unix(stream)) => ObjectInfo {
                local_path: stream.local_addr().ok().as_ref().and_then(unix_path),
                peer_path: stream.peer_addr().ok().as_ref().and_then(unix_path),
                peer_uid: stream.peer_cred().ok().map(|credentials| credentials.uid()),
                ..ObjectInfo::default()
            },
            #[cfg(windows)]
            Self::Stream(Stream::NamedPipeServer(pipe)) => ObjectInfo {
                peer_pid: {
                    use std::os::windows::io::AsHandle as _;
                    bmux_named_pipe::client_process_id(pipe.as_handle()).ok()
                },
                ..ObjectInfo::default()
            },
            Self::Stream(Stream::Udp(socket)) => ObjectInfo {
                local: text(socket.local_addr()),
                peer: text(socket.peer_addr()),
                ..ObjectInfo::default()
            },
            Self::Stream(Stream::UdpBound(socket)) => ObjectInfo {
                local: text(socket.socket.local_addr()),
                ..ObjectInfo::default()
            },
            Self::Stream(_) => ObjectInfo::default(),
            Self::TcpListener(listener) => ObjectInfo {
                local: text(listener.local_addr()),
                ..ObjectInfo::default()
            },
            #[cfg(unix)]
            Self::UnixListener(listener) => ObjectInfo {
                local_path: listener.local_addr().ok().as_ref().and_then(unix_path),
                ..ObjectInfo::default()
            },
            #[cfg(windows)]
            Self::NamedPipeListener(_) => ObjectInfo::default(),
            Self::Child(child) => ObjectInfo {
                pid: child.pid,
                stdin: child.stdin,
                stdout: child.stdout,
                stderr: child.stderr,
                ..ObjectInfo::default()
            },
            Self::Settled(_) => ObjectInfo::default(),
            #[cfg(bmux_quic_local)]
            Self::Quic(_) => ObjectInfo::default(),
        }
    }
}

impl PlugRtHost {
    /// Host IO objects still owned by plugin scopes (diagnostics and
    /// teardown checks).
    #[must_use]
    pub fn io_object_count(&self) -> usize {
        lock(&self.io).len()
    }

    fn io_entry(&self, id: u64) -> Option<Arc<IoEntry>> {
        lock(&self.io).get(&id).cloned()
    }

    fn insert_io(&self, scope: u64, state: State) -> u64 {
        let id = self.id();
        lock(&self.io).insert(
            id,
            Arc::new(IoEntry {
                scope,
                state: Mutex::new(state),
            }),
        );
        id
    }

    /// An object turned into what the plugin holds: a new stream pair
    /// becomes two stream objects of `scope` and the settled ids.
    fn settle(&self, scope: u64, object: Object) -> Object {
        #[cfg(bmux_quic_local)]
        if let Object::Quic(quic) = object {
            let quic::QuicObject::Pair(pair) = *quic else {
                return Object::Quic(quic);
            };
            let (send, recv) = *pair;
            let open = |stream| State::Open(Box::new(Object::Stream(stream)));
            let ids = super::quic_wire::BiIds {
                send: self.insert_io(scope, open(Stream::QuicSend(quic::Tracked::new(send)))),
                recv: self.insert_io(scope, open(Stream::QuicRecv(quic::Tracked::new(recv)))),
            };
            return settled(&Ok::<_, super::quic_wire::CloseReason>(ids));
        }
        let _ = scope;
        object
    }

    /// Release every IO object `scope` owns.
    pub(crate) fn close_scope_io(&self, scope: u64) {
        let released: Vec<_> = {
            let mut objects = lock(&self.io);
            let ids: Vec<u64> = objects
                .iter()
                .filter(|(_, entry)| entry.scope == scope)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| objects.remove(&id))
                .collect()
        };
        // Sockets close and kill-on-drop children die outside the registry lock.
        drop(released);
    }

    fn open(&self, scope: u64, request: OpenRequest) -> Result<(u64, bool), (RtStatus, io::Error)> {
        let needed = request.capability();
        if scope == 0 {
            // Objects belong to a plugin scope, even those needing no grant.
            return Err((
                RT_DENIED,
                needed.map_or_else(
                    || {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "no plugin scope is entered",
                        )
                    },
                    denied,
                ),
            ));
        }
        let granted = lock(&self.scopes)
            .get(&scope)
            .map(crate::background::BackgroundTasks::host_io)
            .ok_or_else(|| {
                (
                    RT_CLOSED,
                    io::Error::new(io::ErrorKind::NotConnected, "plugin scope is closed"),
                )
            })?;
        if let Some(needed) = needed
            && !granted.allows(needed)
        {
            return Err((RT_DENIED, denied(needed)));
        }
        let _runtime = self.runtime.enter();
        let io_error = |error| (RT_IO_ERROR, error);
        let spawn = |request: &SpawnRequest| {
            let child = Object::Child(Box::new(self.spawn_child(scope, request)?));
            Ok((self.insert_io(scope, State::Open(Box::new(child))), true))
        };
        match request {
            OpenRequest::TcpConnect { addr } => {
                let opening: Opening = Box::pin(async move {
                    switchy_async::net::TcpStream::connect(addr.as_str())
                        .await
                        .map(|stream| Object::Stream(Stream::Tcp(net::prompt(stream))))
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            OpenRequest::TcpBind { addr } => {
                let opening: Opening = Box::pin(async move {
                    switchy_async::net::TcpListener::bind(addr.as_str())
                        .await
                        .map(Object::TcpListener)
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            OpenRequest::UdpBind { addr } => {
                let opening: Opening = Box::pin(async move {
                    let socket = switchy_udp::UdpSocket::bind(addr.as_str()).await?;
                    Ok(Object::Stream(Stream::UdpBound(Box::new(UdpBound {
                        socket,
                        scratch: vec![0; 65_535],
                    }))))
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            OpenRequest::UdpConnect { addr } => {
                let opening: Opening = Box::pin(async move {
                    net::connect_native(addr)
                        .await
                        .map(|socket| Object::Stream(Stream::Udp(socket)))
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            #[cfg(unix)]
            OpenRequest::UnixConnect { path } => {
                let opening: Opening = Box::pin(async move {
                    let address = bmux_socket_path::address(std::path::Path::new(&path))?;
                    switchy_async::net::UnixStream::connect(address)
                        .await
                        .map(|stream| Object::Stream(Stream::Unix(stream)))
                });
                Ok((self.insert_io(scope, State::Opening(opening)), false))
            }
            #[cfg(unix)]
            OpenRequest::UnixBind { path } => {
                let listener = bmux_socket_path::address(std::path::Path::new(&path))
                    .and_then(switchy_async::net::UnixListener::bind)
                    .map_err(io_error)?;
                Ok((
                    self.insert_io(scope, State::Open(Box::new(Object::UnixListener(listener)))),
                    true,
                ))
            }
            #[cfg(not(unix))]
            OpenRequest::UnixConnect { .. } | OpenRequest::UnixBind { .. } => {
                Err(io_error(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Unix-domain sockets need a Unix host",
                )))
            }
            #[cfg(windows)]
            OpenRequest::NamedPipeConnect { name } => {
                let client = net::named_pipe::open_native(&name).map_err(io_error)?;
                Ok((
                    self.insert_io(
                        scope,
                        State::Open(Box::new(Object::Stream(Stream::NamedPipeClient(client)))),
                    ),
                    true,
                ))
            }
            #[cfg(windows)]
            OpenRequest::NamedPipeBind { name } => {
                let server = net::named_pipe::create_native(&name).map_err(io_error)?;
                Ok((
                    self.insert_io(
                        scope,
                        State::Open(Box::new(Object::NamedPipeListener(Some(PendingPipe::new(
                            server,
                        ))))),
                    ),
                    true,
                ))
            }
            #[cfg(not(windows))]
            OpenRequest::NamedPipeConnect { .. } | OpenRequest::NamedPipeBind { .. } => {
                Err(io_error(net::named_pipe::unsupported()))
            }
            OpenRequest::Signal { kind } => {
                let signal = NativeSignal::new(kind).map_err(io_error)?;
                Ok((
                    self.insert_io(
                        scope,
                        State::Open(Box::new(Object::Stream(Stream::Signal(signal)))),
                    ),
                    true,
                ))
            }
            OpenRequest::Pipe => {
                let (near, far) = switchy_async::io::duplex(PIPE_BUFFER);
                let (near_read, near_write) = switchy_async::io::split(near);
                let (far_read, far_write) = switchy_async::io::split(far);
                let open = |stream| State::Open(Box::new(Object::Stream(stream)));
                let ids = super::io::PipeIds {
                    plugin_read: self.insert_io(scope, open(Stream::PipeRead(near_read))),
                    plugin_write: self.insert_io(scope, open(Stream::PipeWrite(near_write))),
                    host_read: self.insert_io(scope, open(Stream::PipeRead(far_read))),
                    host_write: self.insert_io(scope, open(Stream::PipeWrite(far_write))),
                };
                Ok((
                    self.insert_io(scope, State::Open(Box::new(settled(&ids)))),
                    true,
                ))
            }
            OpenRequest::SpawnGroup(mut request) => {
                request.process_group = true;
                spawn(&request).map_err(io_error)
            }
            OpenRequest::Spawn(request) => spawn(&request).map_err(io_error),
            #[cfg(bmux_quic_local)]
            quic_request => match self.open_quic(scope, quic_request).map_err(io_error)? {
                quic::Step::Ready(object) => {
                    let object = self.settle(scope, *object);
                    Ok((self.insert_io(scope, State::Open(Box::new(object))), true))
                }
                quic::Step::Opening(opening) => {
                    Ok((self.insert_io(scope, State::Opening(opening)), false))
                }
            },
            #[cfg(not(bmux_quic_local))]
            _ => Err(io_error(io::Error::new(
                io::ErrorKind::Unsupported,
                "this host lacks QUIC (built without the plug-rt `quic` feature)",
            ))),
        }
    }

    /// The object `id` if `scope` owns it. Another scope's object, or one
    /// that does not exist, is not found the same way.
    #[cfg_attr(not(bmux_quic_local), allow(dead_code))]
    fn owned_entry(&self, scope: u64, id: u64) -> io::Result<Arc<IoEntry>> {
        self.io_entry(id)
            .filter(|entry| entry.scope == scope)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such host IO object in this plugin scope",
                )
            })
    }

    fn spawn_child(&self, scope: u64, request: &SpawnRequest) -> io::Result<Child> {
        let mut command = switchy_async::os::process::Command::new(&request.program);
        command.args(&request.args);
        if request.env_clear {
            command.env_clear();
        }
        for (key, value) in &request.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        if let Some(dir) = &request.cwd {
            command.current_dir(dir);
        }
        if let Some(mode) = &request.stdin {
            command.stdin(mode.to_std()?);
        }
        if let Some(mode) = &request.stdout {
            command.stdout(mode.to_std()?);
        }
        if let Some(mode) = &request.stderr {
            command.stderr(mode.to_std()?);
        }
        command.kill_on_drop(request.kill_on_drop);
        #[cfg(unix)]
        if request.process_group {
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        let pipe =
            |stream: Stream| self.insert_io(scope, State::Open(Box::new(Object::Stream(stream))));
        Ok(Child {
            pid: child.id(),
            stdin: child.stdin.take().map(|pipe_| pipe(Stream::Stdin(pipe_))),
            stdout: child.stdout.take().map(|pipe_| pipe(Stream::Stdout(pipe_))),
            stderr: child.stderr.take().map(|pipe_| pipe(Stream::Stderr(pipe_))),
            child: super::process::Spawned::new(child, request),
        })
    }
}

/// A stream taken over from a plugin scope's host IO objects: reads from
/// one object and writes to another (the two halves of a QUIC stream, say).
pub struct HostDuplex {
    read: Stream,
    write: Stream,
}
impl std::fmt::Debug for HostDuplex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("HostDuplex").finish_non_exhaustive()
    }
}
impl AsyncRead for HostDuplex {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().read.poll_read(cx, buf)
    }
}
impl AsyncWrite for HostDuplex {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().write.poll_write(cx, data)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().write.poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().write.poll_shutdown(cx)
    }
}

impl PlugRtHost {
    /// Take the open stream objects `read` and `write` of `scope` out of its
    /// IO table as one stream the host serves; the plugin's handles to them
    /// then report the objects closed. Objects of another scope, unknown ones
    /// and non-streams are refused and left as they are.
    ///
    /// # Errors
    /// Either object is not an open stream `scope` owns, or one is in use by
    /// an operation right now (both are closed then).
    pub fn take_duplex(&self, scope: u64, read: u64, write: u64) -> io::Result<HostDuplex> {
        let refused = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no such host stream in this plugin scope",
            )
        };
        // Checked without the registry lock: polls lock an object's state
        // first and the registry second.
        let is_stream = |id: u64| {
            self.io_entry(id).is_some_and(|entry| {
                entry.scope == scope
                    && matches!(
                        &*lock(&entry.state),
                        State::Open(object) if matches!(**object, Object::Stream(_))
                    )
            })
        };
        if scope == 0 || read == write || !is_stream(read) || !is_stream(write) {
            return Err(refused());
        }
        let (read, write) = {
            let mut objects = lock(&self.io);
            (objects.remove(&read), objects.remove(&write))
        };
        let take =
            |entry: Option<Arc<IoEntry>>| match Arc::into_inner(entry?)?.state.into_inner().ok()? {
                State::Open(object) => match *object {
                    Object::Stream(stream) => Some(stream),
                    _ => None,
                },
                State::Opening(_) => None,
            };
        match (take(read), take(write)) {
            (Some(read), Some(write)) => Ok(HostDuplex { read, write }),
            _ => Err(refused()),
        }
    }
}

/// Run `call` against an opened object with the plugin's waker.
unsafe fn with_open<R>(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
    call: impl FnOnce(&PlugRtHost, &mut Object, &mut Context<'_>) -> Poll<io::Result<R>>,
    done: impl FnOnce(R) -> RtStatus,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let _runtime = host.runtime.enter();
        let mut state = lock(&entry.state);
        let State::Open(object) = &mut *state else {
            return RT_INVALID;
        };
        let polled = unsafe {
            waker::with_waker(cx, |waker| {
                call(host, object, &mut Context::from_waker(waker))
            })
        };
        drop(state);
        match polled {
            Poll::Pending => RT_PENDING,
            Poll::Ready(Ok(value)) => done(value),
            Poll::Ready(Err(failure)) => {
                unsafe { write_error(error, &failure) };
                RT_IO_ERROR
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

/// An operation's outcome as an object.
fn settled<T: serde::Serialize>(value: &T) -> Object {
    let info = super::quic_wire::QuicInfo::Settled {
        value: serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
    };
    Object::Settled(serde_json::to_vec(&info).unwrap_or_default())
}

fn stream(object: &mut Object) -> io::Result<&mut Stream> {
    match object {
        Object::Stream(stream) => Ok(stream),
        _ => Err(unsupported("stream IO")),
    }
}

pub(crate) unsafe extern "C" fn host_io_open(
    host: *const c_void,
    scope: u64,
    request: *const u8,
    length: usize,
    out: *mut u64,
    error: *mut RtIoError,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if out.is_null() || (request.is_null() && length != 0) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let bytes = if length == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(request, length) }
        };
        let request: OpenRequest = match serde_json::from_slice(bytes) {
            Ok(request) => request,
            Err(_) => return RT_INVALID,
        };
        match host.open(scope, request) {
            Ok((id, ready)) => {
                unsafe { out.write(id) };
                if ready { RT_READY } else { RT_PENDING }
            }
            Err((status, failure)) => {
                unsafe { write_error(error, &failure) };
                status
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_open_poll(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if cx.is_null() {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let _runtime = host.runtime.enter();
        let mut state = lock(&entry.state);
        let State::Opening(opening) = &mut *state else {
            return RT_READY;
        };
        let polled = unsafe {
            waker::with_waker(cx, |waker| {
                opening.as_mut().poll(&mut Context::from_waker(waker))
            })
        };
        match polled {
            Poll::Pending => RT_PENDING,
            Poll::Ready(Ok(object)) => {
                *state = State::Open(Box::new(host.settle(entry.scope, object)));
                RT_READY
            }
            Poll::Ready(Err(failure)) => {
                drop(state);
                lock(&host.io).remove(&id);
                unsafe { write_error(error, &failure) };
                RT_IO_ERROR
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_info(
    host: *const c_void,
    id: u64,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if length.is_null() || (capacity > 0 && buffer.is_null()) {
            return RT_INVALID;
        }
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let bytes = match &*lock(&entry.state) {
            State::Open(object) => object.info_bytes(),
            State::Opening(_) => return RT_INVALID,
        };
        let Ok(bytes) = bytes else {
            return RT_INVALID;
        };
        unsafe { length.write(bytes.len()) };
        if bytes.len() > capacity {
            return RT_TOO_SMALL;
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len()) };
        RT_READY
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_accept(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    out: *mut u64,
    error: *mut RtIoError,
) -> RtStatus {
    if out.is_null() {
        return RT_INVALID;
    }
    let scope = {
        let host_state = unsafe { host_ref(host) };
        match host_state.io_entry(id) {
            Some(entry) => entry.scope,
            None => return RT_CLOSED,
        }
    };
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |host, object, cx| {
                let accepted = match object {
                    Object::TcpListener(listener) => listener
                        .poll_accept(cx)
                        .map_ok(|(stream, _)| Stream::Tcp(net::prompt(stream))),
                    #[cfg(unix)]
                    Object::UnixListener(listener) => listener
                        .poll_accept(cx)
                        .map_ok(|(stream, _)| Stream::Unix(stream)),
                    // The pending pipe keeps its connect future across polls;
                    // a settled one is taken, so it is never polled again.
                    #[cfg(windows)]
                    Object::NamedPipeListener(pending) => match pending.as_mut() {
                        Some(pipe) => pipe.connecting.as_mut().poll(cx).map(|connected| {
                            let pipe = pending
                                .take()
                                .ok_or_else(net::named_pipe::already_accepted)?;
                            connected?;
                            pipe.into_connected().map(Stream::NamedPipeServer)
                        }),
                        None => Poll::Ready(Err(net::named_pipe::already_accepted())),
                    },
                    _ => Poll::Ready(Err(unsupported("accept"))),
                };
                accepted.map_ok(|stream| {
                    host.insert_io(scope, State::Open(Box::new(Object::Stream(stream))))
                })
            },
            |accepted| {
                out.write(accepted);
                RT_READY
            },
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_read(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    buffer: *mut u8,
    capacity: usize,
    length: *mut usize,
    error: *mut RtIoError,
) -> RtStatus {
    if length.is_null() || (capacity > 0 && buffer.is_null()) {
        return RT_INVALID;
    }
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| {
                let stream = match stream(object) {
                    Ok(stream) => stream,
                    Err(failure) => return Poll::Ready(Err(failure)),
                };
                // SAFETY: the plugin lends `capacity` writable bytes for this
                // call; `ReadBuf` only ever writes initialized bytes into them.
                let region = if capacity == 0 {
                    &mut [][..]
                } else {
                    std::slice::from_raw_parts_mut(
                        buffer.cast::<std::mem::MaybeUninit<u8>>(),
                        capacity,
                    )
                };
                let mut read = ReadBuf::uninit(region);
                stream
                    .poll_read(cx, &mut read)
                    .map_ok(|()| read.filled().len())
            },
            |read| {
                length.write(read);
                RT_READY
            },
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_write(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    data: *const u8,
    length: usize,
    written: *mut usize,
    error: *mut RtIoError,
) -> RtStatus {
    if written.is_null() || (length > 0 && data.is_null()) {
        return RT_INVALID;
    }
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| {
                let bytes = if length == 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(data, length)
                };
                match stream(object) {
                    Ok(stream) => stream.poll_write(cx, bytes),
                    Err(failure) => Poll::Ready(Err(failure)),
                }
            },
            |count| {
                written.write(count);
                RT_READY
            },
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_flush(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
) -> RtStatus {
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| match stream(object) {
                Ok(stream) => stream.poll_flush(cx),
                Err(failure) => Poll::Ready(Err(failure)),
            },
            |()| RT_READY,
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_shutdown(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    error: *mut RtIoError,
) -> RtStatus {
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| match stream(object) {
                Ok(stream) => stream.poll_shutdown(cx),
                Err(failure) => Poll::Ready(Err(failure)),
            },
            |()| RT_READY,
        )
    }
}

fn child(object: &mut Object) -> io::Result<&mut Child> {
    match object {
        Object::Child(child) => Ok(child.as_mut()),
        _ => Err(unsupported("process control")),
    }
}

pub(crate) unsafe extern "C" fn host_io_wait(
    host: *const c_void,
    id: u64,
    cx: *const RtCx,
    raw: *mut i64,
    error: *mut RtIoError,
) -> RtStatus {
    if raw.is_null() {
        return RT_INVALID;
    }
    let done = |status: std::process::ExitStatus| {
        unsafe { raw.write(super::remote_io::exit_status_to_raw(status)) };
        RT_READY
    };
    if cx.is_null() {
        // Check only: nothing is registered.
        return catch_unwind(AssertUnwindSafe(|| {
            let host = unsafe { host_ref(host) };
            let Some(entry) = host.io_entry(id) else {
                return RT_CLOSED;
            };
            let _runtime = host.runtime.enter();
            let mut state = lock(&entry.state);
            let State::Open(object) = &mut *state else {
                return RT_INVALID;
            };
            match child(object).and_then(|child| child.child.try_wait()) {
                Ok(Some(status)) => done(status),
                Ok(None) => RT_PENDING,
                Err(failure) => {
                    unsafe { write_error(error, &failure) };
                    RT_IO_ERROR
                }
            }
        }))
        .unwrap_or(RT_PANICKED);
    }
    unsafe {
        with_open(
            host,
            id,
            cx,
            error,
            |_, object, cx| match child(object) {
                // The wait future keeps no state of its own: the child does.
                Ok(child) => std::pin::pin!(child.child.wait()).poll(cx),
                Err(failure) => Poll::Ready(Err(failure)),
            },
            done,
        )
    }
}

pub(crate) unsafe extern "C" fn host_io_kill(
    host: *const c_void,
    id: u64,
    error: *mut RtIoError,
) -> RtStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let host = unsafe { host_ref(host) };
        let Some(entry) = host.io_entry(id) else {
            return RT_CLOSED;
        };
        let _runtime = host.runtime.enter();
        let mut state = lock(&entry.state);
        let State::Open(object) = &mut *state else {
            return RT_INVALID;
        };
        match child(object).and_then(|child| child.child.start_kill()) {
            Ok(()) => RT_READY,
            Err(failure) => {
                unsafe { write_error(error, &failure) };
                RT_IO_ERROR
            }
        }
    }))
    .unwrap_or(RT_PANICKED)
}

pub(crate) unsafe extern "C" fn host_io_close(host: *const c_void, id: u64) {
    let _ = catch_unwind(|| {
        let host = unsafe { host_ref(host) };
        let released = lock(&host.io).remove(&id);
        drop(released);
    });
}
