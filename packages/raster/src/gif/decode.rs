//! GIF decoding: a byte-driven state machine over the input, frames expanded to RGBA8.
//!
//! The input is fed to the state machine in 8 KiB windows, the way a buffered
//! reader presents a file. Window boundaries split image data sub-blocks into
//! separate decode calls, which decides where the LZW decoder stops reading
//! trailing codes; keeping them makes acceptance independent of how a caller
//! holds the bytes.

use super::lzw::{self, Status};
use super::{Disposal, Error, FrameInfo};

/// Bytes the state machine sees at once.
const WINDOW: usize = 8 * 1024;
/// GIF palettes are RGB.
const PALETTE_CHANNELS: usize = 3;
/// Decoded frames are RGBA8.
const CHANNELS: usize = 4;

const IMAGE: u8 = 0x2c;
const EXTENSION: u8 = 0x21;
const TRAILER: u8 = 0x3b;

/// The extensions a GIF may contain; any other label is an error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Extension {
    Text,
    Control,
    Comment,
    Application,
}

impl Extension {
    const fn from_label(label: u8) -> Option<Self> {
        match label {
            0x01 => Some(Self::Text),
            0xf9 => Some(Self::Control),
            0xfe => Some(Self::Comment),
            0xff => Some(Self::Application),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum State {
    Magic,
    ScreenDescriptor,
    ImageBlockStart,
    GlobalPalette(usize),
    BlockStart(u8),
    BlockEnd,
    ExtensionBlockStart,
    ExtensionDataSubBlockStart(usize),
    ExtensionDataSubBlock(usize),
    ExtensionBlockEnd,
    LocalPalette(usize),
    LzwInit(u8),
    DecodeSubBlock(usize),
    FrameDecoded,
    Trailer,
}

/// What a step of the state machine produced.
enum Event {
    Nothing,
    GlobalPalette,
    HeaderEnd,
    BlockStart,
    TrailerStart,
    SubBlock {
        extension: Option<Extension>,
        is_last: bool,
    },
    FrameMetadata,
    BytesDecoded(usize),
    DataEnd,
}

/// Where decoded palette indices go.
enum Output<'a> {
    Slice(&'a mut [u8]),
    Discard,
}

/// A frame being described by the stream: its control extension, then its descriptor.
#[derive(Clone)]
struct PendingFrame {
    info: FrameInfo,
    palette: Option<Vec<u8>>,
}

impl Default for PendingFrame {
    fn default() -> Self {
        Self {
            info: FrameInfo {
                left: 0,
                top: 0,
                width: 0,
                height: 0,
                delay: 0,
                dispose: Disposal::Keep,
                transparent: None,
                interlaced: false,
                needs_user_input: false,
            },
            palette: None,
        }
    }
}

struct Stream {
    state: State,
    /// Bytes of a fixed-size field that straddles a window boundary.
    partial: [u8; 9],
    partial_len: usize,
    lzw: Option<lzw::Decoder>,
    width: u16,
    height: u16,
    global_palette: Vec<u8>,
    extension: Option<Extension>,
    /// The current extension sub-block (at most 255 bytes).
    sub_block: Vec<u8>,
    current: Option<PendingFrame>,
    header_end_reached: bool,
}

impl Stream {
    fn new() -> Self {
        Self {
            state: State::Magic,
            partial: [0; 9],
            partial_len: 0,
            lzw: None,
            width: 0,
            height: 0,
            global_palette: Vec::new(),
            extension: None,
            sub_block: Vec::with_capacity(256),
            current: None,
            header_end_reached: false,
        }
    }

    /// Run the state machine over `window` until it produces an event or runs out.
    fn update(&mut self, mut window: &[u8], out: &mut Output<'_>) -> Result<(usize, Event), Error> {
        let len = window.len();
        while !window.is_empty() {
            let (consumed, event) = self.step(window, out)?;
            window = window.get(consumed..).unwrap_or_default();
            if !matches!(event, Event::Nothing) {
                return Ok((len - window.len(), event));
            }
        }
        Ok((len - window.len(), Event::Nothing))
    }

    /// Gather `required` bytes, possibly over several windows. Returns the bytes
    /// consumed and the field once complete.
    fn field<'a>(
        partial: &'a mut [u8; 9],
        partial_len: &mut usize,
        window: &'a [u8],
        required: usize,
    ) -> (usize, Option<&'a [u8]>) {
        if window.len() >= required && *partial_len == 0 {
            return (required, Some(&window[..required]));
        }
        let has = *partial_len;
        let take = window.len().min(required - has);
        partial[has..has + take].copy_from_slice(&window[..take]);
        if has + take < required {
            *partial_len = has + take;
            return (take, None);
        }
        *partial_len = 0;
        (take, Some(&partial[..required]))
    }

    fn goto(&mut self, consumed: usize, state: State, event: Event) -> (usize, Event) {
        self.state = state;
        (consumed, event)
    }

    #[allow(clippy::too_many_lines)] // One arm per state of the GIF grammar.
    fn step(&mut self, window: &[u8], out: &mut Output<'_>) -> Result<(usize, Event), Error> {
        let b = *window.first().ok_or(Error::UnexpectedEof)?;
        Ok(match self.state {
            State::Magic => {
                let (consumed, field) =
                    Self::field(&mut self.partial, &mut self.partial_len, window, 6);
                let Some(magic) = field else {
                    return Ok((consumed, Event::Nothing));
                };
                if magic != b"GIF87a" && magic != b"GIF89a" {
                    return Err(Error::Format("malformed GIF header"));
                }
                self.goto(consumed, State::ScreenDescriptor, Event::Nothing)
            }
            State::ScreenDescriptor => {
                let (consumed, field) =
                    Self::field(&mut self.partial, &mut self.partial_len, window, 7);
                let Some(desc) = field else {
                    return Ok((consumed, Event::Nothing));
                };
                self.width = u16::from_le_bytes([desc[0], desc[1]]);
                self.height = u16::from_le_bytes([desc[2], desc[3]]);
                let flags = desc[4];
                let table_size = if flags & 0x80 == 0 {
                    0
                } else {
                    PALETTE_CHANNELS << ((flags & 0b111) + 1)
                };
                self.global_palette.clear();
                self.global_palette.reserve_exact(table_size);
                self.goto(consumed, State::GlobalPalette(table_size), Event::Nothing)
            }
            State::ImageBlockStart => {
                let (consumed, field) =
                    Self::field(&mut self.partial, &mut self.partial_len, window, 9);
                let Some(header) = field else {
                    return Ok((consumed, Event::Nothing));
                };
                let frame = self.current.as_mut().ok_or(Error::Format("bad state"))?;
                frame.info.left = u16::from_le_bytes([header[0], header[1]]);
                frame.info.top = u16::from_le_bytes([header[2], header[3]]);
                frame.info.width = u16::from_le_bytes([header[4], header[5]]);
                frame.info.height = u16::from_le_bytes([header[6], header[7]]);
                let flags = header[8];
                frame.info.interlaced = flags & 0b0100_0000 != 0;
                let palette_len = if flags & 0b1000_0000 == 0 {
                    0
                } else {
                    let len = PALETTE_CHANNELS << ((flags & 0b111) + 1);
                    frame
                        .palette
                        .get_or_insert_with(Vec::new)
                        .reserve_exact(len);
                    len
                };
                self.goto(consumed, State::LocalPalette(palette_len), Event::Nothing)
            }
            State::GlobalPalette(left) => {
                if left > 0 {
                    let n = left.min(window.len());
                    self.global_palette.extend_from_slice(&window[..n]);
                    self.goto(n, State::GlobalPalette(left - n), Event::Nothing)
                } else {
                    self.goto(1, State::BlockStart(b), Event::GlobalPalette)
                }
            }
            State::BlockStart(kind) => {
                if !self.header_end_reached && kind != EXTENSION {
                    self.header_end_reached = true;
                    return Ok((0, Event::HeaderEnd));
                }
                match kind {
                    IMAGE => {
                        self.current.get_or_insert_with(PendingFrame::default);
                        self.goto(0, State::ImageBlockStart, Event::BlockStart)
                    }
                    EXTENSION => {
                        self.extension = Extension::from_label(b);
                        if self.extension.is_none() {
                            return Err(Error::Format("unknown extension block encountered"));
                        }
                        self.goto(1, State::ExtensionBlockStart, Event::Nothing)
                    }
                    TRAILER => self.goto(1, State::Trailer, Event::TrailerStart),
                    _ => return Err(Error::Format("unknown block type encountered")),
                }
            }
            State::ExtensionBlockStart => self.goto(
                1,
                State::ExtensionDataSubBlockStart(usize::from(b)),
                Event::BlockStart,
            ),
            State::ExtensionBlockEnd => {
                self.sub_block.clear();
                self.goto(0, State::BlockEnd, Event::Nothing)
            }
            State::BlockEnd => {
                if b == TRAILER {
                    // The trailer has no data of its own for BlockStart to read.
                    self.goto(0, State::BlockStart(b), Event::Nothing)
                } else {
                    self.goto(1, State::BlockStart(b), Event::Nothing)
                }
            }
            State::ExtensionDataSubBlockStart(len) => {
                self.sub_block.clear();
                if len == 0 {
                    // A zero-length sub-block terminates the extension.
                    if self.extension == Some(Extension::Control) {
                        self.read_control_extension()?;
                    }
                    let extension = self.extension;
                    self.goto(
                        0,
                        State::ExtensionBlockEnd,
                        Event::SubBlock {
                            extension,
                            is_last: true,
                        },
                    )
                } else {
                    self.goto(0, State::ExtensionDataSubBlock(len), Event::Nothing)
                }
            }
            State::ExtensionDataSubBlock(left) => {
                let extension = self.extension;
                if left > 0 {
                    let n = left.min(window.len());
                    self.sub_block.extend_from_slice(&window[..n]);
                    self.goto(n, State::ExtensionDataSubBlock(left - n), Event::Nothing)
                } else if b == 0 {
                    if extension == Some(Extension::Control) {
                        self.read_control_extension()?;
                    }
                    self.goto(
                        1,
                        State::ExtensionBlockEnd,
                        Event::SubBlock {
                            extension,
                            is_last: true,
                        },
                    )
                } else {
                    self.goto(
                        1,
                        State::ExtensionDataSubBlockStart(usize::from(b)),
                        Event::SubBlock {
                            extension,
                            is_last: false,
                        },
                    )
                }
            }
            State::LocalPalette(left) => {
                if left > 0 {
                    let n = left.min(window.len());
                    let frame = self.current.as_mut().ok_or(Error::Format("bad state"))?;
                    if let Some(palette) = frame.palette.as_mut() {
                        palette.extend_from_slice(&window[..n]);
                    }
                    self.goto(n, State::LocalPalette(left - n), Event::Nothing)
                } else {
                    self.goto(1, State::LzwInit(b), Event::Nothing)
                }
            }
            State::LzwInit(min_size) => {
                if !(1..=11).contains(&min_size) {
                    return Err(Error::Format("invalid minimal code size"));
                }
                // The decoder (and its table) is reused while the code size repeats.
                match self.lzw.as_mut() {
                    Some(decoder) if decoder.min_size() == min_size => decoder.reset(),
                    _ => self.lzw = Some(lzw::Decoder::new(min_size)),
                }
                self.goto(
                    1,
                    State::DecodeSubBlock(usize::from(b)),
                    Event::FrameMetadata,
                )
            }
            State::DecodeSubBlock(left) => self.decode_sub_block(left, window, b, out)?,
            State::FrameDecoded => {
                self.current = None;
                self.goto(1, State::BlockEnd, Event::DataEnd)
            }
            // Unreachable: the trailer ends decoding before another window is read.
            State::Trailer => (window.len(), Event::Nothing),
        })
    }

    fn decode_sub_block(
        &mut self,
        left: usize,
        window: &[u8],
        b: u8,
        out: &mut Output<'_>,
    ) -> Result<(usize, Event), Error> {
        let lzw = self.lzw.as_mut().ok_or(Error::Format("bad state"))?;
        if left > 0 {
            let n = left.min(window.len());
            let target = match out {
                Output::Slice(target) if !lzw.has_ended() => target,
                _ => return Ok(self.goto(n, State::DecodeSubBlock(left - n), Event::Nothing)),
            };
            let step = lzw.decode(&window[..n], target);
            let status = step.status.map_err(|_| Error::InvalidCode)?;
            // A step that cannot progress skips the rest of the sub-block.
            let consumed = if status == Status::NoProgress {
                n
            } else {
                step.consumed_in
            };
            let event = if step.consumed_out > 0 {
                Event::BytesDecoded(step.consumed_out)
            } else {
                Event::Nothing
            };
            Ok(self.goto(consumed, State::DecodeSubBlock(left - consumed), event))
        } else if b != 0 {
            Ok(self.goto(1, State::DecodeSubBlock(usize::from(b)), Event::Nothing))
        } else {
            // The block terminator: drain what the decoder still holds.
            let step = match out {
                Output::Slice(target) => lzw.decode(&[], target),
                Output::Discard => lzw.decode(&[], &mut []),
            };
            let status = step.status.map_err(|_| Error::InvalidCode)?;
            Ok(if step.consumed_out > 0 {
                self.goto(
                    0,
                    State::DecodeSubBlock(0),
                    Event::BytesDecoded(step.consumed_out),
                )
            } else if status == Status::Ok {
                self.goto(0, State::DecodeSubBlock(0), Event::Nothing)
            } else {
                self.goto(0, State::FrameDecoded, Event::Nothing)
            })
        }
    }

    fn read_control_extension(&mut self) -> Result<(), Error> {
        let [flags, delay_low, delay_high, transparent] = self.sub_block[..] else {
            return Err(Error::Format("control extension has wrong length"));
        };
        let frame = &mut self.current.get_or_insert_with(PendingFrame::default).info;
        frame.needs_user_input = flags & 0b10 != 0;
        frame.dispose = Disposal::from_bits((flags & 0b1_1100) >> 2);
        frame.delay = u16::from_le_bytes([delay_low, delay_high]);
        frame.transparent = (flags & 1 != 0).then_some(transparent);
        Ok(())
    }
}

/// What an application extension's sub-blocks are being read as.
#[derive(Clone, Copy)]
enum Application {
    None,
    Netscape,
    Xmp,
    Icc,
    Skip,
}

/// A GIF over a byte slice, read frame by frame.
pub struct Decoder<'a> {
    bytes: &'a [u8],
    position: usize,
    at_eof: bool,
    stream: Stream,
    memory_limit: u64,
    global_palette: Option<Vec<u8>>,
    /// Palette indices of the frame being expanded.
    indices: Vec<u8>,
    current: PendingFrame,
}

impl<'a> Decoder<'a> {
    /// Read the header, the global palette and the extensions before the first frame.
    ///
    /// `memory_limit` bounds each decoded frame buffer and the XMP and ICC metadata read
    /// before the first frame; [`DEFAULT_MEMORY_LIMIT`](super::DEFAULT_MEMORY_LIMIT) is
    /// the customary bound.
    ///
    /// # Errors
    /// Returns an error for a malformed or truncated header, or metadata over the limit.
    pub fn new(bytes: &'a [u8], memory_limit: u64) -> Result<Self, Error> {
        let mut decoder = Self {
            bytes,
            position: 0,
            at_eof: false,
            stream: Stream::new(),
            memory_limit,
            global_palette: None,
            indices: Vec::new(),
            current: PendingFrame::default(),
        };
        decoder.read_header()?;
        Ok(decoder)
    }

    /// Logical screen width.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.stream.width
    }

    /// Logical screen height.
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.stream.height
    }

    fn read_header(&mut self) -> Result<(), Error> {
        let mut application = Application::None;
        let mut xmp_len = 0_u64;
        let mut icc_len = 0_u64;
        loop {
            match self.next_event(&mut Output::Discard)? {
                Some(Event::GlobalPalette) => {
                    let palette = core::mem::take(&mut self.stream.global_palette);
                    self.global_palette = (!palette.is_empty()).then_some(palette);
                }
                Some(Event::SubBlock {
                    extension: Some(Extension::Application),
                    is_last,
                }) => {
                    let data = &self.stream.sub_block;
                    application = match application {
                        Application::None => match &data[..] {
                            b"NETSCAPE2.0" => Application::Netscape,
                            // Each XMP or ICC extension is collected afresh.
                            b"XMP DataXMP" => {
                                xmp_len = 0;
                                Application::Xmp
                            }
                            b"ICCRGBG1012" => {
                                icc_len = 0;
                                Application::Icc
                            }
                            _ => Application::Skip,
                        },
                        Application::Netscape => Application::Skip,
                        Application::Xmp => {
                            // Each sub-block is kept with its length byte.
                            xmp_len = self.reserve(xmp_len, 1 + data.len())?;
                            Application::Xmp
                        }
                        Application::Icc => {
                            icc_len = self.reserve(icc_len, data.len())?;
                            Application::Icc
                        }
                        Application::Skip => Application::Skip,
                    };
                    if is_last {
                        application = Application::None;
                    }
                }
                Some(Event::HeaderEnd) => return Ok(()),
                Some(_) => {}
                None => return Err(Error::Format("file does not contain any image data")),
            }
        }
    }

    /// Account for `additional` metadata bytes on top of `held`.
    fn reserve(&self, held: u64, additional: usize) -> Result<u64, Error> {
        let total = u64::try_from(additional)
            .ok()
            .and_then(|additional| held.checked_add(additional))
            .ok_or(Error::MemoryLimit)?;
        if total > self.memory_limit {
            return Err(Error::MemoryLimit);
        }
        Ok(total)
    }

    /// Feed the state machine window by window until it reports something.
    fn next_event(&mut self, out: &mut Output<'_>) -> Result<Option<Event>, Error> {
        while !self.at_eof {
            let end = self.bytes.len().min((self.position / WINDOW + 1) * WINDOW);
            let window = self.bytes.get(self.position..end).unwrap_or_default();
            if window.is_empty() {
                return Err(Error::UnexpectedEof);
            }
            let (consumed, event) = self.stream.update(window, out)?;
            self.position += consumed;
            match event {
                Event::Nothing => {}
                Event::TrailerStart => self.at_eof = true,
                event => return Ok(Some(event)),
            }
        }
        Ok(None)
    }

    /// Decode more palette indices into `out`; zero once the frame's data ends.
    fn next_indices(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        match self.next_event(&mut Output::Slice(out))? {
            Some(Event::BytesDecoded(len)) => Ok(len),
            Some(Event::DataEnd) => Ok(0),
            _ => Err(Error::Format("unexpected data")),
        }
    }

    /// Advance to the next frame and describe it, skipping what remains of the
    /// previous frame's data. `None` after the trailer.
    ///
    /// # Errors
    /// Returns an error for malformed data or a frame with no palette.
    pub fn next_frame_info(&mut self) -> Result<Option<FrameInfo>, Error> {
        loop {
            match self.next_event(&mut Output::Discard)? {
                Some(Event::FrameMetadata) => {
                    let pending = self
                        .stream
                        .current
                        .as_mut()
                        .ok_or(Error::Format("bad state"))?;
                    self.current = PendingFrame {
                        info: pending.info,
                        palette: pending.palette.take(),
                    };
                    if self.current.palette.is_none() && self.global_palette.is_none() {
                        return Err(Error::Format("no color table available for current frame"));
                    }
                    return Ok(Some(self.current.info));
                }
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// Decode the frame described by [`Self::next_frame_info`] into `rgba`, which must
    /// hold at least `width * height * 4` bytes, deinterlacing it. Pixels whose index
    /// is beyond the palette keep what `rgba` held; transparent ones get alpha 0.
    ///
    /// # Errors
    /// Returns an error if `rgba` is too small, the data is malformed, or it ends
    /// before the frame is complete.
    pub fn read_into(&mut self, rgba: &mut [u8]) -> Result<(), Error> {
        let info = self.current.info;
        let line = usize::from(info.width) * CHANNELS;
        if info.interlaced {
            for row in interlaced_rows(info.height) {
                let line = rgba
                    .get_mut(row * line..)
                    .and_then(|rest| rest.get_mut(..line))
                    .ok_or(Error::Format("buffer too small"))?;
                if !self.fill(line)? {
                    return Err(Error::Format("image truncated"));
                }
            }
        } else {
            let len = line
                .checked_mul(usize::from(info.height))
                .ok_or(Error::Format("buffer too small"))?;
            let buffer = rgba
                .get_mut(..len)
                .ok_or(Error::Format("buffer too small"))?;
            if !self.fill(buffer)? {
                return Err(Error::Format("image truncated"));
            }
        }
        Ok(())
    }

    /// Fill `rgba` completely; `false` if the frame's data ended first.
    fn fill(&mut self, mut rgba: &mut [u8]) -> Result<bool, Error> {
        loop {
            let count = rgba.len() / CHANNELS;
            if count == 0 {
                return Err(Error::Format("odd-sized buffer"));
            }
            if self.indices.len() < count {
                self.indices.resize(count, 0);
            }
            let mut indices = core::mem::take(&mut self.indices);
            let decoded = self.next_indices(&mut indices[..count]);
            let decoded = match decoded {
                Ok(decoded) => decoded,
                Err(error) => {
                    self.indices = indices;
                    return Err(error);
                }
            };
            if decoded == 0 {
                self.indices = indices;
                return Ok(false);
            }
            let palette = self
                .current
                .palette
                .as_deref()
                .or(self.global_palette.as_deref())
                .unwrap_or_default();
            let transparent = self.current.info.transparent;
            let (pixels, rest) = rgba.split_at_mut(decoded * CHANNELS);
            for (pixel, &index) in pixels
                .as_chunks_mut::<CHANNELS>()
                .0
                .iter_mut()
                .zip(&indices[..decoded])
            {
                let at = usize::from(index) * PALETTE_CHANNELS;
                if let Some(color) = palette.get(at..at + PALETTE_CHANNELS) {
                    pixel[..3].copy_from_slice(color);
                    pixel[3] = if transparent == Some(index) { 0 } else { 0xff };
                }
            }
            self.indices = indices;
            rgba = rest;
            if rgba.is_empty() {
                return Ok(true);
            }
        }
    }

    /// Decode the next frame into its own RGBA8 buffer. `None` after the trailer.
    ///
    /// # Errors
    /// Returns an error for malformed data, or a frame buffer over the memory limit.
    pub fn next_frame(&mut self) -> Result<Option<super::Frame>, Error> {
        let Some(info) = self.next_frame_info()? else {
            return Ok(None);
        };
        let len = u64::from(info.width) * u64::from(info.height) * CHANNELS as u64;
        if len > self.memory_limit {
            return Err(Error::OutOfMemory);
        }
        let len = usize::try_from(len).map_err(|_| Error::OutOfMemory)?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(len)
            .map_err(|_| Error::OutOfMemory)?;
        rgba.resize(len, 0);
        self.read_into(&mut rgba)?;
        Ok(Some(super::Frame {
            info: FrameInfo {
                interlaced: false,
                ..info
            },
            rgba,
        }))
    }
}

/// Rows of an interlaced image in stored order: every 8th from 0, every 8th from 4,
/// every 4th from 2, then the odd rows.
fn interlaced_rows(height: u16) -> impl Iterator<Item = usize> {
    let height = usize::from(height);
    [(0, 8), (4, 8), (2, 4), (1, 2)]
        .into_iter()
        .flat_map(move |(start, step)| (start..height).step_by(step))
}
