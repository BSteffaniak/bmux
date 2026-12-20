//! Unicode character properties the shaper needs, from the generated tables.

use super::unicode_table::{COMBINING_CLASS, GENERAL_CATEGORY, INDIC, USE};

/// General categories, numbered as `HarfBuzz`'s `hb_unicode_general_category_t`.
#[allow(dead_code)] // The full set documents the numbering the generated table uses.
pub mod gc {
    pub const CONTROL: u8 = 0;
    pub const FORMAT: u8 = 1;
    pub const UNASSIGNED: u8 = 2;
    pub const PRIVATE_USE: u8 = 3;
    pub const SURROGATE: u8 = 4;
    pub const LOWERCASE_LETTER: u8 = 5;
    pub const MODIFIER_LETTER: u8 = 6;
    pub const OTHER_LETTER: u8 = 7;
    pub const TITLECASE_LETTER: u8 = 8;
    pub const UPPERCASE_LETTER: u8 = 9;
    pub const SPACING_MARK: u8 = 10;
    pub const ENCLOSING_MARK: u8 = 11;
    pub const NON_SPACING_MARK: u8 = 12;
    pub const DECIMAL_NUMBER: u8 = 13;
    pub const LETTER_NUMBER: u8 = 14;
    pub const OTHER_NUMBER: u8 = 15;
    pub const MODIFIER_SYMBOL: u8 = 24;
    pub const SPACE_SEPARATOR: u8 = 29;
}

/// Canonical combining classes used by name.
pub mod ccc {
    pub const ATTACHED_BELOW_LEFT: u8 = 200;
    pub const ATTACHED_BELOW: u8 = 202;
    pub const ATTACHED_ABOVE: u8 = 214;
    pub const ATTACHED_ABOVE_RIGHT: u8 = 216;
    pub const BELOW_LEFT: u8 = 218;
    pub const BELOW: u8 = 220;
    pub const BELOW_RIGHT: u8 = 222;
    pub const ABOVE_LEFT: u8 = 228;
    pub const ABOVE: u8 = 230;
    pub const ABOVE_RIGHT: u8 = 232;
    pub const DOUBLE_BELOW: u8 = 233;
    pub const DOUBLE_ABOVE: u8 = 234;
}

fn run_value(table: &[u32], shift: u32, cp: u32) -> u32 {
    let index = table.partition_point(|&e| (e >> shift) <= cp);
    if index == 0 {
        0
    } else {
        table[index - 1] & ((1 << shift) - 1)
    }
}

/// The general category of `cp`.
#[must_use]
pub fn general_category(cp: u32) -> u8 {
    u8::try_from(run_value(&GENERAL_CATEGORY, 5, cp)).unwrap_or(gc::UNASSIGNED)
}

/// Whether a general category is a mark (`Mn`, `Mc`, `Me`).
#[must_use]
pub const fn is_mark_category(category: u8) -> bool {
    matches!(
        category,
        gc::SPACING_MARK | gc::ENCLOSING_MARK | gc::NON_SPACING_MARK
    )
}

/// The canonical combining class of `cp`.
#[must_use]
pub fn combining_class(cp: u32) -> u8 {
    u8::try_from(run_value(&COMBINING_CLASS, 8, cp)).unwrap_or(0)
}

/// `HarfBuzz`'s modified combining class: Hebrew, Arabic, Syriac, Telugu, Thai, Lao and
/// Tibetan classes renumbered so canonical ordering matches the shaping order.
#[must_use]
pub fn modified_combining_class(cp: u32) -> u8 {
    match cp {
        0x1A60 | 0x0FC6 => return 254, // Sakot after tone marks; padma after vowels.
        0x0F39 => return 127,          // Tsa-phru before U+0F74.
        _ => {}
    }
    match combining_class(cp) {
        10 => 22,
        11 => 15,
        12 => 16,
        13 => 17,
        14 => 23,
        15 => 18,
        16 => 19,
        17 => 20,
        18 => 21,
        19 => 14,
        20 => 24,
        21 => 12,
        22 => 25,
        23 => 13,
        24 => 10,
        25 => 11,
        27 => 28,
        28 => 29,
        29 => 30,
        30 => 31,
        31 => 32,
        32 => 33,
        33 => 27,
        84 => 4,
        91 => 5,
        103 => 3,
        130 => 132,
        132 => 131,
        c => c,
    }
}

/// Indic / Khmer / Myanmar (category, position) of `cp`.
#[must_use]
pub fn indic_properties(cp: u32) -> (u8, u8) {
    let v = run_value(&INDIC, 10, cp);
    #[allow(clippy::cast_possible_truncation)] // Six and four bit fields.
    ((v & 0x3F) as u8, (v >> 6) as u8)
}

/// The Universal Shaping Engine category of `cp`.
#[must_use]
pub fn use_category(cp: u32) -> u8 {
    u8::try_from(run_value(&USE, 6, cp)).unwrap_or(0)
}

/// `Default_Ignorable_Code_Point`, minus the Hangul fillers and shorthand format controls
/// that fonts draw as ordinary glyphs (as `HarfBuzz` does).
#[must_use]
pub const fn is_default_ignorable(cp: u32) -> bool {
    matches!(
        cp,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x17B4..=0x17B5
            | 0x180B..=0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFF0..=0xFFF8
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF
    )
}

/// Default ignorables that are kept (not skipped) during `GSUB`: Mongolian free variation
/// selectors, tag characters and the combining grapheme joiner.
#[must_use]
pub const fn is_hidden(cp: u32) -> bool {
    matches!(cp, 0x180B..=0x180D | 0x180F | 0xE0020..=0xE007F | 0x034F)
}

/// Unicode variation selectors (Mongolian free variation selectors are handled as
/// ordinary hidden characters).
#[must_use]
pub const fn is_variation_selector(cp: u32) -> bool {
    matches!(cp, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

/// The `Bidi_Mirroring_Glyph` of `cp` (common pairs), or `cp`.
#[must_use]
pub fn mirror(cp: u32) -> u32 {
    const PAIRS: [(u32, u32); 30] = [
        (0x28, 0x29),
        (0x3C, 0x3E),
        (0x5B, 0x5D),
        (0x7B, 0x7D),
        (0xAB, 0xBB),
        (0x0F3A, 0x0F3B),
        (0x0F3C, 0x0F3D),
        (0x169B, 0x169C),
        (0x2039, 0x203A),
        (0x2045, 0x2046),
        (0x207D, 0x207E),
        (0x208D, 0x208E),
        (0x2208, 0x220B),
        (0x2209, 0x220C),
        (0x220A, 0x220D),
        (0x2264, 0x2265),
        (0x2266, 0x2267),
        (0x2282, 0x2283),
        (0x2286, 0x2287),
        (0x2308, 0x2309),
        (0x230A, 0x230B),
        (0x2329, 0x232A),
        (0x3008, 0x3009),
        (0x300A, 0x300B),
        (0x300C, 0x300D),
        (0x300E, 0x300F),
        (0x3010, 0x3011),
        (0xFF08, 0xFF09),
        (0xFF3B, 0xFF3D),
        (0xFF5B, 0xFF5D),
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

/// The vertical presentation form of `cp`, used when a font has no `vert` feature
/// (`HarfBuzz`'s `vertical_char_for`).
#[must_use]
pub const fn vertical_char_for(cp: u32) -> u32 {
    match cp {
        0x2013 => 0xFE32,
        0x2014 => 0xFE31,
        0x2025 => 0xFE30,
        0x2026 => 0xFE19,
        0x3001 => 0xFE11,
        0x3002 => 0xFE12,
        0x3008 => 0xFE3F,
        0x3009 => 0xFE40,
        0x300A => 0xFE3D,
        0x300B => 0xFE3E,
        0x300C => 0xFE41,
        0x300D => 0xFE42,
        0x300E => 0xFE43,
        0x300F => 0xFE44,
        0x3010 => 0xFE3B,
        0x3011 => 0xFE3C,
        0x3014 => 0xFE39,
        0x3015 => 0xFE3A,
        0x3016 => 0xFE17,
        0x3017 => 0xFE18,
        0xFE4F => 0xFE34,
        0xFF01 => 0xFE15,
        0xFF08 => 0xFE35,
        0xFF09 => 0xFE36,
        0xFF0C => 0xFE10,
        0xFF1A => 0xFE13,
        0xFF1B => 0xFE14,
        0xFF1F => 0xFE16,
        0xFF3B => 0xFE47,
        0xFF3D => 0xFE48,
        0xFF3F => 0xFE33,
        0xFF5B => 0xFE37,
        0xFF5D => 0xFE38,
        _ => cp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_come_from_the_generated_tables() {
        assert_eq!(general_category(u32::from('a')), gc::LOWERCASE_LETTER);
        assert_eq!(general_category(0x0301), gc::NON_SPACING_MARK);
        assert_eq!(general_category(0x093E), gc::SPACING_MARK);
        assert_eq!(general_category(0x0378), gc::UNASSIGNED);
        assert_eq!(combining_class(0x0301), 230);
        assert_eq!(combining_class(0x094D), 9);
        assert_eq!(modified_combining_class(0x05B0), 22); // sheva
        assert_eq!(modified_combining_class(0x05BC), 12); // dagesh
        // Devanagari KA: consonant, base; vowel sign I: matra, pre-base.
        assert_eq!(indic_properties(0x0915), (1, 4));
        assert_eq!(indic_properties(0x093F), (7, 2));
        assert_eq!(indic_properties(0x0930).0, 15); // Ra
        assert_eq!(indic_properties(0x17C1).0, 22); // Khmer VPre
        // Balinese: letter is a base, vowel sign a dependent vowel.
        assert_eq!(use_category(0x1B13), 1);
        assert_eq!(use_category(0x1B44), 12); // adeg adeg: halant
        assert!(is_default_ignorable(0x200D));
        assert!(!is_default_ignorable(0x115F));
    }
}
