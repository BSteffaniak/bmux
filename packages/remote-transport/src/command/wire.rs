//! Frames of the command protocol (see [`super`]).
use super::Size;
use std::io;
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Most bytes of input or output in one frame.
pub const MAX_DATA: usize = 32 * 1024;
/// Longest [`Ask`](super::Ask): the arguments and variables of a command. Unix
/// systems take few megabytes at most, many a single one.
pub const MAX_ASK: usize = 1024 * 1024;
/// Longest other JSON.
const MAX_JSON: usize = 16 * 1024;
const HEADER: usize = 5;

/// What a frame is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Ask = 1,
    Input = 2,
    InputEnd = 3,
    Stop = 4,
    Resize = 5,
    Ping = 6,
    Answer = 16,
    Credit = 17,
    Output = 18,
    Error = 19,
    End = 20,
    Pong = 21,
}

impl Kind {
    pub const ALL: [Self; 12] = [
        Self::Ask,
        Self::Input,
        Self::InputEnd,
        Self::Stop,
        Self::Resize,
        Self::Ping,
        Self::Answer,
        Self::Credit,
        Self::Output,
        Self::Error,
        Self::End,
        Self::Pong,
    ];

    fn from_wire(byte: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| *kind as u8 == byte)
    }

    /// Longest payload of a frame of this kind.
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::Ask => MAX_ASK,
            Self::Input | Self::Output | Self::Error => MAX_DATA,
            Self::InputEnd | Self::Ping | Self::Pong => 0,
            Self::Credit | Self::Resize => 4,
            Self::Stop | Self::Answer | Self::End => MAX_JSON,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub payload: Vec<u8>,
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

impl Frame {
    #[must_use]
    pub const fn new(kind: Kind, payload: Vec<u8>) -> Self {
        Self { kind, payload }
    }

    /// `value` as the JSON of a `kind` frame.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::InvalidInput`] when it is longer than the frame may be
    pub fn json(kind: Kind, value: &impl serde::Serialize) -> io::Result<Self> {
        let payload = serde_json::to_vec(value)?;
        if payload.len() > kind.limit() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the command and its variables are too long",
            ));
        }
        Ok(Self::new(kind, payload))
    }

    /// A terminal's new size.
    #[must_use]
    pub fn resize(size: Size) -> Self {
        let mut payload = size.columns.to_be_bytes().to_vec();
        payload.extend(size.rows.to_be_bytes());
        Self::new(Kind::Resize, payload)
    }

    /// The size a resize gives.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::InvalidData`] when the payload is no size
    pub fn resized(&self) -> io::Result<Size> {
        let [a, b, c, d] = *self.payload.as_slice() else {
            return Err(invalid("a size is unreadable"));
        };
        Ok(Size {
            columns: u16::from_be_bytes([a, b]),
            rows: u16::from_be_bytes([c, d]),
        })
    }

    /// A credit of `bytes` more.
    #[must_use]
    pub fn credit(bytes: usize) -> Self {
        let bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        Self::new(Kind::Credit, bytes.to_be_bytes().to_vec())
    }

    /// The JSON of the payload.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::InvalidData`] when it is something else
    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> io::Result<T> {
        serde_json::from_slice(&self.payload).map_err(|_| invalid("a frame is unreadable"))
    }

    /// The bytes a credit gives.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::InvalidData`] when the payload is no number
    pub fn credited(&self) -> io::Result<usize> {
        let bytes: [u8; 4] = self
            .payload
            .as_slice()
            .try_into()
            .map_err(|_| invalid("a credit is unreadable"))?;
        usize::try_from(u32::from_be_bytes(bytes)).map_err(|_| invalid("a credit is too large"))
    }
}

/// Writes `frame` and flushes it.
///
/// # Errors
///
/// * The stream's
pub async fn write_frame(stream: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> io::Result<()> {
    let length = u32::try_from(frame.payload.len())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut bytes = Vec::with_capacity(HEADER + frame.payload.len());
    bytes.push(frame.kind as u8);
    bytes.extend(length.to_be_bytes());
    bytes.extend(&frame.payload);
    stream.write_all(&bytes).await?;
    stream.flush().await
}

/// Reads frames; what it has read of one is kept when a read is given up.
pub struct FrameReader<R> {
    stream: R,
    chunk: Box<[u8]>,
    header: Vec<u8>,
    payload: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(stream: R) -> Self {
        Self {
            stream,
            chunk: vec![0; MAX_DATA].into_boxed_slice(),
            header: Vec::new(),
            payload: Vec::new(),
        }
    }

    /// The next frame.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::UnexpectedEof`] when the stream ended
    /// * [`io::ErrorKind::InvalidData`] when it carries something else
    /// * The stream's
    pub async fn read(&mut self) -> io::Result<Frame> {
        fill(&mut self.stream, &mut self.chunk, &mut self.header, HEADER).await?;
        let kind = Kind::from_wire(self.header[0]).ok_or_else(|| invalid("an unknown frame"))?;
        let length = u32::from_be_bytes([
            self.header[1],
            self.header[2],
            self.header[3],
            self.header[4],
        ]);
        let length = usize::try_from(length)
            .ok()
            .filter(|length| *length <= kind.limit())
            .ok_or_else(|| invalid("a frame is too long"))?;
        fill(&mut self.stream, &mut self.chunk, &mut self.payload, length).await?;
        self.header.clear();
        Ok(Frame::new(kind, std::mem::take(&mut self.payload)))
    }
}

/// Reads until `bytes` holds `length`: only as fast as they come, so a length
/// alone costs no memory.
async fn fill(
    stream: &mut (impl AsyncRead + Unpin),
    chunk: &mut [u8],
    bytes: &mut Vec<u8>,
    length: usize,
) -> io::Result<()> {
    while bytes.len() < length {
        let wanted = (length - bytes.len()).min(chunk.len());
        let read = stream.read(&mut chunk[..wanted]).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend(&chunk[..read]);
    }
    Ok(())
}
