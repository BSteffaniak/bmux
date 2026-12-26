//! Single-owner Unix terminal input, preserving opaque protocol input.
//!
//! Every Unix shares one reader: the stdout tty is reopened as an independent
//! nonblocking descriptor (only how its path is found differs per platform),
//! decoded by one [`Decoder`], and waited on with `poll(2)` alongside a wake
//! pipe that `SIGWINCH` and shutdown requests write to. Waits are driven by
//! readiness alone; a timeout is armed only while a lone ESC awaits the rest
//! of a sequence, for exactly its remaining disambiguation window.

use crate::{
    event::{Event, FocusEvent, MouseButton, MouseEvent, MouseEventKind, MouseModifiers},
    geometry::{Point, Size},
};
use bmux_keyboard::{KeyCode, KeyStroke, encode::KeyAlternates};
use std::{
    io::{self, Read},
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 64 * 1024;
/// The most of one bracketed paste, which arrives as one event.
const MAX_PASTE: usize = 16 * 1024 * 1024;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_FRAME: usize = 4096;
const ESC_WAIT: Duration = Duration::from_millis(30);

/// Former name of [`RawInputPacket`], from when raw input was Linux-only.
#[deprecated(since = "0.0.1-alpha.5", note = "renamed to `RawInputPacket`")]
pub type LinuxInputPacket = RawInputPacket;

/// Lossless raw input packet. Opaque bytes are never interpreted as application text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawInputPacket {
    /// Decoded ordinary terminal input.
    Event(Event),
    /// A repeat or release, retaining metadata absent from the TUI action model.
    Key {
        /// Decoded key and modifiers.
        stroke: KeyStroke,
        /// Protocol event kind.
        kind: bmux_keyboard::csi_u::KeyEventKind,
    },
    /// Unmatched protocol frame or undecodable bytes, unchanged.
    Opaque(Vec<u8>),
}

impl RawInputPacket {
    /// Convert to a TUI action: repeats type, releases do not. Opaque input is wiped.
    #[must_use]
    pub fn into_event(self) -> Option<Event> {
        match self {
            Self::Event(event) => Some(event),
            Self::Key {
                kind: bmux_keyboard::csi_u::KeyEventKind::Release,
                ..
            } => None,
            Self::Key { stroke, .. } => Some(Event::Key(stroke)),
            Self::Opaque(mut bytes) => {
                use bmux_wipe::Wipe;
                bytes.wipe();
                None
            }
        }
    }

    /// Convert to an attach event without losing press/repeat/release identity.
    #[must_use]
    pub fn into_terminal_event(self) -> Option<bmux_terminal::event::Event> {
        match self {
            Self::Key { stroke, kind } => {
                let mut key = bmux_terminal::keyboard::stroke_to_key_event(stroke);
                key.kind = match kind {
                    bmux_keyboard::csi_u::KeyEventKind::Press => {
                        bmux_terminal::event::KeyEventKind::Press
                    }
                    bmux_keyboard::csi_u::KeyEventKind::Repeat => {
                        bmux_terminal::event::KeyEventKind::Repeat
                    }
                    bmux_keyboard::csi_u::KeyEventKind::Release => {
                        bmux_terminal::event::KeyEventKind::Release
                    }
                };
                Some(bmux_terminal::event::Event::Key(key))
            }
            other => other.into_event().and_then(super::event_to_terminal),
        }
    }
}

/// A [`RawInputPacket`], and what the terminal said of its key that a [`KeyStroke`] does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawInputItem {
    /// The input.
    pub packet: RawInputPacket,
    /// The key's other names, where the terminal reports alternate keys.
    pub alternates: KeyAlternates,
}

impl RawInputItem {
    /// [`RawInputPacket::into_terminal_event`], with the key's alternates.
    #[must_use]
    pub fn into_terminal_event(self) -> Option<bmux_terminal::event::Event> {
        let mut event = self.packet.into_terminal_event()?;
        if let bmux_terminal::event::Event::Key(key) = &mut event {
            key.alternates = self.alternates;
        }
        Some(event)
    }
}

struct Decoder {
    /// How long a lone ESC waits for the rest of a sequence.
    escape_wait: Duration,
    pending: Vec<u8>,
    /// The alternates of the last packet's key.
    alternates: KeyAlternates,
    /// How much of a pending paste has no end marker, so that a large one is searched once.
    paste_searched: usize,
    since: Option<Instant>,
    failed: bool,
}
impl Default for Decoder {
    fn default() -> Self {
        Self::new(ESC_WAIT)
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        use bmux_wipe::Wipe;
        self.pending.wipe();
    }
}
impl Decoder {
    fn new(escape_wait: Duration) -> Self {
        // Fixed capacity avoids reallocating un-wiped private prefixes while a
        // fragmented key/paste frame is being assembled; only a larger paste grows it.
        Self {
            escape_wait,
            pending: Vec::with_capacity(MAX_PENDING),
            alternates: KeyAlternates::default(),
            paste_searched: 0,
            since: None,
            failed: false,
        }
    }

    fn feed(&mut self, bytes: &[u8], now: Instant) -> io::Result<()> {
        let needed = self.pending.len().saturating_add(bytes.len());
        let budget = if self.pending.starts_with(PASTE_START) {
            MAX_PASTE
        } else {
            MAX_PENDING
        };
        if self.failed || needed > budget {
            self.failed = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "terminal input budget exceeded",
            ));
        }
        if self.pending.is_empty() {
            self.since = Some(now);
        }
        if needed > self.pending.capacity() {
            self.reallocate(needed.next_power_of_two());
        }
        self.pending.extend_from_slice(bytes);
        Ok(())
    }
    /// Move the pending input to an allocation of `capacity` bytes, and wipe the old one.
    fn reallocate(&mut self, capacity: usize) {
        use bmux_wipe::Wipe;
        let mut pending = Vec::with_capacity(capacity);
        pending.extend_from_slice(&self.pending);
        self.pending.wipe();
        self.pending = pending;
    }
    #[expect(
        clippy::unnecessary_wraps,
        reason = "uniform packet extraction helpers compose with incomplete-input branches"
    )]
    fn take(
        &mut self,
        count: usize,
        packet: RawInputPacket,
        now: Instant,
    ) -> Option<RawInputPacket> {
        use bmux_wipe::Wipe;
        // Every decoded key leaves through here: report keys in typed
        // notation (Shift+J is `Char('J')` + Shift), whichever notation the
        // keyboard decoders produced.
        let packet = match packet {
            RawInputPacket::Event(Event::Key(stroke)) => {
                RawInputPacket::Event(Event::Key(stroke.typed()))
            }
            RawInputPacket::Key { stroke, kind } => RawInputPacket::Key {
                stroke: stroke.typed(),
                kind,
            },
            other => other,
        };
        let len = self.pending.len();
        self.pending.copy_within(count.., 0);
        self.pending[len - count..].wipe();
        self.pending.truncate(len - count);
        self.paste_searched = 0;
        self.alternates = KeyAlternates::default();
        if self.pending.capacity() > MAX_PENDING && self.pending.len() <= MAX_PENDING {
            self.reallocate(MAX_PENDING);
        }
        self.since = (!self.pending.is_empty()).then_some(now);
        Some(packet)
    }
    fn opaque(&mut self, count: usize, now: Instant) -> Option<RawInputPacket> {
        let bytes = self.pending[..count].to_vec();
        self.take(count, RawInputPacket::Opaque(bytes), now)
    }
    /// When pending input stops waiting for more bytes, if that is still
    /// ahead: the only moment decoding can change without new input.
    fn deadline(&self, now: Instant) -> Option<Instant> {
        if self.pending.is_empty() {
            return None;
        }
        self.since
            .and_then(|since| since.checked_add(self.escape_wait))
            .filter(|deadline| *deadline > now)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "ordered bounded wire framing keeps consumption decisions adjacent; no side effects before complete packets"
    )]
    fn next(&mut self, now: Instant) -> io::Result<Option<RawInputPacket>> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "terminal input failed closed",
            ));
        }
        if self.pending.is_empty() {
            return Ok(None);
        }
        let bytes = &self.pending;
        let expired = self
            .since
            .is_some_and(|since| now.saturating_duration_since(since) >= self.escape_wait);
        // Never reinterpret a delayed recognized paste opener as executable keys.
        if bytes.len() > 1 && PASTE_START.starts_with(bytes) {
            return Ok(None);
        }
        if bytes.starts_with(PASTE_START) {
            // The last search may have ended within the marker.
            let from = self
                .paste_searched
                .saturating_sub(PASTE_END.len() - 1)
                .max(PASTE_START.len());
            if let Some(end) = bytes[from..]
                .windows(PASTE_END.len())
                .position(|part| part == PASTE_END)
                .map(|index| from + index)
            {
                let count = end + PASTE_END.len();
                let packet = std::str::from_utf8(&bytes[PASTE_START.len()..end]).map_or_else(
                    |_| RawInputPacket::Opaque(bytes[..count].to_vec()),
                    |text| RawInputPacket::Event(Event::Paste(text.to_owned())),
                );
                return Ok(self.take(count, packet, now));
            }
            self.paste_searched = bytes.len();
            return Ok(None);
        }
        if bytes.starts_with(b"\x1b_")
            || bytes.starts_with(b"\x1bP")
            || bytes.starts_with(b"\x1b]")
            || bytes.starts_with(b"\x1b^")
        {
            let st = bytes[2..]
                .windows(2)
                .position(|part| part == b"\x1b\\")
                .map(|end| end + 4);
            let bel = bytes
                .starts_with(b"\x1b]")
                .then(|| {
                    bytes[2..]
                        .iter()
                        .position(|byte| *byte == 7)
                        .map(|end| end + 3)
                })
                .flatten();
            let end = match (st, bel) {
                (Some(st), Some(bel)) => Some(st.min(bel)),
                (st, bel) => st.or(bel),
            };
            if let Some(end) = end {
                if end > MAX_FRAME {
                    self.failed = true;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "terminal control frame budget exceeded",
                    ));
                }
                return Ok(self.opaque(end, now));
            }
            if bytes.len() >= MAX_FRAME {
                self.failed = true;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "terminal control frame budget exceeded",
                ));
            }
            return Ok(None);
        }
        if bytes[0] == 0x1b {
            if bytes.len() == 1 {
                return Ok(if expired {
                    self.take(
                        1,
                        RawInputPacket::Event(Event::Key(KeyStroke::simple(KeyCode::Escape))),
                        now,
                    )
                } else {
                    None
                });
            }
            if bytes[1] == b'[' || bytes[1] == b'O' {
                if bytes.starts_with(b"\x1b[M") {
                    if bytes.len() < 6 {
                        return Ok(None);
                    }
                    let values = (
                        bytes[3].checked_sub(32),
                        bytes[4].checked_sub(32),
                        bytes[5].checked_sub(32),
                    );
                    if let (Some(button), Some(x), Some(y)) = values {
                        let event = mouse(
                            u32::from(button),
                            u32::from(x),
                            u32::from(y),
                            button & 3 == 3,
                        );
                        if let Some(event) = event {
                            return Ok(self.take(
                                6,
                                RawInputPacket::Event(Event::Mouse(event)),
                                now,
                            ));
                        }
                    }
                    return Ok(self.opaque(6, now));
                }
                let Some(end) = bytes[2..]
                    .iter()
                    .position(|byte| (0x40..=0x7e).contains(byte))
                    .map(|index| index + 3)
                else {
                    if bytes.len() >= MAX_FRAME {
                        self.failed = true;
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "CSI budget exceeded",
                        ));
                    }
                    return Ok(if expired {
                        self.opaque(bytes.len(), now)
                    } else {
                        None
                    });
                };
                let sequence = &bytes[..end];
                if sequence == b"\x1b[I" || sequence == b"\x1b[O" {
                    let event = if sequence[2] == b'I' {
                        FocusEvent::Gained
                    } else {
                        FocusEvent::Lost
                    };
                    return Ok(self.take(end, RawInputPacket::Event(Event::Focus(event)), now));
                }
                if sequence.starts_with(b"\x1b[<") && matches!(sequence.last(), Some(b'M' | b'm')) {
                    if let Ok(params) = std::str::from_utf8(&sequence[3..end - 1]) {
                        let mut values = params.split(';').map(str::parse::<u32>);
                        if let (Some(Ok(button)), Some(Ok(x)), Some(Ok(y)), None) =
                            (values.next(), values.next(), values.next(), values.next())
                            && let Some(event) = mouse(button, x, y, sequence[end - 1] == b'm')
                        {
                            return Ok(self.take(
                                end,
                                RawInputPacket::Event(Event::Mouse(event)),
                                now,
                            ));
                        }
                    }
                    return Ok(self.opaque(end, now));
                }
                let decoded = bmux_keyboard::csi_u::decode(sequence)
                    .map(|result| {
                        (
                            result.stroke,
                            result.consumed,
                            result.kind,
                            result.alternates,
                        )
                    })
                    .or_else(|| {
                        bmux_keyboard::legacy::decode_escape(sequence).map(|result| {
                            (
                                result.stroke,
                                result.consumed,
                                bmux_keyboard::csi_u::KeyEventKind::Press,
                                KeyAlternates::default(),
                            )
                        })
                    });
                // Require the whole frame: the legacy decoder's unknown-frame
                // fallback consumes only ESC, but CSI-u can encode a real Escape.
                if let Some((key, consumed, kind, alternates)) = decoded
                    && consumed == end
                {
                    let packet = if kind == bmux_keyboard::csi_u::KeyEventKind::Press {
                        RawInputPacket::Event(Event::Key(key))
                    } else {
                        RawInputPacket::Key { stroke: key, kind }
                    };
                    let packet = self.take(end, packet, now);
                    self.alternates = alternates;
                    return Ok(packet);
                }
                return Ok(self.opaque(end, now));
            }
            // Alt prefixes a complete UTF-8 character/control, never just one byte.
            if let Some((mut key, consumed)) = character(&bytes[1..]) {
                key.modifiers.alt = true;
                return Ok(self.take(consumed + 1, RawInputPacket::Event(Event::Key(key)), now));
            }
            return Ok(if expired {
                self.opaque(bytes.len(), now)
            } else {
                None
            });
        }
        if let Some((key, consumed)) = character(bytes) {
            return Ok(self.take(consumed, RawInputPacket::Event(Event::Key(key)), now));
        }
        if std::str::from_utf8(bytes).is_err_and(|error| error.error_len().is_some()) {
            return Ok(self.opaque(1, now));
        }
        Ok(None)
    }
}

fn character(bytes: &[u8]) -> Option<(KeyStroke, usize)> {
    let first = *bytes.first()?;
    if first < 128 {
        return Some((bmux_keyboard::legacy::decode_single(first).0, 1));
    }
    let width = match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    let text = std::str::from_utf8(bytes.get(..width)?).ok()?;
    Some((
        KeyStroke::simple(KeyCode::Char(text.chars().next()?)),
        width,
    ))
}

fn mouse(button: u32, x: u32, y: u32, release: bool) -> Option<MouseEvent> {
    let position = Point::new(
        u16::try_from(x.checked_sub(1)?).ok()?,
        u16::try_from(y.checked_sub(1)?).ok()?,
    );
    let which = match button & 3 {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => MouseButton::Other(3),
    };
    let kind = if button & 64 != 0 {
        match button & 3 {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            2 => MouseEventKind::ScrollLeft,
            _ => MouseEventKind::ScrollRight,
        }
    } else if release {
        MouseEventKind::Up(which)
    } else if button & 32 != 0 {
        if button & 3 == 3 {
            MouseEventKind::Move
        } else {
            MouseEventKind::Drag(which)
        }
    } else {
        MouseEventKind::Down(which)
    };
    Some(
        MouseEvent::new(kind, position).with_modifiers(MouseModifiers {
            shift: button & 4 != 0,
            alt: button & 8 != 0,
            ctrl: button & 16 != 0,
        }),
    )
}

struct RawOwnership;
impl RawOwnership {
    fn acquire() -> io::Result<Self> {
        if !super::claim_raw_input() {
            return Err(io::Error::other("terminal input ownership unavailable"));
        }
        Ok(Self)
    }
}
impl Drop for RawOwnership {
    fn drop(&mut self) {
        super::release_raw_input();
    }
}

/// Wakes a [`RawInput::wait`] blocked on another thread, which then returns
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

/// Sole nonblocking raw input owner. Do not combine with the shared
/// `bmux_terminal` event reader.
pub struct RawInput {
    file: std::fs::File,
    decoder: Decoder,
    size: Option<Size>,
    wake: Wake,
    // Release only after the descriptor and decoder have been dropped.
    _ownership: RawOwnership,
}
impl RawInput {
    /// Adopt an exclusively owned nonblocking raw tty reader.
    /// Caller configures raw mode and must not create competing readers.
    /// # Errors
    /// Returns `Unsupported` when the descriptor is not a nonblocking tty.
    pub fn from_owned_tty(file: std::fs::File) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let ownership = RawOwnership::acquire()?;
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
            _ownership: ownership,
            file,
            decoder: Decoder::default(),
            size: None,
            wake: Wake::new()?,
        })
    }

    /// Open the actual stdout tty for independent nonblocking reads.
    ///
    /// The tty is reopened by path (never `/dev/tty`, which can differ from
    /// redirected stdout and on macOS retains a controlling-terminal
    /// reference) and must be the same device as stdout.
    /// # Errors
    /// Returns tty identity/open errors; redirected stdout is unsupported.
    pub fn open_stdout_tty() -> io::Result<Self> {
        use std::os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, OpenOptionsExt},
        };
        let ownership = RawOwnership::acquire()?;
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
            _ownership: ownership,
            file,
            decoder: Decoder::default(),
            size: None,
            wake: Wake::new()?,
        })
    }

    /// Wait `wait` (30 ms unless set) for the rest of a sequence after an ESC,
    /// before taking it for the Escape key.
    #[must_use]
    pub const fn with_escape_wait(mut self, wait: Duration) -> Self {
        self.decoder.escape_wait = wait;
        self
    }

    /// A handle that interrupts [`Self::wait`] from any thread.
    #[must_use]
    pub fn waker(&self) -> InputWaker {
        InputWaker(std::sync::Arc::clone(&self.wake.sender))
    }

    /// Block until a packet is decoded or the reader is woken (`Ok(None)`:
    /// by [`InputWaker::wake`], or a `SIGWINCH` that left the size unchanged).
    ///
    /// The first call reports the current size as a resize, and later size
    /// changes arrive through `SIGWINCH`. Nothing is polled: the wait ends on
    /// input or a wake, with a timeout only while a lone ESC is pending.
    ///
    /// A program that asked the terminal for alternate keys and matches releases to presses uses
    /// [`Self::wait_item`]: a key is named by what it types, so `2` pressed, then Shift, is
    /// released as `@`, and only the alternates say that both are one key.
    /// # Errors
    /// Returns read/poll/ioctl/budget errors; no bytes are silently truncated.
    pub fn wait(&mut self) -> io::Result<Option<RawInputPacket>> {
        Ok(self.wait_item()?.map(|item| item.packet))
    }

    /// [`Self::wait`], with the alternates of a key.
    /// # Errors
    /// Returns what [`Self::wait`] does.
    pub fn wait_item(&mut self) -> io::Result<Option<RawInputItem>> {
        Ok(self.wait_packet()?.map(|packet| RawInputItem {
            packet,
            alternates: std::mem::take(&mut self.decoder.alternates),
        }))
    }

    fn wait_packet(&mut self) -> io::Result<Option<RawInputPacket>> {
        use std::os::fd::AsRawFd;
        if self.size.is_none()
            && let Some(resize) = self.resized()?
        {
            return Ok(Some(resize));
        }
        loop {
            let now = Instant::now();
            if let Some(packet) = self.decoder.next(now)? {
                return Ok(Some(packet));
            }
            let timeout = self.decoder.deadline(now).map_or(-1, |deadline| {
                // Round up: waking early would only wait again.
                let micros = deadline.saturating_duration_since(now).as_micros();
                i32::try_from(micros.div_ceil(1000)).unwrap_or(i32::MAX)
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
                    continue;
                }
                return Err(error);
            }
            if fds[0].revents != 0 && self.read_available(Instant::now())? {
                continue;
            }
            if fds[1].revents != 0 {
                self.wake.drain();
                return self.resized();
            }
        }
    }

    /// Feed whatever the tty has; `false` when nothing was there.
    fn read_available(&mut self, now: Instant) -> io::Result<bool> {
        let mut bytes = bmux_wipe::WipeOnDrop::new([0u8; 4096]);
        match self.file.read(&mut bytes[..]) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "terminal closed",
            )),
            Ok(count) => {
                self.decoder.feed(&bytes[..count], now)?;
                Ok(true)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// A resize packet when the tty's size differs from the last reported.
    fn resized(&mut self) -> io::Result<Option<RawInputPacket>> {
        use std::os::fd::AsRawFd;
        let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: live descriptor and correctly sized output storage.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful ioctl initialized winsize.
        let size = unsafe { size.assume_init() };
        let size = Size::new(size.ws_col, size.ws_row);
        Ok((self.size.replace(size) != Some(size))
            .then_some(RawInputPacket::Event(Event::Resize(size))))
    }
    /// Wipe buffered decoded input and flush pending raw tty input at an admission barrier.
    /// The caller must serialize this with reads and fence all application-pending events.
    /// # Errors
    /// Returns a terminal flush failure, leaving the caller responsible for quarantine.
    pub fn drain_and_reset(&mut self) -> io::Result<()> {
        use bmux_wipe::Wipe;
        use std::os::fd::AsRawFd;
        self.decoder.pending.wipe();
        self.decoder = Decoder::new(self.decoder.escape_wait);
        // SAFETY: the descriptor is live and exclusively owned by this reader.
        if unsafe { libc::tcflush(self.file.as_raw_fd(), libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Read or decode at most one bounded packet. Caller must retry after ESC deadline.
    /// # Errors
    /// Returns read/ioctl/budget errors; no bytes are silently truncated.
    pub fn read_ready(&mut self, now: Instant) -> io::Result<Option<RawInputPacket>> {
        if let Some(packet) = self.decoder.next(now)? {
            return Ok(Some(packet));
        }
        if self.read_available(now)? {
            return self.decoder.next(now);
        }
        self.resized()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn encoded_escape_survives_fragmentation_and_attach_conversion() {
        use bmux_terminal::event::{Event as CEvent, KeyCode as CCode, KeyEventKind as Kind};
        let now = Instant::now();
        for (sequence, expected) in [
            (b"\x1b[27u".as_slice(), Kind::Press),
            (b"\x1b[27;1u".as_slice(), Kind::Press),
            (b"\x1b[27;1:1u".as_slice(), Kind::Press),
            (b"\x1b[27;1:2u".as_slice(), Kind::Repeat),
            (b"\x1b[27;1:3u".as_slice(), Kind::Release),
        ] {
            for split in 1..sequence.len() {
                let mut decoder = Decoder::default();
                decoder.feed(&sequence[..split], now).unwrap();
                assert!(decoder.next(now).unwrap().is_none());
                decoder.feed(&sequence[split..], now).unwrap();
                let packet = decoder.next(now).unwrap().unwrap();
                let Some(CEvent::Key(key)) = packet.clone().into_terminal_event() else {
                    panic!("encoded Escape lost at split {split}: {sequence:?}");
                };
                assert_eq!(key.code, CCode::Esc);
                assert_eq!(key.kind, expected);
                assert!(key.modifiers.is_empty());
                assert_eq!(
                    packet.into_event(),
                    (expected != Kind::Release)
                        .then_some(Event::Key(KeyStroke::simple(KeyCode::Escape)))
                );
                assert!(decoder.next(now).unwrap().is_none());
            }
        }
    }

    #[test]
    fn unknown_csi_frames_remain_opaque_and_do_not_synthesize_escape() {
        let now = Instant::now();
        for sequence in [
            b"\x1b[999z".as_slice(),
            b"\x1b[?1;2c".as_slice(),
            b"\x1b[27;1:4u".as_slice(),
        ] {
            for split in 1..sequence.len() {
                let mut decoder = Decoder::default();
                decoder.feed(&sequence[..split], now).unwrap();
                assert!(decoder.next(now).unwrap().is_none());
                decoder.feed(&sequence[split..], now).unwrap();
                decoder.feed(b"q", now).unwrap();
                let packet = decoder.next(now).unwrap().unwrap();
                assert_eq!(packet, RawInputPacket::Opaque(sequence.to_vec()));
                assert!(packet.into_terminal_event().is_none());
                assert_eq!(
                    decoder.next(now).unwrap(),
                    Some(RawInputPacket::Event(Event::Key(KeyStroke::simple(
                        KeyCode::Char('q')
                    ))))
                );
                assert!(decoder.next(now).unwrap().is_none());
            }
        }
    }

    #[test]
    fn fragmented_key_kinds_survive_attach_and_filter_tui_actions() {
        use bmux_terminal::event::{Event as CEvent, KeyEventKind as CKind};
        let now = Instant::now();
        for (code, final_byte) in [("97", 'u'), ("1", 'A'), ("3", '~')] {
            for (suffix, expected) in [
                (":1", CKind::Press),
                (":2", CKind::Repeat),
                (":3", CKind::Release),
            ] {
                let sequence = format!("\x1b[{code};5{suffix}{final_byte}");
                for split in 1..sequence.len() {
                    let mut decoder = Decoder::default();
                    decoder.feed(&sequence.as_bytes()[..split], now).unwrap();
                    assert!(decoder.next(now).unwrap().is_none());
                    decoder.feed(&sequence.as_bytes()[split..], now).unwrap();
                    let packet = decoder.next(now).unwrap().unwrap();
                    let Some(CEvent::Key(key)) = packet.clone().into_terminal_event() else {
                        panic!("missing key");
                    };
                    assert_eq!(key.kind, expected);
                    assert!(
                        key.modifiers
                            .contains(bmux_terminal::event::KeyModifiers::CONTROL)
                    );
                    assert_eq!(packet.into_event().is_some(), expected != CKind::Release);
                    assert!(decoder.next(now).unwrap().is_none());
                }
            }
        }
        for (sequence, count) in [
            (b"\x1b[97;1:1u\x1b[97;1:3u".as_slice(), 1),
            (
                b"\x1b[97;1:1u\x1b[97;1:2u\x1b[97;1:2u\x1b[97;1:3u".as_slice(),
                3,
            ),
        ] {
            let mut decoder = Decoder::default();
            decoder.feed(sequence, now).unwrap();
            let mut typed = 0;
            while let Some(packet) = decoder.next(now).unwrap() {
                if let Some(CEvent::Key(key)) = packet.into_terminal_event()
                    && key.kind != CKind::Release
                {
                    typed += 1;
                }
            }
            assert_eq!(typed, count);
        }
    }

    #[test]
    fn colon_keys_delayed_paste_and_bel_osc_regressions() {
        let now = Instant::now();
        for sequence in [b"\x1b[97;5:1u".as_slice(), b"\x1b[97:65;2u".as_slice()] {
            let mut decoder = Decoder::default();
            decoder.feed(sequence, now).unwrap();
            assert!(matches!(
                decoder.next(now).unwrap(),
                Some(RawInputPacket::Event(Event::Key(_)))
            ));
        }
        let mut decoder = Decoder::default();
        decoder.feed(b"\x1b[20", now).unwrap();
        assert!(
            decoder
                .next(now + Duration::from_secs(1))
                .unwrap()
                .is_none()
        );
        decoder
            .feed(b"0~hello\x1b[201~", now + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            decoder.next(now + Duration::from_secs(1)).unwrap(),
            Some(RawInputPacket::Event(Event::Paste("hello".into())))
        );
        let mut decoder = Decoder::default();
        let mut bytes = b"\x1b]".to_vec();
        bytes.extend(vec![b'x'; MAX_FRAME]);
        bytes.push(7);
        decoder.feed(&bytes, now).unwrap();
        assert!(decoder.next(now).is_err());
    }

    #[test]
    fn modified_keys_utf8_alt_and_fragment_boundaries() {
        let now = Instant::now();
        let cases: &[&[u8]] = &[b"\x1b[97;5u", b"\x1b[1;2A", "\u{1b}é".as_bytes()];
        for sequence in cases {
            for split in 1..sequence.len() {
                let mut decoder = Decoder::default();
                decoder.feed(&sequence[..split], now).unwrap();
                assert!(
                    decoder.next(now).unwrap().is_none(),
                    "premature key at split {split}"
                );
                decoder.feed(&sequence[split..], now).unwrap();
                assert!(matches!(
                    decoder.next(now).unwrap(),
                    Some(RawInputPacket::Event(Event::Key(_)))
                ));
                assert!(decoder.next(now).unwrap().is_none());
            }
        }
    }

    /// Shifted letters arrive in typed notation (`J` + Shift) from every
    /// encoding a terminal may send, and still forward as the same bytes.
    #[test]
    fn shifted_letters_arrive_in_typed_notation() {
        use bmux_keyboard::Modifiers;
        let mods = |ctrl, alt, shift| Modifiers {
            ctrl,
            alt,
            shift,
            ..Modifiers::NONE
        };
        let now = Instant::now();
        let cases: &[(&[u8], KeyCode, Modifiers)] = &[
            // Legacy uppercase byte.
            (b"J", KeyCode::Char('J'), mods(false, false, true)),
            // Unshifted letters are unchanged.
            (b"j", KeyCode::Char('j'), Modifiers::NONE),
            // Kitty reports the unshifted key with the Shift bit...
            (b"\x1b[106;2u", KeyCode::Char('J'), mods(false, false, true)),
            // ...optionally with the shifted key as an alternate.
            (
                b"\x1b[106:74;2u",
                KeyCode::Char('J'),
                mods(false, false, true),
            ),
            // Alt+Shift+R: ESC prefix before the uppercase byte.
            (b"\x1bR", KeyCode::Char('R'), mods(false, true, true)),
            // Ctrl+Shift+letter through CSI-u keeps both modifiers and types `K`.
            (b"\x1b[107;6u", KeyCode::Char('K'), mods(true, false, true)),
            // Legacy terminals cannot report Shift with Ctrl: Ctrl+Shift+K sends
            // the same 0x0b as Ctrl+K, so it arrives as Ctrl+`k`.
            (b"\x0b", KeyCode::Char('k'), mods(true, false, false)),
        ];
        for (bytes, key, modifiers) in cases {
            let mut decoder = Decoder::default();
            decoder.feed(bytes, now).unwrap();
            let stroke = KeyStroke::with_modifiers(*key, *modifiers);
            let packet = decoder.next(now).unwrap();
            assert_eq!(
                packet,
                Some(RawInputPacket::Event(Event::Key(stroke))),
                "{bytes:?}"
            );
            assert!(decoder.next(now).unwrap().is_none());
            // Forwarding to a pane sends what binding notation sent before.
            for enhanced in [false, true] {
                assert_eq!(
                    bmux_keyboard::encode::encode_key(&stroke, enhanced),
                    bmux_keyboard::encode::encode_key(&stroke.binding(), enhanced),
                    "{bytes:?}"
                );
            }
            // The attach conversion agrees with bmux_terminal's own notation.
            let Some(bmux_terminal::event::Event::Key(converted)) =
                packet.unwrap().into_terminal_event()
            else {
                panic!("{bytes:?} did not convert to a terminal key");
            };
            assert_eq!(
                bmux_terminal::keyboard::key_event_to_stroke(&converted),
                Some(stroke.binding()),
                "{bytes:?}"
            );
        }
        // Repeats and releases keep the notation too.
        let mut decoder = Decoder::default();
        decoder.feed(b"\x1b[106;2:2u", now).unwrap();
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Key {
                stroke: KeyStroke::with_modifiers(KeyCode::Char('J'), mods(false, false, true)),
                kind: bmux_keyboard::csi_u::KeyEventKind::Repeat,
            })
        );
    }

    #[test]
    fn oversized_terminated_control_frame_fails_closed() {
        let now = Instant::now();
        let mut decoder = Decoder::default();
        let mut bytes = b"\x1b_".to_vec();
        bytes.extend(vec![b'x'; MAX_FRAME]);
        bytes.extend_from_slice(b"\x1b\\");
        decoder.feed(&bytes, now).unwrap();
        assert!(decoder.next(now).is_err());
        assert!(decoder.next(now).is_err());
    }

    fn assert_pty_key_kinds(master: &mut std::fs::File, reader: &mut RawInput) {
        use bmux_terminal::event::{Event as CEvent, KeyCode as CCode, KeyEventKind as Kind};
        use std::io::Write;
        master
            .write_all(b"\x1b[97;1:1u\x1b[97;1:2u\x1b[97;1:3u")
            .unwrap();
        let mut kinds = Vec::new();
        bmux_test_support::wait::until("three key events", || {
            if let Some(packet) = reader.read_ready(Instant::now()).unwrap()
                && let Some(CEvent::Key(key)) = packet.into_terminal_event()
            {
                assert_eq!(key.code, CCode::Char('a'));
                kinds.push(key.kind);
            }
            kinds.len() == 3
        });
        assert_eq!(kinds, vec![Kind::Press, Kind::Repeat, Kind::Release]);
    }

    /// Raw input has one process-wide owner: pty tests take turns.
    static PTY_OWNER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A raw-mode pty: its master and a reader owning its nonblocking slave.
    fn raw_pty() -> (std::fs::File, RawInput) {
        use std::os::fd::{AsRawFd, FromRawFd};
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: valid descriptor outputs with optional arguments omitted.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &raw mut master,
                    &raw mut slave,
                    std::ptr::null_mut(),
                    // `*mut` coerces where Linux declares `*const`.
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // SAFETY: successful openpty yields distinct owned file descriptors.
        let master = unsafe { std::fs::File::from_raw_fd(master) };
        // SAFETY: owned slave descriptor from openpty.
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let mut attrs = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: output points to correctly sized termios.
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), attrs.as_mut_ptr()) },
            0
        );
        // SAFETY: tcgetattr succeeded.
        let mut attrs = unsafe { attrs.assume_init() };
        // SAFETY: initialized local termios; live exclusive test tty.
        unsafe {
            libc::cfmakeraw(&raw mut attrs);
            assert_eq!(
                libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw const attrs),
                0
            );
        }
        // SAFETY: exclusively owned tty descriptor.
        assert_eq!(
            unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        (master, RawInput::from_owned_tty(slave).unwrap())
    }

    fn set_pty_size(master: &std::fs::File, cols: u16, rows: u16) {
        use std::os::fd::AsRawFd;
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: correctly sized initialized winsize and live master descriptor.
        assert_eq!(
            unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) },
            0
        );
    }

    #[test]
    fn waits_reassemble_split_sequences_and_wake_on_events_only() {
        use std::io::Write;
        let _owner = PTY_OWNER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut master, mut reader) = raw_pty();
        set_pty_size(&master, 80, 24);
        assert_eq!(
            reader.wait().unwrap(),
            Some(RawInputPacket::Event(Event::Resize(Size::new(80, 24)))),
            "the first wait reports the size"
        );

        // A mouse report flushed in two writes is one event, never Esc
        // followed by typed text. The decoder reads at one fixed instant, so
        // the Escape window cannot pass between the writes however late the
        // second one comes.
        let at = Instant::now();
        master.write_all(b"\x1b").unwrap();
        bmux_test_support::wait::until("the decoder to hold the lone ESC", || {
            assert_eq!(reader.read_ready(at).unwrap(), None);
            reader.decoder.deadline(at).is_some()
        });
        master.write_all(b"[<67;115;17M").unwrap();
        let mut packet = None;
        bmux_test_support::wait::until("the completed mouse report", || {
            packet = reader.read_ready(at).unwrap();
            packet.is_some()
        });
        assert!(
            matches!(packet, Some(RawInputPacket::Event(Event::Mouse(mouse))) if mouse.position == Point::new(114, 16)),
            "{packet:?}"
        );

        // A lone ESC resolves to Escape once its window passes, with no
        // further input.
        master.write_all(b"\x1b").unwrap();
        let started = Instant::now();
        assert!(matches!(
            reader.wait().unwrap(),
            Some(RawInputPacket::Event(Event::Key(key))) if key.key == KeyCode::Escape
        ));
        assert!(started.elapsed() >= ESC_WAIT);

        // A waker interrupts a wait blocked with nothing to read.
        let waker = reader.waker();
        let wake = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            waker.wake();
        });
        assert_eq!(reader.wait().unwrap(), None);
        wake.join().unwrap();

        // SIGWINCH reports the new size.
        set_pty_size(&master, 100, 30);
        // SAFETY: raising a signal whose handler is registered by the reader.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        assert_eq!(
            reader.wait().unwrap(),
            Some(RawInputPacket::Event(Event::Resize(Size::new(100, 30))))
        );
    }

    #[test]
    fn real_pty_fragmented_packets_resize_and_flags() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let _owner = PTY_OWNER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut master, mut reader) = raw_pty();
        assert!(RawOwnership::acquire().is_err());
        assert!(super::super::read_event().is_err());
        master.write_all(b"\x1b_Gi=42;O").unwrap();
        for _ in 0..10 {
            assert!(!matches!(
                reader.read_ready(Instant::now()).unwrap(),
                Some(RawInputPacket::Opaque(_))
            ));
        }
        master.write_all(b"K\x1b\\q").unwrap();
        let mut packets = Vec::new();
        bmux_test_support::wait::until("the opaque packet and the key", || {
            if let Some(packet) = reader.read_ready(Instant::now()).unwrap()
                && !matches!(packet, RawInputPacket::Event(Event::Resize(_)))
            {
                packets.push(packet);
            }
            packets.len() == 2
        });
        assert_eq!(
            packets[0],
            RawInputPacket::Opaque(b"\x1b_Gi=42;OK\x1b\\".to_vec())
        );
        assert!(
            matches!(&packets[1], RawInputPacket::Event(Event::Key(key)) if key.key == KeyCode::Char('q'))
        );
        // Incomplete decoded paste and kernel-pending bytes are both erased by a
        // real PTY barrier. The first fresh key is not appended to either canary.
        master
            .write_all(b"\x1b[200~decoded-private-canary")
            .unwrap();
        for _ in 0..10 {
            let _ = reader.read_ready(Instant::now()).unwrap();
        }
        master.write_all(b"kernel-private-canary").unwrap();
        reader.drain_and_reset().unwrap();
        assert_eq!(reader.decoder.pending, [] as [u8; 0]);
        master.write_all(b"z").unwrap();
        bmux_test_support::wait::until("the fresh key", || {
            if let Some(RawInputPacket::Event(Event::Key(key))) =
                reader.read_ready(Instant::now()).unwrap()
            {
                assert_eq!(key.key, KeyCode::Char('z'));
                return true;
            }
            false
        });
        assert_pty_key_kinds(&mut master, &mut reader);
        let size = libc::winsize {
            ws_row: 41,
            ws_col: 93,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: correctly sized initialized winsize and live master descriptor.
        assert_eq!(
            unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) },
            0
        );
        assert_eq!(
            reader.read_ready(Instant::now()).unwrap(),
            Some(RawInputPacket::Event(Event::Resize(Size::new(93, 41))))
        );
    }

    /// A paste larger than the buffer of keys arrives whole however its reads fall, and the
    /// keys after it are keys; only one without an end is refused, at the budget of a paste.
    #[test]
    fn a_large_paste_is_one_event() {
        let now = Instant::now();
        let text: String = ('a'..='z').cycle().take(200 * 1024).collect();
        let input = [PASTE_START, text.as_bytes(), PASTE_END, b"x"].concat();
        for read in [4096, 4099, 1021] {
            let mut decoder = Decoder::default();
            let mut packets = Vec::new();
            for bytes in input.chunks(read) {
                decoder.feed(bytes, now).unwrap();
                while let Some(packet) = decoder.next(now).unwrap() {
                    packets.push(packet);
                }
            }
            assert!(
                packets
                    == [
                        RawInputPacket::Event(Event::Paste(text.clone())),
                        RawInputPacket::Event(Event::Key(KeyStroke::simple(KeyCode::Char('x')))),
                    ],
                "reads of {read} bytes"
            );
            assert!(decoder.pending.capacity() < 2 * MAX_PENDING);
        }
        let mut decoder = Decoder::default();
        decoder.feed(PASTE_START, now).unwrap();
        let endless = vec![b'a'; MAX_PENDING];
        let mut taken = PASTE_START.len();
        while decoder.feed(&endless, now).is_ok() {
            taken += endless.len();
            assert!(decoder.next(now).unwrap().is_none());
        }
        assert!((MAX_PASTE - MAX_PENDING..=MAX_PASTE).contains(&taken));
        assert!(decoder.next(now).is_err());
    }

    #[test]
    fn unicode_control_mouse_focus_and_budgets() {
        let now = Instant::now();
        let mut decoder = Decoder::default();
        decoder
            .feed("é\u{1}\u{1b}[<65;4;3M\u{1b}[I".as_bytes(), now)
            .unwrap();
        assert!(
            matches!(decoder.next(now).unwrap(), Some(RawInputPacket::Event(Event::Key(key))) if key.key == KeyCode::Char('é'))
        );
        assert!(
            matches!(decoder.next(now).unwrap(), Some(RawInputPacket::Event(Event::Key(key))) if key.modifiers.ctrl)
        );
        assert!(
            matches!(decoder.next(now).unwrap(), Some(RawInputPacket::Event(Event::Mouse(event))) if event.kind == MouseEventKind::ScrollDown && event.position == Point::new(3, 2))
        );
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Event(Event::Focus(FocusEvent::Gained)))
        );
        let mut decoder = Decoder::default();
        assert!(decoder.feed(&vec![0; MAX_PENDING + 1], now).is_err());
        assert!(decoder.feed(b"q", now).is_err());
        assert!(decoder.next(now).is_err());
    }

    #[test]
    fn osc_earliest_terminator_preserves_following_ack_at_every_split() {
        let now = Instant::now();
        let osc = b"\x1b]0;title\x07";
        let ack = b"\x1b_Gi=42;OK\x1b\\";
        let wire = [osc.as_slice(), ack.as_slice()].concat();
        for split in 0..=wire.len() {
            let mut decoder = Decoder::default();
            let mut packets = Vec::new();
            for part in [&wire[..split], &wire[split..]] {
                decoder.feed(part, now).unwrap();
                while let Some(packet) = decoder.next(now).unwrap() {
                    packets.push(packet);
                }
            }
            assert_eq!(
                packets,
                vec![
                    RawInputPacket::Opaque(osc.to_vec()),
                    RawInputPacket::Opaque(ack.to_vec())
                ],
                "split {split}"
            );
        }
        let mut decoder = Decoder::default();
        let apc = b"\x1b_Gi=42;O\x07K\x1b\\";
        decoder.feed(apc, now).unwrap();
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Opaque(apc.to_vec()))
        );
    }

    #[test]
    fn fragmented_apc_and_key_are_lossless() {
        let now = Instant::now();
        let mut decoder = Decoder::default();
        decoder.feed(b"\x1b_Gi=7;O", now).unwrap();
        assert!(decoder.next(now).unwrap().is_none());
        decoder.feed(b"K\x1b\\q", now).unwrap();
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Opaque(b"\x1b_Gi=7;OK\x1b\\".to_vec()))
        );
        assert!(
            matches!(decoder.next(now).unwrap(), Some(RawInputPacket::Event(Event::Key(key))) if key.key == bmux_keyboard::KeyCode::Char('q'))
        );
    }

    #[test]
    fn paste_shields_escapes_and_escape_has_deadline() {
        let now = Instant::now();
        let mut decoder = Decoder::default();
        decoder
            .feed(b"\x1b[200~hello\x1b_Gfake\x1b\\\x1b[201~\x1b", now)
            .unwrap();
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Event(Event::Paste(
                "hello\x1b_Gfake\x1b\\".into()
            )))
        );
        assert!(decoder.next(now).unwrap().is_none());
        assert!(
            matches!(decoder.next(now + Duration::from_millis(40)).unwrap(), Some(RawInputPacket::Event(Event::Key(key))) if key.key == bmux_keyboard::KeyCode::Escape)
        );
    }

    #[test]
    fn invalid_utf8_and_unknown_sequences_are_opaque_not_dropped() {
        let now = Instant::now();
        let mut decoder = Decoder::default();
        decoder.feed(b"\xff\x1b[999z", now).unwrap();
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Opaque(vec![255]))
        );
        assert_eq!(
            decoder.next(now).unwrap(),
            Some(RawInputPacket::Opaque(b"\x1b[999z".to_vec()))
        );
    }
}
