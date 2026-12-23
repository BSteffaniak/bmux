//! [`bmux_text::font::ShapingFont`] for a [`Face`]: the owned OpenType shaper behind the
//! text engine's font boundary (feature `text`).

use bmux_text::bidi::Direction;
use bmux_text::font::{FontMetrics, GlyphId, ShapingFont};
use bmux_text::shape::{Glyph, ShapeRequest, ShapedRun};

use crate::face::Face;
use crate::shape::{
    Direction as ShapeDirection, Feature, GlyphPosition, Language, Script, ShapeOptions, shape_with,
};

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
        let rtl = request.direction == Direction::Rtl;
        let direction = if rtl {
            ShapeDirection::Rtl
        } else {
            ShapeDirection::Ltr
        };
        let mut glyphs: Vec<Glyph> = self
            .positions(request, direction)
            .into_iter()
            .map(|g| self.glyph_at(&g, request.size))
            .collect();
        if rtl {
            // The text engine wants logical order.
            glyphs.reverse();
        }
        Some(ShapedRun { glyphs })
    }

    fn vertical_advance(&self, glyph: GlyphId, size: f32) -> f32 {
        #[allow(clippy::cast_precision_loss)] // Font-unit advances are small integers.
        u16::try_from(glyph).map_or(0.0, |g| {
            self.face.vertical_layout_advance(g) as f32 * self.scale(size)
        })
    }

    fn shape_upright(&self, request: &ShapeRequest<'_>) -> Option<ShapedRun> {
        // Top to bottom: `vert` alternates, `vmtx` advances and `VORG` origins. The shaper
        // advances y up (negative); the text engine advances down the line.
        let glyphs = self
            .positions(request, ShapeDirection::Ttb)
            .into_iter()
            .map(|g| {
                let mut glyph = self.glyph_at(&g, request.size);
                glyph.y_advance = -glyph.y_advance;
                glyph
            })
            .collect();
        Some(ShapedRun { glyphs })
    }
}

impl TextFace<'_> {
    /// The shaper's glyph positions for `request` run in `direction` (visual order).
    fn positions(
        &self,
        request: &ShapeRequest<'_>,
        direction: ShapeDirection,
    ) -> Vec<GlyphPosition> {
        let script = Script::from_code(request.script.short_name()).unwrap_or(Script::COMMON);
        let features: Vec<Feature> = request
            .features
            .iter()
            .map(|f| {
                let mut feature = Feature::on(f.tag);
                feature.value = f.value;
                feature
            })
            .collect();
        let options = ShapeOptions {
            direction,
            language: request.language.and_then(Language::from_bcp47),
            features: &features,
            ..ShapeOptions::default()
        };
        shape_with(request.text, script, &options, &self.face)
    }

    /// A shaper position in px at `size`.
    #[allow(clippy::cast_precision_loss)] // Font-unit positions are small integers.
    fn glyph_at(&self, g: &GlyphPosition, size: f32) -> Glyph {
        let s = self.scale(size);
        Glyph {
            id: GlyphId::from(g.glyph_id),
            cluster: g.cluster as usize,
            x_advance: g.x_advance as f32 * s,
            y_advance: g.y_advance as f32 * s,
            x_offset: g.x_offset as f32 * s,
            y_offset: g.y_offset as f32 * s,
        }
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

    /// Upright runs of a vertical line shape top to bottom with the face's vertical metrics
    /// (`vmtx` advances, `VORG` origins) and `vert` alternates, advancing down the line.
    #[test]
    fn shapes_upright_runs_with_vertical_metrics() {
        use bmux_text::props::Script as TextScript;
        use bmux_text::shape::{shape, shape_upright};
        let font = include_bytes!("../tests/fonts/NotoSansJP-Subset.otf");
        let face = TextFace::new(Face::parse(font, 0).unwrap());
        let request = |text| ShapeRequest {
            text,
            script: TextScript::Han,
            direction: Direction::Ltr,
            language: None,
            size: 20.0,
            features: &[],
        };
        let text = "日本語、";
        let run = shape_upright(&face, &request(text));
        // A 1000-unit em: 20 px down the line per glyph, nothing across it.
        let clusters = run.upright_clusters(text);
        assert_eq!(clusters.len(), 4);
        for (cluster, glyph) in clusters.iter().zip(&run.glyphs) {
            assert!((cluster.advance - 20.0).abs() < 1e-3, "{cluster:?}");
            assert!(glyph.x_advance.abs() < 1e-3);
            // Centred across the line, the em box's top at the pen (VORG 880).
            assert!((glyph.x_offset + 10.0).abs() < 1e-3, "{glyph:?}");
            assert!((glyph.y_offset + 17.6).abs() < 1e-3, "{glyph:?}");
        }
        let g = face.glyph('日').unwrap();
        assert!((face.vertical_advance(g, 20.0) - 20.0).abs() < 1e-3);
        // The ideographic comma takes its vertical alternate.
        let horizontal = shape(&face, &request(text));
        assert_ne!(run.glyphs[3].id, horizontal.glyphs[3].id);
        for (upright, flat) in run.glyphs[..3].iter().zip(&horizontal.glyphs) {
            assert_eq!(upright.id, flat.id);
        }
    }
}
