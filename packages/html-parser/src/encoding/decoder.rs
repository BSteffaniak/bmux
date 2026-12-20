//! Incremental decoders with replacement error handling (Encoding Standard §4).

use super::Encoding;

/// Decodes one encoding's byte stream incrementally. Malformed input becomes U+FFFD, as the
/// Encoding Standard's *replacement* error mode specifies.
#[derive(Debug, Clone)]
pub struct Decoder {
    encoding: Encoding,
    kind: Kind,
    /// Bytes of an incomplete sequence carried to the next call.
    pending: [u8; 4],
    pending_len: usize,
    /// A UTF-16 lead surrogate waiting for its trail.
    lead_surrogate: Option<u16>,
    /// The replacement decoder has already produced its one U+FFFD.
    replaced: bool,
    /// Every byte decoded so far was ASCII.
    ascii_only: bool,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Utf8,
    Utf16 { big_endian: bool },
    SingleByte(&'static [u16; 128]),
    UserDefined,
    Replacement,
}

impl Decoder {
    /// A decoder for `encoding`. Encodings this crate cannot decode exactly (see
    /// [`Encoding::is_supported`]) decode as windows-1252.
    #[must_use]
    pub fn new(encoding: Encoding) -> Self {
        let kind = match encoding {
            Encoding::Utf8 => Kind::Utf8,
            Encoding::Utf16be => Kind::Utf16 { big_endian: true },
            Encoding::Utf16le => Kind::Utf16 { big_endian: false },
            Encoding::XUserDefined => Kind::UserDefined,
            Encoding::Replacement => Kind::Replacement,
            other => Kind::SingleByte(
                other
                    .single_byte_index()
                    .or_else(|| Encoding::Windows1252.single_byte_index())
                    .unwrap_or(&WINDOWS_1252_FALLBACK),
            ),
        };
        Self {
            encoding,
            kind,
            pending: [0; 4],
            pending_len: 0,
            lead_surrogate: None,
            replaced: false,
            ascii_only: true,
        }
    }

    /// The encoding being decoded.
    #[must_use]
    pub const fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Whether every byte decoded so far was ASCII (so an ASCII-compatible encoding could be
    /// swapped in without changing what has been decoded).
    #[must_use]
    pub const fn ascii_only(&self) -> bool {
        self.ascii_only
    }

    /// Decode `bytes`, appending characters to `out`. With `last`, the stream ends after these
    /// bytes and any incomplete sequence becomes U+FFFD.
    pub fn decode(&mut self, bytes: &[u8], out: &mut String, last: bool) {
        if self.ascii_only && !bytes.is_ascii() {
            self.ascii_only = false;
        }
        match self.kind {
            Kind::Utf8 => self.decode_utf8(bytes, out, last),
            Kind::Utf16 { big_endian } => self.decode_utf16(bytes, out, last, big_endian),
            Kind::SingleByte(table) => decode_single_byte(bytes, out, table),
            Kind::UserDefined => {
                out.reserve(bytes.len());
                for &byte in bytes {
                    if byte < 0x80 {
                        out.push(char::from(byte));
                    } else {
                        out.push(
                            char::from_u32(0xF780 + u32::from(byte) - 0x80).unwrap_or('\u{FFFD}'),
                        );
                    }
                }
            }
            Kind::Replacement => {
                if !bytes.is_empty() && !self.replaced {
                    self.replaced = true;
                    out.push('\u{FFFD}');
                }
            }
        }
    }

    fn decode_utf8(&mut self, mut bytes: &[u8], out: &mut String, last: bool) {
        // Complete a sequence split across calls.
        while self.pending_len > 0 {
            let Some((&byte, rest)) = bytes.split_first() else {
                if last {
                    self.pending_len = 0;
                    out.push('\u{FFFD}');
                }
                return;
            };
            self.pending[self.pending_len] = byte;
            let candidate = &self.pending[..=self.pending_len];
            match std::str::from_utf8(candidate) {
                Ok(text) => {
                    out.push_str(text);
                    self.pending_len = 0;
                    bytes = rest;
                }
                Err(error) => {
                    if let Some(invalid) = error.error_len() {
                        // The pending prefix is a maximal subpart: replace it and reprocess
                        // the bytes after it.
                        out.push('\u{FFFD}');
                        let consumed_new = (invalid).saturating_sub(self.pending_len);
                        if consumed_new > 0 {
                            bytes = rest;
                        }
                        self.pending_len = 0;
                    } else {
                        self.pending_len += 1;
                        bytes = rest;
                    }
                }
            }
        }
        out.reserve(bytes.len());
        loop {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    out.push_str(text);
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    // SAFETY-free: `valid_up_to` bytes are valid UTF-8.
                    out.push_str(std::str::from_utf8(&bytes[..valid]).unwrap_or_default());
                    if let Some(invalid) = error.error_len() {
                        out.push('\u{FFFD}');
                        bytes = &bytes[valid + invalid..];
                    } else {
                        let tail = &bytes[valid..];
                        if last {
                            out.push('\u{FFFD}');
                        } else {
                            self.pending[..tail.len()].copy_from_slice(tail);
                            self.pending_len = tail.len();
                        }
                        return;
                    }
                }
            }
        }
    }

    fn decode_utf16(&mut self, bytes: &[u8], out: &mut String, last: bool, big_endian: bool) {
        let mut index = 0;
        out.reserve(bytes.len() / 2);
        loop {
            let unit = if self.pending_len == 1 {
                let Some(&byte) = bytes.get(index) else { break };
                index += 1;
                self.pending_len = 0;
                pair(self.pending[0], byte, big_endian)
            } else {
                let (Some(&first), Some(&second)) = (bytes.get(index), bytes.get(index + 1)) else {
                    if let Some(&byte) = bytes.get(index) {
                        self.pending[0] = byte;
                        self.pending_len = 1;
                    }
                    break;
                };
                index += 2;
                pair(first, second, big_endian)
            };
            if let Some(lead) = self.lead_surrogate.take() {
                if (0xDC00..=0xDFFF).contains(&unit) {
                    let point =
                        0x10000 + ((u32::from(lead) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                    out.push(char::from_u32(point).unwrap_or('\u{FFFD}'));
                    continue;
                }
                out.push('\u{FFFD}');
            }
            match unit {
                0xD800..=0xDBFF => self.lead_surrogate = Some(unit),
                0xDC00..=0xDFFF => out.push('\u{FFFD}'),
                _ => out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}')),
            }
        }
        if last && (self.lead_surrogate.take().is_some() || self.pending_len > 0) {
            self.pending_len = 0;
            out.push('\u{FFFD}');
        }
    }
}

const fn pair(first: u8, second: u8, big_endian: bool) -> u16 {
    if big_endian {
        u16::from_be_bytes([first, second])
    } else {
        u16::from_le_bytes([first, second])
    }
}

fn decode_single_byte(bytes: &[u8], out: &mut String, table: &[u16; 128]) {
    out.reserve(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        let ascii = rest
            .iter()
            .position(|b| !b.is_ascii())
            .unwrap_or(rest.len());
        // ASCII bytes are valid UTF-8.
        out.push_str(std::str::from_utf8(&rest[..ascii]).unwrap_or_default());
        rest = &rest[ascii..];
        while let Some((&byte, tail)) = rest.split_first() {
            if byte.is_ascii() {
                break;
            }
            let point = table[usize::from(byte - 0x80)];
            out.push(char::from_u32(u32::from(point)).unwrap_or('\u{FFFD}'));
            rest = tail;
        }
    }
}

/// Unreachable in practice (windows-1252 always has an index); keeps [`Decoder::new`] total.
static WINDOWS_1252_FALLBACK: [u16; 128] = [0xFFFD; 128];

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(encoding: Encoding, bytes: &[u8]) -> String {
        let mut out = String::new();
        Decoder::new(encoding).decode(bytes, &mut out, true);
        out
    }

    fn decode_bytewise(encoding: Encoding, bytes: &[u8]) -> String {
        let mut out = String::new();
        let mut decoder = Decoder::new(encoding);
        for byte in bytes {
            decoder.decode(std::slice::from_ref(byte), &mut out, false);
        }
        decoder.decode(&[], &mut out, true);
        out
    }

    #[test]
    fn utf8_replacement_matches_maximal_subparts() {
        let cases: &[(&[u8], &str)] = &[
            (b"abc", "abc"),
            ("h\u{e9}llo \u{1F600}".as_bytes(), "h\u{e9}llo \u{1F600}"),
            (b"\xFF", "\u{FFFD}"),
            (b"\xE2\x82", "\u{FFFD}"),
            (b"\xE2\x82a", "\u{FFFD}a"),
            (b"\xF0\x9F\x98", "\u{FFFD}"),
            (b"\xC0\xAF", "\u{FFFD}\u{FFFD}"),
            (b"\xED\xA0\x80", "\u{FFFD}\u{FFFD}\u{FFFD}"),
            (b"a\xF4\x90\x80\x80b", "a\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}b"),
        ];
        for (bytes, expected) in cases {
            assert_eq!(decode_all(Encoding::Utf8, bytes), *expected, "{bytes:?}");
            assert_eq!(
                decode_bytewise(Encoding::Utf8, bytes),
                *expected,
                "{bytes:?} bytewise"
            );
        }
    }

    #[test]
    fn utf16_pairs_and_lone_surrogates() {
        let le = [
            0x61, 0x00, 0x3D, 0xD8, 0x00, 0xDE, 0x00, 0xD8, 0x62, 0x00, 0x63,
        ];
        let expected = "a\u{1F600}\u{FFFD}b\u{FFFD}";
        assert_eq!(decode_all(Encoding::Utf16le, &le), expected);
        assert_eq!(decode_bytewise(Encoding::Utf16le, &le), expected);
        let be = [0x00, 0x61, 0xD8, 0x3D, 0xDE, 0x00];
        assert_eq!(decode_all(Encoding::Utf16be, &be), "a\u{1F600}");
    }

    #[test]
    fn single_byte_and_user_defined() {
        assert_eq!(
            decode_all(Encoding::Windows1252, b"\x80\xE9\x81"),
            "\u{20AC}\u{e9}\u{81}"
        );
        assert_eq!(decode_all(Encoding::Iso88592, b"\xA1"), "\u{104}");
        assert_eq!(decode_all(Encoding::XUserDefined, b"a\x80"), "a\u{F780}");
        assert_eq!(decode_all(Encoding::Replacement, b"abc"), "\u{FFFD}");
    }
}
