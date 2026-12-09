//! Byte streams that outlive the carrier under them.
//!
//! A link (see [`super::links`]) survives losing a route, but a stream stays on
//! the route it opened on and fails with it. A bmux session stream lives as
//! long as an attach, and a forwarded TCP connection as long as its program
//! keeps it, so either would break whenever a link moves away from a
//! failing or throttled route. A resumable stream is one logical byte stream
//! carried by a carrier stream at a time: when the carrier fails, or the link
//! moves to another route, the opening side opens a new carrier on the
//! link's current route and both sides carry on from where the other one
//! got to, so the bytes each side reads are exactly the bytes the other
//! wrote, in order, with no gap and no repeat.
//!
//! Every stream has a [`StreamKind`], which the opener names when it opens
//! the stream and the acceptor hands over with it, so the accepting side
//! dispatches each stream by what it carries (a bmux session stream to the
//! server, a forward to its target). An acceptor takes only the kinds it was
//! made for, each up to its own limit; an opener asks which with
//! [`accepted_kinds`] before it opens a kind other than
//! [`StreamKind::Session`].
//!
//! Both sides keep what they wrote until the other acknowledges reading it
//! (at most the kind's window, [`StreamKind::window`], bytes; past that,
//! writing waits), and number every byte by its offset in the stream. All
//! streams of one link side share a [`Ledger`]: it counts each kind's
//! streams and bytes, and bounds the bytes they hold unacknowledged
//! together ([`LINK_BUDGET`]; past it, each stream sends at most a frame at
//! a time until acknowledgements free some). A new carrier starts with a
//! header naming the stream and how much of the other side's bytes this
//! side has received; the answer says the same back; each side then sends
//! again everything past what the other received. Bytes that arrive twice
//! (on the old carrier and again on the new one) are dropped by offset.
//!
//! The application sees an ordinary in-memory duplex stream
//! ([`DuplexStream`]); a task per stream moves its bytes to and from the
//! carriers. A stream that has no carrier for longer than its resume window
//! fails: the application reads its end and writes fail.
//!
//! ```text
//! opener -> acceptor  "BRS1" | op | stream id (16) | received (u64) [| kind (u8)]
//!   op 0  a new session stream (no kind byte: what openers sent before kinds)
//!   op 1  a new carrier for an open stream (no kind byte)
//!   op 2  a new stream of the kind that follows (1 forward)
//!   op 3  which kinds do you take? (stream id and received are zero)
//! acceptor -> opener  status (0 ok, 1 unknown, 2 busy, 3 unsupported kind) | received (u64)
//!   after op 3: count (u8) | kinds (count bytes), then the acceptor finishes
//! then frames, both ways:
//!   1 data   | offset (u64) | length (u32) | bytes
//!   2 ack    | delivered (u64) | end delivered (u8)
//!   3 end    | offset (u64)
//!   4 reset
//! ```
//!
//! An acceptor from before kinds reads only ops 0 and 1: it closes the
//! carrier of any other op without answering, which [`accepted_kinds`]
//! reports as [`Accepts::Unanswered`], so the opener knows to carry other
//! kinds some other way (a forward on its own `bmux/forward/1` connection).
//!
//! Integers are big-endian. Acknowledgements count bytes the application
//! has read, so a side never holds more than a window of the other's bytes
//! unread (twice that across a resume).
use bmux_plugin_runtime::rt;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use switchy_async::io::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf,
};
use switchy_async::sync::{mpsc, watch};

/// A logical stream's name on its link, chosen at random by the opener.
pub type StreamId = [u8; 16];

/// A carrier's sending half.
pub type CarrierSend = Pin<Box<dyn AsyncWrite + Send>>;
/// A carrier's receiving half.
pub type CarrierRecv = Pin<Box<dyn AsyncRead + Send>>;

/// One bidirectional stream of the link that carries a logical stream for
/// now, on route `route` of the link.
pub struct Carrier {
    pub route: u32,
    pub send: CarrierSend,
    pub recv: CarrierRecv,
}

impl std::fmt::Debug for Carrier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Carrier")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

/// A carrier being opened, with nothing borrowed.
pub type OpenFuture = Pin<Box<dyn Future<Output = io::Result<Carrier>> + Send>>;

/// What the opening side needs from its link.
pub trait Opener: Send + Sync + 'static {
    /// Open a carrier on the link's current route (waiting for one while the
    /// link has none).
    fn open(&self) -> OpenFuture;

    /// The route new carriers go to now, when the link has one.
    fn current_route(&self) -> Option<u32>;
}

/// The most of its own bytes a session stream holds unacknowledged; writing
/// waits past it.
pub const WINDOW: usize = 2 * 1024 * 1024;
/// The most of its own bytes a forward stream holds unacknowledged. A link
/// carries many more forwards than session streams (a browser opens several
/// per page), so each holds less.
pub const FORWARD_WINDOW: usize = 1024 * 1024;
/// The most bytes all streams of one link side hold unacknowledged
/// together ([`Ledger`]). Past it, a stream sends at most one frame at a
/// time until acknowledgements free some, so every stream still moves.
pub const LINK_BUDGET: usize = 8 * 1024 * 1024;
/// The largest data frame.
const MAX_FRAME: usize = 64 * 1024;
/// A side acknowledges at least every this many bytes its application read.
const ACK_EVERY: u64 = 64 * 1024;
/// How long a carrier's header (and its answer) may take.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a stream waits for a new carrier by default before it fails:
/// a link's own reconnect window, after which the link is gone anyway.
pub const RESUME_WINDOW: Duration = Duration::from_secs(30);
/// The in-memory buffer between the application and the stream's task.
const APP_BUFFER: usize = 64 * 1024;
/// The first wait before opening a carrier again after a failed open; it
/// doubles up to [`REOPEN_BACKOFF_MAX`].
const REOPEN_BACKOFF_MIN: Duration = Duration::from_millis(100);
const REOPEN_BACKOFF_MAX: Duration = Duration::from_secs(2);

const MAGIC: &[u8; 4] = b"BRS1";
/// A new session stream (what openers sent before kinds).
const OP_NEW: u8 = 0;
/// A new carrier for an open stream.
const OP_RESUME: u8 = 1;
/// A new stream of the kind named after the header.
const OP_NEW_KIND: u8 = 2;
/// Which kinds the acceptor takes.
const OP_KINDS: u8 = 3;
const STATUS_OK: u8 = 0;
const STATUS_UNKNOWN: u8 = 1;
const STATUS_BUSY: u8 = 2;
const STATUS_UNSUPPORTED: u8 = 3;

const FRAME_DATA: u8 = 1;
const FRAME_ACK: u8 = 2;
const FRAME_END: u8 = 3;
const FRAME_RESET: u8 = 4;

fn protocol_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn len_u64(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

/// What a stream carries, which decides who serves it on the accepting
/// side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StreamKind {
    /// A bmux session stream (`bmux/session/2`): one server client. An
    /// attach uses several.
    Session,
    /// A forwarded stream (`bmux/forward/1`'s request and answer, then the
    /// target's bytes or datagrams; see [`super::forward`]).
    Forward,
}

impl StreamKind {
    /// Every kind, in wire order.
    pub const ALL: [Self; 2] = [Self::Session, Self::Forward];

    const fn code(self) -> u8 {
        match self {
            Self::Session => 0,
            Self::Forward => 1,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Session),
            1 => Some(Self::Forward),
            _ => None,
        }
    }

    const fn index(self) -> usize {
        self.code() as usize
    }

    /// Its name in reports and logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Forward => "forward",
        }
    }

    /// The most of its own bytes a stream of this kind holds
    /// unacknowledged; both sides know it, so the receiver refuses a peer
    /// that sends past it.
    #[must_use]
    pub const fn window(self) -> usize {
        match self {
            Self::Session => WINDOW,
            Self::Forward => FORWARD_WINDOW,
        }
    }
}

impl std::fmt::Display for StreamKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

/// One kind's counters in a [`Ledger`].
#[derive(Debug, Default)]
struct KindCounters {
    open: std::sync::atomic::AtomicU64,
    opened: std::sync::atomic::AtomicU64,
    sent: std::sync::atomic::AtomicU64,
    received: std::sync::atomic::AtomicU64,
}

/// What all streams of one link side share: each kind's streams and bytes,
/// and the bytes they hold unacknowledged together, bounded by a budget.
#[derive(Debug)]
pub struct Ledger {
    buffered: std::sync::atomic::AtomicUsize,
    budget: usize,
    /// Bumped whenever acknowledgements free buffered bytes, for streams
    /// waiting on the budget.
    freed: watch::Sender<u64>,
    kinds: [KindCounters; StreamKind::ALL.len()],
}

impl Default for Ledger {
    fn default() -> Self {
        Self::with_budget(LINK_BUDGET)
    }
}

/// One kind's streams in a [`LedgerReport`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KindReport {
    /// [`StreamKind::name`].
    pub kind: String,
    /// Streams open now.
    pub open: u64,
    /// Streams opened (or accepted) since the link started.
    pub opened: u64,
    /// Bytes this side's applications wrote to them.
    pub bytes_sent: u64,
    /// Bytes this side's applications read from them.
    pub bytes_received: u64,
}

/// A [`Ledger`] now, as reports show it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LedgerReport {
    /// Bytes held unacknowledged now, every stream together.
    pub buffered: u64,
    /// The most they hold before streams slow to a frame at a time.
    pub budget: u64,
    /// Every kind, in wire order.
    pub kinds: Vec<KindReport>,
}

impl Ledger {
    /// A ledger whose streams hold at most `budget` bytes unacknowledged
    /// together.
    #[must_use]
    pub fn with_budget(budget: usize) -> Self {
        Self {
            buffered: std::sync::atomic::AtomicUsize::new(0),
            budget,
            freed: watch::channel(0).0,
            kinds: Default::default(),
        }
    }

    const fn counters(&self, kind: StreamKind) -> &KindCounters {
        &self.kinds[kind.index()]
    }

    fn opened(&self, kind: StreamKind) {
        use std::sync::atomic::Ordering::Relaxed;
        let counters = self.counters(kind);
        counters.open.fetch_add(1, Relaxed);
        counters.opened.fetch_add(1, Relaxed);
    }

    fn closed(&self, kind: StreamKind) {
        self.counters(kind)
            .open
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// `count` bytes written by an application of `kind`, held until
    /// acknowledged.
    fn hold(&self, kind: StreamKind, count: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.counters(kind).sent.fetch_add(len_u64(count), Relaxed);
        self.buffered.fetch_add(count, Relaxed);
    }

    /// `count` held bytes acknowledged (or dropped with their stream).
    fn release(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.buffered
            .fetch_sub(count, std::sync::atomic::Ordering::Relaxed);
        self.freed
            .send_modify(|freed| *freed = freed.wrapping_add(1));
    }

    fn delivered(&self, kind: StreamKind, count: usize) {
        self.counters(kind)
            .received
            .fetch_add(len_u64(count), std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the streams hold less than the budget.
    fn has_room(&self) -> bool {
        self.buffered.load(std::sync::atomic::Ordering::Relaxed) < self.budget
    }

    /// Bytes held unacknowledged now, every stream together.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buffered.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Every kind's streams and bytes now.
    #[must_use]
    pub fn report(&self) -> LedgerReport {
        use std::sync::atomic::Ordering::Relaxed;
        LedgerReport {
            buffered: len_u64(self.buffered()),
            budget: len_u64(self.budget),
            kinds: StreamKind::ALL
                .iter()
                .map(|kind| {
                    let counters = self.counters(*kind);
                    KindReport {
                        kind: kind.name().to_owned(),
                        open: counters.open.load(Relaxed),
                        opened: counters.opened.load(Relaxed),
                        bytes_sent: counters.sent.load(Relaxed),
                        bytes_received: counters.received.load(Relaxed),
                    }
                })
                .collect(),
        }
    }
}

/// A carrier's header.
struct Header {
    op: u8,
    id: StreamId,
    received: u64,
    /// The kind's code, for [`OP_NEW_KIND`] (zero otherwise).
    kind: u8,
}

impl Header {
    /// The header that opens a new stream of `kind`: the one openers sent
    /// before kinds for a session stream, so any acceptor takes it.
    const fn new_stream(kind: StreamKind, id: StreamId) -> Self {
        Self {
            op: if matches!(kind, StreamKind::Session) {
                OP_NEW
            } else {
                OP_NEW_KIND
            },
            id,
            received: 0,
            kind: kind.code(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(30);
        bytes.extend_from_slice(MAGIC);
        bytes.push(self.op);
        bytes.extend_from_slice(&self.id);
        bytes.extend_from_slice(&self.received.to_be_bytes());
        if self.op == OP_NEW_KIND {
            bytes.push(self.kind);
        }
        bytes
    }

    async fn read(recv: &mut CarrierRecv) -> io::Result<Self> {
        let mut bytes = [0; 29];
        recv.read_exact(&mut bytes).await?;
        if &bytes[..4] != MAGIC {
            return Err(protocol_error("not a resumable stream"));
        }
        let op = bytes[4];
        if !matches!(op, OP_NEW | OP_RESUME | OP_NEW_KIND | OP_KINDS) {
            return Err(protocol_error("unknown resumable stream operation"));
        }
        let mut id = [0; 16];
        id.copy_from_slice(&bytes[5..21]);
        let mut received = [0; 8];
        received.copy_from_slice(&bytes[21..]);
        let kind = if op == OP_NEW_KIND {
            recv.read_u8().await?
        } else {
            StreamKind::Session.code()
        };
        Ok(Self {
            op,
            id,
            received: u64::from_be_bytes(received),
            kind,
        })
    }
}

fn reply(status: u8, received: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(9);
    bytes.push(status);
    bytes.extend_from_slice(&received.to_be_bytes());
    bytes
}

/// One frame after the handshake.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Data { offset: u64, bytes: Vec<u8> },
    Ack { delivered: u64, end: bool },
    End { offset: u64 },
    Reset,
}

impl Frame {
    fn encode(&self) -> Vec<u8> {
        match self {
            Self::Data { offset, bytes } => {
                let mut out = Vec::with_capacity(13 + bytes.len());
                out.push(FRAME_DATA);
                out.extend_from_slice(&offset.to_be_bytes());
                // Data frames are cut at `MAX_FRAME`, far below `u32::MAX`.
                out.extend_from_slice(
                    &u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_be_bytes(),
                );
                out.extend_from_slice(bytes);
                out
            }
            Self::Ack { delivered, end } => {
                let mut out = Vec::with_capacity(10);
                out.push(FRAME_ACK);
                out.extend_from_slice(&delivered.to_be_bytes());
                out.push(u8::from(*end));
                out
            }
            Self::End { offset } => {
                let mut out = Vec::with_capacity(9);
                out.push(FRAME_END);
                out.extend_from_slice(&offset.to_be_bytes());
                out
            }
            Self::Reset => vec![FRAME_RESET],
        }
    }

    /// The next frame; `None` at a clean end of the carrier.
    async fn read(recv: &mut CarrierRecv) -> io::Result<Option<Self>> {
        let mut kind = [0; 1];
        if recv.read(&mut kind).await? == 0 {
            return Ok(None);
        }
        let frame = match kind[0] {
            FRAME_DATA => {
                let offset = recv.read_u64().await?;
                let length = usize::try_from(recv.read_u32().await?)
                    .map_err(|_| protocol_error("data frame too large"))?;
                if length == 0 || length > MAX_FRAME {
                    return Err(protocol_error("data frame of an invalid size"));
                }
                let mut bytes = vec![0; length];
                recv.read_exact(&mut bytes).await?;
                Self::Data { offset, bytes }
            }
            FRAME_ACK => {
                let delivered = recv.read_u64().await?;
                let end = match recv.read_u8().await? {
                    0 => false,
                    1 => true,
                    _ => return Err(protocol_error("invalid acknowledgement")),
                };
                Self::Ack { delivered, end }
            }
            FRAME_END => Self::End {
                offset: recv.read_u64().await?,
            },
            FRAME_RESET => Self::Reset,
            _ => return Err(protocol_error("unknown frame")),
        };
        Ok(Some(frame))
    }
}

/// What a carrier's tasks tell the stream's task, tagged with the carrier's
/// generation so a replaced carrier's news is ignored.
enum Event {
    Frame(u64, Frame),
    Lost(u64, io::Error),
    /// A carrier the opener opened, with how much the acceptor had
    /// received; or why it could not.
    Opened(io::Result<(Carrier, u64)>),
}

/// What the stream's task tells a carrier's writer.
enum Out {
    Bytes(Vec<u8>),
    /// Finish the carrier: the stream is done.
    Finish,
}

/// A new carrier for an accepted stream, with how much the opener had
/// received.
struct Attach {
    carrier: Carrier,
    received: u64,
}

/// The carrier a stream uses now.
struct Current {
    generation: u64,
    route: u32,
    out: mpsc::UnboundedSender<Out>,
    reader: rt::JoinHandle<()>,
}

impl Drop for Current {
    fn drop(&mut self) {
        // The writer finishes what it was given; the reader stops reading.
        self.reader.abort();
    }
}

async fn write_carrier(
    mut send: CarrierSend,
    mut out: mpsc::UnboundedReceiver<Out>,
    events: mpsc::UnboundedSender<Event>,
    generation: u64,
) {
    while let Some(next) = out.recv().await {
        match next {
            Out::Bytes(bytes) => {
                if let Err(error) = send.write_all(&bytes).await {
                    let _ = events.send(Event::Lost(generation, error));
                    return;
                }
            }
            Out::Finish => break,
        }
    }
    // Replaced or done: finish it, so the peer reads a clean end.
    let _ = send.shutdown().await;
}

async fn read_carrier(
    mut recv: CarrierRecv,
    events: mpsc::UnboundedSender<Event>,
    generation: u64,
) {
    loop {
        match Frame::read(&mut recv).await {
            Ok(Some(frame)) => {
                if events.send(Event::Frame(generation, frame)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                let error = io::Error::new(io::ErrorKind::UnexpectedEof, "the carrier ended");
                let _ = events.send(Event::Lost(generation, error));
                return;
            }
            Err(error) => {
                let _ = events.send(Event::Lost(generation, error));
                return;
            }
        }
    }
}

/// Which side of the stream a task is.
enum Side {
    /// Opens carriers, and moves to the link's current route when it
    /// changes.
    Opener(Arc<dyn Opener>),
    /// Takes carriers the opener opened.
    Acceptor(mpsc::UnboundedReceiver<Attach>),
}

/// One logical stream's state, apart from its IO.
struct Stream {
    id: StreamId,
    kind: StreamKind,
    /// The most own bytes held unacknowledged ([`StreamKind::window`]).
    window: usize,
    /// What every stream of this link side shares.
    ledger: Arc<Ledger>,
    /// Own bytes not yet acknowledged, from offset `acked`.
    unacked: VecDeque<u8>,
    acked: u64,
    /// Own bytes taken from the application so far.
    written: u64,
    /// How far this side's writing got.
    sending: Sending,
    /// The peer's bytes received in order so far.
    received: u64,
    /// The peer's bytes received but not yet read by the application.
    pending: VecDeque<u8>,
    delivered: u64,
    ack_sent: u64,
    peer_end: Option<u64>,
    /// The application's reading side has been told the peer finished.
    app_shut: bool,
    current: Option<Current>,
    generation: u64,
    /// When the stream lost its carrier (for the resume window).
    lost_at: Option<rt::time::Instant>,
    /// A carrier is being opened (opener).
    reopening: bool,
    events: mpsc::UnboundedSender<Event>,
}

/// How far a side's writing got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sending {
    /// The application may write more.
    Open,
    /// The application finished writing (at offset `written`).
    Ended,
    /// The peer has read everything, the end included.
    Acknowledged,
}

/// Why a stream's task ends.
enum Ending {
    Done,
    Failed(io::Error),
}

impl Drop for Stream {
    fn drop(&mut self) {
        // What it still held is no longer held.
        self.ledger.release(self.unacked.len());
        self.ledger.closed(self.kind);
    }
}

impl Stream {
    fn new(
        id: StreamId,
        kind: StreamKind,
        ledger: Arc<Ledger>,
        events: mpsc::UnboundedSender<Event>,
    ) -> Self {
        ledger.opened(kind);
        Self {
            id,
            kind,
            window: kind.window(),
            ledger,
            unacked: VecDeque::new(),
            acked: 0,
            written: 0,
            sending: Sending::Open,
            received: 0,
            pending: VecDeque::new(),
            delivered: 0,
            ack_sent: 0,
            peer_end: None,
            app_shut: false,
            current: None,
            generation: 0,
            lost_at: None,
            reopening: false,
            events,
        }
    }

    fn app_done(&self) -> bool {
        self.sending != Sending::Open
    }

    fn done(&self) -> bool {
        self.sending == Sending::Acknowledged && self.app_shut
    }

    fn send(&self, frame: &Frame) {
        if let Some(current) = &self.current {
            let _ = current.out.send(Out::Bytes(frame.encode()));
        }
    }

    fn send_raw(&self, bytes: Vec<u8>) {
        if let Some(current) = &self.current {
            let _ = current.out.send(Out::Bytes(bytes));
        }
    }

    /// Take `bytes` the application wrote.
    fn wrote(&mut self, bytes: &[u8]) {
        self.send(&Frame::Data {
            offset: self.written,
            bytes: bytes.to_vec(),
        });
        self.unacked.extend(bytes);
        self.ledger.hold(self.kind, bytes.len());
        self.written += len_u64(bytes.len());
    }

    /// The application finished writing.
    fn finished_writing(&mut self) {
        self.sending = Sending::Ended;
        self.send(&Frame::End {
            offset: self.written,
        });
    }

    fn ack(&mut self) {
        let end = self.peer_end == Some(self.delivered) && self.pending.is_empty();
        self.send(&Frame::Ack {
            delivered: self.delivered,
            end,
        });
        self.ack_sent = self.delivered;
    }

    /// The application read `count` pending bytes.
    fn read_by_app(&mut self, count: usize) {
        self.pending.drain(..count);
        self.ledger.delivered(self.kind, count);
        self.delivered += len_u64(count);
        if self.delivered - self.ack_sent >= ACK_EVERY || self.pending.is_empty() {
            self.ack();
        }
    }

    /// Drop own bytes the peer has, up to `offset`.
    fn acknowledged(&mut self, offset: u64) -> io::Result<()> {
        if offset > self.written {
            return Err(protocol_error("acknowledged bytes never sent"));
        }
        if offset > self.acked {
            let count = usize::try_from(offset - self.acked)
                .map_err(|_| protocol_error("acknowledgement out of range"))?;
            let count = count.min(self.unacked.len());
            self.unacked.drain(..count);
            self.ledger.release(count);
            self.acked = offset;
        }
        Ok(())
    }

    fn frame(&mut self, frame: Frame) -> io::Result<Option<Ending>> {
        match frame {
            Frame::Data { offset, bytes } => {
                if offset > self.received {
                    return Err(protocol_error("data past what was received"));
                }
                let end = offset + len_u64(bytes.len());
                if self.peer_end.is_some_and(|peer_end| end > peer_end) {
                    return Err(protocol_error("data past the end"));
                }
                if end > self.received {
                    let skip = usize::try_from(self.received - offset)
                        .map_err(|_| protocol_error("data out of range"))?;
                    self.pending.extend(&bytes[skip..]);
                    self.received = end;
                }
                // The peer may hold at most a window unacknowledged, twice
                // across a resume.
                if self.pending.len() > 2 * self.window + MAX_FRAME {
                    return Err(protocol_error("the peer overran the window"));
                }
            }
            Frame::Ack { delivered, end } => {
                self.acknowledged(delivered)?;
                if end && self.sending == Sending::Ended && delivered == self.written {
                    self.sending = Sending::Acknowledged;
                }
            }
            Frame::End { offset } => {
                if offset < self.received || self.peer_end.is_some_and(|known| known != offset) {
                    return Err(protocol_error("an end before received data"));
                }
                self.peer_end = Some(offset);
            }
            Frame::Reset => {
                return Ok(Some(Ending::Failed(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "the peer reset the stream",
                ))));
            }
        }
        Ok(None)
    }

    /// Carry on over `carrier`, from `received`, what the peer has.
    fn attach(&mut self, carrier: Carrier, received: u64, answer: bool) -> io::Result<()> {
        self.acknowledged(received)?;
        self.generation += 1;
        let generation = self.generation;
        let (out, queue) = mpsc::unbounded_channel();
        let Carrier { route, send, recv } = carrier;
        drop(rt::spawn_named(
            "remote-resume-writer",
            write_carrier(send, queue, self.events.clone(), generation),
        ));
        let reader = rt::spawn_named(
            "remote-resume-reader",
            read_carrier(recv, self.events.clone(), generation),
        );
        // Replacing the old carrier finishes it.
        self.current = Some(Current {
            generation,
            route,
            out,
            reader,
        });
        self.lost_at = None;
        if answer {
            self.send_raw(reply(STATUS_OK, self.received));
        }
        // Everything the peer has not received, again.
        let unacked: Vec<u8> = self.unacked.iter().copied().collect();
        let mut offset = self.acked;
        for chunk in unacked.chunks(MAX_FRAME) {
            self.send(&Frame::Data {
                offset,
                bytes: chunk.to_vec(),
            });
            offset += len_u64(chunk.len());
        }
        if self.app_done() {
            self.send(&Frame::End {
                offset: self.written,
            });
        }
        self.ack();
        Ok(())
    }

    fn lose(&mut self) {
        self.current = None;
        self.lost_at.get_or_insert_with(rt::time::Instant::now);
    }

    /// Whether the application may write more now: within the stream's
    /// window, and within the link's budget (or holding less than a frame,
    /// so every stream moves however full the budget is).
    fn can_take(&self) -> bool {
        !self.app_done()
            && self.unacked.len() < self.window
            && (self.unacked.len() < MAX_FRAME || self.ledger.has_room())
    }

    /// Whether only the link's budget keeps the application from writing.
    fn waits_for_budget(&self) -> bool {
        !self.app_done() && self.unacked.len() < self.window && !self.can_take()
    }

    const fn resume_header(&self) -> Header {
        Header {
            op: OP_RESUME,
            id: self.id,
            received: self.received,
            kind: 0,
        }
    }
}

/// Open a carrier on `opener`'s link, waiting at most `limit`: for a route
/// while the link has none, and for the route's stream credit (QUIC makes
/// an opener past it wait), so a carrier that cannot be had fails visibly
/// instead of waiting for good.
async fn open_carrier(opener: &dyn Opener, limit: Duration) -> io::Result<Carrier> {
    rt::time::timeout(limit, opener.open()).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "no carrier could be opened on the link in time",
        )
    })?
}

/// Open a carrier for an existing stream (waiting at most `limit` for it)
/// and resume it on it.
async fn reopen(
    opener: Arc<dyn Opener>,
    header: Header,
    limit: Duration,
) -> io::Result<(Carrier, u64)> {
    let mut carrier = open_carrier(opener.as_ref(), limit).await?;
    let received = handshake(&mut carrier, &header).await?;
    Ok((carrier, received))
}

/// Write `header` on `carrier` and read the answer: how much the acceptor
/// had received.
async fn handshake(carrier: &mut Carrier, header: &Header) -> io::Result<u64> {
    let exchange = async {
        carrier.send.write_all(&header.encode()).await?;
        carrier.send.flush().await?;
        let status = carrier.recv.read_u8().await?;
        let received = carrier.recv.read_u64().await?;
        match status {
            STATUS_OK => Ok(received),
            STATUS_UNKNOWN => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the peer no longer has the stream",
            )),
            STATUS_BUSY => Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "the peer has too many streams",
            )),
            STATUS_UNSUPPORTED => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the peer does not take streams of this kind",
            )),
            _ => Err(protocol_error("unknown resumable stream status")),
        }
    };
    rt::time::timeout(HANDSHAKE_TIMEOUT, exchange)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the stream handshake timed out"))?
}

/// The application's ends of a stream's in-memory duplex, as its task holds
/// them.
struct AppIo {
    read: ReadHalf<DuplexStream>,
    write: WriteHalf<DuplexStream>,
}

/// Move one stream's bytes between the application and its carriers until
/// it is done or fails.
// One state machine over the stream's every input (the application, the
// carrier, new carriers, route changes, the resume deadline); split up, its
// branches would share all of its state through arguments.
#[allow(clippy::too_many_lines)]
async fn drive(
    mut stream: Stream,
    mut events: mpsc::UnboundedReceiver<Event>,
    mut side: Side,
    mut app: AppIo,
    mut changes: watch::Receiver<u64>,
    window: Duration,
) -> Ending {
    let mut buffer = vec![0; MAX_FRAME];
    let mut freed = stream.ledger.freed.subscribe();
    let mut link_closed = false;
    let mut backoff = REOPEN_BACKOFF_MIN;
    loop {
        if stream.done() {
            if let Some(current) = &stream.current {
                let _ = current.out.send(Out::Finish);
            }
            return Ending::Done;
        }
        // Tell the application the peer finished, once it read everything.
        if !stream.app_shut
            && stream.pending.is_empty()
            && stream.peer_end == Some(stream.delivered)
        {
            let _ = app.write.shutdown().await;
            stream.app_shut = true;
            stream.ack();
            continue;
        }
        let deadline = stream.lost_at.map(|lost_at| lost_at + window);
        if link_closed && stream.current.is_none() && !stream.reopening {
            return Ending::Failed(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the link closed",
            ));
        }
        let can_read = stream.can_take();
        let budget_wait = stream.waits_for_budget();
        let writable = !stream.pending.is_empty();
        let opener = matches!(side, Side::Opener(_));
        switchy_async::select! {
            read = app.read.read(&mut buffer), if can_read => match read {
                Ok(0) | Err(_) => stream.finished_writing(),
                Ok(count) => stream.wrote(&buffer[..count]),
            },
            written = app.write.write(stream.pending.as_slices().0), if writable => match written {
                Ok(count) if count > 0 => stream.read_by_app(count),
                _ => {
                    // The application dropped its end.
                    stream.send(&Frame::Reset);
                    return Ending::Failed(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the application closed the stream",
                    ));
                }
            },
            event = events.recv() => {
                let Some(event) = event else {
                    // Unreachable: the stream holds a sender.
                    return Ending::Failed(io::Error::other("the stream's events ended"));
                };
                match event {
                    Event::Frame(generation, frame) => {
                        if stream.current.as_ref().is_some_and(|current| current.generation == generation) {
                            match stream.frame(frame) {
                                Ok(None) => {}
                                Ok(Some(ending)) => return ending,
                                Err(error) => {
                                    stream.send(&Frame::Reset);
                                    return Ending::Failed(error);
                                }
                            }
                        }
                    }
                    Event::Lost(generation, error) => {
                        if stream.current.as_ref().is_some_and(|current| current.generation == generation) {
                            switchy_log::debug!(error = %error, "connections.resume.carrier_lost");
                            stream.lose();
                            if let Side::Opener(opener) = &side
                                && !stream.reopening
                            {
                                start_reopen(&mut stream, opener, Duration::ZERO, window);
                            }
                        }
                    }
                    Event::Opened(result) => {
                        stream.reopening = false;
                        match result {
                            Ok((carrier, received)) => {
                                backoff = REOPEN_BACKOFF_MIN;
                                if let Err(error) = stream.attach(carrier, received, false) {
                                    stream.send(&Frame::Reset);
                                    return Ending::Failed(error);
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                                // The acceptor finished: it had everything,
                                // the end included, if this side had too.
                                if stream.app_done() && stream.app_shut {
                                    return Ending::Done;
                                }
                                return Ending::Failed(error);
                            }
                            Err(error) => {
                                switchy_log::debug!(error = %error, "connections.resume.reopen_failed");
                                if stream.current.is_none()
                                    && let Side::Opener(opener) = &side
                                    && !link_closed
                                {
                                    start_reopen(&mut stream, opener, backoff, window);
                                    backoff = (backoff * 2).min(REOPEN_BACKOFF_MAX);
                                }
                            }
                        }
                    }
                }
            },
            attach = next_attach(&mut side), if !opener => match attach {
                Some(Attach { carrier, received }) => {
                    if let Err(error) = stream.attach(carrier, received, true) {
                        stream.send(&Frame::Reset);
                        return Ending::Failed(error);
                    }
                }
                None => link_closed = true,
            },
            _ = freed.changed(), if budget_wait => {
                // Acknowledgements freed some of the link's budget.
            },
            routes = changes.changed(), if !link_closed => {
                if routes.is_err() {
                    link_closed = true;
                } else if let Side::Opener(opener) = &side
                    && !stream.reopening
                    && let Some(current) = &stream.current
                    && opener.current_route().is_some_and(|route| route != current.route)
                {
                    // The link moved: follow it, make-before-break.
                    start_reopen(&mut stream, opener, Duration::ZERO, window);
                }
            },
            () = sleep_until(deadline), if deadline.is_some() => {
                return Ending::Failed(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no carrier came back within the resume window",
                ));
            },
        }
    }
}

async fn next_attach(side: &mut Side) -> Option<Attach> {
    match side {
        Side::Acceptor(attaches) => attaches.recv().await,
        Side::Opener(_) => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<rt::time::Instant>) {
    match deadline {
        Some(deadline) => rt::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Open a carrier for `stream` after `delay` (waiting at most `limit` for
/// it), reporting how it went as [`Event::Opened`].
fn start_reopen(stream: &mut Stream, opener: &Arc<dyn Opener>, delay: Duration, limit: Duration) {
    stream.reopening = true;
    let header = stream.resume_header();
    let events = stream.events.clone();
    let opener = Arc::clone(opener);
    drop(rt::spawn_named("remote-resume-reopen", async move {
        if !delay.is_zero() {
            rt::time::sleep(delay).await;
        }
        let result = reopen(opener, header, limit).await;
        let _ = events.send(Event::Opened(result));
    }));
}

fn stream_id() -> io::Result<StreamId> {
    let mut id = [0; 16];
    switchy_random::os_fill_bytes(&mut id)
        .map_err(|error| io::Error::other(format!("no randomness for a stream id: {error}")))?;
    Ok(id)
}

/// Run a stream's task; `on_end` runs when it ends.
fn spawn_stream(
    stream: Stream,
    events: mpsc::UnboundedReceiver<Event>,
    side: Side,
    app: DuplexStream,
    changes: watch::Receiver<u64>,
    window: Duration,
    on_end: impl FnOnce() + Send + 'static,
) {
    let (read, write) = switchy_async::io::split(app);
    drop(rt::spawn_named("remote-resume-stream", async move {
        let ending = drive(stream, events, side, AppIo { read, write }, changes, window).await;
        if let Ending::Failed(error) = ending {
            switchy_log::debug!(error = %error, "connections.resume.stream_failed");
        }
        on_end();
    }));
}

/// Open a new resumable stream of `kind` over `opener`'s link, counted in
/// `ledger` (the link side's, shared by all its streams).
///
/// `changes` changes whenever the link's routes do (a switch, a route
/// draining or closing), and closes when the link does; the stream then
/// follows the link to its current route. It fails after `window` without a
/// carrier.
///
/// # Errors
/// Fails when no carrier can be opened within `window`, or the acceptor
/// refuses the stream:
/// [`io::ErrorKind::ConnectionRefused`] when it has as many streams of
/// `kind` as it takes, [`io::ErrorKind::Unsupported`] when it takes none.
pub async fn open(
    opener: Arc<dyn Opener>,
    changes: watch::Receiver<u64>,
    window: Duration,
    kind: StreamKind,
    ledger: Arc<Ledger>,
) -> io::Result<DuplexStream> {
    let id = stream_id()?;
    let mut carrier = open_carrier(opener.as_ref(), window).await?;
    let received = handshake(&mut carrier, &Header::new_stream(kind, id)).await?;
    let (events_tx, events) = mpsc::unbounded_channel();
    let mut stream = Stream::new(id, kind, ledger, events_tx);
    stream.attach(carrier, received, false)?;
    let (app, ours) = switchy_async::io::duplex(APP_BUFFER);
    spawn_stream(
        stream,
        events,
        Side::Opener(opener),
        ours,
        changes,
        window,
        || {},
    );
    Ok(app)
}

/// What an acceptor answered when asked which kinds it takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accepts {
    /// The kinds it takes (kinds this side does not know are left out).
    Kinds(Vec<StreamKind>),
    /// It closed the carrier, which went on route `route`, without an
    /// answer: an acceptor from before kinds, which takes session streams
    /// only. A carrier that failed with its route reads the same, so the
    /// caller checks the route is still up before trusting it.
    Unanswered { route: u32 },
}

/// Whether a carrier failure reads as the acceptor closing it on purpose
/// (it finished or stopped the carrier) rather than a transport failure.
fn closed_by_peer(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    )
}

/// Ask the acceptor at the other end of `opener`'s link which kinds of
/// stream it takes, on a carrier of its own.
///
/// # Errors
/// Fails when no carrier can be opened, the acceptor answers something
/// unreadable, or nothing comes back within the handshake timeout.
pub async fn accepted_kinds(opener: &dyn Opener) -> io::Result<Accepts> {
    let mut carrier = open_carrier(opener, RESUME_WINDOW).await?;
    let route = carrier.route;
    let header = Header {
        op: OP_KINDS,
        id: [0; 16],
        received: 0,
        kind: 0,
    };
    let exchange = async {
        let sent = async {
            carrier.send.write_all(&header.encode()).await?;
            carrier.send.flush().await
        };
        if let Err(error) = sent.await {
            return if closed_by_peer(&error) {
                Ok(Accepts::Unanswered { route })
            } else {
                Err(error)
            };
        }
        let status = match carrier.recv.read_u8().await {
            Ok(status) => status,
            Err(error) if closed_by_peer(&error) => return Ok(Accepts::Unanswered { route }),
            Err(error) => return Err(error),
        };
        if status != STATUS_OK {
            return Err(protocol_error("unknown answer to which kinds are taken"));
        }
        let _received = carrier.recv.read_u64().await?;
        let count = usize::from(carrier.recv.read_u8().await?);
        let mut codes = vec![0; count];
        carrier.recv.read_exact(&mut codes).await?;
        let _ = carrier.send.shutdown().await;
        Ok(Accepts::Kinds(
            codes
                .into_iter()
                .filter_map(StreamKind::from_code)
                .collect(),
        ))
    };
    rt::time::timeout(HANDSHAKE_TIMEOUT, exchange)
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "no answer to which kinds are taken",
            )
        })?
}

/// An accepted stream's carriers, by stream id, with its kind.
type Registry = HashMap<StreamId, (StreamKind, mpsc::UnboundedSender<Attach>)>;

/// The accepting side's streams of one link.
#[derive(Clone)]
pub struct Acceptor {
    inner: Arc<AcceptorInner>,
}

struct AcceptorInner {
    streams: Mutex<Registry>,
    changes: watch::Receiver<u64>,
    window: Duration,
    /// The kinds it takes, each with how many may be open at once.
    limits: Vec<(StreamKind, usize)>,
    ledger: Arc<Ledger>,
}

impl std::fmt::Debug for Acceptor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Acceptor")
            .field("streams", &self.len())
            .field("limits", &self.inner.limits)
            .finish_non_exhaustive()
    }
}

impl Acceptor {
    /// Streams of a link whose routes change as `changes` does (closed when
    /// the link closes), of the kinds in `limits`, each at most its count
    /// at once, each failing after `window` without a carrier, counted in
    /// `ledger`. Session streams are always taken (an opener from before
    /// kinds opens nothing else): without a limit for them in `limits`, at
    /// most none at once.
    #[must_use]
    pub fn new(
        changes: watch::Receiver<u64>,
        window: Duration,
        limits: &[(StreamKind, usize)],
        ledger: Arc<Ledger>,
    ) -> Self {
        Self {
            inner: Arc::new(AcceptorInner {
                streams: Mutex::new(HashMap::new()),
                changes,
                window,
                limits: limits.to_vec(),
                ledger,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.inner
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Streams open now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no stream is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many streams of `kind` may be open at once; `None` for a kind
    /// it does not take.
    fn limit(&self, kind: StreamKind) -> Option<usize> {
        self.inner
            .limits
            .iter()
            .find(|(known, _)| *known == kind)
            .map(|(_, limit)| *limit)
    }

    /// A new stream `id`'s carriers, unless the acceptor has as many
    /// streams of `kind` as it takes or has a stream by that id.
    fn register(&self, id: StreamId, kind: StreamKind) -> Option<mpsc::UnboundedReceiver<Attach>> {
        let limit = self.limit(kind).unwrap_or(0);
        let mut streams = self.lock();
        let open = streams.values().filter(|(known, _)| *known == kind).count();
        if open >= limit || streams.contains_key(&id) {
            return None;
        }
        let (sender, receiver) = mpsc::unbounded_channel();
        streams.insert(id, (kind, sender));
        drop(streams);
        Some(receiver)
    }

    /// Answer which kinds this acceptor takes, and finish the carrier.
    async fn answer_kinds(&self, mut carrier: Carrier) -> io::Result<()> {
        let mut answer = reply(STATUS_OK, 0);
        let kinds: Vec<u8> = self
            .inner
            .limits
            .iter()
            .map(|(kind, _)| kind.code())
            .collect();
        answer.push(u8::try_from(kinds.len()).unwrap_or(u8::MAX));
        answer.extend(kinds);
        carrier.send.write_all(&answer).await?;
        let _ = carrier.send.shutdown().await;
        Ok(())
    }

    /// Take a carrier the opener opened: a new stream (returned with its
    /// kind, for whoever serves that kind), or a new carrier for a stream
    /// already open, or a question about which kinds it takes (`None`).
    ///
    /// # Errors
    /// Fails on a malformed or late header, or a carrier that fails before
    /// its stream is set up.
    pub async fn accept(
        &self,
        mut carrier: Carrier,
    ) -> io::Result<Option<(StreamKind, DuplexStream)>> {
        let header = rt::time::timeout(HANDSHAKE_TIMEOUT, Header::read(&mut carrier.recv))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stream header timed out"))??;
        match header.op {
            OP_KINDS => {
                self.answer_kinds(carrier).await?;
                return Ok(None);
            }
            OP_RESUME => {
                let attaches = self
                    .lock()
                    .get(&header.id)
                    .map(|(_, sender)| sender.clone());
                let Some(attaches) = attaches else {
                    carrier.send.write_all(&reply(STATUS_UNKNOWN, 0)).await?;
                    let _ = carrier.send.shutdown().await;
                    return Ok(None);
                };
                let attach = Attach {
                    carrier,
                    received: header.received,
                };
                if let Err(mpsc::error::SendError(mut attach)) = attaches.send(attach) {
                    // The stream ended in the meantime.
                    attach
                        .carrier
                        .send
                        .write_all(&reply(STATUS_UNKNOWN, 0))
                        .await?;
                    let _ = attach.carrier.send.shutdown().await;
                }
                return Ok(None);
            }
            _ => {}
        }
        let kind = StreamKind::from_code(header.kind).filter(|kind| self.limit(*kind).is_some());
        let Some(kind) = kind else {
            carrier
                .send
                .write_all(&reply(STATUS_UNSUPPORTED, 0))
                .await?;
            let _ = carrier.send.shutdown().await;
            return Ok(None);
        };
        let Some(attached) = self.register(header.id, kind) else {
            carrier.send.write_all(&reply(STATUS_BUSY, 0)).await?;
            let _ = carrier.send.shutdown().await;
            return Ok(None);
        };
        let (events_tx, events) = mpsc::unbounded_channel();
        let mut stream = Stream::new(header.id, kind, Arc::clone(&self.inner.ledger), events_tx);
        if let Err(error) = stream.attach(carrier, header.received, true) {
            self.lock().remove(&header.id);
            return Err(error);
        }
        let (app, ours) = switchy_async::io::duplex(APP_BUFFER);
        let acceptor = self.clone();
        let id = header.id;
        spawn_stream(
            stream,
            events,
            Side::Acceptor(attached),
            ours,
            self.inner.changes.clone(),
            self.inner.window,
            move || {
                acceptor.lock().remove(&id);
            },
        );
        Ok(Some((kind, app)))
    }
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
