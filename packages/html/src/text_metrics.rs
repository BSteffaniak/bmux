//! Text measurement for scripts and canvases from the one bundled font.
//!
//! Canvas `measureText`, SVG `getBBox` and `getComputedTextLength`, canvas
//! text drawing, and the SVG rasterizer all use BMUX's bundled diagram font,
//! so text measured by a script is the text that is painted (labels laid out
//! by Chart.js or D3 fit the space reserved for them). The font is parsed on
//! first use; no system fonts are loaded.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use bmux_fonts::Face;

/// The font every measurement and drawing uses.
pub const fn font_data() -> &'static [u8] {
    bmux_fonts::DIAGRAM_FONT
}

/// Advances at 1 px per em, cached per character.
struct UnitMetrics {
    advances: Mutex<BTreeMap<char, (u32, f32)>>,
    ascent: f32,
    descent: f32,
}

fn face() -> Option<&'static Face<'static>> {
    static FACE: OnceLock<Option<Face<'static>>> = OnceLock::new();
    FACE.get_or_init(|| Face::parse(font_data(), 0).ok())
        .as_ref()
}

fn unit() -> Option<&'static UnitMetrics> {
    static UNIT: OnceLock<Option<UnitMetrics>> = OnceLock::new();
    UNIT.get_or_init(|| {
        let face = face()?;
        let metrics = face.metrics();
        let upem = f32::from(face.units_per_em());
        Some(UnitMetrics {
            advances: Mutex::new(BTreeMap::new()),
            ascent: metrics.ascent / upem,
            descent: -metrics.descent / upem,
        })
    })
    .as_ref()
}

/// One positioned glyph at a font size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlacedGlyph {
    /// Glyph id in [`font_data`].
    pub id: u32,
    /// Horizontal offset from the text origin, in pixels.
    pub x: f32,
}

/// The glyph and its advance (at 1 px per em) for a character.
fn glyph(ch: char) -> (u32, f32) {
    let Some(unit) = unit() else {
        return (0, 0.5);
    };
    let mut advances = unit.advances.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&cached) = advances.get(&ch) {
        return cached;
    }
    let entry = face().map_or((0, 0.5), |face| {
        let id = face.glyph_index(ch);
        let advance = face.advance(id) / f32::from(face.units_per_em());
        (u32::from(id), advance)
    });
    // Bounded: one entry per distinct character a page measured.
    if advances.len() < 65_536 {
        advances.insert(ch, entry);
    }
    entry
}

/// Glyphs of `text` at `size` pixels per em, with their offsets.
#[must_use]
pub fn layout(text: &str, size: f32) -> (Vec<PlacedGlyph>, f32) {
    let mut glyphs = Vec::with_capacity(text.len());
    let mut x = 0.0f32;
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        let (id, advance) = glyph(ch);
        glyphs.push(PlacedGlyph { id, x });
        x = advance.mul_add(size, x);
    }
    (glyphs, x)
}

/// Metrics of one line of text, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMetrics {
    /// Advance width.
    pub width: f32,
    /// The font's ascent above the baseline.
    pub ascent: f32,
    /// The font's descent below the baseline (positive).
    pub descent: f32,
}

/// Measure `text` at `size` pixels per em.
#[must_use]
pub fn measure(text: &str, size: f32) -> TextMetrics {
    let (_, width) = layout(text, size);
    let (ascent, descent) = unit().map_or((0.8, 0.2), |unit| (unit.ascent, unit.descent));
    TextMetrics {
        width,
        ascent: ascent * size,
        descent: descent * size,
    }
}

/// The pixel size of a CSS font shorthand (`bold 12px Helvetica`), 10 px when
/// none is given.
#[must_use]
pub fn font_size(font: &str) -> f32 {
    for token in font.split_whitespace() {
        let size = token.split('/').next().unwrap_or(token);
        let parse = |suffix: &str, scale: f32| {
            size.strip_suffix(suffix)
                .and_then(|value| value.parse::<f32>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
                .map(|value| value * scale)
        };
        if let Some(px) = parse("px", 1.0)
            .or_else(|| parse("pt", 4.0 / 3.0))
            .or_else(|| parse("rem", 16.0))
            .or_else(|| parse("em", 16.0))
        {
            return px.min(4096.0);
        }
    }
    10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_from_the_bundled_font_in_proportion_to_size() {
        let one = measure("W", 10.0).width;
        assert!(one > 0.0, "{one}");
        assert!(2.0f32.mul_add(-one, measure("WW", 10.0).width).abs() < 0.01);
        assert!(2.0f32.mul_add(-one, measure("W", 20.0).width).abs() < 0.01);
        let metrics = measure("x", 10.0);
        assert!(metrics.ascent > 0.0 && metrics.descent > 0.0);
    }

    #[test]
    fn parses_font_sizes_from_shorthands() {
        assert!((font_size("bold 12px 'Helvetica Neue', sans-serif") - 12.0).abs() < f32::EPSILON);
        assert!((font_size("italic 9pt serif") - 12.0).abs() < 0.01);
        assert!((font_size("14px/1.5 monospace") - 14.0).abs() < f32::EPSILON);
        assert!((font_size("sans-serif") - 10.0).abs() < f32::EPSILON);
    }
}
