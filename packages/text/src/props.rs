//! Unicode character properties (Unicode 18.0.0, [`UNICODE_VERSION`]), backed by compact generated tables.

use crate::tables::{
    BIDI_BRACKETS, BIDI_CLASS, BIDI_MIRRORING, EAST_ASIAN_WIDTH, EMOJI, FLAGS, GENERAL_CATEGORY,
    LINE_BREAK, SCRIPT, SCRIPT_EXTENSIONS, SCRIPT_SET_ENDS, SCRIPT_SET_ITEMS, VERTICAL_ORIENTATION,
    WORD_BREAK,
};
pub use crate::tables::{
    BidiClass, EastAsianWidth, GeneralCategory, LineBreak, Script, UNICODE_VERSION,
    VerticalOrientation, WordBreak,
};

static SCRIPTS: [Script; Script::ALL.len()] = Script::ALL;

/// The UAX #14 `Line_Break` class of `ch`, before LB1 resolution.
#[must_use]
#[inline]
pub fn line_break(ch: char) -> LineBreak {
    LineBreak::ALL[usize::from(LINE_BREAK.get(ch))]
}

/// The UAX #11 `East_Asian_Width` of `ch`.
#[must_use]
#[inline]
pub fn east_asian_width(ch: char) -> EastAsianWidth {
    EastAsianWidth::ALL[usize::from(EAST_ASIAN_WIDTH.get(ch))]
}

/// Whether `ch` is Fullwidth, Wide or Halfwidth (UAX #14's `$EastAsian`).
#[must_use]
#[inline]
pub fn is_east_asian(ch: char) -> bool {
    matches!(
        east_asian_width(ch),
        EastAsianWidth::F | EastAsianWidth::W | EastAsianWidth::H
    )
}

/// The UAX #9 `Bidi_Class` of `ch`.
#[must_use]
#[inline]
pub fn bidi_class(ch: char) -> BidiClass {
    BidiClass::ALL[usize::from(BIDI_CLASS.get(ch))]
}

/// The `General_Category` of `ch`.
#[must_use]
#[inline]
pub fn general_category(ch: char) -> GeneralCategory {
    GeneralCategory::ALL[usize::from(GENERAL_CATEGORY.get(ch))]
}

impl GeneralCategory {
    /// Whether this is a letter category (`L*`).
    #[must_use]
    pub const fn is_letter(self) -> bool {
        matches!(self, Self::Lu | Self::Ll | Self::Lt | Self::Lm | Self::Lo)
    }

    /// Whether this is a mark category (`M*`).
    #[must_use]
    pub const fn is_mark(self) -> bool {
        matches!(self, Self::Mn | Self::Mc | Self::Me)
    }

    /// Whether this is a number category (`N*`).
    #[must_use]
    pub const fn is_number(self) -> bool {
        matches!(self, Self::Nd | Self::Nl | Self::No)
    }

    /// Whether this is a punctuation category (`P*`).
    #[must_use]
    pub const fn is_punctuation(self) -> bool {
        matches!(
            self,
            Self::Pc | Self::Pd | Self::Ps | Self::Pe | Self::Pi | Self::Pf | Self::Po
        )
    }

    /// Whether this is a symbol category (`S*`).
    #[must_use]
    pub const fn is_symbol(self) -> bool {
        matches!(self, Self::Sm | Self::Sc | Self::Sk | Self::So)
    }
}

/// The UAX #24 `Script` of `ch`.
#[must_use]
#[inline]
pub fn script(ch: char) -> Script {
    Script::ALL[usize::from(SCRIPT.get(ch))]
}

/// The UAX #24 `Script_Extensions` of `ch`: an explicit list, or just [`script`].
#[must_use]
pub fn script_extensions(ch: char) -> &'static [Script] {
    let cp = u32::from(ch);
    let found = SCRIPT_EXTENSIONS.binary_search_by(|&(lo, hi, _)| {
        if hi < cp {
            core::cmp::Ordering::Less
        } else if lo > cp {
            core::cmp::Ordering::Greater
        } else {
            core::cmp::Ordering::Equal
        }
    });
    found.map_or_else(
        |_| {
            let i = usize::from(SCRIPT.get(ch));
            &SCRIPTS[i..=i]
        },
        |i| {
            let set = usize::from(SCRIPT_EXTENSIONS[i].2);
            let start = if set == 0 {
                0
            } else {
                usize::from(SCRIPT_SET_ENDS[set - 1])
            };
            &SCRIPT_SET_ITEMS[start..usize::from(SCRIPT_SET_ENDS[set])]
        },
    )
}

impl Script {
    /// Whether this is `Common`, `Inherited` or `Unknown`, which take the script of their
    /// neighbours during itemization.
    #[must_use]
    pub const fn is_neutral(self) -> bool {
        matches!(self, Self::Common | Self::Inherited | Self::Unknown)
    }
}

/// The UAX #29 `Word_Break` value of `ch`.
#[must_use]
#[inline]
pub fn word_break(ch: char) -> WordBreak {
    WordBreak::ALL[usize::from(WORD_BREAK.get(ch))]
}

/// The UAX #50 `Vertical_Orientation` of `ch`.
#[must_use]
#[inline]
pub fn vertical_orientation(ch: char) -> VerticalOrientation {
    VerticalOrientation::ALL[usize::from(VERTICAL_ORIENTATION.get(ch))]
}

/// UTS #51 emoji properties of one code point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct EmojiProperties(u8);

impl EmojiProperties {
    /// `Emoji`.
    #[must_use]
    pub const fn emoji(self) -> bool {
        self.0 & 1 != 0
    }

    /// `Emoji_Presentation`: displayed as emoji by default.
    #[must_use]
    pub const fn emoji_presentation(self) -> bool {
        self.0 & 2 != 0
    }

    /// `Emoji_Modifier` (skin tones).
    #[must_use]
    pub const fn emoji_modifier(self) -> bool {
        self.0 & 4 != 0
    }

    /// `Emoji_Modifier_Base`.
    #[must_use]
    pub const fn emoji_modifier_base(self) -> bool {
        self.0 & 8 != 0
    }

    /// `Emoji_Component`.
    #[must_use]
    pub const fn emoji_component(self) -> bool {
        self.0 & 16 != 0
    }

    /// `Extended_Pictographic`.
    #[must_use]
    pub const fn extended_pictographic(self) -> bool {
        self.0 & 32 != 0
    }
}

/// The emoji properties of `ch`.
#[must_use]
#[inline]
pub fn emoji_properties(ch: char) -> EmojiProperties {
    EmojiProperties(EMOJI.get(ch))
}

/// Assorted binary properties of one code point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CharFlags(u8);

impl CharFlags {
    /// `Cased`.
    #[must_use]
    pub const fn cased(self) -> bool {
        self.0 & 1 != 0
    }

    /// `Case_Ignorable`.
    #[must_use]
    pub const fn case_ignorable(self) -> bool {
        self.0 & 2 != 0
    }

    /// `Soft_Dotted`.
    #[must_use]
    pub const fn soft_dotted(self) -> bool {
        self.0 & 4 != 0
    }

    /// A non-zero `Canonical_Combining_Class`.
    #[must_use]
    pub const fn combining(self) -> bool {
        self.0 & 8 != 0
    }

    /// `Canonical_Combining_Class=Above` (230).
    #[must_use]
    pub const fn combining_above(self) -> bool {
        self.0 & 16 != 0
    }

    /// `Default_Ignorable_Code_Point`: invisible unless the font supports it.
    #[must_use]
    pub const fn default_ignorable(self) -> bool {
        self.0 & 32 != 0
    }

    /// `White_Space`.
    #[must_use]
    pub const fn white_space(self) -> bool {
        self.0 & 64 != 0
    }

    /// `Alphabetic`.
    #[must_use]
    pub const fn alphabetic(self) -> bool {
        self.0 & 128 != 0
    }
}

/// The binary properties of `ch`.
#[must_use]
#[inline]
pub fn char_flags(ch: char) -> CharFlags {
    CharFlags(FLAGS.get(ch))
}

/// `Bidi_Paired_Bracket_Type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BracketType {
    /// An opening paired bracket.
    Open,
    /// A closing paired bracket.
    Close,
}

/// The `Bidi_Paired_Bracket` of `ch` and its type, if `ch` is a paired bracket.
#[must_use]
pub fn bidi_paired_bracket(ch: char) -> Option<(char, BracketType)> {
    let i = BIDI_BRACKETS.binary_search_by_key(&ch, |e| e.0).ok()?;
    let (_, pair, open) = BIDI_BRACKETS[i];
    Some((
        pair,
        if open {
            BracketType::Open
        } else {
            BracketType::Close
        },
    ))
}

/// The `Bidi_Mirroring_Glyph` of `ch`, if any.
#[must_use]
pub fn bidi_mirror(ch: char) -> Option<char> {
    let i = BIDI_MIRRORING.binary_search_by_key(&ch, |e| e.0).ok()?;
    Some(BIDI_MIRRORING[i].1)
}
