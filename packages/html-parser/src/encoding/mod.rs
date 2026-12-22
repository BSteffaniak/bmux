//! Character encodings for the input byte stream (WHATWG Encoding Standard and HTML §13.2.3).
//!
//! * [`Encoding::for_label`] implements *get an encoding*.
//! * [`Decoder`] decodes a byte stream incrementally with replacement error handling.
//! * [`sniff`] implements the *encoding sniffing algorithm*: BOM, transport hint, and the
//!   `<meta>` prescan.
//!
//! UTF-8, UTF-16LE, UTF-16BE, every legacy single-byte encoding (windows-1252, the ISO-8859
//! family, KOI8, IBM866, macintosh, ...), x-user-defined and replacement decode exactly. The
//! multi-byte CJK encodings are recognised by label but decode as windows-1252, so markup still
//! parses; [`Encoding::is_supported`] reports which ones decode exactly.

mod decoder;
mod sniff;
mod tables;

pub use decoder::Decoder;
pub use sniff::{extract_meta_charset, prescan, sniff, sniff_bom};

/// An encoding defined by the WHATWG Encoding Standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[allow(missing_docs)] // Variants are the Encoding Standard names.
pub enum Encoding {
    Utf8,
    Ibm866,
    Iso88592,
    Iso88593,
    Iso88594,
    Iso88595,
    Iso88596,
    Iso88597,
    Iso88598,
    Iso88598I,
    Iso885910,
    Iso885913,
    Iso885914,
    Iso885915,
    Iso885916,
    Koi8R,
    Koi8U,
    Macintosh,
    Windows874,
    Windows1250,
    Windows1251,
    Windows1252,
    Windows1253,
    Windows1254,
    Windows1255,
    Windows1256,
    Windows1257,
    Windows1258,
    XMacCyrillic,
    Gbk,
    Gb18030,
    Big5,
    EucJp,
    Iso2022Jp,
    ShiftJis,
    EucKr,
    Replacement,
    Utf16be,
    Utf16le,
    XUserDefined,
}

/// How sure the parser is of the encoding in use (HTML §13.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// The encoding came from a guess or a prescan; a `<meta>` may still change it.
    Tentative,
    /// The encoding came from a BOM, the transport layer, or the caller.
    Certain,
    /// The input was already Unicode.
    Irrelevant,
}

/// Label `i` of [`tables::LABELS`] (lowercase).
fn label_name(i: usize) -> &'static [u8] {
    let start = if i == 0 {
        0
    } else {
        usize::from(tables::LABELS[i - 1].0)
    };
    &tables::LABEL_NAMES[start..usize::from(tables::LABELS[i].0)]
}

impl Encoding {
    /// *Get an encoding*: the encoding a label names, ignoring surrounding ASCII whitespace and
    /// ASCII case.
    #[must_use]
    pub fn for_label(label: &str) -> Option<Self> {
        Self::for_label_bytes(label.as_bytes())
    }

    /// [`Self::for_label`] over bytes (labels are ASCII).
    #[must_use]
    pub fn for_label_bytes(label: &[u8]) -> Option<Self> {
        let is_ws = |b: &u8| matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ');
        let start = label.iter().position(|b| !is_ws(b))?;
        let end = label.iter().rposition(|b| !is_ws(b))? + 1;
        let label = &label[start..end];
        if label.len() > 32 {
            return None;
        }
        let mut lower = [0_u8; 32];
        for (slot, byte) in lower.iter_mut().zip(label) {
            *slot = byte.to_ascii_lowercase();
        }
        let lower = &lower[..label.len()];
        let (mut lo, mut hi) = (0, tables::LABELS.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match label_name(mid).cmp(lower) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(tables::LABELS[mid].1),
            }
        }
        None
    }

    /// The encoding's canonical name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Ibm866 => "IBM866",
            Self::Iso88592 => "ISO-8859-2",
            Self::Iso88593 => "ISO-8859-3",
            Self::Iso88594 => "ISO-8859-4",
            Self::Iso88595 => "ISO-8859-5",
            Self::Iso88596 => "ISO-8859-6",
            Self::Iso88597 => "ISO-8859-7",
            Self::Iso88598 => "ISO-8859-8",
            Self::Iso88598I => "ISO-8859-8-I",
            Self::Iso885910 => "ISO-8859-10",
            Self::Iso885913 => "ISO-8859-13",
            Self::Iso885914 => "ISO-8859-14",
            Self::Iso885915 => "ISO-8859-15",
            Self::Iso885916 => "ISO-8859-16",
            Self::Koi8R => "KOI8-R",
            Self::Koi8U => "KOI8-U",
            Self::Macintosh => "macintosh",
            Self::Windows874 => "windows-874",
            Self::Windows1250 => "windows-1250",
            Self::Windows1251 => "windows-1251",
            Self::Windows1252 => "windows-1252",
            Self::Windows1253 => "windows-1253",
            Self::Windows1254 => "windows-1254",
            Self::Windows1255 => "windows-1255",
            Self::Windows1256 => "windows-1256",
            Self::Windows1257 => "windows-1257",
            Self::Windows1258 => "windows-1258",
            Self::XMacCyrillic => "x-mac-cyrillic",
            Self::Gbk => "GBK",
            Self::Gb18030 => "gb18030",
            Self::Big5 => "Big5",
            Self::EucJp => "EUC-JP",
            Self::Iso2022Jp => "ISO-2022-JP",
            Self::ShiftJis => "Shift_JIS",
            Self::EucKr => "EUC-KR",
            Self::Replacement => "replacement",
            Self::Utf16be => "UTF-16BE",
            Self::Utf16le => "UTF-16LE",
            Self::XUserDefined => "x-user-defined",
        }
    }

    /// Whether this crate decodes the encoding exactly (the multi-byte CJK encodings fall back
    /// to windows-1252).
    #[must_use]
    pub const fn is_supported(self) -> bool {
        !matches!(
            self,
            Self::Gbk
                | Self::Gb18030
                | Self::Big5
                | Self::EucJp
                | Self::Iso2022Jp
                | Self::ShiftJis
                | Self::EucKr
        )
    }

    /// Whether the encoding is UTF-16BE or UTF-16LE (*UTF-16BE/LE*).
    #[must_use]
    pub const fn is_utf16(self) -> bool {
        matches!(self, Self::Utf16be | Self::Utf16le)
    }

    /// Whether ASCII bytes decode to the same ASCII characters (all but UTF-16 and replacement).
    #[must_use]
    pub const fn is_ascii_compatible(self) -> bool {
        !matches!(
            self,
            Self::Utf16be | Self::Utf16le | Self::Replacement | Self::Iso2022Jp
        )
    }

    /// The 128-entry index for bytes 0x80..=0xFF of a single-byte encoding.
    #[must_use]
    pub const fn single_byte_index(self) -> Option<&'static [u16; 128]> {
        match self {
            Self::Iso88598I => tables::single_byte_index(Self::Iso88598),
            other => tables::single_byte_index(other),
        }
    }

    /// The encoding an HTML document actually uses for a declared encoding: a declared
    /// UTF-16 becomes UTF-8 and x-user-defined becomes windows-1252 (HTML §13.2.3.2).
    #[must_use]
    pub const fn for_html_declaration(self) -> Self {
        match self {
            Self::Utf16be | Self::Utf16le => Self::Utf8,
            Self::XUserDefined => Self::Windows1252,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_resolve() {
        assert_eq!(Encoding::for_label("utf-8"), Some(Encoding::Utf8));
        assert_eq!(Encoding::for_label("  UTF8\t"), Some(Encoding::Utf8));
        assert_eq!(Encoding::for_label("latin1"), Some(Encoding::Windows1252));
        assert_eq!(
            Encoding::for_label("ISO-8859-1"),
            Some(Encoding::Windows1252)
        );
        assert_eq!(Encoding::for_label("us-ascii"), Some(Encoding::Windows1252));
        assert_eq!(Encoding::for_label("utf-16"), Some(Encoding::Utf16le));
        assert_eq!(Encoding::for_label("sjis"), Some(Encoding::ShiftJis));
        assert_eq!(
            Encoding::for_label("iso-2022-kr"),
            Some(Encoding::Replacement)
        );
        assert_eq!(Encoding::for_label("utf-7"), None);
        assert_eq!(Encoding::for_label(""), None);
    }

    #[test]
    fn every_single_byte_encoding_has_an_index() {
        for (_, encoding) in tables::LABELS {
            let single_byte = !matches!(
                encoding,
                Encoding::Utf8
                    | Encoding::Utf16be
                    | Encoding::Utf16le
                    | Encoding::Replacement
                    | Encoding::XUserDefined
            ) && encoding.is_supported();
            assert_eq!(
                single_byte,
                encoding.single_byte_index().is_some(),
                "{encoding:?}"
            );
        }
    }
}
