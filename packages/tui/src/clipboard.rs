//! Terminal clipboard writes (OSC 52).
//!
//! [`osc52_copy`] encodes text as the `OSC 52` sequence that asks the terminal to put it on
//! the system clipboard. It reaches the clipboard of the terminal the user sees, also across
//! SSH and through multiplexers that forward it (tmux with `set-clipboard` on). Write it
//! outside frame presentation, for example with
//! [`Terminal::write_control`](crate::terminal::Terminal::write_control).

/// Largest text [`osc52_copy`] encodes, in bytes; longer text is not copied. Terminals cap the
/// sequence (xterm at about 100 KB of payload by default), and one this size still flushes
/// promptly.
pub const MAX_OSC52_TEXT: usize = 74_000;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The `OSC 52` sequence that copies `text` to the clipboard (`c`), terminated by BEL; `None`
/// when `text` is longer than [`MAX_OSC52_TEXT`].
#[must_use]
pub fn osc52_copy(text: &str) -> Option<Vec<u8>> {
    if text.len() > MAX_OSC52_TEXT {
        return None;
    }
    let mut out = Vec::with_capacity(8 + text.len().div_ceil(3) * 4);
    out.extend_from_slice(b"\x1b]52;c;");
    for chunk in text.as_bytes().chunks(3) {
        let bytes = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let packed = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        let sextet = |shift: u32| ALPHABET[((packed >> shift) & 0x3f) as usize];
        out.push(sextet(18));
        out.push(sextet(12));
        out.push(if chunk.len() > 1 { sextet(6) } else { b'=' });
        out.push(if chunk.len() > 2 { sextet(0) } else { b'=' });
    }
    out.push(0x07);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_text_as_base64_inside_osc_52() {
        assert_eq!(osc52_copy("hi").unwrap(), b"\x1b]52;c;aGk=\x07");
        assert_eq!(osc52_copy("").unwrap(), b"\x1b]52;c;\x07");
        assert_eq!(osc52_copy("abc").unwrap(), b"\x1b]52;c;YWJj\x07");
        assert_eq!(osc52_copy("ab").unwrap(), b"\x1b]52;c;YWI=\x07");
        assert_eq!(osc52_copy("日本").unwrap(), b"\x1b]52;c;5pel5pys\x07");
        assert!(osc52_copy(&"x".repeat(MAX_OSC52_TEXT + 1)).is_none());
    }
}
