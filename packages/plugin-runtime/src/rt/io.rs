//! Host IO capabilities and the wire forms shared by both sides of plug-rt.
//!
//! Sockets and child processes are host facilities. A plugin reaches them
//! through [`super::net`] and [`super::process`], the same API in both
//! packaging modes, and only for the kinds it declared
//! (`Declarations::host_io`). The declaration travels in the plugin's
//! metadata; the host binds it to the activation scope
//! ([`BackgroundTasks::with_host_io`](crate::background::BackgroundTasks::with_host_io)),
//! and every open is checked against the scope it is made from: by the
//! bundled facade in process, by the host table for a dynamic library.
//! Code running outside any plugin scope holds no grant.
use super::abi::{RT_IO_ERROR_MESSAGE, RtIoError};
use super::quic_wire::{BindConfig, TransportLimits, WireAddr};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, io, net::SocketAddr};

/// One kind of host IO a plugin may declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostIo {
    /// Outgoing TCP connections ([`super::net::TcpStream::connect`]).
    TcpConnect,
    /// TCP listeners ([`super::net::TcpListener::bind`]).
    TcpListen,
    /// Outgoing Unix-domain stream connections.
    UnixConnect,
    /// Unix-domain stream listeners.
    UnixListen,
    /// Child processes ([`super::process::Command::spawn`]).
    Process,
    /// QUIC endpoints and their connections and streams (`rt::quic`, with
    /// the runtime's `quic` feature).
    Quic,
    /// Process signals and console control events delivered to the host
    /// process ([`super::signal::Signal`], [`super::signal::ctrl_c`]).
    Signal,
    /// UDP sockets, bound or connected ([`super::net::UdpSocket`]).
    Udp,
    /// Outgoing connections to Windows named pipes the current user owns
    /// ([`super::net::NamedPipeStream::connect`]).
    NamedPipeConnect,
    /// Windows named pipe servers private to the current user
    /// ([`super::net::NamedPipeListener::bind`]).
    NamedPipeListen,
}
impl HostIo {
    pub const ALL: [Self; 10] = [
        Self::TcpConnect,
        Self::TcpListen,
        Self::UnixConnect,
        Self::UnixListen,
        Self::Process,
        Self::Quic,
        Self::Signal,
        Self::Udp,
        Self::NamedPipeConnect,
        Self::NamedPipeListen,
    ];
    const fn bit(self) -> u32 {
        1 << (self as u32)
    }
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TcpConnect => "tcp-connect",
            Self::TcpListen => "tcp-listen",
            Self::UnixConnect => "unix-connect",
            Self::UnixListen => "unix-listen",
            Self::Process => "process",
            Self::Quic => "quic",
            Self::Signal => "signal",
            Self::Udp => "udp",
            Self::NamedPipeConnect => "named-pipe-connect",
            Self::NamedPipeListen => "named-pipe-listen",
        }
    }
}
impl std::fmt::Display for HostIo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The host IO kinds one scope was granted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HostIoSet(u32);
impl HostIoSet {
    pub const NONE: Self = Self(0);
    #[must_use]
    pub const fn allows(self, io: HostIo) -> bool {
        self.0 & io.bit() != 0
    }
    #[must_use]
    pub const fn with(self, io: HostIo) -> Self {
        Self(self.0 | io.bit())
    }
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub fn iter(self) -> impl Iterator<Item = HostIo> {
        HostIo::ALL.into_iter().filter(move |io| self.allows(*io))
    }
}
impl FromIterator<HostIo> for HostIoSet {
    fn from_iter<I: IntoIterator<Item = HostIo>>(iter: I) -> Self {
        iter.into_iter().fold(Self::NONE, Self::with)
    }
}
impl<'a> FromIterator<&'a HostIo> for HostIoSet {
    fn from_iter<I: IntoIterator<Item = &'a HostIo>>(iter: I) -> Self {
        iter.into_iter().copied().collect()
    }
}

pub(crate) fn denied(io: HostIo) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("host IO '{io}' was not declared by this plugin (Declarations::host_io)"),
    )
}

/// The grant of the bundled scope entered on this thread.
#[cfg_attr(bmux_plugin_dylib, allow(dead_code))]
pub(crate) fn check_local(io: HostIo) -> io::Result<()> {
    match super::scope::current() {
        Some(super::scope::Current::Local(tasks)) if tasks.host_io().allows(io) => Ok(()),
        _ => Err(denied(io)),
    }
}

/// A byte stream handed over to the host (to be served as a connection,
/// say): in process when bundled, or host IO objects the calling scope owns
/// inside a dynamic plugin.
pub enum HandOff {
    Local(Box<dyn Duplex>),
    Remote(HostObjects),
}
impl std::fmt::Debug for HandOff {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Local(_) => "HandOff::Local",
            Self::Remote(_) => "HandOff::Remote",
        })
    }
}

/// A readable and writable in-process stream.
pub trait Duplex:
    switchy_async::io::AsyncRead + switchy_async::io::AsyncWrite + Send + Unpin + 'static
{
}
impl<T> Duplex for T where
    T: switchy_async::io::AsyncRead + switchy_async::io::AsyncWrite + Send + Unpin + 'static
{
}

/// The host IO objects of one handed-over stream: the one read from and the
/// one written to. Dropped unreleased, they are closed.
pub struct HostObjects {
    pub(crate) read: super::remote_io::RemoteObject,
    pub(crate) write: super::remote_io::RemoteObject,
}
impl std::fmt::Debug for HostObjects {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostObjects")
            .finish_non_exhaustive()
    }
}
impl HostObjects {
    /// The objects' ids, for a host call that takes them over
    /// ([`super::host::PlugRtHost::take_duplex`]); this side no longer
    /// closes them.
    #[must_use]
    pub fn release(self) -> (u64, u64) {
        (self.read.release(), self.write.release())
    }
}

/// What the plugin asks the host to open.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub(crate) enum OpenRequest {
    TcpConnect {
        addr: String,
    },
    TcpBind {
        addr: String,
    },
    UnixConnect {
        path: OsString,
    },
    UnixBind {
        path: OsString,
    },
    /// Open the Windows named pipe `name`, refused unless the current user
    /// owns it (as `bmux_named_pipe::verify_owned_by_current_user` checks).
    NamedPipeConnect {
        name: OsString,
    },
    /// Create the first instance of the Windows named pipe `name`, private to
    /// the current user and rejecting remote clients; it accepts one client.
    NamedPipeBind {
        name: OsString,
    },
    /// A socket bound to `addr`, receiving from and sending to anyone.
    UdpBind {
        addr: String,
    },
    /// A socket on an ephemeral port, connected to `addr`.
    UdpConnect {
        addr: SocketAddr,
    },
    Spawn(SpawnRequest),
    // QUIC (see `quic_wire`). Every id names an object of the opening scope.
    QuicBind(BindConfig),
    QuicAccept {
        endpoint: u64,
    },
    QuicIncomingAccept {
        incoming: u64,
    },
    QuicIncomingRefuse {
        incoming: u64,
        /// Why, recorded as the endpoint's `IncomingRefused` reason (hosts
        /// from before it record a refusal by the application).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    QuicIncomingIgnore {
        incoming: u64,
    },
    QuicConnect {
        endpoint: u64,
        addr: WireAddr,
        alpn: Vec<u8>,
        transport: TransportLimits,
        /// The dial's `switchy_p2p::DialOptions::tag` (hosts from before it
        /// record none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<u64>,
    },
    QuicSetAlpns {
        endpoint: u64,
        alpns: Vec<Vec<u8>>,
    },
    QuicOnline {
        endpoint: u64,
    },
    QuicEndpointClose {
        endpoint: u64,
    },
    QuicOpenBi {
        connection: u64,
    },
    QuicAcceptBi {
        connection: u64,
    },
    QuicClose {
        connection: u64,
        code: u64,
        reason: Vec<u8>,
    },
    QuicClosed {
        connection: u64,
    },
    QuicReset {
        stream: u64,
        code: u64,
    },
    QuicStop {
        stream: u64,
        code: u64,
    },
    QuicStopped {
        stream: u64,
    },
    /// An endpoint's or connection's observer history and details.
    QuicObserve {
        object: u64,
    },
    /// A subscription to an endpoint's or connection's observer: a host
    /// object of its own, holding only the observer, so it outlives the
    /// endpoint or connection (newer hosts; older ones cannot parse it).
    QuicObserveSubscribe {
        object: u64,
    },
    /// Wait until a subscription's observer records events after `after`
    /// (any, for `None`) or stops recording ([`super::quic_wire::ObserveBatch`]).
    QuicObserveNext {
        observer: u64,
        after: Option<u64>,
    },
    /// Why a stream's latest operation failed, as a `switchy_p2p::StreamError`
    /// in its serde form, or `null` (newer hosts).
    QuicStreamError {
        stream: u64,
    },
    Signal {
        kind: super::signal::SignalKind,
    },
    /// An in-memory pipe in the host: two connected ends, each a read and a
    /// write object ([`PipeIds`]), one for the plugin and one to hand over
    /// ([`hand_off_local`]). It reaches no OS resource, so it needs no
    /// declared capability (newer hosts; older ones cannot parse it).
    Pipe,
    /// As [`Self::Spawn`], the child leading a process group of its own. Not a
    /// field alone: a host that does not know it must refuse, not ignore it.
    SpawnGroup(SpawnRequest),
}
impl OpenRequest {
    /// The declared host IO the request needs, if any.
    pub(crate) const fn capability(&self) -> Option<HostIo> {
        Some(match self {
            Self::TcpConnect { .. } => HostIo::TcpConnect,
            Self::TcpBind { .. } => HostIo::TcpListen,
            Self::UnixConnect { .. } => HostIo::UnixConnect,
            Self::UnixBind { .. } => HostIo::UnixListen,
            Self::NamedPipeConnect { .. } => HostIo::NamedPipeConnect,
            Self::NamedPipeBind { .. } => HostIo::NamedPipeListen,
            Self::UdpBind { .. } | Self::UdpConnect { .. } => HostIo::Udp,
            Self::Spawn(_) | Self::SpawnGroup(_) => HostIo::Process,
            Self::QuicBind(_)
            | Self::QuicAccept { .. }
            | Self::QuicIncomingAccept { .. }
            | Self::QuicIncomingRefuse { .. }
            | Self::QuicIncomingIgnore { .. }
            | Self::QuicConnect { .. }
            | Self::QuicSetAlpns { .. }
            | Self::QuicOnline { .. }
            | Self::QuicEndpointClose { .. }
            | Self::QuicOpenBi { .. }
            | Self::QuicAcceptBi { .. }
            | Self::QuicClose { .. }
            | Self::QuicClosed { .. }
            | Self::QuicReset { .. }
            | Self::QuicStop { .. }
            | Self::QuicStopped { .. }
            | Self::QuicObserve { .. }
            | Self::QuicObserveSubscribe { .. }
            | Self::QuicObserveNext { .. }
            | Self::QuicStreamError { .. } => HostIo::Quic,
            Self::Signal { .. } => HostIo::Signal,
            Self::Pipe => return None,
        })
    }
}

/// A host pipe's objects ([`OpenRequest::Pipe`]): the plugin's end and the
/// end handed over, each as a read and a write object.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PipeIds {
    pub(crate) plugin_read: u64,
    pub(crate) plugin_write: u64,
    pub(crate) host_read: u64,
    pub(crate) host_write: u64,
}

/// Hand an in-process byte stream (one the plugin serves itself: a resumable
/// stream over a link, say) over to the host, for a host call that serves
/// it ([`HandOff`]).
///
/// Bundled, the stream itself crosses. Inside a dynamic plugin, whose
/// memory the host does not read, the host opens a pipe in the calling
/// scope: the pipe's far end crosses, and a plug-rt task of the scope copies
/// between the stream and the near end until both directions end (each
/// direction's end shuts down the other side's writing).
///
/// # Errors
///
/// Inside a dynamic plugin: no plugin scope is entered, the scope is
/// closed, or the host predates pipes.
pub async fn hand_off_local(stream: impl Duplex) -> io::Result<HandOff> {
    #[cfg(bmux_plugin_dylib)]
    {
        hand_off_via(super::net::Route::current()?, stream).await
    }
    #[cfg(not(bmux_plugin_dylib))]
    {
        Ok(HandOff::Local(Box::new(stream)))
    }
}

/// [`hand_off_local`] through a pipe the host of `route` opens (always
/// compiled, so the boundary is tested in process).
#[cfg_attr(not(bmux_plugin_dylib), allow(dead_code))]
pub(crate) async fn hand_off_via(
    route: super::net::Route,
    stream: impl Duplex,
) -> io::Result<HandOff> {
    use super::remote_io::RemoteObject;
    // A dynamic plugin's route is always the host's; only a bundled build
    // has a local one, whose stream crosses as it is.
    let (table, matched) = match route {
        super::net::Route::Remote { table, matched, .. } => (table, matched),
        #[cfg(not(bmux_plugin_dylib))]
        super::net::Route::Local => return Ok(HandOff::Local(Box::new(stream))),
    };
    let ids = open_pipe(route).await?;
    let adopt = |id| RemoteObject::adopt(table, matched, id);
    let near = (
        PipeEnd(adopt(ids.plugin_read)),
        PipeEnd(adopt(ids.plugin_write)),
    );
    let far = HostObjects {
        read: adopt(ids.host_read),
        write: adopt(ids.host_write),
    };
    let (local_read, local_write) = switchy_async::io::split(stream);
    drop(super::spawn_named(
        "plug-rt-pipe",
        pump((local_read, local_write), near),
    ));
    Ok(HandOff::Remote(far))
}

/// Open a host pipe in `route`'s scope: its four objects' ids, each owned by
/// the caller from here on.
async fn open_pipe(route: super::net::Route) -> io::Result<PipeIds> {
    use super::quic_wire::QuicInfo;
    let invalid = |error: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, error);
    let opened = route.open(&OpenRequest::Pipe).await?;
    let QuicInfo::Settled { value } =
        serde_json::from_slice(&opened.info_bytes()?).map_err(invalid)?
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected host pipe answer",
        ));
    };
    // Dropping the settled object releases it; the pipe's objects stay.
    drop(opened);
    serde_json::from_value(value).map_err(invalid)
}

/// Whether [`hand_off_local`] can hand streams over in the current scope.
///
/// Bundled, always. Inside a dynamic plugin, when the host opens a pipe in
/// the current scope: a host from before pipes refuses the request (as
/// invalid), and every hand-off would then fail. The probe's pipe is closed
/// again at once.
pub async fn hand_off_available() -> bool {
    #[cfg(bmux_plugin_dylib)]
    {
        match super::net::Route::current() {
            Ok(route) => probe_hand_off(route).await.is_ok(),
            Err(_) => false,
        }
    }
    #[cfg(not(bmux_plugin_dylib))]
    {
        true
    }
}

/// [`hand_off_available`] on `route` (always compiled, so the boundary is
/// tested in process).
#[cfg_attr(not(bmux_plugin_dylib), allow(dead_code))]
pub(crate) async fn probe_hand_off(route: super::net::Route) -> io::Result<()> {
    use super::remote_io::RemoteObject;
    let (table, matched) = match route {
        super::net::Route::Remote { table, matched, .. } => (table, matched),
        #[cfg(not(bmux_plugin_dylib))]
        super::net::Route::Local => return Ok(()),
    };
    let ids = open_pipe(route).await?;
    // Adopting each object and dropping it closes the pipe.
    for id in [
        ids.plugin_read,
        ids.plugin_write,
        ids.host_read,
        ids.host_write,
    ] {
        drop(RemoteObject::adopt(table, matched, id));
    }
    Ok(())
}

/// Copies both ways between a local stream and a host pipe's near end.
async fn pump<R, W>(
    (mut local_read, mut local_write): (R, W),
    (mut near_read, mut near_write): (PipeEnd, PipeEnd),
) where
    R: switchy_async::io::AsyncRead + Unpin,
    W: switchy_async::io::AsyncWrite + Unpin,
{
    use switchy_async::io::AsyncWriteExt as _;
    let outbound = async {
        let _ = switchy_async::io::copy(&mut local_read, &mut near_write).await;
        let _ = near_write.shutdown().await;
    };
    let inbound = async {
        let _ = switchy_async::io::copy(&mut near_read, &mut local_write).await;
        let _ = local_write.shutdown().await;
    };
    switchy_async::join!(outbound, inbound);
}

/// One half of a host pipe's near end.
struct PipeEnd(super::remote_io::RemoteObject);
impl switchy_async::io::AsyncRead for PipeEnd {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut switchy_async::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        self.0.poll_read(cx, buf)
    }
}
impl switchy_async::io::AsyncWrite for PipeEnd {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        self.0.poll_write(cx, data)
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        self.0.poll_flush(cx)
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        self.0.poll_shutdown(cx)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum StdioMode {
    #[default]
    Inherit,
    Piped,
    Null,
    /// The file at this path, created or truncated by the side that spawns.
    File(OsString),
}
impl StdioMode {
    /// The standard stream this mode connects, opened by the spawning side.
    pub(crate) fn to_std(&self) -> io::Result<std::process::Stdio> {
        Ok(match self {
            Self::Inherit => std::process::Stdio::inherit(),
            Self::Piped => std::process::Stdio::piped(),
            Self::Null => std::process::Stdio::null(),
            // simulation-safe: only a program a run never starts takes it
            Self::File(path) => std::fs::File::create(path)?.into(),
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SpawnRequest {
    pub(crate) program: OsString,
    pub(crate) args: Vec<OsString>,
    pub(crate) env_clear: bool,
    /// `None` removes the variable.
    pub(crate) env: Vec<(OsString, Option<OsString>)>,
    pub(crate) cwd: Option<OsString>,
    pub(crate) stdin: Option<StdioMode>,
    pub(crate) stdout: Option<StdioMode>,
    pub(crate) stderr: Option<StdioMode>,
    pub(crate) kill_on_drop: bool,
    /// Which request it is says so ([`OpenRequest::SpawnGroup`]).
    #[serde(skip)]
    pub(crate) process_group: bool,
}

/// What the host reports about an opened object.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ObjectInfo {
    pub(crate) local: Option<String>,
    pub(crate) peer: Option<String>,
    pub(crate) local_path: Option<OsString>,
    pub(crate) peer_path: Option<OsString>,
    /// The effective user id of a Unix-domain stream's peer.
    #[serde(default)]
    pub(crate) peer_uid: Option<u32>,
    /// The process id of the client connected to a named pipe server.
    #[serde(default)]
    pub(crate) peer_pid: Option<u32>,
    pub(crate) pid: Option<u32>,
    pub(crate) stdin: Option<u64>,
    pub(crate) stdout: Option<u64>,
    pub(crate) stderr: Option<u64>,
}

const KINDS: [io::ErrorKind; 19] = [
    io::ErrorKind::Other,
    io::ErrorKind::NotFound,
    io::ErrorKind::PermissionDenied,
    io::ErrorKind::ConnectionRefused,
    io::ErrorKind::ConnectionReset,
    io::ErrorKind::ConnectionAborted,
    io::ErrorKind::NotConnected,
    io::ErrorKind::AddrInUse,
    io::ErrorKind::AddrNotAvailable,
    io::ErrorKind::BrokenPipe,
    io::ErrorKind::AlreadyExists,
    io::ErrorKind::WouldBlock,
    io::ErrorKind::InvalidInput,
    io::ErrorKind::InvalidData,
    io::ErrorKind::TimedOut,
    io::ErrorKind::WriteZero,
    io::ErrorKind::Interrupted,
    io::ErrorKind::Unsupported,
    io::ErrorKind::UnexpectedEof,
];

/// Describe `error` for the other side of the boundary.
pub(crate) fn export_error(error: &io::Error) -> RtIoError {
    let mut out = RtIoError::empty();
    out.kind = KINDS
        .iter()
        .position(|kind| *kind == error.kind())
        .and_then(|index| u32::try_from(index).ok())
        .unwrap_or(0);
    if let Some(code) = error.raw_os_error() {
        out.has_os_code = 1;
        out.os_code = code;
    }
    let message = error.to_string();
    let mut length = message.len().min(RT_IO_ERROR_MESSAGE);
    while !message.is_char_boundary(length) {
        length -= 1;
    }
    out.message[..length].copy_from_slice(&message.as_bytes()[..length]);
    out.message_len = u32::try_from(length).unwrap_or(0);
    out
}

/// Rebuild an error described by [`export_error`].
pub(crate) fn import_error(error: &RtIoError) -> io::Error {
    if error.has_os_code == 1 {
        return io::Error::from_raw_os_error(error.os_code);
    }
    let kind = usize::try_from(error.kind)
        .ok()
        .and_then(|index| KINDS.get(index).copied())
        .unwrap_or(io::ErrorKind::Other);
    let length = usize::try_from(error.message_len)
        .unwrap_or(0)
        .min(RT_IO_ERROR_MESSAGE);
    let message = String::from_utf8_lossy(&error.message[..length]).into_owned();
    io::Error::new(kind, message)
}

/// Write `error` through a nullable out-pointer.
///
/// # Safety
/// `out` must be null or writable.
pub(crate) unsafe fn write_error(out: *mut RtIoError, error: &io::Error) {
    if !out.is_null() {
        unsafe { out.write(export_error(error)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_kind_os_code_and_message_across_the_boundary() {
        let os = io::Error::from_raw_os_error(2);
        let back = import_error(&export_error(&os));
        assert_eq!(back.raw_os_error(), Some(2));
        assert_eq!(back.kind(), os.kind());
        let plain = io::Error::new(io::ErrorKind::BrokenPipe, "pipe gone");
        let back = import_error(&export_error(&plain));
        assert_eq!(back.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(back.to_string(), "pipe gone");
        let long = io::Error::other("é".repeat(400));
        assert!(import_error(&export_error(&long)).to_string().len() <= RT_IO_ERROR_MESSAGE);
    }

    #[test]
    fn grants_are_a_set_of_declared_kinds() {
        let set: HostIoSet = [HostIo::TcpConnect, HostIo::Process].iter().collect();
        assert!(set.allows(HostIo::TcpConnect) && set.allows(HostIo::Process));
        assert!(!set.allows(HostIo::TcpListen));
        assert_eq!(set.iter().count(), 2);
        assert!(HostIoSet::NONE.is_empty());
        assert_eq!(
            serde_json::to_string(&HostIo::UnixListen).unwrap(),
            "\"unix-listen\""
        );
        // Every kind has its own bit and its serde name is its display name.
        let every: HostIoSet = HostIo::ALL.iter().collect();
        assert_eq!(every.iter().count(), HostIo::ALL.len());
        for io in HostIo::ALL {
            assert_eq!(serde_json::to_string(&io).unwrap(), format!("\"{io}\""));
        }
    }
}
