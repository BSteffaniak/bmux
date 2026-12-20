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
//! Supported: the default shaping model (Latin, Cyrillic, Greek, CJK, and every script
//! without a complex shaper), Arabic-style joining (Arabic, Syriac, N'Ko, Mongolian and
//! other joining scripts) with `isol` / `fina` / `medi` / `init` / `rlig` / `calt` stages,
//! all `GSUB` lookup types (single, multiple, alternate, ligature, context, chained
//! context, extension, reverse chaining) and all `GPOS` lookup types (single, pair,
//! cursive, mark-to-base, mark-to-ligature, mark-to-mark, context, chained context,
//! extension), lookup flags and mark filtering sets, feature variations, device-table
//! variation deltas, `kern` table fallback, Unicode variation sequences, and mirroring
//! for right-to-left text.
//!
//! Not yet supported (documented follow-ups): the Indic, Khmer, Myanmar, Hangul-jamo,
//! Thai / Lao and Universal Shaping Engine reordering models (those scripts shape with the
//! default model, which handles fonts that need no reordering), Unicode normalization
//! (decomposing characters the font lacks), vertical layout features, and fallback mark
//! positioning for fonts without `GPOS`.

mod apply;
pub mod arabic;
mod joining_table;

use crate::face::{Face, tags};
use crate::reader::Tag;
use crate::tables::layout::{Gdef, LayoutTable, glyph_class};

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
            b"Beng" => vec![t(b"bng2"), t(b"beng")],
            b"Deva" => vec![t(b"dev2"), t(b"deva")],
            b"Gujr" => vec![t(b"gjr2"), t(b"gujr")],
            b"Guru" => vec![t(b"gur2"), t(b"guru")],
            b"Knda" => vec![t(b"knd2"), t(b"knda")],
            b"Mlym" => vec![t(b"mlm2"), t(b"mlym")],
            b"Orya" => vec![t(b"ory2"), t(b"orya")],
            b"Taml" => vec![t(b"tml2"), t(b"taml")],
            b"Telu" => vec![t(b"tel2"), t(b"telu")],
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

/// A glyph being shaped.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Info {
    pub glyph: u16,
    pub cluster: u32,
    pub codepoint: u32,
    pub mask: u32,
    pub class: u8,
    pub lig_id: u8,
    pub lig_comp: u8,
    /// 0 none, 1 ZWJ, 2 ZWNJ, 3 other default ignorable.
    pub ignorable: u8,
}

/// Its position.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pos {
    pub x_advance: i32,
    pub y_advance: i32,
    pub x_offset: i32,
    pub y_offset: i32,
    pub attach_type: u8,
    pub attach_chain: i16,
}

pub(crate) const ATTACH_MARK: u8 = 1;
pub(crate) const ATTACH_CURSIVE: u8 = 2;

/// One feature in the shaping plan.
#[derive(Debug, Clone)]
struct PlanFeature {
    tag: Tag,
    mask: u32,
    value: u32,
    manual_zwj: bool,
}

const fn is_default_ignorable(cp: u32) -> u8 {
    match cp {
        0x200D => 1,
        0x200C => 2,
        0x00AD
        | 0x034F
        | 0x061C
        | 0x115F
        | 0x1160
        | 0x17B4
        | 0x17B5
        | 0x180B..=0x180F
        | 0x200B
        | 0x200E
        | 0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x206F
        | 0x3164
        | 0xFE00..=0xFE0F
        | 0xFEFF
        | 0xFFA0
        | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF => 3,
        _ => 0,
    }
}

const fn is_variation_selector(cp: u32) -> bool {
    matches!(cp, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF | 0x180B..=0x180D | 0x180F)
}

fn mirror(cp: u32) -> u32 {
    const PAIRS: [(u32, u32); 18] = [
        (0x28, 0x29),
        (0x3C, 0x3E),
        (0x5B, 0x5D),
        (0x7B, 0x7D),
        (0xAB, 0xBB),
        (0x2039, 0x203A),
        (0x2045, 0x2046),
        (0x207D, 0x207E),
        (0x208D, 0x208E),
        (0x2208, 0x220B),
        (0x2264, 0x2265),
        (0x2329, 0x232A),
        (0x3008, 0x3009),
        (0x300A, 0x300B),
        (0x300C, 0x300D),
        (0x300E, 0x300F),
        (0x3010, 0x3011),
        (0xFF08, 0xFF09),
    ];
    for (a, b) in PAIRS {
        if cp == a {
            return b;
        }
        if cp == b {
            return a;
        }
    }
    cp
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
#[allow(clippy::too_many_lines)] // The shaping pipeline, stage by stage.
#[must_use]
pub fn shape_directed(
    text: &str,
    script: Script,
    rtl: bool,
    language: Option<Language>,
    features: &[Feature],
    face: &Face<'_>,
) -> Vec<GlyphPosition> {
    let gdef = face.table(tags::GDEF).map(Gdef::parse).unwrap_or_default();
    let gsub = face
        .table(tags::GSUB)
        .and_then(|d| LayoutTable::parse(d, 7));
    let gpos = face
        .table(tags::GPOS)
        .and_then(|d| LayoutTable::parse(d, 9));

    // Map characters, folding variation selectors into their base.
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut infos: Vec<Info> = Vec::with_capacity(chars.len());
    let mut k = 0;
    while k < chars.len() {
        let (offset, ch) = chars[k];
        let mut cp = u32::from(ch);
        if rtl {
            let m = mirror(cp);
            if m != cp && char::from_u32(m).is_some_and(|c| face.glyph_index(c) != 0) {
                cp = m;
            }
        }
        let mapped_char = char::from_u32(cp).unwrap_or(ch);
        let mut glyph = face.glyph_index(mapped_char);
        if let Some(&(_, next)) = chars.get(k + 1)
            && is_variation_selector(u32::from(next))
        {
            if let Some(v) = face.glyph_variant(mapped_char, next) {
                glyph = v;
            }
            k += 1;
        }
        infos.push(Info {
            glyph,
            cluster: u32::try_from(offset).unwrap_or(u32::MAX),
            codepoint: cp,
            ignorable: is_default_ignorable(cp),
            ..Info::default()
        });
        k += 1;
    }
    if infos.is_empty() {
        return Vec::new();
    }
    form_clusters(&mut infos);

    // Glyph classes: GDEF, else synthesized from Unicode (transparent = mark).
    let synth = !gdef.has_glyph_classes();
    let classify = |info: &mut Info| {
        info.class = if synth {
            if arabic::joining_type(info.codepoint) == arabic::JoiningType::T && info.ignorable == 0
            {
                glyph_class::MARK
            } else {
                glyph_class::BASE
            }
        } else {
            gdef.glyph_class(info.glyph)
        };
    };
    infos.iter_mut().for_each(classify);

    // Plan features.
    let script_tags = script.opentype_tags();
    let lang = language.map(|l| l.0);
    let joining = script.is_joining();
    let mut stages_gsub: Vec<Vec<Tag>> = Vec::new();
    let t = |s: &[u8; 4]| Tag::new(s);
    stages_gsub.push(vec![t(b"rvrn")]);
    stages_gsub.push(if rtl {
        vec![t(b"rtla"), t(b"rtlm")]
    } else {
        vec![t(b"ltra"), t(b"ltrm")]
    });
    stages_gsub.push(vec![t(b"frac"), t(b"numr"), t(b"dnom")]);
    if joining {
        stages_gsub.push(vec![t(b"stch")]);
        stages_gsub.push(vec![t(b"ccmp"), t(b"locl")]);
        for f in [
            b"isol", b"fina", b"fin2", b"fin3", b"medi", b"med2", b"init",
        ] {
            stages_gsub.push(vec![t(f)]);
        }
        stages_gsub.push(vec![t(b"rlig")]);
        stages_gsub.push(vec![t(b"calt")]);
        stages_gsub.push(vec![t(b"rclt"), t(b"liga"), t(b"clig"), t(b"mset")]);
    } else {
        stages_gsub.push(vec![
            t(b"ccmp"),
            t(b"locl"),
            t(b"rlig"),
            t(b"rclt"),
            t(b"calt"),
            t(b"clig"),
            t(b"liga"),
        ]);
    }
    let gpos_defaults = [
        t(b"abvm"),
        t(b"blwm"),
        t(b"mark"),
        t(b"mkmk"),
        t(b"curs"),
        t(b"dist"),
        t(b"kern"),
    ];
    let default_on: Vec<Tag> = {
        let mut v = vec![
            t(b"rvrn"),
            t(b"ccmp"),
            t(b"locl"),
            t(b"rlig"),
            t(b"rclt"),
            t(b"calt"),
            t(b"clig"),
            t(b"liga"),
            t(b"abvm"),
            t(b"blwm"),
            t(b"mark"),
            t(b"mkmk"),
            t(b"curs"),
            t(b"dist"),
            t(b"kern"),
        ];
        v.extend(if rtl {
            [t(b"rtla"), t(b"rtlm")]
        } else {
            [t(b"ltra"), t(b"ltrm")]
        });
        if joining {
            v.extend([
                t(b"stch"),
                t(b"isol"),
                t(b"fina"),
                t(b"fin2"),
                t(b"fin3"),
                t(b"medi"),
                t(b"med2"),
                t(b"init"),
                t(b"mset"),
            ]);
        }
        v
    };
    // Collect user features into stages.
    let mut user_gsub: Vec<Tag> = Vec::new();
    for f in features {
        let known =
            stages_gsub.iter().flatten().any(|&x| x == f.tag) || gpos_defaults.contains(&f.tag);
        if !known && !user_gsub.contains(&f.tag) {
            user_gsub.push(f.tag);
        }
    }
    if let Some(last) = stages_gsub.last_mut() {
        last.extend(user_gsub.iter().copied());
    }

    // Allocate mask bits.
    let mut plan: Vec<PlanFeature> = Vec::new();
    let mut next_bit = 1u32;
    let mut global_mask = 0u32;
    let all_tags: Vec<Tag> = stages_gsub
        .iter()
        .flatten()
        .copied()
        .chain(gpos_defaults)
        .chain(user_gsub.iter().copied())
        .collect();
    for tag in all_tags {
        if plan.iter().any(|p| p.tag == tag) {
            continue;
        }
        let mut value = u32::from(default_on.contains(&tag));
        let mut ranged = Vec::new();
        for f in features.iter().filter(|f| f.tag == tag) {
            if f.start == 0 && f.end == u32::MAX {
                value = f.value;
                ranged.clear();
            } else {
                ranged.push(*f);
            }
        }
        if value == 0 && ranged.iter().all(|f| f.value == 0) {
            continue;
        }
        if next_bit == 0 {
            break;
        }
        let mask = next_bit;
        next_bit = next_bit.checked_shl(1).unwrap_or(0);
        let positional = joining
            && matches!(
                &tag.0,
                b"isol" | b"fina" | b"fin2" | b"fin3" | b"medi" | b"med2" | b"init"
            );
        if value != 0 && !positional && ranged.is_empty() {
            global_mask |= mask;
        }
        for info in &mut infos {
            for f in &ranged {
                if info.cluster >= f.start && info.cluster < f.end {
                    if f.value == 0 {
                        info.mask &= !mask;
                    } else {
                        info.mask |= mask;
                    }
                }
            }
        }
        if !ranged.is_empty() && value != 0 {
            for info in &mut infos {
                if !ranged
                    .iter()
                    .any(|f| info.cluster >= f.start && info.cluster < f.end)
                {
                    info.mask |= mask;
                }
            }
        }
        plan.push(PlanFeature {
            tag,
            mask,
            value: value.max(ranged.iter().map(|f| f.value).max().unwrap_or(0)),
            manual_zwj: matches!(
                &tag.0,
                b"rlig" | b"calt" | b"isol" | b"fina" | b"medi" | b"init"
            ),
        });
    }
    for info in &mut infos {
        info.mask |= global_mask;
    }
    if joining {
        let cps: Vec<u32> = infos.iter().map(|i| i.codepoint).collect();
        let forms = arabic::forms(&cps);
        for (info, form) in infos.iter_mut().zip(forms) {
            let tag = match form {
                arabic::Form::Isolated => b"isol",
                arabic::Form::Final => b"fina",
                arabic::Form::Medial => b"medi",
                arabic::Form::Initial => b"init",
                arabic::Form::None => continue,
            };
            if let Some(p) = plan.iter().find(|p| p.tag == Tag::new(tag)) {
                info.mask |= p.mask;
            }
        }
    }

    let mut buffer = apply::Buffer {
        info: infos,
        pos: Vec::new(),
        next_lig_id: 1,
    };
    let coords = face.coords();

    // GSUB.
    if let Some(gsub) = gsub {
        let (required, lang_features) = gsub.language_features(&script_tags, lang);
        for stage in &stages_gsub {
            let mut lookups: Vec<(u16, u32, u32, bool)> = Vec::new();
            for &tag in stage {
                let Some(p) = plan.iter().find(|p| p.tag == tag) else {
                    continue;
                };
                for &fi in required.iter().chain(&lang_features) {
                    if gsub.feature_tag(fi) == Some(tag) {
                        for l in gsub.feature_lookups(fi, coords) {
                            lookups.push((l, p.mask, p.value, p.manual_zwj));
                        }
                    }
                }
            }
            lookups.sort_by_key(|l| l.0);
            let mut merged: Vec<(u16, u32, u32, bool)> = Vec::new();
            for l in lookups {
                match merged.last_mut() {
                    Some(m) if m.0 == l.0 => m.1 |= l.1,
                    _ => merged.push(l),
                }
            }
            for (index, mask, value, manual_zwj) in merged {
                let mut ctx = apply::Ctx::new(face, gsub, gdef, &mut buffer, false);
                ctx.feature_value = value;
                ctx.auto_zwj = !manual_zwj;
                ctx.apply_lookup(index, mask);
            }
        }
        if synth {
            // Classes of substituted glyphs stay as synthesized from their characters.
        } else {
            for info in &mut buffer.info {
                info.class = gdef.glyph_class(info.glyph);
            }
        }
    }

    // Default advances.
    buffer.pos = buffer
        .info
        .iter()
        .map(|i| Pos {
            #[allow(clippy::cast_possible_truncation)] // Advances are font-unit sized.
            x_advance: face.advance(i.glyph).round() as i32,
            ..Pos::default()
        })
        .collect();

    // GPOS, or the legacy kern table.
    let mut kerned = false;
    if let Some(gpos) = gpos {
        let (required, lang_features) = gpos.language_features(&script_tags, lang);
        let mut lookups: Vec<(u16, u32)> = Vec::new();
        for p in &plan {
            for &fi in required.iter().chain(&lang_features) {
                if gpos.feature_tag(fi) == Some(p.tag) {
                    if p.tag == t(b"kern") {
                        kerned = true;
                    }
                    for l in gpos.feature_lookups(fi, coords) {
                        lookups.push((l, p.mask));
                    }
                }
            }
        }
        lookups.sort_by_key(|l| l.0);
        let mut merged: Vec<(u16, u32)> = Vec::new();
        for l in lookups {
            match merged.last_mut() {
                Some(m) if m.0 == l.0 => m.1 |= l.1,
                _ => merged.push(l),
            }
        }
        for (index, mask) in merged {
            let mut ctx = apply::Ctx::new(face, gpos, gdef, &mut buffer, true);
            ctx.apply_lookup(index, mask);
        }
    }
    let kern_on = plan.iter().any(|p| p.tag == t(b"kern"));
    if !kerned && kern_on {
        apply::kern_table(face, &mut buffer);
    }
    // Zero mark advances (GDEF marks), then resolve attachments.
    for (info, pos) in buffer.info.iter().zip(buffer.pos.iter_mut()) {
        if info.class == glyph_class::MARK && gpos.is_some() {
            pos.x_advance = 0;
            pos.y_advance = 0;
        }
    }
    apply::propagate_attachments(&mut buffer.pos, !rtl);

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
                ..GlyphPosition::default()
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
    if rtl {
        out.reverse();
    }
    out
}

/// Total advance of a shaped run, in font units.
#[must_use]
pub fn advance_width(glyphs: &[GlyphPosition]) -> i64 {
    glyphs.iter().map(|g| i64::from(g.x_advance)).sum()
}

/// Merge grapheme continuations (marks, ZWJ sequences, emoji modifiers and tags) into the
/// cluster of their base, as `HarfBuzz`'s default cluster level does.
fn form_clusters(infos: &mut [Info]) {
    for k in 1..infos.len() {
        let cp = infos[k].codepoint;
        let prev = infos[k - 1].codepoint;
        let continues = (arabic::joining_type(cp) == arabic::JoiningType::T
            && infos[k].ignorable == 0)
            || cp == 0x200D
            || prev == 0x200D
            || (0x1F3FB..=0x1F3FF).contains(&cp)
            || (0xE0020..=0xE007F).contains(&cp);
        if continues {
            infos[k].cluster = infos[k - 1].cluster;
        }
    }
}
