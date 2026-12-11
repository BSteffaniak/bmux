//! What a cell's glyph draws, at sub-cell resolution, and the glyphs that redraw it.
//!
//! The resampler reads every source cell as a [`Class`]: blank, text, a shade, a block element,
//! a Braille pattern or a box-drawing glyph. Structural classes have an *ink pattern*, an 8x8
//! bit grid over the cell (bit `row * 8 + column`), so they can be sampled at any position and
//! redrawn at another size: blocks through [`best_block_glyph`], Braille and box strokes through
//! dot masks, box glyphs on axis-aligned grids through their arms ([`compose_box`]). Text has no
//! inner structure: it inks its whole cell.

use crate::subcell::{braille_dot_bit, braille_glyph, half_block_glyph, quadrant_glyph};

/// An arm reaching the top edge of a box-drawing cell.
pub const UP: u8 = 1;
/// An arm reaching the bottom edge.
pub const DOWN: u8 = 2;
/// An arm reaching the left edge.
pub const LEFT: u8 = 4;
/// An arm reaching the right edge.
pub const RIGHT: u8 = 8;

/// The stroke weight of a box-drawing glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Light,
    Heavy,
    Double,
}

/// What a source cell's glyph draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// A space, or nothing: no ink.
    Blank,
    /// Any other grapheme: ink over the whole cell, no inner structure.
    Text,
    /// A shade (`░▒▓`), by level 1 to 3: a texture, repeated as it is.
    Shade(u8),
    /// A block element, as its 8x8 ink pattern.
    Block(u64),
    /// A Braille pattern, as its dot mask.
    Braille(u8),
    /// A box-drawing glyph: the edges its arms reach, its weight, and whether its corner is
    /// rounded.
    Box {
        arms: u8,
        family: Family,
        rounded: bool,
    },
}

/// Every bit of the 8x8 grid.
pub const FULL: u64 = u64::MAX;

/// The bits of columns `x0..x1` and rows `y0..y1` (eighths of the cell).
pub const fn rect(x0: u32, x1: u32, y0: u32, y1: u32) -> u64 {
    let mut bits = 0;
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            bits |= 1 << (y * 8 + x);
            x += 1;
        }
        y += 1;
    }
    bits
}

const TOP_LEFT: u64 = rect(0, 4, 0, 4);
const TOP_RIGHT: u64 = rect(4, 8, 0, 4);
const BOTTOM_LEFT: u64 = rect(0, 4, 4, 8);
const BOTTOM_RIGHT: u64 = rect(4, 8, 4, 8);

/// Block glyphs a dot grid may be redrawn with, each with its pattern. Earlier entries win ties,
/// so halves and quadrants are preferred to eighths.
const BLOCKS: [(char, u64); 25] = [
    (' ', 0),
    ('█', FULL),
    ('▀', rect(0, 8, 0, 4)),
    ('▄', rect(0, 8, 4, 8)),
    ('▌', rect(0, 4, 0, 8)),
    ('▐', rect(4, 8, 0, 8)),
    ('▘', TOP_LEFT),
    ('▝', TOP_RIGHT),
    ('▖', BOTTOM_LEFT),
    ('▗', BOTTOM_RIGHT),
    ('▚', TOP_LEFT | BOTTOM_RIGHT),
    ('▞', TOP_RIGHT | BOTTOM_LEFT),
    ('▛', TOP_LEFT | TOP_RIGHT | BOTTOM_LEFT),
    ('▜', TOP_LEFT | TOP_RIGHT | BOTTOM_RIGHT),
    ('▙', TOP_LEFT | BOTTOM_LEFT | BOTTOM_RIGHT),
    ('▟', TOP_RIGHT | BOTTOM_LEFT | BOTTOM_RIGHT),
    ('▁', rect(0, 8, 7, 8)),
    ('▂', rect(0, 8, 6, 8)),
    ('▃', rect(0, 8, 5, 8)),
    ('▅', rect(0, 8, 3, 8)),
    ('▆', rect(0, 8, 2, 8)),
    ('▇', rect(0, 8, 1, 8)),
    ('▔', rect(0, 8, 0, 1)),
    ('▏', rect(0, 1, 0, 8)),
    ('▕', rect(7, 8, 0, 8)),
];

/// Left eighths `▎▍▋▊▉` (2, 3, 5, 6, 7 eighths), matched after [`BLOCKS`].
const LEFT_EIGHTHS: [(char, u64); 5] = [
    ('▎', rect(0, 2, 0, 8)),
    ('▍', rect(0, 3, 0, 8)),
    ('▋', rect(0, 5, 0, 8)),
    ('▊', rect(0, 6, 0, 8)),
    ('▉', rect(0, 7, 0, 8)),
];

/// Classify a cell's symbol.
pub fn classify(symbol: &str) -> Class {
    let mut chars = symbol.chars();
    let Some(first) = chars.next() else {
        return Class::Blank;
    };
    if chars.next().is_some() {
        return Class::Text;
    }
    let code = u32::from(first);
    match first {
        ' ' => Class::Blank,
        '\u{2800}'..='\u{28ff}' => Class::Braille(u8::try_from(code - 0x2800).unwrap_or(0)),
        '░' => Class::Shade(1),
        '▒' => Class::Shade(2),
        '▓' => Class::Shade(3),
        '\u{2580}'..='\u{259f}' => block_pattern(first).map_or(Class::Text, Class::Block),
        '\u{2500}'..='\u{257f}' => {
            box_arms(first).map_or(Class::Text, |(arms, family, rounded)| Class::Box {
                arms,
                family,
                rounded,
            })
        }
        _ => Class::Text,
    }
}

/// The 8x8 pattern of a block element.
fn block_pattern(glyph: char) -> Option<u64> {
    let code = u32::from(glyph);
    Some(match glyph {
        '▀' => rect(0, 8, 0, 4),
        // Lower one to eight eighths.
        '\u{2581}'..='\u{2588}' => rect(0, 8, 8 - (code - 0x2580), 8),
        // Left seven down to one eighths.
        '\u{2589}'..='\u{258f}' => rect(0, 8 - (code - 0x2588), 0, 8),
        '▐' => rect(4, 8, 0, 8),
        '▔' => rect(0, 8, 0, 1),
        '▕' => rect(7, 8, 0, 8),
        '▖' => BOTTOM_LEFT,
        '▗' => BOTTOM_RIGHT,
        '▘' => TOP_LEFT,
        '▙' => TOP_LEFT | BOTTOM_LEFT | BOTTOM_RIGHT,
        '▚' => TOP_LEFT | BOTTOM_RIGHT,
        '▛' => TOP_LEFT | TOP_RIGHT | BOTTOM_LEFT,
        '▜' => TOP_LEFT | TOP_RIGHT | BOTTOM_RIGHT,
        '▝' => TOP_RIGHT,
        '▞' => TOP_RIGHT | BOTTOM_LEFT,
        '▟' => TOP_RIGHT | BOTTOM_LEFT | BOTTOM_RIGHT,
        _ => return None,
    })
}

/// The arms, weight and rounding of a box-drawing glyph; `None` for the diagonals.
fn box_arms(glyph: char) -> Option<(u8, Family, bool)> {
    use Family::{Double, Heavy, Light};
    let code = u32::from(glyph);
    // Weight groups list the light form first and the heavy (or double) form last; the mixed
    // forms between them are drawn light.
    let weighted = |arms: u8, heavy: u32, family: Family| {
        Some((arms, if code == heavy { family } else { Light }, false))
    };
    match glyph {
        '─' | '┄' | '┈' | '╌' | '╼' | '╾' => Some((LEFT | RIGHT, Light, false)),
        '━' | '┅' | '┉' | '╍' => Some((LEFT | RIGHT, Heavy, false)),
        '│' | '┆' | '┊' | '╎' | '╽' | '╿' => Some((UP | DOWN, Light, false)),
        '┃' | '┇' | '┋' | '╏' => Some((UP | DOWN, Heavy, false)),
        '\u{250c}'..='\u{250f}' => weighted(DOWN | RIGHT, 0x250f, Heavy),
        '\u{2510}'..='\u{2513}' => weighted(DOWN | LEFT, 0x2513, Heavy),
        '\u{2514}'..='\u{2517}' => weighted(UP | RIGHT, 0x2517, Heavy),
        '\u{2518}'..='\u{251b}' => weighted(UP | LEFT, 0x251b, Heavy),
        '\u{251c}'..='\u{2523}' => weighted(UP | DOWN | RIGHT, 0x2523, Heavy),
        '\u{2524}'..='\u{252b}' => weighted(UP | DOWN | LEFT, 0x252b, Heavy),
        '\u{252c}'..='\u{2533}' => weighted(DOWN | LEFT | RIGHT, 0x2533, Heavy),
        '\u{2534}'..='\u{253b}' => weighted(UP | LEFT | RIGHT, 0x253b, Heavy),
        '\u{253c}'..='\u{254b}' => weighted(UP | DOWN | LEFT | RIGHT, 0x254b, Heavy),
        '═' => Some((LEFT | RIGHT, Double, false)),
        '║' => Some((UP | DOWN, Double, false)),
        '\u{2552}'..='\u{2554}' => weighted(DOWN | RIGHT, 0x2554, Double),
        '\u{2555}'..='\u{2557}' => weighted(DOWN | LEFT, 0x2557, Double),
        '\u{2558}'..='\u{255a}' => weighted(UP | RIGHT, 0x255a, Double),
        '\u{255b}'..='\u{255d}' => weighted(UP | LEFT, 0x255d, Double),
        '\u{255e}'..='\u{2560}' => weighted(UP | DOWN | RIGHT, 0x2560, Double),
        '\u{2561}'..='\u{2563}' => weighted(UP | DOWN | LEFT, 0x2563, Double),
        '\u{2564}'..='\u{2566}' => weighted(DOWN | LEFT | RIGHT, 0x2566, Double),
        '\u{2567}'..='\u{2569}' => weighted(UP | LEFT | RIGHT, 0x2569, Double),
        '\u{256a}'..='\u{256c}' => weighted(UP | DOWN | LEFT | RIGHT, 0x256c, Double),
        '╭' => Some((DOWN | RIGHT, Light, true)),
        '╮' => Some((DOWN | LEFT, Light, true)),
        '╯' => Some((UP | LEFT, Light, true)),
        '╰' => Some((UP | RIGHT, Light, true)),
        '╴' => Some((LEFT, Light, false)),
        '╵' => Some((UP, Light, false)),
        '╶' => Some((RIGHT, Light, false)),
        '╷' => Some((DOWN, Light, false)),
        '╸' => Some((LEFT, Heavy, false)),
        '╹' => Some((UP, Heavy, false)),
        '╺' => Some((RIGHT, Heavy, false)),
        '╻' => Some((DOWN, Heavy, false)),
        _ => None,
    }
}

/// The box-drawing glyph with `arms` in `family`; `None` for no arms. Double strokes have no
/// half arms, so a lone double arm draws a full line.
pub const fn compose_box(arms: u8, family: Family, rounded: bool) -> Option<char> {
    const LIGHT: [char; 16] = [
        ' ', '╵', '╷', '│', '╴', '┘', '┐', '┤', '╶', '└', '┌', '├', '─', '┴', '┬', '┼',
    ];
    const HEAVY: [char; 16] = [
        ' ', '╹', '╻', '┃', '╸', '┛', '┓', '┫', '╺', '┗', '┏', '┣', '━', '┻', '┳', '╋',
    ];
    const DOUBLE: [char; 16] = [
        ' ', '║', '║', '║', '═', '╝', '╗', '╣', '═', '╚', '╔', '╠', '═', '╩', '╦', '╬',
    ];
    let arms = arms & 0x0f;
    if arms == 0 {
        return None;
    }
    let index = arms as usize;
    Some(match family {
        Family::Light if rounded => match arms {
            0b0101 => '╯',
            0b0110 => '╮',
            0b1001 => '╰',
            0b1010 => '╭',
            _ => LIGHT[index],
        },
        Family::Light => LIGHT[index],
        Family::Heavy => HEAVY[index],
        Family::Double => DOUBLE[index],
    })
}

/// The 8x8 ink pattern of a box glyph's strokes: a horizontal band over rows 3-4 and a vertical
/// band over columns 2-5 (terminal cells are about twice as tall as wide), each arm from the
/// centre to its edge.
pub const fn box_pattern(arms: u8) -> u64 {
    if arms == 0 {
        return 0;
    }
    let mut bits = rect(2, 6, 3, 5);
    if arms & LEFT != 0 {
        bits |= rect(0, 4, 3, 5);
    }
    if arms & RIGHT != 0 {
        bits |= rect(4, 8, 3, 5);
    }
    if arms & UP != 0 {
        bits |= rect(2, 6, 0, 4);
    }
    if arms & DOWN != 0 {
        bits |= rect(2, 6, 4, 8);
    }
    bits
}

/// The ink a box glyph summarizes as when minified: each arm's half of the cell, since a stroke
/// is thinner than the dot it falls in and point samples would miss it.
pub const fn dilated_box_pattern(arms: u8) -> u64 {
    let mut bits = 0;
    if arms & LEFT != 0 {
        bits |= rect(0, 4, 0, 8);
    }
    if arms & RIGHT != 0 {
        bits |= rect(4, 8, 0, 8);
    }
    if arms & UP != 0 {
        bits |= rect(0, 8, 0, 4);
    }
    if arms & DOWN != 0 {
        bits |= rect(0, 8, 4, 8);
    }
    bits
}

/// The 8x8 pattern of a Braille mask: each dot a 4x2 block.
pub fn braille_pattern(mask: u8) -> u64 {
    let mut bits = 0;
    for x in 0..2_u8 {
        for y in 0..4_u8 {
            if mask & braille_dot_bit(x, y) != 0 {
                let (x, y) = (u32::from(x), u32::from(y));
                bits |= rect(x * 4, x * 4 + 4, y * 2, y * 2 + 2);
            }
        }
    }
    bits
}

impl Class {
    /// The ink pattern this class summarizes as: text inks its whole cell, a shade half or more
    /// inks it, a blank inks nothing.
    pub fn ink(self) -> u64 {
        match self {
            Self::Blank => 0,
            Self::Text => FULL,
            Self::Shade(level) => {
                if level >= 2 {
                    FULL
                } else {
                    0
                }
            }
            Self::Block(bits) => bits,
            Self::Braille(mask) => braille_pattern(mask),
            Self::Box { arms, .. } => box_pattern(arms),
        }
    }

    /// Whether the class has ink at `(fx, fy)` when it is summarized (minified): box strokes are
    /// dilated ([`dilated_box_pattern`]), everything else is as drawn.
    pub fn summary_inked_at(self, fx: f64, fy: f64) -> bool {
        match self {
            Self::Box { arms, .. } => dilated_box_pattern(arms) & (1 << bit_index(fx, fy)) != 0,
            _ => self.inked_at(fx, fy),
        }
    }

    /// Whether the class has ink at the fractional position `(fx, fy)` of its cell.
    pub fn inked_at(self, fx: f64, fy: f64) -> bool {
        match self {
            Self::Blank => false,
            Self::Text => true,
            _ => self.ink() & (1 << bit_index(fx, fy)) != 0,
        }
    }
}

/// The bit of the 8x8 grid holding the fractional position `(fx, fy)`, clamped into the cell.
pub fn bit_index(fx: f64, fy: f64) -> u32 {
    eighth(fy) * 8 + eighth(fx)
}

fn eighth(fraction: f64) -> u32 {
    let scaled = fraction * 8.0;
    if scaled.is_nan() || scaled < 1.0 {
        0
    } else if scaled >= 7.0 {
        7
    } else {
        // Inside (1, 7): the truncation is the floor and fits.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let eighth = scaled as u32;
        eighth
    }
}

/// The block glyph closest to an 8x8 occupancy pattern (fewest differing bits; earlier glyphs
/// of the table win ties).
pub fn best_block_glyph(pattern: u64) -> char {
    let mut best = (' ', u32::MAX);
    for &(glyph, bits) in BLOCKS.iter().chain(LEFT_EIGHTHS.iter()) {
        let distance = (bits ^ pattern).count_ones();
        if distance < best.1 {
            best = (glyph, distance);
        }
    }
    best.0
}

/// The sextant glyph for a 2x3 `mask` (top-left 1, top-right 2, middle-left 4, middle-right 8,
/// bottom-left 16, bottom-right 32): the Symbols for Legacy Computing block, with the four
/// patterns it omits drawn by their existing glyphs (space, half blocks, full block).
pub fn sextant_glyph(mask: u8) -> char {
    match mask & 0x3f {
        0 => ' ',
        21 => '▌',
        42 => '▐',
        63 => '█',
        mask => {
            let skipped = u32::from(mask > 21) + u32::from(mask > 42);
            char::from_u32(0x1fb00 + u32::from(mask) - 1 - skipped).unwrap_or('█')
        }
    }
}

/// How many dots across and down each sub-cell glyph set has.
pub const fn dots(glyphs: crate::resample::SubcellGlyphs) -> (u8, u8) {
    use crate::resample::SubcellGlyphs;
    match glyphs {
        SubcellGlyphs::Braille => (2, 4),
        SubcellGlyphs::Quadrant => (2, 2),
        SubcellGlyphs::Sextant => (2, 3),
        SubcellGlyphs::HalfBlock => (1, 2),
    }
}

/// The mask bit of dot `(x, y)` in a sub-cell glyph set.
pub fn dot_bit(glyphs: crate::resample::SubcellGlyphs, x: u8, y: u8) -> u8 {
    use crate::resample::SubcellGlyphs;
    match glyphs {
        SubcellGlyphs::Braille => braille_dot_bit(x, y),
        SubcellGlyphs::Quadrant => match (x, y) {
            (0, 0) => 1,
            (1, 0) => 2,
            (0, 1) => 4,
            (1, 1) => 8,
            _ => 0,
        },
        SubcellGlyphs::Sextant => {
            if x < 2 && y < 3 {
                1 << (y * 2 + x)
            } else {
                0
            }
        }
        SubcellGlyphs::HalfBlock => match (x, y) {
            (0, 0) => 1,
            (0, 1) => 2,
            _ => 0,
        },
    }
}

/// The glyph showing `mask` in a sub-cell glyph set; a space for an empty mask.
pub fn dot_glyph(glyphs: crate::resample::SubcellGlyphs, mask: u8) -> char {
    use crate::resample::SubcellGlyphs;
    if mask == 0 {
        return ' ';
    }
    match glyphs {
        SubcellGlyphs::Braille => braille_glyph(mask),
        SubcellGlyphs::Quadrant => quadrant_glyph(mask),
        SubcellGlyphs::Sextant => sextant_glyph(mask),
        SubcellGlyphs::HalfBlock => half_block_glyph(mask),
    }
}

/// The shade ramp a density summary draws with, from no ink to full.
pub const DENSITY: [char; 5] = [' ', '░', '▒', '▓', '█'];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_block_element_round_trips_through_its_pattern() {
        for code in 0x2580..=0x259f_u32 {
            let glyph = char::from_u32(code).unwrap();
            if let Class::Block(bits) = classify(&glyph.to_string()) {
                assert_eq!(best_block_glyph(bits), glyph, "{glyph}");
            }
        }
    }

    #[test]
    fn every_box_glyph_composes_back_to_its_simplest_form() {
        for code in 0x2500..=0x257f_u32 {
            let glyph = char::from_u32(code).unwrap();
            let Class::Box {
                arms,
                family,
                rounded,
            } = classify(&glyph.to_string())
            else {
                continue;
            };
            let composed = compose_box(arms, family, rounded).unwrap();
            assert_eq!(
                classify(&composed.to_string()),
                classify(&compose_box(arms, family, rounded).unwrap().to_string())
            );
            if matches!(
                glyph,
                '─' | '│' | '┌' | '┏' | '╔' | '╭' | '┼' | '╋' | '╬' | '╴'
            ) {
                assert_eq!(composed, glyph);
            }
        }
    }

    #[test]
    fn sextants_cover_every_mask_once() {
        let glyphs: std::collections::BTreeSet<char> = (0..64).map(sextant_glyph).collect();
        assert_eq!(glyphs.len(), 64);
        assert_eq!(sextant_glyph(1), '\u{1fb00}');
        assert_eq!(sextant_glyph(62), '\u{1fb3b}');
    }

    #[test]
    fn classes_ink_as_drawn() {
        assert!(!classify(" ").inked_at(0.5, 0.5));
        assert!(classify("a").inked_at(0.0, 0.0));
        assert!(classify("─").inked_at(0.1, 0.45));
        assert!(!classify("─").inked_at(0.1, 0.1));
        assert!(classify("▄").inked_at(0.5, 0.9));
        assert!(!classify("▄").inked_at(0.5, 0.1));
        assert!(classify("⠁").inked_at(0.1, 0.1));
        assert!(!classify("⠁").inked_at(0.9, 0.9));
    }
}
