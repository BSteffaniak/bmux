//! Text measurement for scripts: canvas `measureText`, SVG `getBBox` and
//! `getComputedTextLength`.
//!
//! A CSS `font` shorthand selects a face from the page fonts ([`crate::fonts`]: system fonts
//! by CSS font matching, the bundled diagram face as the fallback), the same selection SVG
//! and canvas text are painted with, and the text is shaped with it (kerning and ligatures
//! included, characters the face lacks measured in a fallback face), so text measured by a
//! script is the text that is painted.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use bmux_fonts::Face;
use bmux_fonts::shape::{Script, shape_directed};
use bmux_fonts::system::{Family, FontQuery, Style};

use crate::fonts::{FaceData, page_fonts};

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

/// A parsed CSS `font` shorthand: what face matching needs, and the size.
#[derive(Debug, Clone, PartialEq)]
pub struct FontSpec {
    /// The face query.
    pub query: FontQuery,
    /// The size in CSS px.
    pub size: f32,
}

/// Parse a CSS `font` shorthand (`italic bold 12px/1.5 'Helvetica Neue', sans-serif`):
/// style, variant, weight and stretch keywords, the size, an optional line height, then the
/// family list. Missing parts take their initial values (`10px sans-serif`, the canvas
/// default, when nothing is given).
#[must_use]
pub fn parse_font(font: &str) -> FontSpec {
    let mut query = FontQuery {
        families: Vec::new(),
        weight: 400.0,
        stretch: 100.0,
        style: Style::Normal,
    };
    let mut size = None;
    let mut rest = font.trim();
    while size.is_none() && !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "normal" | "small-caps" => {}
            "italic" => query.style = Style::Italic,
            "oblique" => query.style = Style::Oblique,
            "bold" | "bolder" => query.weight = 700.0,
            "lighter" => query.weight = 100.0,
            "ultra-condensed" => query.stretch = 50.0,
            "extra-condensed" => query.stretch = 62.5,
            "condensed" => query.stretch = 75.0,
            "semi-condensed" => query.stretch = 87.5,
            "semi-expanded" => query.stretch = 112.5,
            "expanded" => query.stretch = 125.0,
            "extra-expanded" => query.stretch = 150.0,
            "ultra-expanded" => query.stretch = 200.0,
            _ => {
                if let Ok(weight) = lower.parse::<f32>()
                    && (1.0..=1000.0).contains(&weight)
                {
                    query.weight = weight;
                } else if let Some(px) = length_px(lower.split('/').next().unwrap_or("")) {
                    size = Some(px);
                } else {
                    // No size: the rest is the family list.
                    break;
                }
            }
        }
        rest = rest[end..].trim_start();
    }
    for family in rest.split(',') {
        let name = family.trim().trim_matches(|c| c == '"' || c == '\'');
        if !name.is_empty() {
            query.families.push(Family::parse(name));
        }
    }
    if query.families.is_empty() {
        query.families.push(Family::SansSerif);
    }
    FontSpec {
        query,
        size: size.unwrap_or(10.0).min(4096.0),
    }
}

/// A CSS length in px for a `font` size (absolute units, and `em` / `rem` at 16 px).
fn length_px(text: &str) -> Option<f32> {
    let parse = |suffix: &str, scale: f32| {
        text.strip_suffix(suffix)
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value * scale)
    };
    parse("px", 1.0)
        .or_else(|| parse("pt", 4.0 / 3.0))
        .or_else(|| parse("pc", 16.0))
        .or_else(|| parse("in", 96.0))
        .or_else(|| parse("cm", 96.0 / 2.54))
        .or_else(|| parse("mm", 96.0 / 25.4))
        .or_else(|| parse("rem", 16.0))
        .or_else(|| parse("em", 16.0))
        .or_else(|| parse("%", 0.16))
}

type FaceCache = Mutex<BTreeMap<(usize, u32), Option<&'static Face<'static>>>>;

/// Parsed faces, by font data and index (kept for the process: pages use few faces).
fn parsed(face: &FaceData) -> Option<&'static Face<'static>> {
    static FACES: OnceLock<FaceCache> = OnceLock::new();
    let key = (Arc::as_ptr(&face.data).cast::<u8>() as usize, face.index);
    let mut faces = FACES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *faces.entry(key).or_insert_with(|| {
        // Parsed views borrow their data: a handle to it (shared with the font database,
        // not a copy) is kept for the process.
        let data: &'static Arc<[u8]> = Box::leak(Box::new(Arc::clone(&face.data)));
        Face::parse(&data[..], face.index)
            .ok()
            .map(|face| &*Box::leak(Box::new(face)))
    })
}

/// The shaping script and direction of a run.
fn script_of(text: &str) -> (Script, bool) {
    for c in text.chars() {
        match u32::from(c) {
            0x0590..=0x05FF | 0xFB1D..=0xFB4F => return (Script::HEBREW, true),
            0x0600..=0x06FF
            | 0x0750..=0x077F
            | 0x08A0..=0x08FF
            | 0xFB50..=0xFDFF
            | 0xFE70..=0xFEFF => return (Script::ARABIC, true),
            0x0400..=0x052F => return (Script::CYRILLIC, false),
            0x0370..=0x03FF => return (Script::GREEK, false),
            _ => {}
        }
    }
    (Script::LATIN, false)
}

/// The advance of `text` shaped with `face` at `size` px per em.
fn shaped_width(text: &str, face: &Face<'_>, size: f32) -> f32 {
    let (script, rtl) = script_of(text);
    let upem = f32::from(face.units_per_em().max(1));
    #[allow(clippy::cast_precision_loss)]
    // Advances are font units, far below f32 precision limits.
    let units: f32 = shape_directed(text, script, rtl, None, &[], face)
        .iter()
        .map(|glyph| glyph.x_advance as f32)
        .sum();
    units * size / upem
}

/// Measure `text` set in the CSS `font` shorthand `font`.
#[must_use]
pub fn measure(font: &str, text: &str) -> TextMetrics {
    let spec = parse_font(font);
    let fonts = page_fonts();
    let Some(face) = parsed(&fonts.select(&spec.query)).or_else(|| parsed(&fonts.bundled())) else {
        #[allow(clippy::cast_precision_loss)]
        // A character count, far below f32 precision limits.
        let width = text.chars().count() as f32 * spec.size * 0.5;
        return TextMetrics {
            width,
            ascent: spec.size * 0.8,
            descent: spec.size * 0.2,
        };
    };
    // Runs the primary face covers are shaped with it; others with a fallback face.
    let mut width = 0.0;
    let mut run = String::new();
    let mut run_face: &Face<'_> = face;
    for ch in text.chars().filter(|c| !c.is_control()) {
        let chosen = if face.glyph_index(ch) != 0 || ch.is_whitespace() {
            face
        } else {
            fonts
                .fallback(ch, &spec.query)
                .and_then(|fallback| parsed(&fallback))
                .unwrap_or(face)
        };
        if !run.is_empty() && !std::ptr::eq(run_face, chosen) {
            width += shaped_width(&run, run_face, spec.size);
            run.clear();
        }
        run_face = chosen;
        run.push(ch);
    }
    if !run.is_empty() {
        width += shaped_width(&run, run_face, spec.size);
    }
    let metrics = face.metrics();
    let upem = f32::from(face.units_per_em().max(1));
    TextMetrics {
        width,
        ascent: metrics.ascent / upem * spec.size,
        descent: -metrics.descent / upem * spec.size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_in_proportion_to_size() {
        let one = measure("10px sans-serif", "W").width;
        assert!(one > 0.0, "{one}");
        assert!(
            2.0f32
                .mul_add(-one, measure("20px sans-serif", "W").width)
                .abs()
                < 0.01
        );
        let metrics = measure("10px sans-serif", "x");
        assert!(metrics.ascent > 0.0 && metrics.descent > 0.0);
    }

    #[test]
    fn keyword_and_numeric_weights_select_the_same_face() {
        assert!(
            (measure("bold 16px serif", "Text").width - measure("700 16px serif", "Text").width)
                .abs()
                < f32::EPSILON
        );
    }

    #[test]
    fn parses_font_shorthands() {
        let spec = parse_font("italic bold 12px/1.5 'Helvetica Neue', sans-serif");
        assert!((spec.size - 12.0).abs() < f32::EPSILON);
        assert_eq!(spec.query.style, Style::Italic);
        assert!((spec.query.weight - 700.0).abs() < f32::EPSILON);
        assert_eq!(
            spec.query.families,
            [Family::Name("Helvetica Neue".into()), Family::SansSerif]
        );
        assert!((parse_font("9pt serif").size - 12.0).abs() < 0.01);
        assert!((parse_font("300 condensed 14px monospace").query.stretch - 75.0).abs() < 0.01);
        assert!((parse_font("sans-serif").size - 10.0).abs() < f32::EPSILON);
    }
}
