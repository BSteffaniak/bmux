//! The font boundary: [`ShapingFont`] for one face, [`FontProvider`] for selection and fallback.
//!
//! The text engine never parses font files. An OpenType implementation (for example in
//! `bmux_fonts`) implements [`ShapingFont`]: the required methods give the basic shaper what
//! it needs (cmap, advances, metrics), [`ShapingFont::kerning`] adds pair kerning, and
//! [`ShapingFont::shape`] lets a full GSUB / GPOS shaper replace the basic one entirely.
//! [`MonospaceFont`] is a built-in face for terminals and tests.

use bmux_cell_geometry::grapheme_width;

use crate::props::char_flags;
use crate::shape::{ShapeRequest, ShapedRun};

/// A glyph index within a font.
pub type GlyphId = u32;

/// An opaque font identifier issued by a [`FontProvider`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontId(pub u32);

/// Vertical metrics in CSS px at a given font size.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct FontMetrics {
    /// Distance from the baseline to the top of the em box ascent (positive up).
    pub ascent: f32,
    /// Distance from the baseline to the bottom of the descent (positive down).
    pub descent: f32,
    /// Extra recommended gap between lines.
    pub line_gap: f32,
    /// Height of lowercase letters, if known.
    pub x_height: Option<f32>,
    /// Height of capital letters, if known.
    pub cap_height: Option<f32>,
    /// Underline offset below the baseline (positive down).
    pub underline_offset: f32,
    /// Underline and strike-through thickness.
    pub stroke_thickness: f32,
}

impl FontMetrics {
    /// `line-height: normal` for this font.
    #[must_use]
    pub fn normal_line_height(&self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }
}

/// Font weight, style and stretch used to select faces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontStyle {
    /// CSS `font-weight` (1–1000).
    pub weight: f32,
    /// Italic or oblique.
    pub italic: bool,
    /// CSS `font-stretch` as a percentage.
    pub stretch: f32,
}

impl Default for FontStyle {
    fn default() -> Self {
        Self {
            weight: 400.0,
            italic: false,
            stretch: 100.0,
        }
    }
}

/// One font face that can map characters to glyphs and measure them.
pub trait ShapingFont {
    /// Vertical metrics at `size` CSS px.
    fn metrics(&self, size: f32) -> FontMetrics;

    /// The glyph for `ch`, or `None` if the face has no glyph (cmap lookup).
    fn glyph(&self, ch: char) -> Option<GlyphId>;

    /// The horizontal advance of `glyph` at `size` px.
    fn advance(&self, glyph: GlyphId, size: f32) -> f32;

    /// Pair kerning adjustment between two adjacent glyphs at `size` px (added to the left
    /// glyph's advance). The default has no kerning.
    fn kerning(&self, _left: GlyphId, _right: GlyphId, _size: f32) -> f32 {
        0.0
    }

    /// Shape a run completely (substitution and positioning), or return `None` to use the
    /// basic shaper. OpenType GSUB / GPOS shapers implement this.
    fn shape(&self, _request: &ShapeRequest<'_>) -> Option<ShapedRun> {
        None
    }

    /// The vertical advance of `glyph` at `size` px, set upright in a vertical line. The
    /// default (a face without vertical metrics) is the em box's height: ascent plus
    /// descent.
    fn vertical_advance(&self, _glyph: GlyphId, size: f32) -> f32 {
        let m = self.metrics(size);
        m.ascent + m.descent
    }

    /// Shape a run set upright in a vertical line (top to bottom, with vertical alternates
    /// and vertical metrics; see [`crate::shape::shape_upright`] for the glyphs' form), or
    /// return `None` to use the basic shaper's upright form.
    fn shape_upright(&self, _request: &ShapeRequest<'_>) -> Option<ShapedRun> {
        None
    }

    /// Whether the face covers `ch`. Default-ignorable characters count as covered.
    fn covers(&self, ch: char) -> bool {
        self.glyph(ch).is_some() || char_flags(ch).default_ignorable()
    }
}

/// Font selection: resolves family lists into fallback chains and finds fonts for characters
/// the chain does not cover.
pub trait FontProvider {
    /// The face for `id`. Ids come from [`FontProvider::chain`] and
    /// [`FontProvider::fallback`].
    fn font(&self, id: FontId) -> &dyn ShapingFont;

    /// The fallback chain for a family list and style, primary face first. It must not be
    /// empty.
    fn chain(&self, families: &[String], style: FontStyle) -> Vec<FontId>;

    /// A face (outside the chain) covering every character of `cluster`, if any.
    fn fallback(&self, _cluster: &str, _style: FontStyle) -> Option<FontId> {
        None
    }
}

/// A monospace face: every character has the same advance (two for wide characters), with
/// em-relative or fixed-pixel metrics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonospaceFont {
    /// Advance of a narrow character, in em (or px when `fixed`).
    pub advance: f32,
    /// Ascent in em (or px when `fixed`).
    pub ascent: f32,
    /// Descent in em (or px when `fixed`).
    pub descent: f32,
    /// Whether the metrics are fixed CSS px, independent of the font size (terminal cells).
    pub fixed: bool,
}

impl Default for MonospaceFont {
    fn default() -> Self {
        Self {
            advance: 0.6,
            ascent: 0.8,
            descent: 0.2,
            fixed: false,
        }
    }
}

impl MonospaceFont {
    /// A font where every grapheme occupies whole terminal cells of the given pixel size;
    /// the baseline sits at 80% of the cell height.
    #[must_use]
    pub fn cells(cell_width: f32, cell_height: f32) -> Self {
        Self {
            advance: cell_width,
            ascent: cell_height * 0.8,
            descent: cell_height * 0.2,
            fixed: true,
        }
    }

    const fn scale(&self, size: f32) -> f32 {
        if self.fixed { 1.0 } else { size }
    }
}

impl ShapingFont for MonospaceFont {
    fn metrics(&self, size: f32) -> FontMetrics {
        let s = self.scale(size);
        FontMetrics {
            ascent: self.ascent * s,
            descent: self.descent * s,
            line_gap: 0.0,
            x_height: Some(self.ascent * s * 0.6),
            cap_height: Some(self.ascent * s * 0.85),
            underline_offset: self.descent * s * 0.5,
            stroke_thickness: (self.ascent + self.descent) * s / 16.0,
        }
    }

    fn glyph(&self, ch: char) -> Option<GlyphId> {
        (!ch.is_control()).then_some(u32::from(ch))
    }

    fn advance(&self, glyph: GlyphId, size: f32) -> f32 {
        let cells = char::from_u32(glyph).map_or(1, |c| {
            if char_flags(c).default_ignorable() {
                0
            } else {
                bmux_cell_geometry::unicode_scalar_width(c)
                    .unwrap_or(1)
                    .min(2)
            }
        });
        #[allow(clippy::cast_precision_loss)] // At most 2.
        let cells = cells as f32;
        self.advance * self.scale(size) * cells
    }

    fn shape(&self, request: &ShapeRequest<'_>) -> Option<ShapedRun> {
        // One glyph per grapheme, advancing whole cells by its terminal width.
        let unit = self.advance * self.scale(request.size);
        Some(ShapedRun::per_grapheme(request.text, |cluster| {
            let cells = grapheme_width(cluster);
            #[allow(clippy::cast_precision_loss)] // At most 2.
            let advance = unit * cells as f32;
            (cluster.chars().next().map_or(0, u32::from), advance)
        }))
    }

    fn shape_upright(&self, request: &ShapeRequest<'_>) -> Option<ShapedRun> {
        // One glyph per grapheme, a row (an em) each, centred across the line.
        let unit = self.advance * self.scale(request.size);
        let m = self.metrics(request.size);
        let mut run = ShapedRun::per_grapheme(request.text, |cluster| {
            let cells = grapheme_width(cluster);
            #[allow(clippy::cast_precision_loss)] // At most 2.
            let width = unit * cells as f32;
            (cluster.chars().next().map_or(0, u32::from), width)
        });
        for glyph in &mut run.glyphs {
            glyph.x_offset = -glyph.x_advance / 2.0;
            glyph.y_offset = -m.ascent;
            glyph.y_advance = if glyph.x_advance > 0.0 {
                m.ascent + m.descent
            } else {
                0.0
            };
            glyph.x_advance = 0.0;
        }
        Some(run)
    }
}

/// A [`FontProvider`] over a fixed list of faces, used in order as the fallback chain for every
/// family list.
pub struct FontList<'a> {
    fonts: Vec<&'a dyn ShapingFont>,
}

impl<'a> FontList<'a> {
    /// A provider over `fonts`, primary first.
    ///
    /// # Panics
    ///
    /// Panics if `fonts` is empty.
    #[must_use]
    pub fn new(fonts: Vec<&'a dyn ShapingFont>) -> Self {
        assert!(!fonts.is_empty(), "a font list needs at least one face");
        Self { fonts }
    }
}

impl FontProvider for FontList<'_> {
    fn font(&self, id: FontId) -> &dyn ShapingFont {
        self.fonts[usize::try_from(id.0).unwrap_or(0).min(self.fonts.len() - 1)]
    }

    fn chain(&self, _families: &[String], _style: FontStyle) -> Vec<FontId> {
        (0..self.fonts.len())
            .map(|i| FontId(u32::try_from(i).unwrap_or(u32::MAX)))
            .collect()
    }
}
