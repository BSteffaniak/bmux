//! The shape plan: script shaper selection, feature collection and the compiled map.

use super::map::{Map, MapBuilder, Pause, Selected, flags};
use super::{
    Direction, Feature, Language, Script, arabic, hangul, indic, khmer, myanmar, use_shaper,
};
use crate::face::{Face, tags};
use crate::reader::Tag;
use crate::tables::layout::{Gdef, LayoutTable};

/// The script-specific shaping model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaperKind {
    Default,
    Arabic,
    Hebrew,
    Thai,
    Hangul,
    Indic,
    Khmer,
    Myanmar,
    Use,
}

/// When mark advances are zeroed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZeroMarks {
    None,
    ByGdefEarly,
    ByGdefLate,
}

/// The normalization preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizationMode {
    /// No normalization.
    None,
    /// Compose diacritics, mapping characters the font has directly.
    ComposedDiacritics,
    /// Compose diacritics, always trying to decompose first.
    ComposedDiacriticsNoShortCircuit,
}

impl ShaperKind {
    fn categorize(script: Script, direction: Direction, gsub_script: Option<Tag>) -> Self {
        let dflt_or_latn =
            matches!(gsub_script.map(|t| t.0), Some(t) if &t == b"DFLT" || &t == b"latn");
        match &script.0 {
            b"Arab" | b"Syrc" => {
                if (gsub_script.is_some_and(|t| &t.0 != b"DFLT") || script == Script::ARABIC)
                    && direction.is_horizontal()
                {
                    Self::Arabic
                } else {
                    Self::Default
                }
            }
            b"Thai" | b"Laoo" => Self::Thai,
            b"Hang" => Self::Hangul,
            b"Hebr" => Self::Hebrew,
            b"Beng" | b"Deva" | b"Gujr" | b"Guru" | b"Knda" | b"Mlym" | b"Orya" | b"Taml"
            | b"Telu" => {
                if dflt_or_latn {
                    Self::Default
                } else if gsub_script.is_some_and(|t| t.0[3] == b'3') {
                    Self::Use
                } else {
                    Self::Indic
                }
            }
            b"Khmr" => Self::Khmer,
            b"Mymr" => {
                if dflt_or_latn || gsub_script.is_some_and(|t| &t.0 == b"mymr") {
                    Self::Default
                } else {
                    Self::Myanmar
                }
            }
            code if use_shaper::is_use_script(*code) => {
                if dflt_or_latn {
                    Self::Default
                } else {
                    Self::Use
                }
            }
            _ => Self::Default,
        }
    }

    pub const fn zero_width_marks(self) -> ZeroMarks {
        match self {
            Self::Indic | Self::Khmer | Self::Hangul => ZeroMarks::None,
            Self::Myanmar | Self::Use => ZeroMarks::ByGdefEarly,
            Self::Default | Self::Arabic | Self::Hebrew | Self::Thai => ZeroMarks::ByGdefLate,
        }
    }

    pub const fn fallback_position(self) -> bool {
        matches!(self, Self::Default | Self::Arabic | Self::Hebrew)
    }

    pub const fn normalization_mode(self) -> NormalizationMode {
        match self {
            Self::Hangul => NormalizationMode::None,
            Self::Indic | Self::Khmer | Self::Myanmar | Self::Use => {
                NormalizationMode::ComposedDiacriticsNoShortCircuit
            }
            _ => NormalizationMode::ComposedDiacritics,
        }
    }

    const fn gpos_tag(self) -> Option<Tag> {
        match self {
            Self::Hebrew => Some(Tag::new(b"hebr")),
            _ => None,
        }
    }
}

/// Per-shaper plan data.
#[derive(Debug, Clone, Default)]
pub enum ShaperData {
    #[default]
    None,
    Arabic(arabic::ArabicPlan),
    Indic(Box<indic::IndicPlan>),
    Khmer(khmer::KhmerPlan),
    Use(use_shaper::UsePlan),
    Hangul(hangul::HangulPlan),
}

/// A compiled shape plan.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // HarfBuzz's plan flags.
pub struct Plan<'a> {
    pub script: Script,
    pub direction: Direction,
    pub shaper: ShaperKind,
    pub map: Map,
    pub gsub: Option<Selected<'a>>,
    pub gpos: Option<Selected<'a>>,
    pub gdef: Gdef<'a>,
    pub data: ShaperData,
    pub apply_gpos: bool,
    pub apply_kern: bool,
    pub zero_marks: bool,
    pub fallback_mark_positioning: bool,
    pub adjust_mark_positioning_when_zeroing: bool,
    pub fallback_glyph_classes: bool,
    pub has_gpos_mark: bool,
    pub frac_mask: u32,
    pub numr_mask: u32,
    pub dnom_mask: u32,
    pub rtlm_mask: u32,
    pub has_vert: bool,
}

impl<'a> Plan<'a> {
    /// Plan shaping `script` in `direction` with `face`.
    #[allow(clippy::too_many_lines)] // HarfBuzz's collect_features, in order.
    pub fn new(
        face: &Face<'a>,
        script: Script,
        direction: Direction,
        language: Option<Language>,
        user_features: &[Feature],
    ) -> Self {
        let gdef = face.table(tags::GDEF).map(Gdef::parse).unwrap_or_default();
        let script_tags = script.opentype_tags();
        let lang = language.map(|l| l.0);
        let gsub = face
            .table(tags::GSUB)
            .and_then(|d| LayoutTable::parse(d, 7))
            .map(|table| Selected::new(table, &script_tags, lang));
        let gpos = face
            .table(tags::GPOS)
            .and_then(|d| LayoutTable::parse(d, 9))
            .map(|table| Selected::new(table, &script_tags, lang));
        let shaper = ShaperKind::categorize(
            script,
            direction,
            gsub.as_ref().and_then(|g| g.chosen_script),
        );

        let mut map = MapBuilder::default();
        map.enable_feature(Tag::new(b"rvrn"), 0);
        map.add_gsub_pause(Pause::None);
        match direction {
            Direction::Ltr => {
                map.enable_feature(Tag::new(b"ltra"), 0);
                map.enable_feature(Tag::new(b"ltrm"), 0);
            }
            Direction::Rtl => {
                map.enable_feature(Tag::new(b"rtla"), 0);
                map.add_feature(Tag::new(b"rtlm"), 0, 1);
            }
            Direction::Ttb | Direction::Btt => {}
        }
        map.add_feature(Tag::new(b"frac"), 0, 1);
        map.add_feature(Tag::new(b"numr"), 0, 1);
        map.add_feature(Tag::new(b"dnom"), 0, 1);
        // `rand` takes the maximum value so alternates are random.
        map.add_feature(
            Tag::new(b"rand"),
            flags::GLOBAL | flags::RANDOM,
            super::map::MAX_VALUE,
        );
        let has_feature = |tag: Tag| {
            gsub.as_ref()
                .is_some_and(|g| g.feature_index(tag).is_some())
                || gpos
                    .as_ref()
                    .is_some_and(|g| g.feature_index(tag).is_some())
        };
        match shaper {
            ShaperKind::Arabic => arabic::collect_features(&mut map, script, &has_feature),
            ShaperKind::Hangul => hangul::collect_features(&mut map),
            ShaperKind::Indic => indic::collect_features(&mut map),
            ShaperKind::Khmer => khmer::collect_features(&mut map),
            ShaperKind::Myanmar => myanmar::collect_features(&mut map),
            ShaperKind::Use => use_shaper::collect_features(&mut map),
            ShaperKind::Default | ShaperKind::Hebrew | ShaperKind::Thai => {}
        }
        for tag in [b"abvm", b"blwm", b"ccmp", b"locl"] {
            map.add_feature(Tag::new(tag), flags::GLOBAL, 1);
        }
        for tag in [b"mark", b"mkmk"] {
            map.add_feature(Tag::new(tag), flags::GLOBAL | flags::MANUAL_JOINERS, 1);
        }
        map.add_feature(Tag::new(b"rlig"), flags::GLOBAL, 1);
        if direction.is_horizontal() {
            for tag in [b"calt", b"clig", b"curs", b"dist"] {
                map.add_feature(Tag::new(tag), flags::GLOBAL, 1);
            }
            map.add_feature(Tag::new(b"kern"), flags::GLOBAL | flags::HAS_FALLBACK, 1);
            for tag in [b"liga", b"rclt"] {
                map.add_feature(Tag::new(tag), flags::GLOBAL, 1);
            }
        } else {
            map.add_feature(Tag::new(b"vert"), flags::GLOBAL | flags::GLOBAL_SEARCH, 1);
        }
        for f in user_features {
            let global = f.start == 0 && f.end == u32::MAX;
            map.add_feature(f.tag, if global { flags::GLOBAL } else { 0 }, f.value);
        }
        match shaper {
            ShaperKind::Indic => indic::override_features(&mut map),
            ShaperKind::Khmer => khmer::override_features(&mut map),
            ShaperKind::Hangul => hangul::override_features(&mut map),
            _ => {}
        }
        let map = map.compile([gsub.as_ref(), gpos.as_ref()], face.coords());

        let kern_tag = if direction.is_horizontal() {
            Tag::new(b"kern")
        } else {
            Tag::new(b"vkrn")
        };
        let has_gpos_kern = map.feature_index(1, kern_tag).is_some();
        let disable_gpos = shaper
            .gpos_tag()
            .is_some_and(|tag| gpos.as_ref().and_then(|g| g.chosen_script) != Some(tag));
        let has_gpos = !disable_gpos && gpos.is_some();
        let apply_gpos = has_gpos;
        let apply_kern = (!has_gpos_kern || !apply_gpos)
            && face.table(tags::KERN).is_some()
            && map.mask(kern_tag).0 != 0;
        let script_zero_marks = shaper.zero_width_marks() != ZeroMarks::None;
        let adjust = !apply_gpos;
        let mut plan = Self {
            script,
            direction,
            shaper,
            gsub,
            gpos,
            gdef,
            data: ShaperData::None,
            apply_gpos,
            apply_kern,
            zero_marks: script_zero_marks,
            fallback_mark_positioning: adjust && shaper.fallback_position(),
            adjust_mark_positioning_when_zeroing: adjust,
            fallback_glyph_classes: !gdef.has_glyph_classes(),
            has_gpos_mark: map.one_mask(Tag::new(b"mark")) != 0,
            frac_mask: map.one_mask(Tag::new(b"frac")),
            numr_mask: map.one_mask(Tag::new(b"numr")),
            dnom_mask: map.one_mask(Tag::new(b"dnom")),
            rtlm_mask: map.one_mask(Tag::new(b"rtlm")),
            has_vert: map.one_mask(Tag::new(b"vert")) != 0,
            map,
        };
        plan.data = match shaper {
            ShaperKind::Arabic => ShaperData::Arabic(arabic::ArabicPlan::new(&plan)),
            ShaperKind::Indic => ShaperData::Indic(Box::new(indic::IndicPlan::new(&plan))),
            ShaperKind::Khmer => ShaperData::Khmer(khmer::KhmerPlan::new(&plan)),
            ShaperKind::Use => ShaperData::Use(use_shaper::UsePlan::new(&plan)),
            ShaperKind::Hangul => ShaperData::Hangul(hangul::HangulPlan::new(&plan)),
            _ => ShaperData::None,
        };
        plan
    }

    /// The chosen `GSUB` script tag.
    pub fn gsub_script(&self) -> Option<Tag> {
        self.gsub.as_ref().and_then(|g| g.chosen_script)
    }

    /// Whether the `GSUB` script was found (not a fallback).
    pub fn gsub_found(&self) -> bool {
        self.gsub.as_ref().is_some_and(|g| g.found_script)
    }
}
