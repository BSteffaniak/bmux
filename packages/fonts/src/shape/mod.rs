//! An OpenType shaper: character mapping, `GSUB` substitution and `GPOS` positioning with
//! script, language and feature selection.
//!
//! [`shape`] is the entry point a text engine calls once per run of one script, direction
//! and font:
//!
//! ```no_run
//! use bmux_fonts::Face;
//! use bmux_fonts::shape::{Feature, Script, shape};
//! # let data: Vec<u8> = Vec::new();
//! let face = Face::parse(&data, 0).unwrap();
//! let glyphs = shape("office", Script::LATIN, None, &[Feature::off(*b"liga")], &face);
//! for g in &glyphs {
//!     println!("glyph {} cluster {} advance {}", g.glyph_id, g.cluster, g.x_advance);
//! }
//! ```
//!
//! Output is in font units (scale by `px_per_em / units_per_em`) and in visual order:
//! right-to-left scripts come back reversed, with clusters descending. `cluster` is the
//! UTF-8 byte offset of the first character the glyph came from.
//!
//! Shaping models (selected per script and the font's chosen script tag, as `HarfBuzz`
//! does): the default model; Arabic-style joining (Arabic, Syriac with Alaph `fin2` /
//! `fin3` / `med2`, and other joining scripts); Indic (Devanagari, Bengali, Gurmukhi,
//! Gujarati, Oriya, Tamil, Telugu, Kannada, Malayalam; old and new script tags); Khmer;
//! Myanmar; the Universal Shaping Engine (Balinese, Javanese, Tibetan, Sinhala and the
//! other scripts it covers, and `*3` Indic tags); Hangul jamo composition; Hebrew; Thai
//! and Lao. All `GSUB` (1-8) and `GPOS` (1-9) lookup types, lookup flags, mark filtering
//! sets, feature variations, device deltas, `kern` fallback, variation sequences,
//! mirroring, vertical layout (`vert`, `vmtx` / `VORG` origins; `vrt2` and `vkrn` on
//! request) and fallback mark positioning for fonts without `GPOS`.
//!
//! Unicode decomposition and composition data plug in through [`Normalizer`]
//! ([`shape_with`]); with the `normalization` feature the default is
//! `switchy_unicode_normalization`, otherwise only shaper-specific decompositions apply.

mod apply;
pub mod arabic;
mod buffer;
mod fallback;
mod hangul;
mod hebrew;
mod indic;
mod joining_table;
mod khmer;
mod map;
mod myanmar;
mod normalize;
mod plan;
mod syllable;
mod thai;
mod unicode;
mod unicode_table;
mod use_shaper;

#[cfg(feature = "normalization")]
pub use normalize::UnicodeNormalizer;
pub use normalize::{NoNormalization, Normalizer, default_normalizer};
pub use unicode_table::UNICODE_VERSION;

use crate::face::Face;
use crate::reader::Tag;
use crate::tables::layout::glyph_class;
use buffer::{Info, Pos};
use map::Pause;
use plan::{Plan, ShaperData, ShaperKind, ZeroMarks};

/// One shaped glyph, in font units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GlyphPosition {
    /// Glyph id in the face.
    pub glyph_id: u16,
    /// UTF-8 byte offset of the first character of the cluster this glyph belongs to.
    pub cluster: u32,
    /// Horizontal advance.
    pub x_advance: i32,
    /// Vertical advance (0 for horizontal text).
    pub y_advance: i32,
    /// Horizontal offset from the pen position.
    pub x_offset: i32,
    /// Vertical offset from the pen position (positive up).
    pub y_offset: i32,
}

/// An ISO 15924 script code (`Latn`, `Arab`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Script(pub [u8; 4]);

impl Script {
    /// Latin.
    pub const LATIN: Self = Self(*b"Latn");
    /// Cyrillic.
    pub const CYRILLIC: Self = Self(*b"Cyrl");
    /// Greek.
    pub const GREEK: Self = Self(*b"Grek");
    /// Arabic.
    pub const ARABIC: Self = Self(*b"Arab");
    /// Hebrew.
    pub const HEBREW: Self = Self(*b"Hebr");
    /// Syriac.
    pub const SYRIAC: Self = Self(*b"Syrc");
    /// Han (CJK ideographs).
    pub const HAN: Self = Self(*b"Hani");
    /// Hiragana.
    pub const HIRAGANA: Self = Self(*b"Hira");
    /// Katakana.
    pub const KATAKANA: Self = Self(*b"Kana");
    /// Hangul.
    pub const HANGUL: Self = Self(*b"Hang");
    /// Devanagari.
    pub const DEVANAGARI: Self = Self(*b"Deva");
    /// Bengali.
    pub const BENGALI: Self = Self(*b"Beng");
    /// Tamil.
    pub const TAMIL: Self = Self(*b"Taml");
    /// Khmer.
    pub const KHMER: Self = Self(*b"Khmr");
    /// Myanmar.
    pub const MYANMAR: Self = Self(*b"Mymr");
    /// Thai.
    pub const THAI: Self = Self(*b"Thai");
    /// Common (punctuation, digits, symbols).
    pub const COMMON: Self = Self(*b"Zyyy");
    /// Unknown.
    pub const UNKNOWN: Self = Self(*b"Zzzz");

    /// A script from its four-letter code (case-insensitive).
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        let b = code.as_bytes();
        if b.len() != 4 || !b.iter().all(u8::is_ascii_alphabetic) {
            return None;
        }
        Some(Self([
            b[0].to_ascii_uppercase(),
            b[1].to_ascii_lowercase(),
            b[2].to_ascii_lowercase(),
            b[3].to_ascii_lowercase(),
        ]))
    }

    /// Whether the script is written right to left.
    #[must_use]
    pub const fn is_rtl(self) -> bool {
        matches!(
            &self.0,
            b"Arab"
                | b"Hebr"
                | b"Syrc"
                | b"Thaa"
                | b"Nkoo"
                | b"Samr"
                | b"Mand"
                | b"Mend"
                | b"Adlm"
                | b"Rohg"
                | b"Yezi"
                | b"Avst"
                | b"Cprt"
                | b"Hatr"
                | b"Khar"
                | b"Lydi"
                | b"Mani"
                | b"Narb"
                | b"Nbat"
                | b"Palm"
                | b"Phli"
                | b"Phlp"
                | b"Phnx"
                | b"Prti"
                | b"Sarb"
                | b"Sogd"
                | b"Sogo"
                | b"Ougr"
                | b"Chrs"
                | b"Elym"
                | b"Orkh"
                | b"Hung"
                | b"Armi"
                | b"Mero"
                | b"Merc"
        )
    }

    /// Whether the script uses Arabic-style cursive joining.
    #[must_use]
    pub const fn is_joining(self) -> bool {
        matches!(
            &self.0,
            b"Arab"
                | b"Syrc"
                | b"Nkoo"
                | b"Mong"
                | b"Mand"
                | b"Mani"
                | b"Phlp"
                | b"Adlm"
                | b"Rohg"
                | b"Sogd"
                | b"Chrs"
                | b"Ougr"
        )
    }

    /// OpenType script tags to try, most preferred first.
    #[must_use]
    pub fn opentype_tags(self) -> Vec<Tag> {
        let t = |s: &[u8; 4]| Tag::new(s);
        match &self.0 {
            b"Hira" | b"Kana" => vec![t(b"kana")],
            b"Hani" => vec![t(b"hani")],
            b"Hang" => vec![t(b"hang")],
            b"Zyyy" | b"Zinh" | b"Zzzz" => vec![t(b"DFLT")],
            // USE (`*3`), new-spec (`*2`) and old-spec Indic tags.
            b"Beng" => vec![t(b"bng3"), t(b"bng2"), t(b"beng")],
            b"Deva" => vec![t(b"dev3"), t(b"dev2"), t(b"deva")],
            b"Gujr" => vec![t(b"gjr3"), t(b"gjr2"), t(b"gujr")],
            b"Guru" => vec![t(b"gur3"), t(b"gur2"), t(b"guru")],
            b"Knda" => vec![t(b"knd3"), t(b"knd2"), t(b"knda")],
            b"Mlym" => vec![t(b"mlm3"), t(b"mlm2"), t(b"mlym")],
            b"Orya" => vec![t(b"ory3"), t(b"ory2"), t(b"orya")],
            b"Taml" => vec![t(b"tml3"), t(b"tml2"), t(b"taml")],
            b"Telu" => vec![t(b"tel3"), t(b"tel2"), t(b"telu")],
            b"Mymr" => vec![t(b"mym2"), t(b"mymr")],
            b"Laoo" => vec![t(b"lao ")],
            b"Yiii" => vec![t(b"yi  ")],
            b"Nkoo" => vec![t(b"nko ")],
            b"Vaii" => vec![t(b"vai ")],
            code => {
                let lower = [code[0].to_ascii_lowercase(), code[1], code[2], code[3]];
                vec![Tag(lower)]
            }
        }
    }
}

/// An OpenType language system tag (`TRK `, `ROM `, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Language(pub Tag);

impl Language {
    /// The OpenType language system for a BCP 47 tag's primary subtag (a common subset;
    /// unknown languages use the font's default language system).
    #[must_use]
    pub fn from_bcp47(tag: &str) -> Option<Self> {
        let primary = tag.split(['-', '_']).next()?.to_ascii_lowercase();
        let ot: &[u8; 4] = match primary.as_str() {
            "ar" => b"ARA ",
            "az" => b"AZE ",
            "be" => b"BEL ",
            "bg" => b"BGR ",
            "ca" => b"CAT ",
            "crh" => b"CRT ",
            "cs" => b"CSY ",
            "cv" => b"CHU ",
            "da" => b"DAN ",
            "de" => b"DEU ",
            "el" => b"ELL ",
            "en" => b"ENG ",
            "es" => b"ESP ",
            "fa" => b"FAR ",
            "fi" => b"FIN ",
            "fr" => b"FRA ",
            "ga" => b"IRI ",
            "he" => b"IWR ",
            "hu" => b"HUN ",
            "is" => b"ISL ",
            "it" => b"ITA ",
            "ja" => b"JAN ",
            "kk" => b"KAZ ",
            "ko" => b"KOR ",
            "ku" => b"KUR ",
            "mk" => b"MKD ",
            "mn" => b"MNG ",
            "mt" => b"MTS ",
            "nl" => b"NLD ",
            "no" | "nb" => b"NOR ",
            "pl" => b"PLK ",
            "ps" => b"PAS ",
            "pt" => b"PTG ",
            "ro" | "mo" => b"ROM ",
            "ru" => b"RUS ",
            "sd" => b"SND ",
            "sk" => b"SKY ",
            "sr" => b"SRB ",
            "sv" => b"SVE ",
            "tat" | "tt" => b"TAT ",
            "tr" => b"TRK ",
            "ug" => b"UYG ",
            "uk" => b"UKR ",
            "ur" => b"URD ",
            "vi" => b"VIT ",
            "zh" => {
                let lower = tag.to_ascii_lowercase();
                if lower.contains("hant") || lower.contains("-tw") || lower.contains("-hk") {
                    b"ZHT "
                } else {
                    b"ZHS "
                }
            }
            _ => return None,
        };
        Some(Self(Tag::new(ot)))
    }
}

/// A feature setting: `value` 0 disables, 1 enables, larger values pick alternates.
/// `start..end` limits it to clusters (UTF-8 byte offsets) in that range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Feature {
    /// Feature tag.
    pub tag: Tag,
    /// Value.
    pub value: u32,
    /// First byte offset the feature applies to.
    pub start: u32,
    /// End byte offset (exclusive).
    pub end: u32,
}

impl Feature {
    /// Enable `tag` everywhere.
    #[must_use]
    pub const fn on(tag: [u8; 4]) -> Self {
        Self {
            tag: Tag(tag),
            value: 1,
            start: 0,
            end: u32::MAX,
        }
    }

    /// Disable `tag` everywhere.
    #[must_use]
    pub const fn off(tag: [u8; 4]) -> Self {
        Self {
            tag: Tag(tag),
            value: 0,
            start: 0,
            end: u32::MAX,
        }
    }

    /// Parse a CSS `font-feature-settings` item such as `"liga" 0` or `"ss01"`.
    #[must_use]
    pub fn parse_css(item: &str) -> Option<Self> {
        let item = item.trim();
        let quote = item.chars().next()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let rest = &item[1..];
        let close = rest.find(quote)?;
        let tag = &rest[..close];
        if tag.len() != 4 || !tag.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            return None;
        }
        let value = match rest[close + 1..].trim() {
            "" | "on" => 1,
            "off" => 0,
            v => v.parse().ok()?,
        };
        let mut f = Self::on([0; 4]);
        f.tag = Tag::from_str_padded(tag);
        f.value = value;
        Some(f)
    }
}

/// The direction of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    /// Left to right.
    #[default]
    Ltr,
    /// Right to left.
    Rtl,
    /// Top to bottom.
    Ttb,
    /// Bottom to top.
    Btt,
}

impl Direction {
    /// Left to right or right to left.
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Ltr | Self::Rtl)
    }

    /// Left to right or top to bottom.
    #[must_use]
    pub const fn is_forward(self) -> bool {
        matches!(self, Self::Ltr | Self::Ttb)
    }
}

/// Options for [`shape_with`].
#[derive(Clone, Copy)]
pub struct ShapeOptions<'a> {
    /// Run direction. Vertical runs apply `vert` and position with vertical metrics;
    /// `y_advance` is then negative (y up), as in `HarfBuzz`.
    pub direction: Direction,
    /// OpenType language system.
    pub language: Option<Language>,
    /// Feature settings (see [`Feature`]).
    pub features: &'a [Feature],
    /// Unicode decomposition / composition data.
    pub normalizer: &'a dyn Normalizer,
}

impl std::fmt::Debug for ShapeOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShapeOptions")
            .field("direction", &self.direction)
            .field("language", &self.language)
            .field("features", &self.features)
            .finish_non_exhaustive()
    }
}

impl Default for ShapeOptions<'_> {
    fn default() -> Self {
        Self {
            direction: Direction::Ltr,
            language: None,
            features: &[],
            normalizer: default_normalizer(),
        }
    }
}

/// Shape `text` (one run of a single script and direction) with `face`.
///
/// `language` selects the OpenType language system; `features` adjust the default
/// features (see [`Feature`]). The result is in font units and visual order.
#[must_use]
pub fn shape(
    text: &str,
    script: Script,
    language: Option<Language>,
    features: &[Feature],
    face: &Face<'_>,
) -> Vec<GlyphPosition> {
    shape_directed(text, script, script.is_rtl(), language, features, face)
}

/// Like [`shape`], with the run direction given explicitly (`rtl`), for callers that run
/// the bidi algorithm themselves. Right-to-left output is in visual order.
#[must_use]
pub fn shape_directed(
    text: &str,
    script: Script,
    rtl: bool,
    language: Option<Language>,
    features: &[Feature],
    face: &Face<'_>,
) -> Vec<GlyphPosition> {
    let options = ShapeOptions {
        direction: if rtl { Direction::Rtl } else { Direction::Ltr },
        language,
        features,
        normalizer: default_normalizer(),
    };
    shape_with(text, script, &options, face)
}

/// Total advance of a shaped run, in font units.
#[must_use]
pub fn advance_width(glyphs: &[GlyphPosition]) -> i64 {
    glyphs.iter().map(|g| i64::from(g.x_advance)).sum()
}

/// A rough `Extended_Pictographic` test for emoji ZWJ sequences.
const fn is_extended_pictographic(cp: u32) -> bool {
    matches!(
        cp,
        0x00A9
            | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2194..=0x21AA
            | 0x231A..=0x23FF
            | 0x24C2
            | 0x25AA..=0x25FE
            | 0x2600..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F000..=0x1FAFF
            | 0x1FC00..=0x1FFFD
    )
}

const fn is_regional_indicator(cp: u32) -> bool {
    matches!(cp, 0x1F1E6..=0x1F1FF)
}

/// Grapheme continuations beyond marks: emoji modifiers, ZWJ sequences, regional
/// indicator pairs, tags and halfwidth kana voicing marks (`hb_set_unicode_props`).
fn set_continuations(infos: &mut [Info]) {
    let mut i = 0;
    while i < infos.len() {
        let cp = infos[i].codepoint;
        let gc = infos[i].gc;
        if cp < 0x80
            || matches!(
                gc,
                unicode::gc::LOWERCASE_LETTER
                    | unicode::gc::UPPERCASE_LETTER
                    | unicode::gc::TITLECASE_LETTER
                    | unicode::gc::OTHER_LETTER
                    | unicode::gc::SPACE_SEPARATOR
            )
        {
            i += 1;
            continue;
        }
        if gc == unicode::gc::MODIFIER_SYMBOL && (0x1F3FB..=0x1F3FF).contains(&cp) {
            infos[i].continuation = true;
        } else if i > 0 && is_regional_indicator(cp) {
            if is_regional_indicator(infos[i - 1].codepoint) && !infos[i - 1].continuation {
                infos[i].continuation = true;
            }
        } else if infos[i].is_zwj() {
            infos[i].continuation = true;
            if i + 1 < infos.len() && is_extended_pictographic(infos[i + 1].codepoint) {
                i += 1;
                infos[i].continuation = true;
            }
        } else if matches!(cp, 0xFF9E..=0xFF9F | 0xE0020..=0xE007F) {
            infos[i].continuation = true;
        }
        i += 1;
    }
}

/// Merge each grapheme (a base and its continuations) into one cluster.
fn form_clusters(infos: &mut [Info]) {
    let mut start = 0;
    for i in 1..=infos.len() {
        if i == infos.len() || !infos[i].continuation {
            buffer::merge_clusters(infos, start, i);
            start = i;
        }
    }
}

/// Mirror characters in right-to-left runs (else request `rtlm`), and use vertical forms
/// when the font has no `vert`.
fn rotate_chars(plan: &Plan<'_>, face: &Face<'_>, infos: &mut [Info]) {
    let has = |cp: u32| char::from_u32(cp).is_some_and(|c| face.glyph_index(c) != 0);
    if plan.direction == Direction::Rtl || plan.direction == Direction::Btt {
        for info in infos.iter_mut() {
            let m = unicode::mirror(info.codepoint);
            if m != info.codepoint && has(m) {
                info.codepoint = m;
            } else {
                info.mask |= plan.rtlm_mask;
            }
        }
    }
    if !plan.direction.is_horizontal() && !plan.has_vert {
        for info in infos.iter_mut() {
            let v = unicode::vertical_char_for(info.codepoint);
            if v != info.codepoint && has(v) {
                info.codepoint = v;
            }
        }
    }
}

/// `frac` / `numr` / `dnom` masks around U+2044 FRACTION SLASH.
fn setup_masks_fraction(plan: &Plan<'_>, infos: &mut [Info]) {
    let has_frac = plan.frac_mask != 0 || (plan.numr_mask != 0 && plan.dnom_mask != 0);
    if !has_frac || !infos.iter().any(|i| i.codepoint == 0x2044) {
        return;
    }
    let (pre, post) = if plan.direction.is_forward() {
        (
            plan.numr_mask | plan.frac_mask,
            plan.frac_mask | plan.dnom_mask,
        )
    } else {
        (
            plan.frac_mask | plan.dnom_mask,
            plan.numr_mask | plan.frac_mask,
        )
    };
    let count = infos.len();
    let mut i = 0;
    while i < count {
        if infos[i].codepoint == 0x2044 {
            let mut start = i;
            let mut end = i + 1;
            while start > 0 && infos[start - 1].gc == unicode::gc::DECIMAL_NUMBER {
                start -= 1;
            }
            while end < count && infos[end].gc == unicode::gc::DECIMAL_NUMBER {
                end += 1;
            }
            if start == i || end == i + 1 {
                i += 1;
                continue;
            }
            for info in &mut infos[start..i] {
                info.mask |= pre;
            }
            infos[i].mask |= plan.frac_mask;
            for info in &mut infos[i + 1..end] {
                info.mask |= post;
            }
            i = end;
            continue;
        }
        i += 1;
    }
}

fn run_pause(pause: Pause, plan: &Plan<'_>, face: &Face<'_>, infos: &mut Vec<Info>) {
    match pause {
        Pause::None | Pause::ClearSyllables => {}
        Pause::ClearSubstitutionFlags => use_shaper::clear_substitution_flags(infos),
        Pause::IndicSetupSyllables => indic::setup_syllables(infos),
        Pause::IndicInitialReordering => indic::initial_reordering(plan, face, infos),
        Pause::IndicFinalReordering => indic::final_reordering(plan, face, infos),
        Pause::KhmerSetupSyllables => khmer::setup_syllables(infos),
        Pause::KhmerReorder => khmer::reorder(plan, face, infos),
        Pause::MyanmarSetupSyllables => myanmar::setup_syllables(infos),
        Pause::MyanmarReorder => myanmar::reorder(face, infos),
        Pause::UseSetupSyllables => use_shaper::setup_syllables(plan, infos),
        Pause::UseRecordRphf => use_shaper::record_rphf(plan, infos),
        Pause::UseRecordPref => use_shaper::record_pref(infos),
        Pause::UseReorder => use_shaper::reorder(face, infos),
    }
}

/// Shape `text` with explicit [`ShapeOptions`]: direction (including vertical),
/// language, features and a Unicode [`Normalizer`]. Output is in visual order.
#[allow(clippy::too_many_lines)] // The shaping pipeline, stage by stage.
#[must_use]
pub fn shape_with(
    text: &str,
    script: Script,
    options: &ShapeOptions<'_>,
    face: &Face<'_>,
) -> Vec<GlyphPosition> {
    let direction = options.direction;
    let plan = Plan::new(face, script, direction, options.language, options.features);
    let mut infos: Vec<Info> = text
        .char_indices()
        .map(|(offset, ch)| Info::new(u32::from(ch), u32::try_from(offset).unwrap_or(u32::MAX)))
        .collect();
    if infos.is_empty() {
        return Vec::new();
    }
    for info in &mut infos {
        info.mask = plan.map.global_mask;
    }
    set_continuations(&mut infos);
    form_clusters(&mut infos);

    // Shaper text preprocessing.
    match plan.shaper {
        ShaperKind::Thai => thai::preprocess_text(&plan, face, &mut infos),
        ShaperKind::Hangul => hangul::preprocess_text(face, &mut infos),
        ShaperKind::Indic | ShaperKind::Use => {
            indic::insert_vowel_constraint_dotted_circles(script.0, &mut infos);
        }
        _ => {}
    }

    // Characters to glyphs.
    rotate_chars(&plan, face, &mut infos);
    normalize::normalize(&plan, face, options.normalizer, &mut infos);
    setup_masks_fraction(&plan, &mut infos);
    match (&plan.shaper, &plan.data) {
        (ShaperKind::Arabic, ShaperData::Arabic(a)) => a.setup_masks(&mut infos, script),
        (ShaperKind::Hangul, ShaperData::Hangul(h)) => h.setup_masks(&mut infos),
        (ShaperKind::Indic, _) => indic::setup_masks(&mut infos),
        (ShaperKind::Khmer, _) => khmer::setup_masks(&mut infos),
        (ShaperKind::Myanmar, _) => myanmar::setup_masks(&mut infos),
        (ShaperKind::Use, _) => use_shaper::setup_masks(&plan, &mut infos),
        _ => {}
    }
    for f in options.features {
        if f.start == 0 && f.end == u32::MAX {
            continue;
        }
        let (mask, shift) = plan.map.mask(f.tag);
        if mask == 0 {
            continue;
        }
        let value = (f.value << shift) & mask;
        for info in &mut infos {
            if info.cluster >= f.start && info.cluster < f.end {
                info.mask = (info.mask & !mask) | value;
            }
        }
    }
    if plan.fallback_mark_positioning {
        fallback::recategorize_marks(&mut infos);
    }

    // Glyph classes: GDEF, else from the general category.
    for info in &mut infos {
        info.class = if plan.fallback_glyph_classes {
            if info.gc == unicode::gc::NON_SPACING_MARK && info.ignorable == 0 {
                glyph_class::MARK
            } else {
                glyph_class::BASE
            }
        } else {
            plan.gdef.glyph_class(info.glyph)
        };
    }

    // GSUB, stage by stage with pauses.
    let mut buffer = apply::Buffer::new(infos);
    {
        let mut start = 0;
        for stage in &plan.map.stages[0] {
            if let Some(gsub) = &plan.gsub {
                for lookup in &plan.map.lookups[0][start..stage.last_lookup] {
                    let mut ctx = apply::Ctx::new(face, gsub.table, plan.gdef, &mut buffer, false);
                    ctx.apply_lookup(lookup);
                }
            }
            start = stage.last_lookup;
            run_pause(stage.pause, &plan, face, &mut buffer.info);
        }
    }

    // Default advances and origins.
    let horizontal = direction.is_horizontal();
    buffer.pos = buffer
        .info
        .iter()
        .map(|i| {
            if horizontal {
                #[allow(clippy::cast_possible_truncation)] // Advances are font-unit sized.
                let x_advance = face.advance(i.glyph).round() as i32;
                Pos {
                    x_advance,
                    ..Pos::default()
                }
            } else {
                let (ox, oy) = face.vertical_origin(i.glyph);
                Pos {
                    y_advance: -face.vertical_layout_advance(i.glyph),
                    x_offset: -ox,
                    y_offset: -oy,
                    ..Pos::default()
                }
            }
        })
        .collect();

    // GPOS (or the legacy kern table), with mark advances zeroed early or late.
    let adjust_offsets = plan.adjust_mark_positioning_when_zeroing && direction.is_forward();
    let zero_marks = |buffer: &mut apply::Buffer| {
        for (info, pos) in buffer.info.iter().zip(buffer.pos.iter_mut()) {
            if info.is_mark() {
                if adjust_offsets {
                    pos.x_offset -= pos.x_advance;
                    pos.y_offset -= pos.y_advance;
                }
                pos.x_advance = 0;
                pos.y_advance = 0;
            }
        }
    };
    if plan.zero_marks && plan.shaper.zero_width_marks() == ZeroMarks::ByGdefEarly {
        zero_marks(&mut buffer);
    }
    if plan.apply_gpos
        && let Some(gpos) = &plan.gpos
    {
        for lookup in &plan.map.lookups[1] {
            let mut ctx = apply::Ctx::new(face, gpos.table, plan.gdef, &mut buffer, true);
            ctx.apply_lookup(lookup);
        }
    }
    if plan.apply_kern && horizontal {
        apply::kern_table(face, &mut buffer);
    }
    if plan.zero_marks && plan.shaper.zero_width_marks() == ZeroMarks::ByGdefLate {
        zero_marks(&mut buffer);
    }
    apply::propagate_attachments(&mut buffer.pos, direction.is_forward());
    for (info, pos) in buffer.info.iter().zip(buffer.pos.iter_mut()) {
        if info.ignorable != 0 {
            pos.x_advance = 0;
            pos.y_advance = 0;
            if horizontal {
                pos.x_offset = 0;
            } else {
                pos.y_offset = 0;
            }
        }
    }
    if plan.fallback_mark_positioning {
        fallback::position_marks(
            face,
            direction,
            &buffer.info,
            &mut buffer.pos,
            adjust_offsets,
        );
    }
    if !direction.is_forward() {
        buffer.info.reverse();
        buffer.pos.reverse();
    }

    // Default ignorables become invisible: the space glyph with no advance, or dropped.
    let space = face.glyph_index(' ');
    let mut out: Vec<GlyphPosition> = Vec::with_capacity(buffer.info.len());
    for (info, pos) in buffer.info.iter().zip(&buffer.pos) {
        if info.ignorable != 0 {
            if space == 0 {
                continue;
            }
            out.push(GlyphPosition {
                glyph_id: space,
                cluster: info.cluster,
                x_advance: pos.x_advance,
                y_advance: pos.y_advance,
                x_offset: pos.x_offset,
                y_offset: pos.y_offset,
            });
            continue;
        }
        out.push(GlyphPosition {
            glyph_id: info.glyph,
            cluster: info.cluster,
            x_advance: pos.x_advance,
            y_advance: pos.y_advance,
            x_offset: pos.x_offset,
            y_offset: pos.y_offset,
        });
    }
    out
}
