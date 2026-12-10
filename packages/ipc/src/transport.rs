#[cfg(unix)]
#[path = "unix_security.rs"]
mod unix_security;

#[cfg(unix)]
#[path = "transport/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "transport/windows.rs"]
mod platform;

#[path = "security_policy.rs"]
mod security_policy;
pub use security_policy::{IdentityPolicy, SymlinkPolicy, UnixSecurityPolicy};

use crate::frame::{
    FrameDecodeError, FrameEncodeError, MAX_COMPRESSED_FRAME_SIZE, MAX_FRAME_PAYLOAD_SIZE,
    decode_frame_compressed, decode_frame_exact, encode_frame, encode_frame_compressed,
};
use crate::{Envelope, IpcEndpoint};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use switchy_async::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use switchy_error_derive::Error;

#[cfg(windows)]
use switchy_async::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};

/// Local IPC listener abstraction.
///
/// On Unix, bind and drop never unlink the endpoint pathname. A pathname's
/// metadata cannot prove ownership across a later unlink: another process can
/// replace it between either operation. Cleanup and stale-name recovery require
/// caller-owned lifecycle serialization covering all binders and removers.
/// Dropping closes this handle only; duplicated descriptors remain independent.
#[derive(Debug)]
pub struct LocalIpcListener {
    inner: ListenerInner,
    #[cfg(unix)]
    security: UnixSecurityPolicy,
}

#[derive(Debug)]
enum ListenerInner {
    #[cfg(unix)]
    Unix(switchy_async::net::UnixListener),
    #[cfg(windows)]
    WindowsNamedPipe {
        pipe_name: String,
        // Keep an instance open from bind through drop so another listener
        // cannot claim first-instance ownership between accepts.
        pending: switchy_async::sync::Mutex<NamedPipeServer>,
    },
}

/// Local IPC stream abstraction.
#[derive(Debug)]
pub struct LocalIpcStream {
    inner: StreamInner,
}

/// Trait alias for erased async duplex streams used by framed IPC wrappers.
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// Told by the side writing a stream whether it holds data back for its peer.
///
/// The writer has more to send, but sends no more until the peer acknowledges
/// what it has (it paces itself by the peer), so the transport carrying the
/// stream never sees the writes wait. A transport that measures its routes by
/// whether they keep up with demand counts this as demand too.
pub type HoldBackReporter = Arc<dyn Fn(bool) + Send + Sync>;

/// Framed IPC stream backed by an erased async duplex transport.
pub struct ErasedIpcStream {
    inner: Box<dyn AsyncReadWrite>,
    /// The transport's [`HoldBackReporter`], when it takes reports.
    hold_back: Option<HoldBackReporter>,
    /// Optional frame compression codec (Layer 2).
    frame_codec: Option<Arc<dyn crate::compression::CompressionCodec>>,
    /// Whether to expect the compressed frame format on reads.
    compressed_frames: bool,
}

impl std::fmt::Debug for ErasedIpcStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErasedIpcStream(..)")
    }
}

#[derive(Debug)]
enum StreamInner {
    #[cfg(unix)]
    Unix(switchy_async::net::UnixStream),
    #[cfg(windows)]
    WindowsServer(NamedPipeServer),
    #[cfg(windows)]
    WindowsClient(NamedPipeClient),
}

/// Errors returned by local IPC transport operations.
#[derive(Debug, Error)]
pub enum IpcTransportError {
    #[error("unsupported endpoint for this platform")]
    UnsupportedEndpoint,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame encoding failed: {0}")]
    FrameEncode(#[from] FrameEncodeError),
    #[error("frame decoding failed: {0}")]
    FrameDecode(#[from] FrameDecodeError),
}

impl LocalIpcListener {
    /// Bind a local listener for the provided endpoint.
    ///
    /// On Unix the immediate parent must be owned by the effective user, have
    /// mode 0700, and not be a symlink. Missing parents are created privately. Existing insecure
    /// directories are rejected, never repaired; stop an old runtime before
    /// explicitly migrating its directory or choosing a new private runtime.
    /// Socket mode is 0600. Ancestors must prevent other users replacing it.
    /// A path of any length works: one too long for the platform's socket address is
    /// bound through [`bmux_socket_path::address`]'s alias, the socket still at the path.
    ///
    /// # Errors
    ///
    /// Returns an error when the endpoint is unsupported on this platform,
    /// its directory is insecure, or the listener cannot be created.
    pub fn bind(endpoint: &IpcEndpoint) -> Result<Self, IpcTransportError> {
        Self::bind_with_policy(endpoint, UnixSecurityPolicy::strict())
    }

    /// Bind with explicit Unix policy; other platforms reject non-default policies.
    ///
    /// # Errors
    /// Returns an error for invalid/unsupported policy, insecure paths, or bind failure.
    pub fn bind_with_policy(
        endpoint: &IpcEndpoint,
        policy: UnixSecurityPolicy,
    ) -> Result<Self, IpcTransportError> {
        policy.validate()?;
        #[cfg(not(unix))]
        if policy != UnixSecurityPolicy::strict() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix IPC policy on non-Unix platform",
            )
            .into());
        }
        #[cfg(unix)]
        {
            if let IpcEndpoint::UnixSocket(path) = endpoint {
                unix_security::prepare_parent_with_policy(path, policy)?;
                // A path too long for sun_path binds through its alias; the socket
                // itself is created at `path`.
                let listener =
                    switchy_async::net::UnixListener::bind(bmux_socket_path::address(path)?)?;
                // The validated private parent prevents access before chmod.
                // Never change the process-wide umask in a multithreaded host.
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(
                        path,
                        std::fs::Permissions::from_mode(policy.socket_mode),
                    )?;
                }
                return Ok(Self {
                    inner: ListenerInner::Unix(listener),
                    security: policy,
                });
            }
        }

        #[cfg(windows)]
        {
            if let IpcEndpoint::WindowsNamedPipe(pipe_name) = endpoint {
                let pending = platform::create_server(pipe_name, true)?;
                return Ok(Self {
                    inner: ListenerInner::WindowsNamedPipe {
                        pipe_name: pipe_name.clone(),
                        pending: switchy_async::sync::Mutex::new(pending),
                    },
                });
            }
        }

        Err(IpcTransportError::UnsupportedEndpoint)
    }

    /// Accept an incoming local connection.
    ///
    /// # Errors
    ///
    /// Returns an error when accepting fails.
    pub async fn accept(&self) -> Result<LocalIpcStream, IpcTransportError> {
        match &self.inner {
            #[cfg(unix)]
            ListenerInner::Unix(listener) => loop {
                let (stream, _) = listener.accept().await?;
                if let Err(error) =
                    unix_security::verify_peer_with_policy(&stream, self.security.peer)
                {
                    if !matches!(
                        error.kind(),
                        std::io::ErrorKind::NotConnected
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ) {
                        return Err(error.into());
                    }
                    // A disconnected readiness probe is not a listener failure.
                    // Keep policy mismatches as errors; never admit unchecked
                    // streams. Yield to bound work under repeated disconnects.
                    drop(stream);
                    switchy_async::task::yield_now().await;
                    continue;
                }
                return Ok(LocalIpcStream {
                    inner: StreamInner::Unix(stream),
                });
            },
            #[cfg(windows)]
            ListenerInner::WindowsNamedPipe { pipe_name, pending } => {
                let server = {
                    let mut pending = pending.lock().await;
                    pending.connect().await?;
                    // Create the successor while the connected instance still
                    // owns the name. On failure retain ownership and report it.
                    let next = platform::create_server(pipe_name, false)?;
                    std::mem::replace(&mut *pending, next)
                };
                Ok(LocalIpcStream {
                    inner: StreamInner::WindowsServer(server),
                })
            }
        }
    }
}

/// Write half of a split [`LocalIpcStream`].
pub struct IpcStreamWriter {
    inner: switchy_async::io::WriteHalf<LocalIpcStream>,
    /// Optional frame compression codec, activated after capability negotiation.
    frame_codec: Option<Arc<dyn crate::compression::CompressionCodec>>,
}

impl std::fmt::Debug for IpcStreamWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IpcStreamWriter(..)")
    }
}

/// Write half of a split [`ErasedIpcStream`].
pub struct ErasedIpcStreamWriter {
    inner: switchy_async::io::WriteHalf<Box<dyn AsyncReadWrite>>,
    /// Optional frame compression codec, activated after capability negotiation.
    frame_codec: Option<Arc<dyn crate::compression::CompressionCodec>>,
}

impl std::fmt::Debug for ErasedIpcStreamWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErasedIpcStreamWriter(..)")
    }
}

/// Read half of a split [`LocalIpcStream`].
pub struct IpcStreamReader {
    inner: switchy_async::io::ReadHalf<LocalIpcStream>,
    /// Whether to expect the compressed frame format (1-byte compression id
    /// prefix).  Activated after capability negotiation.
    compressed_frames: bool,
}

impl std::fmt::Debug for IpcStreamReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IpcStreamReader(..)")
    }
}

/// Read half of a split [`ErasedIpcStream`].
pub struct ErasedIpcStreamReader {
    inner: switchy_async::io::ReadHalf<Box<dyn AsyncReadWrite>>,
    /// Whether to expect the compressed frame format (1-byte compression id
    /// prefix). Activated after capability negotiation.
    compressed_frames: bool,
}

/// Per-frame client/server send attribution in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IpcWriteTiming {
    pub frame_encode_us: u128,
    pub socket_write_us: u128,
}

/// Per-frame client/server receive attribution in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IpcReadTiming {
    pub socket_read_us: u128,
    pub frame_decode_us: u128,
}

impl std::fmt::Debug for ErasedIpcStreamReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErasedIpcStreamReader(..)")
    }
}

impl IpcStreamWriter {
    /// Send a single framed envelope.
    ///
    /// Uses compressed frame format if a frame codec has been set via
    /// [`enable_frame_compression`](Self::enable_frame_compression).
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope(&mut self, envelope: &Envelope) -> Result<(), IpcTransportError> {
        self.send_envelope_with_timing(envelope).await.map(|_| ())
    }

    /// Send a framed envelope and return frame/socket timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope_with_timing(
        &mut self,
        envelope: &Envelope,
    ) -> Result<IpcWriteTiming, IpcTransportError> {
        let encode_started = Instant::now();
        let frame = if self.frame_codec.is_some() {
            encode_frame_compressed(envelope, self.frame_codec.as_deref())?
        } else {
            encode_frame(envelope)?
        };
        let frame_encode_us = encode_started.elapsed().as_micros();
        let write_started = Instant::now();
        write_frame(&mut self.inner, &frame).await?;
        Ok(IpcWriteTiming {
            frame_encode_us,
            socket_write_us: write_started.elapsed().as_micros(),
        })
    }

    /// Write a pre-encoded frame (length-prefixed bytes) directly to the socket.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub async fn write_raw_frame(&mut self, frame: &[u8]) -> Result<(), IpcTransportError> {
        write_frame(&mut self.inner, frame).await
    }

    /// Enable frame-level compression for all subsequent `send_envelope` calls.
    pub fn enable_frame_compression(
        &mut self,
        codec: Arc<dyn crate::compression::CompressionCodec>,
    ) {
        self.frame_codec = Some(codec);
    }
}

impl ErasedIpcStreamWriter {
    /// Send a single framed envelope.
    ///
    /// Uses compressed frame format if a frame codec has been set via
    /// [`enable_frame_compression`](Self::enable_frame_compression).
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope(&mut self, envelope: &Envelope) -> Result<(), IpcTransportError> {
        self.send_envelope_with_timing(envelope).await.map(|_| ())
    }

    /// Send a framed envelope and return frame/socket timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope_with_timing(
        &mut self,
        envelope: &Envelope,
    ) -> Result<IpcWriteTiming, IpcTransportError> {
        let encode_started = Instant::now();
        let frame = if self.frame_codec.is_some() {
            encode_frame_compressed(envelope, self.frame_codec.as_deref())?
        } else {
            encode_frame(envelope)?
        };
        let frame_encode_us = encode_started.elapsed().as_micros();
        let write_started = Instant::now();
        write_frame(&mut self.inner, &frame).await?;
        Ok(IpcWriteTiming {
            frame_encode_us,
            socket_write_us: write_started.elapsed().as_micros(),
        })
    }

    /// Write a pre-encoded frame (length-prefixed bytes) directly to the transport.
    ///
    /// # Errors
    ///
    /// Returns an error if writing fails.
    pub async fn write_raw_frame(&mut self, frame: &[u8]) -> Result<(), IpcTransportError> {
        write_frame(&mut self.inner, frame).await
    }

    /// Enable frame-level compression for all subsequent `send_envelope` calls.
    pub fn enable_frame_compression(
        &mut self,
        codec: Arc<dyn crate::compression::CompressionCodec>,
    ) {
        self.frame_codec = Some(codec);
    }
}

impl IpcStreamReader {
    /// Receive a single framed envelope.
    ///
    /// Uses compressed frame format if compression was enabled via
    /// [`enable_frame_compression`](Self::enable_frame_compression).
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.recv_envelope_with_timing()
            .await
            .map(|(envelope, _)| envelope)
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        if self.compressed_frames {
            read_frame_compressed_with_timing(&mut self.inner).await
        } else {
            read_frame_with_timing(&mut self.inner).await
        }
    }

    /// Enable compressed frame format for all subsequent `recv_envelope` calls.
    pub const fn enable_frame_compression(&mut self) {
        self.compressed_frames = true;
    }
}

impl ErasedIpcStreamReader {
    /// Receive a single framed envelope.
    ///
    /// Uses compressed frame format if compression was enabled via
    /// [`enable_frame_compression`](Self::enable_frame_compression).
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.recv_envelope_with_timing()
            .await
            .map(|(envelope, _)| envelope)
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        if self.compressed_frames {
            read_frame_compressed_with_timing(&mut self.inner).await
        } else {
            read_frame_with_timing(&mut self.inner).await
        }
    }

    /// Enable compressed frame format for all subsequent `recv_envelope` calls.
    pub const fn enable_frame_compression(&mut self) {
        self.compressed_frames = true;
    }
}

impl LocalIpcStream {
    /// Split this stream into independent read and write halves.
    ///
    /// This allows concurrent reading and writing on the same underlying
    /// connection, which is required for server-push event delivery alongside
    /// request/response traffic.
    #[must_use]
    pub fn into_split(self) -> (IpcStreamReader, IpcStreamWriter) {
        let (read_half, write_half) = switchy_async::io::split(self);
        (
            IpcStreamReader {
                inner: read_half,
                compressed_frames: false,
            },
            IpcStreamWriter {
                inner: write_half,
                frame_codec: None,
            },
        )
    }

    /// Connect to a local endpoint.
    ///
    /// # Errors
    ///
    /// Returns an error when the endpoint is unsupported on this platform or
    /// the connection fails.
    // The Windows named-pipe path (`ClientOptions::open`) is synchronous, so
    // this function contains no `.await` on that platform.  It must remain
    pub async fn connect(endpoint: &IpcEndpoint) -> Result<Self, IpcTransportError> {
        Self::connect_with_policy(endpoint, IdentityPolicy::EffectiveUser).await
    }

    /// Connect with an explicit peer identity requirement.
    ///
    /// # Errors
    /// Returns errors for failed connections, rejected peers, or unsupported checks.
    pub async fn connect_with_policy(
        endpoint: &IpcEndpoint,
        peer: IdentityPolicy,
    ) -> Result<Self, IpcTransportError> {
        platform::connect(endpoint, peer).await
    }

    /// Send a single framed envelope.
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope(&mut self, envelope: &Envelope) -> Result<(), IpcTransportError> {
        self.send_envelope_with_timing(envelope).await.map(|_| ())
    }

    /// Send a framed envelope and return frame/socket timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope_with_timing(
        &mut self,
        envelope: &Envelope,
    ) -> Result<IpcWriteTiming, IpcTransportError> {
        let encode_started = Instant::now();
        let frame = encode_frame(envelope)?;
        let frame_encode_us = encode_started.elapsed().as_micros();
        let write_started = Instant::now();
        match &mut self.inner {
            #[cfg(unix)]
            StreamInner::Unix(stream) => write_frame(stream, &frame).await?,
            #[cfg(windows)]
            StreamInner::WindowsServer(stream) => write_frame(stream, &frame).await?,
            #[cfg(windows)]
            StreamInner::WindowsClient(stream) => write_frame(stream, &frame).await?,
        }
        Ok(IpcWriteTiming {
            frame_encode_us,
            socket_write_us: write_started.elapsed().as_micros(),
        })
    }

    /// Receive a single framed envelope.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.recv_envelope_with_timing()
            .await
            .map(|(envelope, _)| envelope)
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        match &mut self.inner {
            #[cfg(unix)]
            StreamInner::Unix(stream) => read_frame_with_timing(stream).await,
            #[cfg(windows)]
            StreamInner::WindowsServer(stream) => read_frame_with_timing(stream).await,
            #[cfg(windows)]
            StreamInner::WindowsClient(stream) => read_frame_with_timing(stream).await,
        }
    }
}

impl From<LocalIpcStream> for ErasedIpcStream {
    fn from(stream: LocalIpcStream) -> Self {
        Self::new(Box::new(stream))
    }
}

impl ErasedIpcStream {
    #[must_use]
    pub fn new(inner: Box<dyn AsyncReadWrite>) -> Self {
        Self {
            inner,
            hold_back: None,
            frame_codec: None,
            compressed_frames: false,
        }
    }

    /// Give the stream its transport's [`HoldBackReporter`].
    #[must_use]
    pub fn with_hold_back(mut self, reporter: HoldBackReporter) -> Self {
        self.hold_back = Some(reporter);
        self
    }

    /// The transport's [`HoldBackReporter`], when it takes reports.
    #[must_use]
    pub fn hold_back(&self) -> Option<HoldBackReporter> {
        self.hold_back.clone()
    }

    /// Send a single framed envelope over the erased transport.
    ///
    /// Uses compressed frame format if a frame codec has been set via
    /// [`enable_frame_compression`](Self::enable_frame_compression).
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope(&mut self, envelope: &Envelope) -> Result<(), IpcTransportError> {
        self.send_envelope_with_timing(envelope).await.map(|_| ())
    }

    /// Send a framed envelope and return frame/socket timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame encoding or socket writes fail.
    pub async fn send_envelope_with_timing(
        &mut self,
        envelope: &Envelope,
    ) -> Result<IpcWriteTiming, IpcTransportError> {
        let encode_started = Instant::now();
        let frame = if self.frame_codec.is_some() {
            encode_frame_compressed(envelope, self.frame_codec.as_deref())?
        } else {
            encode_frame(envelope)?
        };
        let frame_encode_us = encode_started.elapsed().as_micros();
        let write_started = Instant::now();
        write_frame(&mut self.inner, &frame).await?;
        Ok(IpcWriteTiming {
            frame_encode_us,
            socket_write_us: write_started.elapsed().as_micros(),
        })
    }

    /// Receive a single framed envelope from the erased transport.
    ///
    /// Uses compressed frame format if decompression was enabled via
    /// [`enable_frame_decompression`](Self::enable_frame_decompression).
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.recv_envelope_with_timing()
            .await
            .map(|(envelope, _)| envelope)
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        if self.compressed_frames {
            read_frame_compressed_with_timing(&mut self.inner).await
        } else {
            read_frame_with_timing(&mut self.inner).await
        }
    }

    /// Enable frame-level compression for all subsequent sends.
    pub fn enable_frame_compression(
        &mut self,
        codec: Arc<dyn crate::compression::CompressionCodec>,
    ) {
        self.frame_codec = Some(codec);
    }

    /// Enable compressed frame format for all subsequent receives.
    pub const fn enable_frame_decompression(&mut self) {
        self.compressed_frames = true;
    }

    /// Split this stream into independent read and write halves.
    #[must_use]
    pub fn into_split(self) -> (ErasedIpcStreamReader, ErasedIpcStreamWriter) {
        let (read_half, write_half) = switchy_async::io::split(self.inner);
        (
            ErasedIpcStreamReader {
                inner: read_half,
                compressed_frames: self.compressed_frames,
            },
            ErasedIpcStreamWriter {
                inner: write_half,
                frame_codec: self.frame_codec,
            },
        )
    }
}

// ── AsyncRead + AsyncWrite delegation for raw I/O ────────────────────────────
//
// These impls allow `LocalIpcStream` to be used with `BufReader`, `BufWriter`,
// `switchy_async::io::split()`, etc. — enabling line-based protocols (like the playbook
// interactive NDJSON protocol) on top of the cross-platform transport.
//
// Safety: all inner stream types (`UnixStream`, `NamedPipeServer`,
// `NamedPipeClient`) implement `Unpin`, so `Pin::new(s)` is sound.

impl AsyncRead for LocalIpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            #[cfg(unix)]
            StreamInner::Unix(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            StreamInner::WindowsServer(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            StreamInner::WindowsClient(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for LocalIpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().inner {
            #[cfg(unix)]
            StreamInner::Unix(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            StreamInner::WindowsServer(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            StreamInner::WindowsClient(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            #[cfg(unix)]
            StreamInner::Unix(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            StreamInner::WindowsServer(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            StreamInner::WindowsClient(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            #[cfg(unix)]
            StreamInner::Unix(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            StreamInner::WindowsServer(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            StreamInner::WindowsClient(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

async fn write_frame<T>(stream: &mut T, frame: &[u8]) -> Result<(), IpcTransportError>
where
    T: AsyncWrite + Unpin,
{
    stream.write_all(frame).await?;
    stream.flush().await?;
    Ok(())
}

/// Refuse a frame length read from the peer before any buffer is sized by it.
const fn check_frame_len(actual: usize, max: usize) -> Result<(), FrameDecodeError> {
    if actual > max {
        return Err(FrameDecodeError::PayloadTooLarge { actual, max });
    }
    Ok(())
}

async fn read_frame_with_timing<T>(
    stream: &mut T,
) -> Result<(Envelope, IpcReadTiming), IpcTransportError>
where
    T: AsyncRead + Unpin,
{
    let mut len_bytes = [0_u8; 4];
    let read_started = Instant::now();
    stream.read_exact(&mut len_bytes).await?;
    let payload_len = u32::from_le_bytes(len_bytes) as usize;
    // The length is untrusted: refuse it before allocating for it.
    check_frame_len(payload_len, MAX_FRAME_PAYLOAD_SIZE)?;
    let mut frame = Vec::with_capacity(4 + payload_len);
    frame.extend_from_slice(&len_bytes);
    frame.resize(4 + payload_len, 0);
    stream.read_exact(&mut frame[4..]).await?;
    let socket_read_us = read_started.elapsed().as_micros();
    let decode_started = Instant::now();
    let envelope = decode_frame_exact(&frame)?;
    Ok((
        envelope,
        IpcReadTiming {
            socket_read_us,
            frame_decode_us: decode_started.elapsed().as_micros(),
        },
    ))
}

/// Read one frame using the compressed frame format (1-byte compression id
/// prefix after the length).
async fn read_frame_compressed_with_timing<T>(
    stream: &mut T,
) -> Result<(Envelope, IpcReadTiming), IpcTransportError>
where
    T: AsyncRead + Unpin,
{
    let mut len_bytes = [0_u8; 4];
    let read_started = Instant::now();
    stream.read_exact(&mut len_bytes).await?;
    let total_len = u32::from_le_bytes(len_bytes) as usize;
    check_frame_len(total_len, MAX_COMPRESSED_FRAME_SIZE)?;
    let mut frame = Vec::with_capacity(4 + total_len);
    frame.extend_from_slice(&len_bytes);
    frame.resize(4 + total_len, 0);
    stream.read_exact(&mut frame[4..]).await?;
    let socket_read_us = read_started.elapsed().as_micros();
    let decode_started = Instant::now();
    let envelope = decode_frame_compressed(&frame)?;
    Ok((
        envelope,
        IpcReadTiming {
            socket_read_us,
            frame_decode_us: decode_started.elapsed().as_micros(),
        },
    ))
}

#[cfg(all(test, unix))]
#[path = "security_policy_tests.rs"]
mod security_policy_tests;

/// Apply the peer check of [`LocalIpcStream::connect_with_policy`] to a peer uid.
///
/// For a Unix-domain connection another party opened: `peer_uid` is the
/// peer's effective user id as the socket's owner observed it (for example a
/// plugin host connecting on a dynamic plugin's behalf).
///
/// # Errors
/// The peer does not satisfy `policy`, or this platform cannot verify peers.
#[cfg(unix)]
pub fn verify_peer_uid(peer_uid: u32, policy: IdentityPolicy) -> Result<(), IpcTransportError> {
    unix_security::verify_peer_uid_with_policy(peer_uid, policy).map_err(Into::into)
}

/// Create and validate an owner-private directory for local IPC artifacts.
///
/// `migrate_legacy` must only be selected by the owner of a managed directory,
/// not by generic socket binding. It removes group/other read and search access
/// from an owned, non-writable legacy directory without touching its contents.
/// Existing sockets and running listeners are unaffected; this grants no
/// authority to reclaim an endpoint or start a competing runtime.
///
/// Returns whether existing directory permissions were tightened.
///
/// # Errors
/// Returns an error for unsafe ownership, ancestors, symlinks, shared writable
/// modes, or filesystem failures. Non-Unix platforms only create the directory.
pub fn prepare_private_directory(
    path: &std::path::Path,
    migrate_legacy: bool,
) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        UnixSecurityPolicy::strict()
            .prepare_private_directory(path, migrate_legacy)
            .map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!(
                        "preparing private IPC directory {}: {error}",
                        path.display()
                    ),
                )
            })
    }
    #[cfg(not(unix))]
    {
        let _ = migrate_legacy;
        std::fs::create_dir_all(path)?;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::{IpcTransportError, LocalIpcListener, LocalIpcStream};
    use crate::{Envelope, EnvelopeKind, IpcEndpoint, Request, decode, encode};
    use switchy_uuid::Uuid;

    #[cfg(unix)]
    struct PrivateTestDir(std::path::PathBuf);

    #[cfg(unix)]
    impl PrivateTestDir {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt as _;
            let path = bmux_test_tmp::root().join(format!("bmux-ipc-{}", Uuid::new_v4()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }

    #[cfg(unix)]
    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn peer_uid_requires_exact_known_identity() {
        assert!(super::unix_security::require_uid(Some(123), 123).is_ok());
        assert!(super::unix_security::require_uid(Some(124), 123).is_err());
        assert!(super::unix_security::require_uid(None, 123).is_err());
        assert!(super::unix_security::require_uid(Some(0), 123).is_err());
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn private_directory_and_socket_modes_allow_same_user() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = PrivateTestDir::new();
        let parent = directory.0.join("nested").join("private");
        let path = parent.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        drop((client, accepted));
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn disconnected_readiness_probes_do_not_terminate_accept() {
        use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        for _ in 0..8 {
            let address = bmux_socket_path::address(&path).unwrap();
            drop(std::os::unix::net::UnixStream::connect(address).unwrap());
        }
        let mut client = LocalIpcStream::connect(&endpoint).await.unwrap();
        client.write_all(&[42]).await.unwrap();
        // Some systems can still authenticate a closed peer; those accepted
        // streams are legitimate. Drain at most the probes plus the live client.
        switchy_async::time::timeout(std::time::Duration::from_secs(5), async {
            for _ in 0..9 {
                let mut stream = listener.accept().await.unwrap();
                let mut byte = [0];
                if stream.read(&mut byte).await.unwrap() == 1 {
                    assert_eq!(byte, [42]);
                    return;
                }
            }
            panic!("live client was not accepted after readiness probes");
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn managed_directory_migration_preserves_live_endpoint_and_contents() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        let state = directory.0.join("state");
        std::fs::write(&state, b"retained").unwrap();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::prepare_private_directory(&directory.0, true).unwrap());
        assert!(!super::prepare_private_directory(&directory.0, true).unwrap());
        assert_eq!(
            std::fs::metadata(&directory.0)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(std::fs::read(&state).unwrap(), b"retained");
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        drop((client, accepted));
    }

    #[cfg(unix)]
    #[test]
    fn migration_rejects_shared_modes_and_symlinks_without_repair() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = PrivateTestDir::new();
        let target = directory.0.join("target");
        std::fs::create_dir(&target).unwrap();
        for mode in [0o770, 0o777, 0o1755, 0o2755, 0o555] {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
            let actual_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
            // macOS can clear setgid for an unprivileged caller; only test
            // rejection of special bits when the filesystem retained them.
            if actual_mode != mode {
                assert_eq!(mode, 0o2755);
                continue;
            }
            assert!(
                super::prepare_private_directory(&target, true).is_err(),
                "requested mode {mode:o}, actual mode {actual_mode:o}"
            );
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
                mode
            );
        }
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = directory.0.join("alias");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::prepare_private_directory(&link, true).is_err());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(super::prepare_private_directory(&target, true).is_err());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn insecure_parent_modes_are_rejected_without_repair() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        for mode in [0o755, 0o770, 0o777, 0o1700 | 0o077] {
            std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).is_err());
            assert!(!path.exists());
            assert_eq!(
                std::fs::metadata(&directory.0)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                mode
            );
        }
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn symlink_parent_is_rejected_without_touching_target() {
        let directory = PrivateTestDir::new();
        let target = PrivateTestDir::new();
        let link = directory.0.join("alias");
        std::os::unix::fs::symlink(&target.0, &link).unwrap();
        let endpoint = IpcEndpoint::unix_socket(link.join("ipc.sock"));
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        assert!(!target.0.join("ipc.sock").exists());
        assert!(
            std::fs::symlink_metadata(link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn writable_ancestor_is_rejected_before_child_creation() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = PrivateTestDir::new();
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o777)).unwrap();
        let parent = directory.0.join("child");
        assert!(
            LocalIpcListener::bind(&IpcEndpoint::unix_socket(parent.join("ipc.sock"))).is_err()
        );
        assert!(!parent.exists());
        std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn drop_closes_only_owned_descriptor_and_preserves_pathname() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let directory = PrivateTestDir::new();
        let socket_path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&socket_path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let super::ListenerInner::Unix(socket) = &listener.inner;
        // SAFETY: dup creates a separately owned descriptor for this live socket.
        let duplicate = unsafe { libc::dup(socket.as_raw_fd()) };
        assert!(duplicate >= 0);
        let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
        drop(listener);
        assert!(
            LocalIpcStream::connect(&endpoint).await.is_ok(),
            "duplicate remains independently owned"
        );
        drop(duplicate);
        assert!(
            socket_path.exists(),
            "generic drop must never unlink a pathname"
        );
        assert!(LocalIpcStream::connect(&endpoint).await.is_err());
        std::fs::remove_file(socket_path).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn old_listener_drop_preserves_replacement_endpoint() {
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let old = LocalIpcListener::bind(&endpoint).unwrap();
        std::fs::remove_file(&path).unwrap();
        let replacement = LocalIpcListener::bind(&endpoint).unwrap();
        drop(old);
        assert!(LocalIpcStream::connect(&endpoint).await.is_ok());
        drop(replacement);
        assert!(path.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn drop_preserves_replacement_installed_after_construction() {
        // There is deliberately no identity-capture or pre-unlink phase to
        // inject into: generic drop performs no filesystem mutation at all.
        // Replace the pathname before drop with each possible collision kind.
        for replacement_is_symlink in [false, true] {
            let directory = PrivateTestDir::new();
            let path = directory.0.join("ipc.sock");
            let target = path.with_extension("target");
            let listener = LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).unwrap();
            std::fs::remove_file(&path).unwrap();
            if replacement_is_symlink {
                std::fs::write(&target, b"replacement").unwrap();
                std::os::unix::fs::symlink(&target, &path).unwrap();
            } else {
                std::fs::write(&path, b"replacement").unwrap();
            }
            drop(listener);
            assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
            assert_eq!(
                std::fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                replacement_is_symlink
            );
            std::fs::remove_file(path).unwrap();
            if replacement_is_symlink {
                std::fs::remove_file(target).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn concurrent_binders_have_exactly_one_winner() {
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let handle = switchy_async::runtime::Handle::current();
        let (left, right) = std::thread::scope(|scope| {
            let bind = || {
                let _entered = handle.enter();
                barrier.wait();
                LocalIpcListener::bind(&endpoint)
            };
            let left = scope.spawn(bind);
            let right = scope.spawn(bind);
            barrier.wait();
            (left.join().unwrap(), right.join().unwrap())
        });
        assert_ne!(left.is_ok(), right.is_ok());
        assert!(LocalIpcStream::connect(&endpoint).await.is_ok());
        drop(left);
        drop(right);
        assert!(path.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn bind_preserves_live_and_stale_socket_names() {
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        assert!(LocalIpcStream::connect(&endpoint).await.is_ok());
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        // A dead socket is not automatically recoverable without lifecycle authority.
        let stale =
            std::os::unix::net::UnixListener::bind(bmux_socket_path::address(&path).unwrap())
                .unwrap();
        drop(stale);
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        assert!(path.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn bind_preserves_files_and_symlinks() {
        use std::os::unix::fs::symlink;
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let target = path.with_extension("target");
        std::fs::write(&target, b"keep").unwrap();
        std::fs::write(&path, b"keep").unwrap();
        assert!(LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        std::fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).is_err());
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(target).unwrap();
    }

    #[cfg(windows)]
    #[switchy_async::test]
    async fn named_pipe_bind_claims_exclusive_ownership_before_accept() {
        let endpoint =
            IpcEndpoint::WindowsNamedPipe(format!(r"\\.\pipe\bmux-test-{}", Uuid::new_v4()));
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let server = listener.accept().await.unwrap();
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        drop(client);
        drop(server);
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        drop(listener);
        // Dropping a Tokio pipe whose overlapped connect is still pending closes
        // its handle only once that operation completes on the I/O driver, so
        // the name is released shortly after, not at the drop.
        let deadline = std::time::Instant::now() + bmux_test_support::wait::HANG_GUARD;
        let rebound = loop {
            match LocalIpcListener::bind(&endpoint) {
                Ok(listener) => break listener,
                Err(error) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "name never released: {error}"
                    );
                    switchy_async::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        };
        drop(rebound);
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn unix_transport_roundtrip_between_client_and_server() {
        let directory = PrivateTestDir::new();
        let socket_path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&socket_path);

        let listener = LocalIpcListener::bind(&endpoint).expect("listener should bind");

        let server_task = switchy_async::task::spawn(async move {
            let mut server_stream = listener.accept().await.expect("accept should work");
            let envelope = server_stream
                .recv_envelope()
                .await
                .expect("receive should work");
            assert_eq!(envelope.kind, EnvelopeKind::Request);
            let request: Request = decode(&envelope.payload).expect("payload should decode");
            assert_eq!(request, Request::Ping);

            let reply_payload = encode(&Request::ServerStatus).expect("reply payload encode");
            let reply = Envelope::new(envelope.request_id, EnvelopeKind::Response, reply_payload);
            server_stream
                .send_envelope(&reply)
                .await
                .expect("send reply should work");
        });

        let mut client_stream = LocalIpcStream::connect(&endpoint)
            .await
            .expect("client should connect");
        let request_payload = encode(&Request::Ping).expect("request payload encode");
        let request = Envelope::new(5, EnvelopeKind::Request, request_payload);
        client_stream
            .send_envelope(&request)
            .await
            .expect("send request should work");
        let response = client_stream
            .recv_envelope()
            .await
            .expect("receive response should work");
        assert_eq!(response.request_id, 5);
        assert_eq!(response.kind, EnvelopeKind::Response);

        server_task.await.expect("server task should finish");
        if socket_path.exists() {
            std::fs::remove_file(&socket_path).expect("socket cleanup should succeed");
        }
    }

    /// A socket path past the platform's address limit binds and connects through its
    /// alias; the socket, its mode and the stale-name refusal all stay at the path.
    #[cfg(unix)]
    #[switchy_async::test]
    async fn over_long_socket_paths_bind_and_connect_in_place() {
        use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
        let directory = PrivateTestDir::new();
        let parent = (0..4).fold(directory.0.clone(), |path, _| path.join("d".repeat(40)));
        let path = parent.join("ipc.sock");
        assert!(!bmux_socket_path::fits(&path));
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        drop((client, accepted, listener));
        // The stale name is still refused, and removing it at the path frees it.
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(LocalIpcStream::connect(&endpoint).await.is_err());
        let _rebound = LocalIpcListener::bind(&endpoint).unwrap();
    }

    #[cfg(windows)]
    #[switchy_async::test]
    async fn windows_transport_roundtrip_between_client_and_server() {
        let pipe_name = format!(r"\\.\pipe\bmux-ipc-{}", Uuid::new_v4());
        let endpoint = IpcEndpoint::windows_named_pipe(&pipe_name);

        let listener = LocalIpcListener::bind(&endpoint).expect("listener should bind");

        let server_task = switchy_async::task::spawn(async move {
            let mut server_stream = listener.accept().await.expect("accept should work");
            let envelope = server_stream
                .recv_envelope()
                .await
                .expect("receive should work");
            assert_eq!(envelope.kind, EnvelopeKind::Request);
            let request: Request = decode(&envelope.payload).expect("payload should decode");
            assert_eq!(request, Request::Ping);

            let reply_payload = encode(&Request::ServerStatus).expect("reply payload encode");
            let reply = Envelope::new(envelope.request_id, EnvelopeKind::Response, reply_payload);
            server_stream
                .send_envelope(&reply)
                .await
                .expect("send reply should work");
        });

        let mut client_stream = LocalIpcStream::connect(&endpoint)
            .await
            .expect("client should connect");
        let request_payload = encode(&Request::Ping).expect("request payload encode");
        let request = Envelope::new(5, EnvelopeKind::Request, request_payload);
        client_stream
            .send_envelope(&request)
            .await
            .expect("send request should work");
        let response = client_stream
            .recv_envelope()
            .await
            .expect("receive response should work");
        assert_eq!(response.request_id, 5);
        assert_eq!(response.kind, EnvelopeKind::Response);

        server_task.await.expect("server task should finish");
    }

    #[switchy_async::test]
    async fn connect_rejects_wrong_transport_for_platform() {
        #[cfg(unix)]
        let endpoint = IpcEndpoint::windows_named_pipe(r"\\.\pipe\bmux-test");

        #[cfg(windows)]
        let endpoint = IpcEndpoint::unix_socket(std::env::temp_dir().join("bmux-test.sock"));

        let result = LocalIpcStream::connect(&endpoint).await;
        assert!(matches!(
            result,
            Err(IpcTransportError::UnsupportedEndpoint)
        ));
    }
}
