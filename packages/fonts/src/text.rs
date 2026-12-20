//! [`bmux_text::font::ShapingFont`] for a [`Face`]: the owned OpenType shaper behind the
//! text engine's font boundary (feature `text`).

use bmux_text::bidi::Direction;
use bmux_text::font::{FontMetrics, GlyphId, ShapingFont};
use bmux_text::shape::{Glyph, ShapeRequest, ShapedRun};

use crate::face::Face;
use crate::shape::{Feature, Language, Script, shape_directed};

/// A face that `bmux_text` can shape and measure with.
#[derive(Debug, Clone)]
pub struct TextFace<'a> {
    face: Face<'a>,
}

impl<'a> TextFace<'a> {
    /// Wrap a parsed face.
    #[must_use]
    pub const fn new(face: Face<'a>) -> Self {
        Self { face }
    }

    /// The wrapped face.
    #[must_use]
    pub const fn face(&self) -> &Face<'a> {
        &self.face
    }

    fn scale(&self, size: f32) -> f32 {
        size / f32::from(self.face.units_per_em())
    }
}

impl ShapingFont for TextFace<'_> {
    fn metrics(&self, size: f32) -> FontMetrics {
        let s = self.scale(size);
        let m = self.face.metrics();
        FontMetrics {
            ascent: m.ascent * s,
            descent: -m.descent * s,
            line_gap: m.line_gap * s,
            x_height: m.x_height.map(|v| v * s),
            cap_height: m.cap_height.map(|v| v * s),
            underline_offset: -m.underline_position * s,
            stroke_thickness: m.underline_thickness * s,
        }
    }

    fn glyph(&self, ch: char) -> Option<GlyphId> {
        let g = self.face.glyph_index(ch);
        (g != 0).then_some(GlyphId::from(g))
    }

    fn advance(&self, glyph: GlyphId, size: f32) -> f32 {
        u16::try_from(glyph).map_or(0.0, |g| self.face.advance(g) * self.scale(size))
    }

    fn shape(&self, request: &ShapeRequest<'_>) -> Option<ShapedRun> {
        let script = Script::from_code(request.script.short_name()).unwrap_or(Script::COMMON);
        let rtl = request.direction == Direction::Rtl;
        let language = request.language.and_then(Language::from_bcp47);
        let features: Vec<Feature> = request
            .features
            .iter()
            .map(|f| {
                let mut feature = Feature::on(f.tag);
                feature.value = f.value;
                feature
            })
            .collect();
        let s = self.scale(request.size);
        #[allow(clippy::cast_precision_loss)] // Font-unit positions are small integers.
        let mut glyphs: Vec<Glyph> =
            shape_directed(request.text, script, rtl, language, &features, &self.face)
                .into_iter()
                .map(|g| Glyph {
                    id: GlyphId::from(g.glyph_id),
                    cluster: g.cluster as usize,
                    x_advance: g.x_advance as f32 * s,
                    y_advance: g.y_advance as f32 * s,
                    x_offset: g.x_offset as f32 * s,
                    y_offset: g.y_offset as f32 * s,
                })
                .collect();
        if rtl {
            // The text engine wants logical order.
            glyphs.reverse();
        }
        Some(ShapedRun { glyphs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_and_measures_through_the_text_boundary() {
        let face = TextFace::new(Face::parse(crate::DIAGRAM_FONT, 0).unwrap());
        let m = face.metrics(10.0);
        assert!((m.ascent - 10.2).abs() < 1e-3);
        assert!((m.descent - 3.0).abs() < 1e-3);
        let g = face.glyph('A').unwrap();
        assert!((face.advance(g, 10.0) - 6.0).abs() < 1e-3);
        assert_eq!(face.glyph('\u{10FFFD}'), None);
    }
}
