//! What a program's pane process and the engine tell each other: a tag byte,
//! the payload's length (32 bits, little endian) and the payload.

/// From the pane process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromPane {
    /// First: the terminal is raw and this large.
    Hello {
        cols: u16,
        rows: u16,
    },
    Input(Vec<u8>),
    /// The terminal's size changed. Sent before any input read after it did.
    Size {
        cols: u16,
        rows: u16,
    },
    /// This signal came in.
    Signal(i32),
    /// Last: the pane process got a message that it cannot read, and ends.
    Failed(String),
}

/// To the pane process, which obeys in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToPane {
    Write(Vec<u8>),
    /// Send yourself this signal, as another process would.
    Raise(i32),
    /// Exit once the terminal took all output.
    Exit(i32),
    /// End by this signal once the terminal took all output.
    EndBy(i32),
    /// End by a memory fault at once.
    Crash,
}

/// Neither side puts more bytes than this into one message.
pub const MAX_BYTES: usize = 64 * 1024;
/// A frame larger than this is no frame of ours.
const MAX_PAYLOAD: usize = 1024 * 1024;
const HEADER: usize = 5;

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.push(tag);
    // Both sides stay far below the limit.
    let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn invalid() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed program message")
}

/// Take the first whole frame off `buffer`.
fn take_frame(buffer: &mut Vec<u8>) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let Some(&[tag, a, b, c, d]) = buffer.first_chunk::<HEADER>() else {
        return Ok(None);
    };
    let length = usize::try_from(u32::from_le_bytes([a, b, c, d])).map_err(|_| invalid())?;
    if length > MAX_PAYLOAD {
        return Err(invalid());
    }
    if buffer.len() < HEADER + length {
        return Ok(None);
    }
    let payload = buffer[HEADER..HEADER + length].to_vec();
    buffer.drain(..HEADER + length);
    Ok(Some((tag, payload)))
}

fn size(payload: &[u8]) -> std::io::Result<(u16, u16)> {
    let &[a, b, c, d] = payload else {
        return Err(invalid());
    };
    Ok((u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])))
}

fn number(payload: &[u8]) -> std::io::Result<i32> {
    let bytes = payload.try_into().map_err(|_| invalid())?;
    Ok(i32::from_le_bytes(bytes))
}

fn encode_size(tag: u8, cols: u16, rows: u16) -> Vec<u8> {
    let ([a, b], [c, d]) = (cols.to_le_bytes(), rows.to_le_bytes());
    frame(tag, &[a, b, c, d])
}

impl FromPane {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Hello { cols, rows } => encode_size(b'h', *cols, *rows),
            Self::Input(bytes) => frame(b'i', bytes),
            Self::Size { cols, rows } => encode_size(b's', *cols, *rows),
            Self::Signal(signal) => frame(b'g', &signal.to_le_bytes()),
            Self::Failed(reason) => frame(b'f', reason.as_bytes()),
        }
    }

    /// Take the first whole message off `buffer`.
    ///
    /// # Errors
    /// The bytes are no message.
    pub fn take(buffer: &mut Vec<u8>) -> std::io::Result<Option<Self>> {
        let Some((tag, payload)) = take_frame(buffer)? else {
            return Ok(None);
        };
        Ok(Some(match tag {
            b'h' => {
                let (cols, rows) = size(&payload)?;
                Self::Hello { cols, rows }
            }
            b'i' => Self::Input(payload),
            b's' => {
                let (cols, rows) = size(&payload)?;
                Self::Size { cols, rows }
            }
            b'g' => Self::Signal(number(&payload)?),
            b'f' => Self::Failed(String::from_utf8_lossy(&payload).into_owned()),
            _ => return Err(invalid()),
        }))
    }
}

impl ToPane {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Write(bytes) => frame(b'w', bytes),
            Self::Raise(signal) => frame(b'r', &signal.to_le_bytes()),
            Self::Exit(code) => frame(b'x', &code.to_le_bytes()),
            Self::EndBy(signal) => frame(b'e', &signal.to_le_bytes()),
            Self::Crash => frame(b'c', &[]),
        }
    }

    /// Take the first whole message off `buffer`.
    ///
    /// # Errors
    /// The bytes are no message.
    pub fn take(buffer: &mut Vec<u8>) -> std::io::Result<Option<Self>> {
        let Some((tag, payload)) = take_frame(buffer)? else {
            return Ok(None);
        };
        Ok(Some(match tag {
            b'w' => Self::Write(payload),
            b'r' => Self::Raise(number(&payload)?),
            b'x' => Self::Exit(number(&payload)?),
            b'e' => Self::EndBy(number(&payload)?),
            b'c' => Self::Crash,
            _ => return Err(invalid()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_any_split() {
        let sent = [
            FromPane::Hello { cols: 80, rows: 24 },
            FromPane::Input(b"\x1b[A".to_vec()),
            FromPane::Size { cols: 300, rows: 1 },
            FromPane::Signal(15),
            FromPane::Failed("malformed".to_owned()),
        ];
        let bytes = sent.iter().flat_map(FromPane::encode).collect::<Vec<_>>();
        let (mut buffer, mut received) = (Vec::new(), Vec::new());
        for byte in bytes {
            buffer.push(byte);
            received.extend(FromPane::take(&mut buffer).unwrap());
        }
        assert_eq!(received, sent);
        assert!(buffer.is_empty());

        for message in [
            ToPane::Write(vec![0; 70_000]),
            ToPane::Raise(1),
            ToPane::Exit(3),
            ToPane::EndBy(2),
            ToPane::Crash,
        ] {
            let mut buffer = message.encode();
            assert_eq!(ToPane::take(&mut buffer).unwrap(), Some(message));
            assert!(buffer.is_empty());
        }
    }

    #[test]
    fn foreign_bytes_are_refused() {
        assert!(FromPane::take(&mut b"?\0\0\0\0".to_vec()).is_err());
        assert!(ToPane::take(&mut b"w\xff\xff\xff\xff".to_vec()).is_err());
        assert!(FromPane::take(&mut b"s\x01\0\0\0x".to_vec()).is_err());
    }
}
