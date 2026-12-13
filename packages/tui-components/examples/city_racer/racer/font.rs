//! A 3 × 5 pixel font drawn with half blocks: each glyph is three cells wide and three cells
//! tall (two pixels per cell), so headline text on a billboard is still readable when the
//! board is drawn as pixels far away, where ordinary glyphs become smudges of ink.

use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Color, Style};

/// Cells a glyph takes across, with the gap after it.
pub const ADVANCE: u16 = 4;
/// Cells a line of big text takes down.
pub const ROWS: u16 = 3;

/// The rows of `c` (three bits each, the leftmost pixel the highest bit), or `None` for a
/// character the font does not have (drawn as a blank).
#[must_use]
pub const fn glyph(c: char) -> Option<[u8; 5]> {
    Some(match c.to_ascii_uppercase() {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b011, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        'A' => [0b010, 0b101, 0b111, 0b101, 0b101],
        'B' => [0b110, 0b101, 0b110, 0b101, 0b110],
        'C' => [0b011, 0b100, 0b100, 0b100, 0b011],
        'D' => [0b110, 0b101, 0b101, 0b101, 0b110],
        'E' => [0b111, 0b100, 0b110, 0b100, 0b111],
        'F' => [0b111, 0b100, 0b110, 0b100, 0b100],
        'G' => [0b011, 0b100, 0b101, 0b101, 0b011],
        'H' => [0b101, 0b101, 0b111, 0b101, 0b101],
        'I' => [0b111, 0b010, 0b010, 0b010, 0b111],
        'J' => [0b001, 0b001, 0b001, 0b101, 0b010],
        'K' => [0b101, 0b101, 0b110, 0b101, 0b101],
        'L' => [0b100, 0b100, 0b100, 0b100, 0b111],
        'M' => [0b101, 0b111, 0b111, 0b101, 0b101],
        'N' => [0b110, 0b101, 0b101, 0b101, 0b101],
        'O' => [0b010, 0b101, 0b101, 0b101, 0b010],
        'P' => [0b110, 0b101, 0b110, 0b100, 0b100],
        'Q' => [0b010, 0b101, 0b101, 0b110, 0b011],
        'R' => [0b110, 0b101, 0b110, 0b101, 0b101],
        'S' => [0b011, 0b100, 0b010, 0b001, 0b110],
        'T' => [0b111, 0b010, 0b010, 0b010, 0b010],
        'U' => [0b101, 0b101, 0b101, 0b101, 0b111],
        'V' => [0b101, 0b101, 0b101, 0b101, 0b010],
        'W' => [0b101, 0b101, 0b111, 0b111, 0b101],
        'X' => [0b101, 0b101, 0b010, 0b101, 0b101],
        'Y' => [0b101, 0b101, 0b010, 0b010, 0b010],
        'Z' => [0b111, 0b001, 0b010, 0b100, 0b111],
        ':' => [0b000, 0b010, 0b000, 0b010, 0b000],
        '.' => [0b000, 0b000, 0b000, 0b000, 0b010],
        '-' => [0b000, 0b000, 0b111, 0b000, 0b000],
        '/' => [0b001, 0b001, 0b010, 0b100, 0b100],
        '!' => [0b010, 0b010, 0b010, 0b000, 0b010],
        '?' => [0b110, 0b001, 0b010, 0b000, 0b010],
        '+' => [0b000, 0b010, 0b111, 0b010, 0b000],
        '%' => [0b101, 0b001, 0b010, 0b100, 0b101],
        ' ' => [0; 5],
        _ => return None,
    })
}

/// Whether pixel `(x, y)` of `c`'s 3 × 5 grid is inked.
#[must_use]
pub fn inked(c: char, x: u16, y: u16) -> bool {
    x < 3 && y < 5 && glyph(c).is_some_and(|rows| rows[usize::from(y)] & (0b100 >> x) != 0)
}

/// How many cells `text` takes across in big letters.
#[must_use]
pub fn width(text: &str) -> u16 {
    u16::try_from(text.chars().count())
        .unwrap_or(u16::MAX / ADVANCE)
        .saturating_mul(ADVANCE)
        .saturating_sub(1)
}

/// Draw `text` in big letters with its top-left cell at local `(x, y)`, `ink` on `paper`,
/// within `width` cells.
pub fn paint(
    cx: &mut PaintCx<'_, '_>,
    x: i32,
    y: i64,
    width: u16,
    text: &str,
    ink: Color,
    paper: Color,
) {
    for (index, c) in text.chars().enumerate() {
        let Ok(index) = u16::try_from(index) else {
            break;
        };
        let left = index.saturating_mul(ADVANCE);
        if left >= width {
            break;
        }
        for column in 0..3_u16.min(width - left) {
            for row in 0..ROWS {
                let (upper, lower) = (inked(c, column, row * 2), inked(c, column, row * 2 + 1));
                let (symbol, style) = match (upper, lower) {
                    (true, true) => ("█", Style::new().fg(ink).bg(paper)),
                    (true, false) => ("▀", Style::new().fg(ink).bg(paper)),
                    (false, true) => ("▄", Style::new().fg(ink).bg(paper)),
                    (false, false) => (" ", Style::new().bg(paper)),
                };
                cx.replace_cell(
                    x.saturating_add(i32::from(left + column)),
                    y.saturating_add(i64::from(row)),
                    symbol,
                    style,
                );
            }
        }
        if left + 3 < width {
            for row in 0..ROWS {
                cx.replace_cell(
                    x.saturating_add(i32::from(left + 3)),
                    y.saturating_add(i64::from(row)),
                    " ",
                    Style::new().bg(paper),
                );
            }
        }
    }
}

/// Cells a glyph of the double-size font takes across, with the gap after it.
pub const DOUBLE_ADVANCE: u16 = 7;
/// Cells a line of double-size text takes down.
pub const DOUBLE_ROWS: u16 = 5;

/// How many cells `text` takes across in double-size letters.
#[must_use]
pub fn double_width(text: &str) -> u16 {
    u16::try_from(text.chars().count())
        .unwrap_or(u16::MAX / DOUBLE_ADVANCE)
        .saturating_mul(DOUBLE_ADVANCE)
        .saturating_sub(1)
}

/// Draw `text` in double-size letters (each pixel of the font two cells wide and one cell
/// tall, a square of two by two pixels) with its top-left cell at local `(x, y)`, `ink` on
/// `paper`, within `width` cells.
pub fn paint_double(
    cx: &mut PaintCx<'_, '_>,
    x: i32,
    y: i64,
    width: u16,
    text: &str,
    ink: Color,
    paper: Color,
) {
    for (index, c) in text.chars().enumerate() {
        let Ok(index) = u16::try_from(index) else {
            break;
        };
        let left = index.saturating_mul(DOUBLE_ADVANCE);
        for column in 0..DOUBLE_ADVANCE.min(width.saturating_sub(left)) {
            for row in 0..DOUBLE_ROWS {
                let style = if inked(c, column / 2, row) && column < 6 {
                    Style::new().bg(ink)
                } else {
                    Style::new().bg(paper)
                };
                cx.replace_cell(
                    x.saturating_add(i32::from(left + column)),
                    y.saturating_add(i64::from(row)),
                    " ",
                    style,
                );
            }
        }
    }
}
