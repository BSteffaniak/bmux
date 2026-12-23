//! Shaping: turning a run of text in one font into positioned glyphs grouped in clusters.

use core::ops::Range;

use bmux_unicode_segmentation::grapheme_indices;

use crate::bidi::Direction;
use crate::font::{GlyphId, ShapingFont};
use crate::props::{GeneralCategory, Script, char_flags, general_category};

/// A glyph id that paints nothing (used for clusters of default-ignorable characters).
pub const INVISIBLE_GLYPH: GlyphId = GlyphId::MAX;

/// An OpenType feature setting (`font-feature-settings`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontFeature {
    /// The four-byte feature tag, such as `*b"liga"`.
    pub tag: [u8; 4],
    /// The value (0 disables, 1 enables, larger selects alternates).
    pub value: u32,
}

/// Everything a shaper needs for one run.
#[derive(Clone, Copy, Debug)]
pub struct ShapeRequest<'a> {
    /// The run's text. Cluster offsets in the result are byte offsets into it.
    pub text: &'a str,
    /// The run's script.
    pub script: Script,
    /// The run's direction.
    pub direction: Direction,
    /// BCP 47 language, if known.
    pub language: Option<&'a str>,
    /// Font size in CSS px.
    pub size: f32,
    /// Feature settings.
    pub features: &'a [FontFeature],
}

/// One positioned glyph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glyph {
    /// Glyph index in the font (`0` is `.notdef`).
    pub id: GlyphId,
    /// Byte offset (in the run text) of the start of this glyph's cluster.
    pub cluster: usize,
    /// Horizontal advance in px.
    pub x_advance: f32,
    /// Vertical advance in px: zero for horizontal text, and for upright runs of a vertical
    /// line ([`shape_upright`]) the advance down the line (positive; `x_advance` is zero).
    pub y_advance: f32,
    /// Horizontal offset from the pen position in px.
    pub x_offset: f32,
    /// Vertical offset from the baseline in px (positive up).
    pub y_offset: f32,
}

/// A cluster: the smallest unit of text that maps to a contiguous group of glyphs.
#[derive(Clone, Debug, PartialEq)]
pub struct GlyphCluster {
    /// Byte range in the run text.
    pub text: Range<usize>,
    /// Range into [`ShapedRun::glyphs`].
    pub glyphs: Range<usize>,
    /// Total advance in px.
    pub advance: f32,
}

/// A shaped run.
///
/// Glyphs are in **logical** order (cluster offsets non-decreasing); renderers reverse
/// right-to-left runs when painting. Shapers that produce visual order must reverse their
/// output before returning it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShapedRun {
    /// The glyphs.
    pub glyphs: Vec<Glyph>,
}

impl ShapedRun {
    /// One glyph per grapheme cluster, from a `(glyph, advance)` function.
    pub fn per_grapheme(text: &str, mut glyph: impl FnMut(&str) -> (GlyphId, f32)) -> Self {
        let glyphs = grapheme_indices(text)
            .map(|(i, cluster)| {
                let (id, x_advance) = glyph(cluster);
                Glyph {
                    id,
                    cluster: i,
                    x_advance,
                    y_advance: 0.0,
                    x_offset: 0.0,
                    y_offset: 0.0,
                }
            })
            .collect();
        Self { glyphs }
    }

    /// Total advance in px.
    #[must_use]
    pub fn advance(&self) -> f32 {
        self.glyphs.iter().map(|g| g.x_advance).sum()
    }

    /// Total advance down the line of an upright run ([`shape_upright`]), in px.
    #[must_use]
    pub fn upright_advance(&self) -> f32 {
        self.glyphs.iter().map(|g| g.y_advance).sum()
    }

    /// Group glyphs into clusters for `text` (the text that was shaped). Clusters are merged so
    /// that each starts on a grapheme boundary and covers a contiguous glyph range, so line
    /// breaking and hit testing never split a grapheme or a ligature.
    #[must_use]
    pub fn clusters(&self, text: &str) -> Vec<GlyphCluster> {
        self.clusters_along(text, false)
    }

    /// [`Self::clusters`] of an upright run ([`shape_upright`]): their advances are down
    /// the line.
    #[must_use]
    pub fn upright_clusters(&self, text: &str) -> Vec<GlyphCluster> {
        self.clusters_along(text, true)
    }

    fn clusters_along(&self, text: &str, upright: bool) -> Vec<GlyphCluster> {
        let along = |g: &Glyph| if upright { g.y_advance } else { g.x_advance };
        let graphemes: Vec<usize> = grapheme_indices(text).map(|(i, _)| i).collect();
        let mut out: Vec<GlyphCluster> = Vec::new();
        let mut g = 0;
        while g < self.glyphs.len() {
            let start = self.glyphs[g].cluster;
            let mut end_glyph = g;
            while end_glyph < self.glyphs.len() && self.glyphs[end_glyph].cluster == start {
                end_glyph += 1;
            }
            let advance: f32 = self.glyphs[g..end_glyph].iter().map(along).sum();
            let on_grapheme = graphemes.binary_search(&start).is_ok();
            match out.last_mut() {
                Some(last) if !on_grapheme || start <= last.text.start => {
                    last.glyphs.end = end_glyph;
                    last.advance += advance;
                }
                _ => {
                    if let Some(last) = out.last_mut() {
                        last.text.end = start;
                    }
                    out.push(GlyphCluster {
                        text: start..text.len(),
                        glyphs: g..end_glyph,
                        advance,
                    });
                }
            }
            g = end_glyph;
        }
        // Text not covered by any glyph (fully ignorable) joins the previous cluster.
        if let Some(first) = out.first_mut() {
            first.text.start = 0;
        }
        out
    }
}

/// The built-in shaper: cmap lookup per character, zero-advance marks, optional pair kerning,
/// and `.notdef` for whole grapheme clusters the font cannot render.
#[must_use]
pub fn basic_shape(font: &dyn ShapingFont, request: &ShapeRequest<'_>) -> ShapedRun {
    let size = request.size;
    let mut glyphs: Vec<Glyph> = Vec::with_capacity(request.text.len());
    let mut previous_base: Option<(usize, GlyphId)> = None;
    for (start, cluster) in grapheme_indices(request.text) {
        let renderable = cluster
            .chars()
            .all(|c| font.glyph(c).is_some() || char_flags(c).default_ignorable());
        if !renderable {
            glyphs.push(Glyph {
                id: 0,
                cluster: start,
                x_advance: font.advance(0, size),
                y_advance: 0.0,
                x_offset: 0.0,
                y_offset: 0.0,
            });
            previous_base = None;
            continue;
        }
        let mut base_advance = 0.0;
        let first_glyph = glyphs.len();
        for ch in cluster.chars() {
            let Some(id) = font.glyph(ch) else {
                continue; // Default-ignorable without a glyph: invisible.
            };
            if char_flags(ch).default_ignorable() {
                continue;
            }
            let is_mark = matches!(
                general_category(ch),
                GeneralCategory::Mn | GeneralCategory::Me
            );
            if is_mark && !glyphs.is_empty() && base_advance > 0.0 {
                // Centre the mark over the cluster's base.
                let mark_advance = font.advance(id, size);
                glyphs.push(Glyph {
                    id,
                    cluster: start,
                    x_advance: 0.0,
                    y_advance: 0.0,
                    x_offset: -(base_advance + mark_advance) / 2.0,
                    y_offset: 0.0,
                });
                continue;
            }
            let advance = font.advance(id, size);
            if let Some((index, left)) = previous_base {
                glyphs[index].x_advance += font.kerning(left, id, size);
            }
            previous_base = Some((glyphs.len(), id));
            base_advance = advance;
            glyphs.push(Glyph {
                id,
                cluster: start,
                x_advance: advance,
                y_advance: 0.0,
                x_offset: 0.0,
                y_offset: 0.0,
            });
        }
        if glyphs.len() == first_glyph {
            // Only default-ignorable characters: keep the cluster with an invisible glyph.
            glyphs.push(Glyph {
                id: INVISIBLE_GLYPH,
                cluster: start,
                x_advance: 0.0,
                y_advance: 0.0,
                x_offset: 0.0,
                y_offset: 0.0,
            });
        }
    }
    ShapedRun { glyphs }
}

/// Shape with the font's own shaper if it has one, otherwise with [`basic_shape`].
#[must_use]
pub fn shape(font: &dyn ShapingFont, request: &ShapeRequest<'_>) -> ShapedRun {
    font.shape(request)
        .unwrap_or_else(|| basic_shape(font, request))
}

/// Shape a run set upright in a vertical line (CSS Writing Modes 4 §5.1).
///
/// The run is clusters [`crate::vertical::orientation_runs`] sets upright. It is shaped
/// with the font's own upright shaper ([`ShapingFont::shape_upright`]: vertical alternates,
/// vertical metrics) if it has one, otherwise with the basic shaper, each glyph advancing
/// by [`ShapingFont::vertical_advance`] and centred across the line.
///
/// Glyphs advance down the line by `y_advance` (positive) with `x_advance` zero
/// ([`ShapedRun::upright_clusters`] and [`ShapedRun::upright_advance`] read it). The pen sits on the line's
/// centre at the top of the glyph's em box (its vertical origin); `x_offset` and `y_offset`
/// (y up) place the glyph's horizontal origin from there, as OpenType vertical layout does.
/// The request's direction is ignored: upright text runs top to bottom.
#[must_use]
pub fn shape_upright(font: &dyn ShapingFont, request: &ShapeRequest<'_>) -> ShapedRun {
    if let Some(run) = font.shape_upright(request) {
        return run;
    }
    let ascent = font.metrics(request.size).ascent;
    let mut run = basic_shape(font, request);
    for glyph in &mut run.glyphs {
        let width = font.advance(glyph.id, request.size);
        // A mark keeps its place over its base (no advance of its own).
        let mark = glyph.x_advance == 0.0;
        glyph.y_advance = if mark || glyph.id == INVISIBLE_GLYPH {
            0.0
        } else {
            font.vertical_advance(glyph.id, request.size)
        };
        glyph.x_advance = 0.0;
        glyph.x_offset = -width / 2.0;
        glyph.y_offset = -ascent;
    }
    run
}
