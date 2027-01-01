//! Decoding a stylesheet's bytes (CSS Syntax Level 3, section 3.2).
//!
//! Supported encodings are UTF-8, UTF-16LE, UTF-16BE, windows-1252 (and its `latin1` /
//! `ascii` labels), ISO-8859-2 and ISO-8859-5. Labels of other WHATWG encodings are treated as
//! unknown, which makes the algorithm fall through to the next source.

/// An encoding this crate can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Encoding {
    /// UTF-8.
    Utf8,
    /// UTF-16, little endian.
    Utf16Le,
    /// UTF-16, big endian.
    Utf16Be,
    /// windows-1252 (also used for `iso-8859-1` and `ascii` labels).
    Windows1252,
    /// ISO-8859-2.
    Iso8859_2,
    /// ISO-8859-5.
    Iso8859_5,
}

impl Encoding {
    /// The WHATWG name, lowercase.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Windows1252 => "windows-1252",
            Self::Iso8859_2 => "iso-8859-2",
            Self::Iso8859_5 => "iso-8859-5",
        }
    }

    /// The WHATWG "get an encoding" for `label`, limited to supported encodings.
    #[must_use]
    pub fn for_label(label: &str) -> Option<Self> {
        let label = label
            .trim_matches(|c: char| matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' '))
            .to_ascii_lowercase();
        Some(match label.as_str() {
            "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8"
            | "x-unicode20utf8" => Self::Utf8,
            "unicodefffe" | "utf-16be" => Self::Utf16Be,
            "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16"
            | "utf-16le" => Self::Utf16Le,
            "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819"
            | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
            | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252" | "x-cp1252" => {
                Self::Windows1252
            }
            "csisolatin2" | "iso-8859-2" | "iso-ir-101" | "iso8859-2" | "iso88592"
            | "iso_8859-2" | "iso_8859-2:1987" | "l2" | "latin2" => Self::Iso8859_2,
            "csisolatincyrillic" | "cyrillic" | "iso-8859-5" | "iso-ir-144" | "iso8859-5"
            | "iso88595" | "iso_8859-5" | "iso_8859-5:1988" => Self::Iso8859_5,
            _ => return None,
        })
    }

    /// Decodes `bytes` (without a BOM), replacing errors with U+FFFD.
    #[must_use]
    pub fn decode(self, bytes: &[u8]) -> String {
        match self {
            // (Most texts are valid, which is told much faster than errors are found.)
            Self::Utf8 => std::str::from_utf8(bytes).map_or_else(
                |_| String::from_utf8_lossy(bytes).into_owned(),
                str::to_owned,
            ),
            Self::Utf16Le | Self::Utf16Be => {
                let units = bytes.chunks(2).map(|pair| match pair {
                    [a, b] if self == Self::Utf16Le => Some(u16::from_le_bytes([*a, *b])),
                    [a, b] => Some(u16::from_be_bytes([*a, *b])),
                    _ => None,
                });
                let mut out = String::with_capacity(bytes.len() / 2);
                let mut odd = false;
                let complete: Vec<u16> = units
                    .filter_map(|unit| {
                        if unit.is_none() {
                            odd = true;
                        }
                        unit
                    })
                    .collect();
                out.extend(
                    char::decode_utf16(complete).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
                );
                if odd {
                    out.push(char::REPLACEMENT_CHARACTER);
                }
                out
            }
            Self::Windows1252 => bytes.iter().map(|&b| windows_1252(b)).collect(),
            Self::Iso8859_2 => bytes.iter().map(|&b| iso_8859_2(b)).collect(),
            Self::Iso8859_5 => bytes.iter().map(|&b| iso_8859_5(b)).collect(),
        }
    }
}

const WINDOWS_1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

fn windows_1252(byte: u8) -> char {
    if (0x80..0xA0).contains(&byte) {
        char::from_u32(u32::from(WINDOWS_1252_HIGH[usize::from(byte - 0x80)])).unwrap_or('\u{FFFD}')
    } else {
        char::from(byte)
    }
}

const ISO_8859_2_HIGH: [u16; 96] = [
    0x00A0, 0x0104, 0x02D8, 0x0141, 0x00A4, 0x013D, 0x015A, 0x00A7, 0x00A8, 0x0160, 0x015E, 0x0164,
    0x0179, 0x00AD, 0x017D, 0x017B, 0x00B0, 0x0105, 0x02DB, 0x0142, 0x00B4, 0x013E, 0x015B, 0x02C7,
    0x00B8, 0x0161, 0x015F, 0x0165, 0x017A, 0x02DD, 0x017E, 0x017C, 0x0154, 0x00C1, 0x00C2, 0x0102,
    0x00C4, 0x0139, 0x0106, 0x00C7, 0x010C, 0x00C9, 0x0118, 0x00CB, 0x011A, 0x00CD, 0x00CE, 0x010E,
    0x0110, 0x0143, 0x0147, 0x00D3, 0x00D4, 0x0150, 0x00D6, 0x00D7, 0x0158, 0x016E, 0x00DA, 0x0170,
    0x00DC, 0x00DD, 0x0162, 0x00DF, 0x0155, 0x00E1, 0x00E2, 0x0103, 0x00E4, 0x013A, 0x0107, 0x00E7,
    0x010D, 0x00E9, 0x0119, 0x00EB, 0x011B, 0x00ED, 0x00EE, 0x010F, 0x0111, 0x0144, 0x0148, 0x00F3,
    0x00F4, 0x0151, 0x00F6, 0x00F7, 0x0159, 0x016F, 0x00FA, 0x0171, 0x00FC, 0x00FD, 0x0163, 0x02D9,
];

fn iso_8859_2(byte: u8) -> char {
    if byte >= 0xA0 {
        char::from_u32(u32::from(ISO_8859_2_HIGH[usize::from(byte - 0xA0)])).unwrap_or('\u{FFFD}')
    } else {
        char::from(byte)
    }
}

fn iso_8859_5(byte: u8) -> char {
    let code = match byte {
        0xA1..=0xAC => 0x0401 + u32::from(byte - 0xA1),
        0xAE..=0xEF => 0x040E + u32::from(byte - 0xAE),
        0xF0 => 0x2116,
        0xF1..=0xFC => 0x0451 + u32::from(byte - 0xF1),
        0xFD => 0x00A7,
        0xFE..=0xFF => 0x045E + u32::from(byte - 0xFE),
        _ => u32::from(byte),
    };
    char::from_u32(code).unwrap_or('\u{FFFD}')
}

/// Reads the `@charset "label";` byte pattern at the start of `bytes`.
fn charset_label(bytes: &[u8]) -> Option<&str> {
    let rest = bytes.strip_prefix(b"@charset \"")?;
    let end = rest.iter().position(|&b| b == b'"')?;
    if rest.get(end + 1) != Some(&b';') {
        return None;
    }
    std::str::from_utf8(&rest[..end]).ok()
}

/// "Determine the fallback encoding".
#[must_use]
pub fn fallback_encoding(
    bytes: &[u8],
    protocol_encoding: Option<&str>,
    environment_encoding: Option<&str>,
) -> Encoding {
    if let Some(encoding) = protocol_encoding.and_then(Encoding::for_label) {
        return encoding;
    }
    if let Some(encoding) = charset_label(bytes).and_then(Encoding::for_label) {
        return match encoding {
            Encoding::Utf16Le | Encoding::Utf16Be => Encoding::Utf8,
            other => other,
        };
    }
    if let Some(encoding) = environment_encoding.and_then(Encoding::for_label) {
        return encoding;
    }
    Encoding::Utf8
}

/// Decodes a stylesheet's bytes: a BOM wins, then the fallback encoding. Returns the text
/// (not yet preprocessed) and the encoding used.
#[must_use]
pub fn decode_stylesheet_bytes(
    bytes: &[u8],
    protocol_encoding: Option<&str>,
    environment_encoding: Option<&str>,
) -> (String, Encoding) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return (Encoding::Utf8.decode(rest), Encoding::Utf8);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return (Encoding::Utf16Be.decode(rest), Encoding::Utf16Be);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return (Encoding::Utf16Le.decode(rest), Encoding::Utf16Le);
    }
    let encoding = fallback_encoding(bytes, protocol_encoding, environment_encoding);
    (encoding.decode(bytes), encoding)
}
