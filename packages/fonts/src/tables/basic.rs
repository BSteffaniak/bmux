//! Fixed-layout tables: `head`, `hhea` / `vhea`, `maxp`, `hmtx` / `vmtx`, `OS/2`, `post`
//! and `name`.

use crate::reader::{Reader, i16_at, u16_at};

/// The font header (`head`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Head {
    /// Design units per em.
    pub units_per_em: u16,
    /// Union of glyph bounding boxes: x min, y min, x max, y max.
    pub bbox: [i16; 4],
    /// `macStyle` bits (bit 0 bold, bit 1 italic).
    pub mac_style: u16,
    /// 0 for short `loca` offsets, 1 for long.
    pub index_to_loc_format: i16,
    /// Smallest readable size in pixels.
    pub lowest_rec_ppem: u16,
}

impl Head {
    /// Parse `head`.
    #[must_use]
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 54 {
            return None;
        }
        let units_per_em = u16_at(data, 18)?;
        Some(Self {
            units_per_em: if (16..=16384).contains(&units_per_em) {
                units_per_em
            } else {
                1000
            },
            bbox: [
                i16_at(data, 36)?,
                i16_at(data, 38)?,
                i16_at(data, 40)?,
                i16_at(data, 42)?,
            ],
            mac_style: u16_at(data, 44)?,
            lowest_rec_ppem: u16_at(data, 46)?,
            index_to_loc_format: i16_at(data, 50)?,
        })
    }
}

/// Horizontal or vertical header (`hhea` / `vhea`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricsHeader {
    /// Ascender (vertical: half the advance height of the vertical line).
    pub ascender: i16,
    /// Descender (negative below the baseline).
    pub descender: i16,
    /// Line gap.
    pub line_gap: i16,
    /// Largest advance.
    pub advance_max: u16,
    /// Caret slope rise and run.
    pub caret_slope: (i16, i16),
    /// Number of long metrics in `hmtx` / `vmtx`.
    pub number_of_metrics: u16,
}

impl MetricsHeader {
    /// Parse `hhea` or `vhea`.
    #[must_use]
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 36 {
            return None;
        }
        Some(Self {
            ascender: i16_at(data, 4)?,
            descender: i16_at(data, 6)?,
            line_gap: i16_at(data, 8)?,
            advance_max: u16_at(data, 10)?,
            caret_slope: (i16_at(data, 18)?, i16_at(data, 20)?),
            number_of_metrics: u16_at(data, 34)?,
        })
    }
}

/// The glyph count from `maxp`.
#[must_use]
pub fn num_glyphs(maxp: &[u8]) -> Option<u16> {
    u16_at(maxp, 4)
}

/// Horizontal or vertical metrics (`hmtx` / `vmtx`).
#[derive(Debug, Clone, Copy)]
pub struct Metrics<'a> {
    data: &'a [u8],
    long: u16,
}

impl<'a> Metrics<'a> {
    /// Metrics over `data` with `long` long records.
    #[must_use]
    pub const fn new(data: &'a [u8], long: u16) -> Self {
        Self { data, long }
    }

    /// The advance of `glyph`.
    #[must_use]
    pub fn advance(&self, glyph: u16) -> Option<u16> {
        if self.long == 0 {
            return None;
        }
        let index = glyph.min(self.long - 1);
        u16_at(self.data, usize::from(index) * 4)
    }

    /// The side bearing (left or top) of `glyph`.
    #[must_use]
    pub fn side_bearing(&self, glyph: u16) -> Option<i16> {
        if glyph < self.long {
            i16_at(self.data, usize::from(glyph) * 4 + 2)
        } else {
            let at = usize::from(self.long) * 4 + usize::from(glyph - self.long) * 2;
            i16_at(self.data, at)
        }
    }
}

/// The `OS/2` table fields used for metrics and matching.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Os2 {
    /// Table version.
    pub version: u16,
    /// Average character width.
    pub avg_char_width: i16,
    /// Weight class (100..=900).
    pub weight_class: u16,
    /// Width class (1..=9).
    pub width_class: u16,
    /// Embedding permissions.
    pub fs_type: u16,
    /// Subscript / superscript / strikeout metrics (strikeout size, position).
    pub strikeout: (i16, i16),
    /// PANOSE classification.
    pub panose: [u8; 10],
    /// Unicode range bits.
    pub unicode_range: [u32; 4],
    /// Selection flags (bit 0 italic, 5 bold, 6 regular, 7 use typo metrics, 9 oblique).
    pub fs_selection: u16,
    /// Typographic ascender, descender and line gap.
    pub typo: (i16, i16, i16),
    /// Windows ascent and descent (both positive).
    pub win: (u16, u16),
    /// x-height (version 2+).
    pub x_height: Option<i16>,
    /// Cap height (version 2+).
    pub cap_height: Option<i16>,
}

impl Os2 {
    /// Parse `OS/2`.
    #[must_use]
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 78 {
            return None;
        }
        let version = u16_at(data, 0)?;
        let mut panose = [0u8; 10];
        panose.copy_from_slice(data.get(32..42)?);
        let mut r = Reader::at(data, 42);
        let unicode_range = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
        let v2 = version >= 2 && data.len() >= 96;
        Some(Self {
            version,
            avg_char_width: i16_at(data, 2)?,
            weight_class: u16_at(data, 4)?,
            width_class: u16_at(data, 6)?,
            fs_type: u16_at(data, 8)?,
            strikeout: (i16_at(data, 26)?, i16_at(data, 28)?),
            panose,
            unicode_range,
            fs_selection: u16_at(data, 62)?,
            typo: (i16_at(data, 68)?, i16_at(data, 70)?, i16_at(data, 72)?),
            win: (u16_at(data, 74)?, u16_at(data, 76)?),
            x_height: if v2 { i16_at(data, 86) } else { None },
            cap_height: if v2 { i16_at(data, 88) } else { None },
        })
    }

    /// Whether `USE_TYPO_METRICS` is set.
    #[must_use]
    pub const fn use_typo_metrics(&self) -> bool {
        self.fs_selection & (1 << 7) != 0
    }
}

/// The `post` table.
#[derive(Debug, Clone, Copy)]
pub struct Post<'a> {
    data: &'a [u8],
    /// Italic angle in degrees (counter-clockwise from vertical).
    pub italic_angle: f32,
    /// Underline position.
    pub underline_position: i16,
    /// Underline thickness.
    pub underline_thickness: i16,
    /// Whether the font is monospaced.
    pub is_fixed_pitch: bool,
}

impl<'a> Post<'a> {
    /// Parse `post`.
    #[must_use]
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let mut r = Reader::at(data, 4);
        Some(Self {
            data,
            italic_angle: r.fixed()?,
            underline_position: r.i16()?,
            underline_thickness: r.i16()?,
            is_fixed_pitch: r.u32()? != 0,
        })
    }

    /// The PostScript name of `glyph` (versions 1.0 and 2.0).
    #[must_use]
    pub fn glyph_name(&self, glyph: u16) -> Option<String> {
        let version = crate::reader::u32_at(self.data, 0)?;
        if version == 0x0001_0000 {
            return mac_glyph_name(usize::from(glyph)).map(str::to_owned);
        }
        if version != 0x0002_0000 {
            return None;
        }
        let count = u16_at(self.data, 32)?;
        if glyph >= count {
            return None;
        }
        let index = u16_at(self.data, 34 + usize::from(glyph) * 2)?;
        if index < 258 {
            return mac_glyph_name(usize::from(index)).map(str::to_owned);
        }
        let mut r = Reader::at(self.data, 34 + usize::from(count) * 2);
        for _ in 258..index {
            let len = r.u8()?;
            r.skip(usize::from(len));
        }
        let len = r.u8()?;
        let bytes = r.bytes(usize::from(len))?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Name IDs of interest.
pub mod name_id {
    /// Copyright notice.
    pub const COPYRIGHT: u16 = 0;
    /// Family name.
    pub const FAMILY: u16 = 1;
    /// Subfamily (style) name.
    pub const SUBFAMILY: u16 = 2;
    /// Unique identifier.
    pub const UNIQUE_ID: u16 = 3;
    /// Full name.
    pub const FULL_NAME: u16 = 4;
    /// Version string.
    pub const VERSION: u16 = 5;
    /// PostScript name.
    pub const POSTSCRIPT_NAME: u16 = 6;
    /// Typographic family name.
    pub const TYPOGRAPHIC_FAMILY: u16 = 16;
    /// Typographic subfamily name.
    pub const TYPOGRAPHIC_SUBFAMILY: u16 = 17;
}

/// One decoded `name` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRecord {
    /// Platform ID.
    pub platform: u16,
    /// Encoding ID.
    pub encoding: u16,
    /// Language ID.
    pub language: u16,
    /// Name ID.
    pub name_id: u16,
    /// Decoded string.
    pub value: String,
}

/// Decode all decodable records of a `name` table.
#[must_use]
pub fn names(data: &[u8]) -> Vec<NameRecord> {
    names_with_ids(data, None)
}

/// Decode the decodable records of a `name` table whose name id is in `ids`.
///
/// `None` decodes all of them. Fonts carry long license and description strings in many
/// languages; reading only a few ids skips decoding those.
#[must_use]
pub fn names_with_ids(data: &[u8], ids: Option<&[u16]>) -> Vec<NameRecord> {
    let mut out = Vec::new();
    let mut r = Reader::new(data);
    let (Some(_), Some(count), Some(storage)) = (r.u16(), r.u16(), r.u16()) else {
        return out;
    };
    for _ in 0..count {
        let (Some(platform), Some(encoding), Some(language), Some(name_id), Some(len), Some(off)) =
            (r.u16(), r.u16(), r.u16(), r.u16(), r.u16(), r.u16())
        else {
            break;
        };
        if ids.is_some_and(|ids| !ids.contains(&name_id)) {
            continue;
        }
        let start = usize::from(storage) + usize::from(off);
        let Some(bytes) = crate::reader::slice(data, start, usize::from(len)) else {
            continue;
        };
        let value = match (platform, encoding) {
            (0, _) | (3, 0 | 1 | 10) => decode_utf16be(bytes),
            (1, 0) => bytes.iter().map(|&b| mac_roman(b)).collect(),
            _ => continue,
        };
        out.push(NameRecord {
            platform,
            encoding,
            language,
            name_id,
            value,
        });
    }
    out
}

/// The preferred string for `name_id`: Windows English (US), then any Windows, Unicode,
/// then Macintosh English.
#[must_use]
pub fn best_name(records: &[NameRecord], name_id: u16) -> Option<String> {
    let rank = |r: &NameRecord| match (r.platform, r.language) {
        (3, 0x409) => 0,
        (3, _) => 1,
        (0, _) => 2,
        (1, 0) => 3,
        _ => 4,
    };
    records
        .iter()
        .filter(|r| r.name_id == name_id && !r.value.is_empty())
        .min_by_key(|r| rank(r))
        .map(|r| r.value.clone())
}

fn decode_utf16be(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes([c[0], c[1]]));
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn mac_roman(byte: u8) -> char {
    const HIGH: [u16; 128] = [
        0xC4, 0xC5, 0xC7, 0xC9, 0xD1, 0xD6, 0xDC, 0xE1, 0xE0, 0xE2, 0xE4, 0xE3, 0xE5, 0xE7, 0xE9,
        0xE8, 0xEA, 0xEB, 0xED, 0xEC, 0xEE, 0xEF, 0xF1, 0xF3, 0xF2, 0xF4, 0xF6, 0xF5, 0xFA, 0xF9,
        0xFB, 0xFC, 0x2020, 0xB0, 0xA2, 0xA3, 0xA7, 0x2022, 0xB6, 0xDF, 0xAE, 0xA9, 0x2122, 0xB4,
        0xA8, 0x2260, 0xC6, 0xD8, 0x221E, 0xB1, 0x2264, 0x2265, 0xA5, 0xB5, 0x2202, 0x2211, 0x220F,
        0x3C0, 0x222B, 0xAA, 0xBA, 0x3A9, 0xE6, 0xF8, 0xBF, 0xA1, 0xAC, 0x221A, 0x192, 0x2248,
        0x2206, 0xAB, 0xBB, 0x2026, 0xA0, 0xC0, 0xC3, 0xD5, 0x152, 0x153, 0x2013, 0x2014, 0x201C,
        0x201D, 0x2018, 0x2019, 0xF7, 0x25CA, 0xFF, 0x178, 0x2044, 0x20AC, 0x2039, 0x203A, 0xFB01,
        0xFB02, 0x2021, 0xB7, 0x201A, 0x201E, 0x2030, 0xC2, 0xCA, 0xC1, 0xCB, 0xC8, 0xCD, 0xCE,
        0xCF, 0xCC, 0xD3, 0xD4, 0xF8FF, 0xD2, 0xDA, 0xDB, 0xD9, 0x131, 0x2C6, 0x2DC, 0xAF, 0x2D8,
        0x2D9, 0x2DA, 0xB8, 0x2DD, 0x2DB, 0x2C7,
    ];
    if byte < 0x80 {
        char::from(byte)
    } else {
        char::from_u32(u32::from(HIGH[usize::from(byte - 0x80)])).unwrap_or('?')
    }
}

/// The 258 standard Macintosh glyph names (`post` versions 1.0 and 2.0).
#[rustfmt::skip]
pub const MAC_GLYPH_NAMES: [&str; 258] = [
    ".notdef", ".null", "nonmarkingreturn", "space", "exclam", "quotedbl", "numbersign",
    "dollar", "percent", "ampersand", "quotesingle", "parenleft", "parenright", "asterisk",
    "plus", "comma", "hyphen", "period", "slash", "zero", "one", "two", "three", "four", "five",
    "six", "seven", "eight", "nine", "colon", "semicolon", "less", "equal", "greater",
    "question", "at", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O",
    "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "bracketleft", "backslash",
    "bracketright", "asciicircum", "underscore", "grave", "a", "b", "c", "d", "e", "f", "g", "h",
    "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
    "braceleft", "bar", "braceright", "asciitilde", "Adieresis", "Aring", "Ccedilla", "Eacute",
    "Ntilde", "Odieresis", "Udieresis", "aacute", "agrave", "acircumflex", "adieresis", "atilde",
    "aring", "ccedilla", "eacute", "egrave", "ecircumflex", "edieresis", "iacute", "igrave",
    "icircumflex", "idieresis", "ntilde", "oacute", "ograve", "ocircumflex", "odieresis",
    "otilde", "uacute", "ugrave", "ucircumflex", "udieresis", "dagger", "degree", "cent",
    "sterling", "section", "bullet", "paragraph", "germandbls", "registered", "copyright",
    "trademark", "acute", "dieresis", "notequal", "AE", "Oslash", "infinity", "plusminus",
    "lessequal", "greaterequal", "yen", "mu", "partialdiff", "summation", "product", "pi",
    "integral", "ordfeminine", "ordmasculine", "Omega", "ae", "oslash", "questiondown",
    "exclamdown", "logicalnot", "radical", "florin", "approxequal", "Delta", "guillemotleft",
    "guillemotright", "ellipsis", "nonbreakingspace", "Agrave", "Atilde", "Otilde", "OE", "oe",
    "endash", "emdash", "quotedblleft", "quotedblright", "quoteleft", "quoteright", "divide",
    "lozenge", "ydieresis", "Ydieresis", "fraction", "currency", "guilsinglleft",
    "guilsinglright", "fi", "fl", "daggerdbl", "periodcentered", "quotesinglbase",
    "quotedblbase", "perthousand", "Acircumflex", "Ecircumflex", "Aacute", "Edieresis", "Egrave",
    "Iacute", "Icircumflex", "Idieresis", "Igrave", "Oacute", "Ocircumflex", "apple", "Ograve",
    "Uacute", "Ucircumflex", "Ugrave", "dotlessi", "circumflex", "tilde", "macron", "breve",
    "dotaccent", "ring", "cedilla", "hungarumlaut", "ogonek", "caron", "Lslash", "lslash",
    "Scaron", "scaron", "Zcaron", "zcaron", "brokenbar", "Eth", "eth", "Yacute", "yacute",
    "Thorn", "thorn", "minus", "multiply", "onesuperior", "twosuperior", "threesuperior",
    "onehalf", "onequarter", "threequarters", "franc", "Gbreve", "gbreve", "Idotaccent",
    "Scedilla", "scedilla", "Cacute", "cacute", "Ccaron", "ccaron", "dcroat",
];

/// The bytes of every name of [`MAC_GLYPH_NAMES`].
const MAC_GLYPH_TEXT_LEN: usize = {
    let mut len = 0;
    let mut i = 0;
    while i < MAC_GLYPH_NAMES.len() {
        len += MAC_GLYPH_NAMES[i].len();
        i += 1;
    }
    len
};

/// [`MAC_GLYPH_NAMES`] in one string, built at compile time: a table of string pointers needs a
/// load-time relocation per name, this needs none.
static MAC_GLYPH_TEXT: [u8; MAC_GLYPH_TEXT_LEN] = {
    let mut text = [0_u8; MAC_GLYPH_TEXT_LEN];
    let mut at = 0;
    let mut i = 0;
    while i < MAC_GLYPH_NAMES.len() {
        let name = MAC_GLYPH_NAMES[i].as_bytes();
        let mut j = 0;
        while j < name.len() {
            text[at] = name[j];
            at += 1;
            j += 1;
        }
        i += 1;
    }
    text
};

/// Where each name ends in [`MAC_GLYPH_TEXT`] (it starts where the previous one ends).
static MAC_GLYPH_ENDS: [u16; 258] = {
    let mut ends = [0_u16; 258];
    let mut at = 0;
    let mut i = 0;
    while i < MAC_GLYPH_NAMES.len() {
        at += MAC_GLYPH_NAMES[i].len();
        #[allow(clippy::cast_possible_truncation)] // About 2 KiB of names.
        {
            ends[i] = at as u16;
        }
        i += 1;
    }
    ends
};

/// Standard Macintosh glyph name `i`.
fn mac_glyph_name(i: usize) -> Option<&'static str> {
    let end = usize::from(*MAC_GLYPH_ENDS.get(i)?);
    let start = if i == 0 {
        0
    } else {
        usize::from(MAC_GLYPH_ENDS[i - 1])
    };
    std::str::from_utf8(&MAC_GLYPH_TEXT[start..end]).ok()
}
