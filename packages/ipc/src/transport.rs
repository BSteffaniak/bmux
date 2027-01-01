#[cfg(all(unix, not(feature = "simulator")))]
#[path = "unix_security.rs"]
mod unix_security;

// Each target's local transport: its listener, its stream, connecting, and preparing the
// private directory an endpoint lives in.
#[cfg(feature = "simulator")]
#[path = "transport/simulated.rs"]
mod platform;
#[cfg(all(unix, not(feature = "simulator")))]
#[path = "transport/unix.rs"]
mod platform;
#[cfg(all(windows, not(feature = "simulator")))]
#[path = "transport/windows.rs"]
mod platform;

#[path = "transport/frame_reader.rs"]
mod frame_reader;

#[path = "security_policy.rs"]
mod security_policy;
pub use security_policy::{IdentityPolicy, SymlinkPolicy, UnixSecurityPolicy};

use crate::frame::{FrameDecodeError, FrameEncodeError, encode_frame, encode_frame_compressed};
use crate::{Envelope, IpcEndpoint};
use frame_reader::FrameReader;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use switchy_async::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use switchy_error_derive::Error;
use switchy_time::Instant;

/// Whether accepting a peer (or checking who it is) failed because it already left.
///
/// A disconnected readiness probe is not a listener failure: accepting goes on to the next
/// peer (yielding, to bound the work repeated disconnects make). Policy mismatches stay
/// errors, and unchecked streams are never admitted.
fn peer_left(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotConnected
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

/// Local IPC listener abstraction.
///
/// On Unix, bind and drop never unlink the endpoint pathname. A pathname's
/// metadata cannot prove ownership across a later unlink: another process can
/// replace it between either operation. Cleanup and stale-name recovery require
/// caller-owned lifecycle serialization covering all binders and removers.
/// Dropping closes this handle only; duplicated descriptors remain independent.
#[derive(Debug)]
pub struct LocalIpcListener {
    inner: platform::Listener,
}

/// Local IPC stream abstraction.
#[derive(Debug)]
pub struct LocalIpcStream {
    inner: platform::Stream,
    reader: Box<FrameReader>,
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
    inner: ErasedInner,
    reader: Box<FrameReader>,
    /// The transport's [`HoldBackReporter`], when it takes reports.
    hold_back: Option<HoldBackReporter>,
    /// Optional frame compression codec (Layer 2).
    frame_codec: Option<Arc<dyn crate::compression::CompressionCodec>>,
}

/// The transport under an [`ErasedIpcStream`]. A local one is kept as itself, so that its halves
/// need no lock between them.
enum ErasedInner {
    Local(platform::Stream),
    Dyn(Box<dyn AsyncReadWrite>),
}

impl std::fmt::Debug for ErasedIpcStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ErasedIpcStream(..)")
    }
}

enum ErasedReadHalf {
    Local(platform::ReadHalf),
    Dyn(switchy_async::io::ReadHalf<Box<dyn AsyncReadWrite>>),
}

enum ErasedWriteHalf {
    Local(platform::WriteHalf),
    Dyn(switchy_async::io::WriteHalf<Box<dyn AsyncReadWrite>>),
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
        let inner = platform::Listener::bind(endpoint, policy)?;
        Ok(Self { inner })
    }

    /// Accept an incoming local connection.
    ///
    /// # Errors
    ///
    /// Returns an error when accepting fails.
    pub async fn accept(&self) -> Result<LocalIpcStream, IpcTransportError> {
        loop {
            match self.inner.accept().await {
                Ok(inner) => return Ok(LocalIpcStream::new(inner)),
                Err(IpcTransportError::Io(error)) if peer_left(&error) => {
                    switchy_async::task::yield_now().await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Accept the next local connection, whatever it takes.
    ///
    /// A failed accept concerns one connection, or a shortage that passes (this process or the
    /// system is out of file descriptors): what the listener's owner serves already goes on, so
    /// each failure is only `report`ed, and accepting resumes after a pause that grows from
    /// [`ACCEPT_PAUSE`] while failures repeat.
    pub async fn accept_next(&self, mut report: impl FnMut(&IpcTransportError)) -> LocalIpcStream {
        let mut pause = ACCEPT_PAUSE;
        loop {
            match self.accept().await {
                Ok(stream) => return stream,
                Err(error) => {
                    report(&error);
                    switchy_async::time::sleep(pause).await;
                    pause = (pause * 2).min(MAX_ACCEPT_PAUSE);
                }
            }
        }
    }
}

/// How long [`LocalIpcListener::accept_next`] pauses after a failure, at first and at most.
const ACCEPT_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);
const MAX_ACCEPT_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

/// Write half of a split [`LocalIpcStream`].
pub struct IpcStreamWriter {
    inner: platform::WriteHalf,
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
    inner: ErasedWriteHalf,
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
    inner: platform::ReadHalf,
    reader: Box<FrameReader>,
}

impl std::fmt::Debug for IpcStreamReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IpcStreamReader(..)")
    }
}

/// Read half of a split [`ErasedIpcStream`].
pub struct ErasedIpcStreamReader {
    inner: ErasedReadHalf,
    reader: Box<FrameReader>,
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

    /// Write one encoded frame, however long it takes, as long as the peer keeps reading:
    /// only `stall` without progress ends it. What was written of the frame stays on the
    /// wire, so nothing may be written after an error.
    ///
    /// # Errors
    ///
    /// Returns an error if a write fails, or [`io::ErrorKind::TimedOut`] after a stall.
    pub async fn write_raw_frame_unless_stalled(
        &mut self,
        frame: &[u8],
        stall: std::time::Duration,
    ) -> Result<(), IpcTransportError> {
        write_frame_unless_stalled(&mut self.inner, frame, stall).await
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
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.reader.recv(&mut self.inner).await
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        self.reader.recv_with_timing(&mut self.inner).await
    }

    /// Enable compressed frame format for all subsequent `recv_envelope` calls.
    pub const fn enable_frame_compression(&mut self) {
        self.reader.enable_compression();
    }
}

impl ErasedIpcStreamReader {
    /// Receive a single framed envelope.
    ///
    /// Uses compressed frame format if compression was enabled via
    /// [`enable_frame_compression`](Self::enable_frame_compression).
    ///
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.reader.recv(&mut self.inner).await
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        self.reader.recv_with_timing(&mut self.inner).await
    }

    /// Enable compressed frame format for all subsequent `recv_envelope` calls.
    pub const fn enable_frame_compression(&mut self) {
        self.reader.enable_compression();
    }
}

impl LocalIpcStream {
    fn new(inner: platform::Stream) -> Self {
        Self {
            inner,
            reader: Box::default(),
        }
    }

    /// Split this stream into independent read and write halves.
    ///
    /// This allows concurrent reading and writing on the same underlying
    /// connection, which is required for server-push event delivery alongside
    /// request/response traffic.
    #[must_use]
    pub fn into_split(self) -> (IpcStreamReader, IpcStreamWriter) {
        let (read_half, write_half) = platform::split(self.inner);
        (
            IpcStreamReader {
                inner: read_half,
                reader: self.reader,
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
        let inner = platform::connect(endpoint, peer).await?;
        Ok(Self::new(inner))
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
        write_frame(&mut self.inner, &frame).await?;
        Ok(IpcWriteTiming {
            frame_encode_us,
            socket_write_us: write_started.elapsed().as_micros(),
        })
    }

    /// Receive a single framed envelope.
    ///
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.reader.recv(&mut self.inner).await
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        self.reader.recv_with_timing(&mut self.inner).await
    }
}

impl From<LocalIpcStream> for ErasedIpcStream {
    fn from(stream: LocalIpcStream) -> Self {
        Self {
            inner: ErasedInner::Local(stream.inner),
            // With whatever it read ahead.
            reader: stream.reader,
            hold_back: None,
            frame_codec: None,
        }
    }
}

impl ErasedIpcStream {
    #[must_use]
    pub fn new(inner: Box<dyn AsyncReadWrite>) -> Self {
        Self {
            inner: ErasedInner::Dyn(inner),
            reader: Box::default(),
            hold_back: None,
            frame_codec: None,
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
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope(&mut self) -> Result<Envelope, IpcTransportError> {
        self.reader.recv(&mut self.inner).await
    }

    /// Receive a framed envelope and return socket/decode timing.
    ///
    /// Cancellation safe: dropping the future loses no bytes, and the next call goes on with
    /// the same frame.
    ///
    /// # Errors
    ///
    /// Returns an error if frame reads fail or the frame is invalid.
    pub async fn recv_envelope_with_timing(
        &mut self,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError> {
        self.reader.recv_with_timing(&mut self.inner).await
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
        self.reader.enable_compression();
    }

    /// Split this stream into independent read and write halves.
    #[must_use]
    pub fn into_split(self) -> (ErasedIpcStreamReader, ErasedIpcStreamWriter) {
        let (read_half, write_half) = match self.inner {
            ErasedInner::Local(stream) => {
                let (read, write) = platform::split(stream);
                (ErasedReadHalf::Local(read), ErasedWriteHalf::Local(write))
            }
            ErasedInner::Dyn(stream) => {
                let (read, write) = switchy_async::io::split(stream);
                (ErasedReadHalf::Dyn(read), ErasedWriteHalf::Dyn(write))
            }
        };
        (
            ErasedIpcStreamReader {
                inner: read_half,
                reader: self.reader,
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
// Every platform's stream is `Unpin`, so `Pin::new` is sound.

impl AsyncRead for LocalIpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        // Bytes read ahead of the last received envelope come before the socket's.
        if this.reader.read_buffered(buf)? {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalIpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// `AsyncRead` for an enum of streams, by its variants.
macro_rules! delegate_read {
    ($name:ident { $($(#[$attr:meta])* $variant:ident),+ $(,)? }) => {
        impl AsyncRead for $name {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                match self.get_mut() {
                    $($(#[$attr])* Self::$variant(stream) => Pin::new(stream).poll_read(cx, buf),)+
                }
            }
        }
    };
}

/// `AsyncWrite` for an enum of streams, by its variants.
macro_rules! delegate_write {
    ($name:ident { $($(#[$attr:meta])* $variant:ident),+ $(,)? }) => {
        impl AsyncWrite for $name {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                match self.get_mut() {
                    $($(#[$attr])* Self::$variant(stream) => Pin::new(stream).poll_write(cx, buf),)+
                }
            }

            fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                match self.get_mut() {
                    $($(#[$attr])* Self::$variant(stream) => Pin::new(stream).poll_flush(cx),)+
                }
            }

            fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                match self.get_mut() {
                    $($(#[$attr])* Self::$variant(stream) => Pin::new(stream).poll_shutdown(cx),)+
                }
            }
        }
    };
}

delegate_read!(ErasedInner { Local, Dyn });
delegate_write!(ErasedInner { Local, Dyn });
delegate_read!(ErasedReadHalf { Local, Dyn });
delegate_write!(ErasedWriteHalf { Local, Dyn });

/// How much of a frame [`ErasedIpcStreamWriter::write_raw_frame_unless_stalled`] offers at once: a
/// transport that takes writes whole (a Windows pipe) still shows its progress.
const WRITE_CHUNK: usize = 64 * 1024;

/// Write `frame`, giving up once the peer takes nothing of it for `stall`.
async fn write_frame_unless_stalled<T>(
    stream: &mut T,
    frame: &[u8],
    stall: std::time::Duration,
) -> Result<(), IpcTransportError>
where
    T: AsyncWrite + Unpin,
{
    let stalled = |_| io::Error::new(io::ErrorKind::TimedOut, "the peer stopped reading");
    let mut rest = frame;
    while !rest.is_empty() {
        let chunk = &rest[..rest.len().min(WRITE_CHUNK)];
        let written = switchy_async::time::timeout(stall, stream.write(chunk))
            .await
            .map_err(stalled)??;
        if written == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero).into());
        }
        rest = &rest[written..];
    }
    switchy_async::time::timeout(stall, stream.flush())
        .await
        .map_err(stalled)??;
    Ok(())
}

async fn write_frame<T>(stream: &mut T, frame: &[u8]) -> Result<(), IpcTransportError>
where
    T: AsyncWrite + Unpin,
{
    stream.write_all(frame).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(all(test, unix, not(feature = "simulator")))]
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
pub fn verify_peer_uid(peer_uid: u32, policy: IdentityPolicy) -> Result<(), IpcTransportError> {
    platform::verify_peer_uid(peer_uid, policy).map_err(Into::into)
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

#[cfg(test)]
mod tests {
    #[cfg(any(unix, not(feature = "simulator")))]
    use super::IpcTransportError;
    use super::{LocalIpcListener, LocalIpcStream};
    use crate::{Envelope, EnvelopeKind, IpcEndpoint, Request, decode, encode};
    use switchy_uuid::Uuid;

    #[cfg(unix)]
    struct PrivateTestDir(std::path::PathBuf);

    #[cfg(unix)]
    impl PrivateTestDir {
        fn new() -> Self {
            let path = bmux_test_tmp::root().join(format!("bmux-ipc-{}", Uuid::new_v4()));
            switchy_fs::sync::create_dir_all(&path).unwrap();
            let private = switchy_fs::Permissions::from_mode(0o700);
            switchy_fs::sync::set_permissions(&path, private).unwrap();
            Self(path)
        }
    }

    #[cfg(unix)]
    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            switchy_fs::sync::remove_dir_all(&self.0).unwrap();
        }
    }

    // Not in simulator builds: the check is of a real socket's peer.
    #[cfg(all(unix, not(feature = "simulator")))]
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
        let directory = PrivateTestDir::new();
        let parent = directory.0.join("nested").join("private");
        let path = parent.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        assert_eq!(
            switchy_fs::sync::metadata(&parent).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            switchy_fs::sync::metadata(&path).unwrap().mode() & 0o777,
            0o600
        );
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        drop((client, accepted));
    }

    // Not in simulator builds: it connects real sockets.
    #[cfg(all(unix, not(feature = "simulator")))]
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
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let file = switchy_fs::sync::metadata(&path).unwrap().file_id();
        let state = directory.0.join("state");
        switchy_fs::sync::write(&state, b"retained").unwrap();
        switchy_fs::sync::set_permissions(&directory.0, switchy_fs::Permissions::from_mode(0o755))
            .unwrap();
        assert!(super::prepare_private_directory(&directory.0, true).unwrap());
        assert!(!super::prepare_private_directory(&directory.0, true).unwrap());
        assert_eq!(
            switchy_fs::sync::metadata(&directory.0).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(switchy_fs::sync::metadata(&path).unwrap().file_id(), file);
        assert_eq!(switchy_fs::sync::read(&state).unwrap(), b"retained");
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        drop((client, accepted));
    }

    #[cfg(unix)]
    #[test]
    fn migration_rejects_shared_modes_and_symlinks_without_repair() {
        let directory = PrivateTestDir::new();
        let target = directory.0.join("target");
        switchy_fs::sync::create_dir(&target).unwrap();
        for mode in [0o770, 0o777, 0o1755, 0o2755, 0o555] {
            switchy_fs::sync::set_permissions(&target, switchy_fs::Permissions::from_mode(mode))
                .unwrap();
            let actual_mode = switchy_fs::sync::metadata(&target).unwrap().mode() & 0o7777;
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
                switchy_fs::sync::metadata(&target).unwrap().mode() & 0o7777,
                mode
            );
        }
        switchy_fs::sync::set_permissions(&target, switchy_fs::Permissions::from_mode(0o755))
            .unwrap();
        let link = directory.0.join("alias");
        switchy_fs::sync::symlink(&target, &link).unwrap();
        assert!(super::prepare_private_directory(&link, true).is_err());
        assert_eq!(
            switchy_fs::sync::metadata(&target).unwrap().mode() & 0o777,
            0o755
        );
        // The directories above a simulated one are not checked.
        #[cfg(not(feature = "simulator"))]
        {
            switchy_fs::sync::set_permissions(
                &directory.0,
                switchy_fs::Permissions::from_mode(0o777),
            )
            .unwrap();
            assert!(super::prepare_private_directory(&target, true).is_err());
            assert_eq!(
                switchy_fs::sync::metadata(&target).unwrap().mode() & 0o777,
                0o755
            );
            switchy_fs::sync::set_permissions(
                &directory.0,
                switchy_fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
    }

    #[cfg(unix)]
    async fn connected_pair() -> (PrivateTestDir, LocalIpcStream, LocalIpcStream) {
        let directory = PrivateTestDir::new();
        let endpoint = IpcEndpoint::unix_socket(directory.0.join("ipc.sock"));
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        (directory, client, accepted)
    }

    #[cfg(unix)]
    fn numbered(id: u64, payload_len: usize) -> Envelope {
        let byte = u8::try_from(id % 251).unwrap();
        Envelope::new(id, EnvelopeKind::Event, vec![byte; payload_len])
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn frames_read_ahead_before_a_split_are_received_after_it() {
        for erased in [false, true] {
            let (_directory, mut client, mut accepted) = connected_pair().await;
            for id in 0..3 {
                client.send_envelope(&numbered(id, 10)).await.unwrap();
            }
            // Reads all three.
            assert_eq!(accepted.recv_envelope().await.unwrap(), numbered(0, 10));
            if erased {
                let mut accepted = super::ErasedIpcStream::from(accepted);
                assert_eq!(accepted.recv_envelope().await.unwrap(), numbered(1, 10));
                let (mut reader, _writer) = accepted.into_split();
                assert_eq!(reader.recv_envelope().await.unwrap(), numbered(2, 10));
            } else {
                let (mut reader, _writer) = accepted.into_split();
                assert_eq!(reader.recv_envelope().await.unwrap(), numbered(1, 10));
                assert_eq!(reader.recv_envelope().await.unwrap(), numbered(2, 10));
            }
        }
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn raw_reads_after_an_envelope_start_where_it_ended() {
        use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (_directory, mut client, mut accepted) = connected_pair().await;
        client.send_envelope(&numbered(1, 10)).await.unwrap();
        client.write_all(b"raw").await.unwrap();
        assert_eq!(accepted.recv_envelope().await.unwrap(), numbered(1, 10));
        let mut raw = [0; 3];
        accepted.read_exact(&mut raw).await.unwrap();
        assert_eq!(&raw, b"raw");
    }

    /// Receiving under a short timeout, over a socket whose peer writes in small and torn
    /// pieces, both ways at once: every envelope arrives once, in order.
    #[cfg(unix)]
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receives_dropped_by_timeouts_lose_nothing_on_a_split_stream() {
        use std::time::Duration;
        use switchy_async::io::AsyncWriteExt as _;

        const FRAMES: u64 = 60;
        #[cfg(not(feature = "simulator"))]
        const TICK: Duration = Duration::from_micros(100);
        // A step of the simulated clock.
        #[cfg(feature = "simulator")]
        const TICK: Duration = Duration::from_millis(1);
        // Small, larger than the read buffer, and larger than the socket's.
        fn sized(id: u64) -> Envelope {
            numbered(id, [20, 100_000, 700_000][usize::try_from(id % 3).unwrap()])
        }
        // Nothing else moves the clock here.
        #[cfg(feature = "simulator")]
        let clock = {
            switchy_time::simulator::set_step_multiplier(1);
            switchy_async::task::spawn(async {
                loop {
                    let _ = switchy_time::simulator::next_step();
                    switchy_async::task::yield_now().await;
                }
            })
        };
        let (_directory, client, accepted) = connected_pair().await;
        let (mut client_reader, mut client_writer) = client.into_split();
        let (mut reader, mut writer) = super::ErasedIpcStream::from(accepted).into_split();
        let torn = switchy_async::task::spawn(async move {
            for id in 0..FRAMES {
                let frame = crate::frame::encode_frame(&sized(id)).unwrap();
                for piece in frame.chunks(37_000) {
                    client_writer.inner.write_all(piece).await.unwrap();
                    switchy_async::time::sleep(2 * TICK).await;
                }
            }
            client_writer
        });
        let echoes = switchy_async::task::spawn(async move {
            for id in 0..FRAMES {
                assert_eq!(
                    client_reader.recv_envelope().await.unwrap(),
                    numbered(id, 50)
                );
            }
        });
        let mut dropped = 0;
        for id in 0..FRAMES {
            let received = loop {
                match switchy_async::time::timeout(3 * TICK, reader.recv_envelope()).await {
                    Ok(received) => break received.unwrap(),
                    Err(_) => dropped += 1,
                }
            };
            assert!(received == sized(id), "envelope {id}");
            writer.send_envelope(&numbered(id, 50)).await.unwrap();
        }
        assert!(dropped > 0, "no receive was dropped part way");
        drop(torn.await.unwrap());
        echoes.await.unwrap();
        // The peer dropped its write half: the stream ends here.
        assert!(matches!(
            reader.recv_envelope().await,
            Err(IpcTransportError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        #[cfg(feature = "simulator")]
        clock.abort();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn insecure_parent_modes_are_rejected_without_repair() {
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        for mode in [0o755, 0o770, 0o777, 0o1700 | 0o077] {
            switchy_fs::sync::set_permissions(
                &directory.0,
                switchy_fs::Permissions::from_mode(mode),
            )
            .unwrap();
            assert!(LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).is_err());
            assert!(!switchy_fs::exists(&path));
            assert_eq!(
                switchy_fs::sync::metadata(&directory.0).unwrap().mode() & 0o7777,
                mode
            );
        }
        switchy_fs::sync::set_permissions(&directory.0, switchy_fs::Permissions::from_mode(0o700))
            .unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn symlink_parent_is_rejected_without_touching_target() {
        let directory = PrivateTestDir::new();
        let target = PrivateTestDir::new();
        let link = directory.0.join("alias");
        switchy_fs::sync::symlink(&target.0, &link).unwrap();
        let endpoint = IpcEndpoint::unix_socket(link.join("ipc.sock"));
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        assert!(!switchy_fs::exists(target.0.join("ipc.sock")));
        assert!(
            switchy_fs::sync::symlink_metadata(link)
                .unwrap()
                .is_symlink()
        );
    }

    // Not in simulator builds: the directories above a simulated one are not checked.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn writable_ancestor_is_rejected_before_child_creation() {
        let directory = PrivateTestDir::new();
        switchy_fs::sync::set_permissions(&directory.0, switchy_fs::Permissions::from_mode(0o777))
            .unwrap();
        let parent = directory.0.join("child");
        assert!(
            LocalIpcListener::bind(&IpcEndpoint::unix_socket(parent.join("ipc.sock"))).is_err()
        );
        assert!(!switchy_fs::exists(&parent));
        switchy_fs::sync::set_permissions(&directory.0, switchy_fs::Permissions::from_mode(0o700))
            .unwrap();
    }

    // Not in simulator builds: it is about file descriptors.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[switchy_async::test]
    async fn drop_closes_only_owned_descriptor_and_preserves_pathname() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        let directory = PrivateTestDir::new();
        let socket_path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&socket_path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let socket = listener.inner.socket();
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
            switchy_fs::exists(&socket_path),
            "generic drop must never unlink a pathname"
        );
        assert!(LocalIpcStream::connect(&endpoint).await.is_err());
        switchy_fs::sync::remove_file(socket_path).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn old_listener_drop_preserves_replacement_endpoint() {
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let endpoint = IpcEndpoint::unix_socket(&path);
        let old = LocalIpcListener::bind(&endpoint).unwrap();
        switchy_fs::sync::remove_file(&path).unwrap();
        let replacement = LocalIpcListener::bind(&endpoint).unwrap();
        drop(old);
        assert!(LocalIpcStream::connect(&endpoint).await.is_ok());
        drop(replacement);
        assert!(switchy_fs::exists(&path));
        switchy_fs::sync::remove_file(path).unwrap();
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
            switchy_fs::sync::remove_file(&path).unwrap();
            if replacement_is_symlink {
                switchy_fs::sync::write(&target, b"replacement").unwrap();
                switchy_fs::sync::symlink(&target, &path).unwrap();
            } else {
                switchy_fs::sync::write(&path, b"replacement").unwrap();
            }
            drop(listener);
            assert_eq!(switchy_fs::sync::read(&path).unwrap(), b"replacement");
            assert_eq!(
                switchy_fs::sync::symlink_metadata(&path)
                    .unwrap()
                    .is_symlink(),
                replacement_is_symlink
            );
            switchy_fs::sync::remove_file(path).unwrap();
            if replacement_is_symlink {
                switchy_fs::sync::remove_file(target).unwrap();
            }
        }
    }

    // Not in simulator builds: its threads are real ones.
    #[cfg(all(unix, not(feature = "simulator")))]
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
        assert!(switchy_fs::exists(&path));
        switchy_fs::sync::remove_file(path).unwrap();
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
        switchy_fs::sync::remove_file(&path).unwrap();
        // A dead socket is not automatically recoverable without lifecycle authority.
        drop(LocalIpcListener::bind(&endpoint).unwrap());
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        assert!(switchy_fs::exists(&path));
        switchy_fs::sync::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[switchy_async::test]
    async fn bind_preserves_files_and_symlinks() {
        use switchy_fs::sync::symlink;
        let directory = PrivateTestDir::new();
        let path = directory.0.join("ipc.sock");
        let target = path.with_extension("target");
        switchy_fs::sync::write(&target, b"keep").unwrap();
        switchy_fs::sync::write(&path, b"keep").unwrap();
        assert!(LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).is_err());
        assert_eq!(switchy_fs::sync::read(&path).unwrap(), b"keep");
        switchy_fs::sync::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path)).is_err());
        assert!(
            switchy_fs::sync::symlink_metadata(&path)
                .unwrap()
                .is_symlink()
        );
        assert_eq!(switchy_fs::sync::read(&target).unwrap(), b"keep");
        switchy_fs::sync::remove_file(path).unwrap();
        switchy_fs::sync::remove_file(target).unwrap();
    }

    // A simulated machine has named pipes too.
    #[cfg(any(windows, feature = "simulator"))]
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
        if switchy_fs::exists(&socket_path) {
            switchy_fs::sync::remove_file(&socket_path).expect("socket cleanup should succeed");
        }
    }

    /// A socket path past the platform's address limit binds and connects through its
    /// alias; the socket, its mode and the stale-name refusal all stay at the path.
    #[cfg(unix)]
    #[switchy_async::test]
    async fn over_long_socket_paths_bind_and_connect_in_place() {
        let directory = PrivateTestDir::new();
        let parent = (0..4).fold(directory.0.clone(), |path, _| path.join("d".repeat(40)));
        let path = parent.join("ipc.sock");
        assert!(!bmux_socket_path::fits(&path));
        let endpoint = IpcEndpoint::unix_socket(&path);
        let listener = LocalIpcListener::bind(&endpoint).unwrap();
        let metadata = switchy_fs::sync::symlink_metadata(&path).unwrap();
        assert!(metadata.is_socket());
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(
            switchy_fs::sync::metadata(&parent).unwrap().mode() & 0o777,
            0o700
        );
        let client = LocalIpcStream::connect(&endpoint).await.unwrap();
        let accepted = listener.accept().await.unwrap();
        drop((client, accepted, listener));
        // The stale name is still refused, and removing it at the path frees it.
        assert!(LocalIpcListener::bind(&endpoint).is_err());
        switchy_fs::sync::remove_file(&path).unwrap();
        assert!(LocalIpcStream::connect(&endpoint).await.is_err());
        let _rebound = LocalIpcListener::bind(&endpoint).unwrap();
    }

    // A simulated machine has named pipes too.
    #[cfg(any(windows, feature = "simulator"))]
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

    // Not in simulator builds: a simulated machine has endpoints of either kind.
    #[cfg(not(feature = "simulator"))]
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
