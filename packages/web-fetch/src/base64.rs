//! Base64 as the Infra Standard defines it: the forgiving decoder (used by `data:` URLs
//! and `atob`) and the standard encoder (used to compare SRI digests).

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Whether `byte` is ASCII whitespace (TAB, LF, FF, CR or SPACE).
#[must_use]
pub const fn is_ascii_whitespace(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0C | b'\r' | b' ')
}

const fn sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// The Infra Standard's forgiving-base64 decode. `None` is failure.
///
/// ASCII whitespace anywhere is ignored, padding is optional but must be correct when
/// present, and leftover bits in the last group are discarded.
#[must_use]
pub fn forgiving_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut data: Vec<u8> = input
        .iter()
        .copied()
        .filter(|byte| !is_ascii_whitespace(*byte))
        .collect();
    if data.len().is_multiple_of(4) {
        if data.ends_with(b"==") {
            data.truncate(data.len() - 2);
        } else if data.ends_with(b"=") {
            data.truncate(data.len() - 1);
        }
    }
    if data.len() % 4 == 1 {
        return None;
    }
    let mut output = Vec::with_capacity(data.len() / 4 * 3 + 2);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in data {
        let value = sextet(byte)?;
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits == 24 {
            output.extend_from_slice(&buffer.to_be_bytes()[1..]);
            buffer = 0;
            bits = 0;
        }
    }
    match bits {
        12 => output.push(u8::try_from(buffer >> 4).ok()?),
        18 => {
            let value = buffer >> 2;
            output.push(u8::try_from(value >> 8).ok()?);
            output.push(u8::try_from(value & 0xFF).ok()?);
        }
        _ => {}
    }
    Some(output)
}

/// Standard base64 with padding.
#[must_use]
pub fn encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(ALPHABET[usize::from(b0 >> 2)]));
        out.push(char::from(
            ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                ALPHABET[usize::from(((b1 & 0x0F) << 2) | (b2 >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(ALPHABET[usize::from(b2 & 0x3F)]));
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{encode, forgiving_decode};

    #[test]
    fn round_trips() {
        for input in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            assert_eq!(
                forgiving_decode(encode(input).as_bytes()).as_deref(),
                Some(input)
            );
        }
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode(b"fo"), "Zm8=");
    }

    #[test]
    fn forgiving_rules() {
        assert_eq!(
            forgiving_decode(b" ab c d ").as_deref(),
            Some(&[105, 183, 29][..])
        );
        assert_eq!(forgiving_decode(b"a"), None);
        assert_eq!(forgiving_decode(b"ab=").as_deref(), None);
        assert_eq!(forgiving_decode(b"ab==").as_deref(), Some(&[105][..]));
    }
}
