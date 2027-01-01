//! Cell-local shaping and rasterization. Terminal columns are input authority, never font advances.
//!
//! One call consumes one retained terminal cell's complete cluster (including combining marks,
//! ZWJ sequences and wide-cell content). The caller supplies its cell origin and clip rectangle.
//! Glyph positions are physical pixels relative to that origin's baseline, y increasing down.
//! Source ranges are UTF-8 byte ranges in the supplied string, not selectable new layout nodes.
//! No cross-cell ligatures, line breaking, or bidi reordering is performed.

use std::{fmt, ops::Range, sync::Arc};

use swash::{
    scale::{Render, ScaleContext, Source, StrikeWith, image::Content},
    shape::ShapeContext,
    text::{Codepoint, Script},
};

use crate::{
    fonts::{Face, Fonts},
    text_cache::{CachedCell, KeyRef, TextCache},
};

#[path = "typography.rs"]
mod typography;
pub use typography::{
    CellLayout, MAX_SIDE_CELLS, RendererGeometry, RendererTypography, projected_cells,
};

/// Inclusive physical-pixel raster size bounds. Frontends must clamp effective
/// typography against DPI before calling the renderer; configuration is unchanged.
pub const MIN_RASTER_PIXEL_SIZE: f32 = 1.0;
pub const MAX_RASTER_PIXEL_SIZE: f32 = 2048.0;
/// Inclusive logical font size ceiling, independent of the physical raster bound.
pub const MAX_LOGICAL_FONT_SIZE: f32 = 2048.0;

/// Most of a cell's text that is shaped, in bytes, bounding the work one cell can cause. A
/// program can stack any number of combining marks on one letter; those past this are not
/// drawn.
pub const MAX_CLUSTER_BYTES: usize = 1024;
/// Most bitmap bytes one cell's glyphs may take; the glyphs past it are not drawn. Room for
/// one in color of the largest size.
const MAX_CELL_BITMAP_BYTES: usize = 32 * 1024 * 1024;

/// Font face selection; colors remain caller-owned paint properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextStyle {
    pub bold: bool,
    pub italic: bool,
}

/// Owned bitmap representation; no rasterizer types escape this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitmapFormat {
    /// One coverage byte per pixel; tint with the retained cell foreground.
    Mask,
    /// Four RGBA bytes per pixel containing intrinsic color.
    Rgba,
}

/// A positioned glyph. Clip all pixels to the authoritative cell allocation.
#[derive(Debug)]
pub struct GlyphBitmap {
    pub source: Range<usize>,
    pub glyph_id: u16,
    pub missing: bool,
    /// Bitmap baseline offset from the pixel the cell starts in, whole physical pixels, y
    /// down. Fractional shaped offsets are incorporated into antialiased coverage at raster
    /// time.
    pub x: f32,
    pub y: f32,
    /// Bitmap left bearing and top distance above the glyph baseline.
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub format: BitmapFormat,
    pub pixels: Vec<u8>,
}

#[derive(Debug)]
pub struct RasterizedCell {
    /// Unmodified caller-supplied terminal column allocation, including zero-width clusters.
    pub columns: u16,
    /// Bytes of the cell's text that were shaped: all of it, up to [`MAX_CLUSTER_BYTES`].
    pub source_bytes: usize,
    pub glyphs: Vec<GlyphBitmap>,
}

/// Metrics for converting a configured font size to physical cell dimensions.
#[derive(Clone, Copy, Debug)]
pub struct CellMetrics {
    pub advance: f32,
    pub ascent: f32,
    pub descent: f32,
    pub leading: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    NoFonts,
    InvalidPixelSize,
    InvalidTypography,
    /// No font size within bounds lays the window out in as few cells as asked for.
    TooManyCells,
    RasterizationFailed,
}
impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "native text: {self:?}")
    }
}
impl std::error::Error for TextError {}

/// Window/renderer-owned, non-global shaping state and derived bitmap cache.
/// Retention starts at 8 MiB/4096 cells and follows the window's size
/// ([`Self::fit_window`]); at most 256 faces are loaded, bundled ones in place and installed
/// ones mapped.
/// Returned `Arc`s may outlive eviction; consumers must bound their own in-flight frames.
pub struct TextRasterizer {
    fonts: Fonts,
    shape: ShapeContext,
    scale: ScaleContext,
    cache: TextCache,
    /// Cells found in the raster cache and cells rasterized, over this rasterizer's life.
    lookups: [u64; 2],
}

impl TextRasterizer {
    /// Deterministic bundled fonts only; does not inspect the host font installation.
    pub fn bundled() -> Result<Self, TextError> {
        Self::with_fonts(Fonts::bundled())
    }

    /// Bundled primary faces, with installed ones to fall back to, colour emoji included.
    pub fn with_system_fonts() -> Result<Self, TextError> {
        Self::with_typography(&RendererTypography::default())
    }

    /// Resolve requested families once; missing names use the bundled safety net.
    pub fn with_typography(typography: &RendererTypography) -> Result<Self, TextError> {
        typography.validate()?;
        Self::with_fonts(Fonts::configured(
            typography.family.as_deref(),
            &typography.fallback,
        ))
    }

    fn with_fonts(fonts: Fonts) -> Result<Self, TextError> {
        if fonts.is_empty() {
            return Err(TextError::NoFonts);
        }
        Ok(Self {
            fonts,
            shape: ShapeContext::with_max_entries(8),
            scale: ScaleContext::with_max_entries(8),
            cache: TextCache::new(),
            lookups: [0; 2],
        })
    }

    pub fn metrics(&self, pixel_size: f32) -> Result<CellMetrics, TextError> {
        face_metrics(self.cell_face(), pixel_size)
    }

    /// The face cells are measured by. Faces loaded later never take its place.
    fn cell_face(&self) -> &Face {
        self.fonts.get(0)
    }

    /// Cache retention only, excluding caller-held returned bitmaps and immutable font data.
    pub fn cache_usage(&self) -> (usize, usize) {
        self.cache.usage()
    }

    /// Raster cache lookups that hit, and that missed (and rasterized), so far.
    pub(crate) const fn cache_lookups(&self) -> [u64; 2] {
        self.lookups
    }

    /// Size the cache for a window of `cells` cells and `pixels` pixels, so everything one
    /// screen shows stays rasterized.
    pub(crate) fn fit_window(&mut self, cells: usize, pixels: usize) {
        self.cache.fit(cells, pixels);
    }

    pub fn rasterize_cell(
        &mut self,
        text: &str,
        columns: u16,
        style: TextStyle,
        pixel_size: f32,
    ) -> Result<Arc<RasterizedCell>, TextError> {
        self.cached_cell(text, columns, style, pixel_size, 0)
            .map(|cached| Arc::clone(&cached.cell))
    }

    /// The raster of a cell starting `phase` quarters into a pixel (see [`raster_origin`]),
    /// its baseline on a pixel edge, with the atlas slots kept beside it.
    ///
    /// Terminal content never fails: a cell is one of thousands in a frame, and an error here
    /// drops them all, again for every frame until the cell leaves the screen. What cannot be
    /// drawn (text past [`MAX_CLUSTER_BYTES`], a glyph with no image) is left out instead.
    pub(crate) fn cached_cell(
        &mut self,
        text: &str,
        columns: u16,
        style: TextStyle,
        pixel_size: f32,
        phase: u8,
    ) -> Result<&mut CachedCell, TextError> {
        validate_size(pixel_size)?;
        // Shape and raster share 1/64 physical-pixel size identities. Layout
        // remains continuous; bitmaps are rasterized at size, never rescaled.
        let pixel_size = (pixel_size * 64.0).round() / 64.0;
        // Bound transient shape/raster work too, not just retained entries.
        let text = &text[..text.floor_char_boundary(MAX_CLUSTER_BYTES)];
        let key = KeyRef {
            text,
            columns,
            style,
            size: pixel_size.to_bits(),
            phase,
        };
        if let Some(id) = self.cache.find(key) {
            self.lookups[0] += 1;
            return self.cache.cell(id).ok_or(TextError::RasterizationFailed);
        }
        self.lookups[1] += 1;
        let cell = self.metrics(pixel_size)?;
        let source_bytes = text.len();
        // Few fonts have this one but as a button; its Unicode name is "black circle for record".
        let text = if columns == 1
            && text.trim_end_matches('\u{fe0e}') == RECORD
            && !self.fonts.first_covers(text)
        {
            CIRCLE
        } else {
            text
        };
        let font = {
            let face = self.fonts.select(text, style, columns);
            self.fonts.get(face).font()
        };
        let script = text
            .chars()
            .map(|ch| ch.properties().script())
            .find(|script| !matches!(script, Script::Common | Script::Inherited));
        let mut shaper = self
            .shape
            .builder(font)
            .size(pixel_size)
            .script(script.unwrap_or(Script::Latin))
            .build();
        shaper.add_str(text);
        let mut shaped = Vec::new();
        shaper.shape_with(|cluster| {
            for glyph in cluster.glyphs {
                shaped.push((cluster.source.to_range(), *glyph));
            }
        });
        // A symbol of another font may be wider than its cells, which cut it off: it is drawn
        // smaller instead, about the same middle. Letters keep the size of those beside them.
        let fit = match shaped.as_slice() {
            [(_, glyph)] if script.is_none() => {
                fit(glyph.advance, cell.advance * f32::from(columns))
            }
            _ => 1.0,
        };
        let raise = (1.0 - fit) * (cell.ascent - cell.descent) / 2.0;
        let mut scaler = self
            .scale
            .builder(font)
            .size(pixel_size * fit)
            .hint(false)
            .build();
        let mut glyphs = Vec::new();
        let mut pen = 0.0;
        let mut bytes = 0;
        let phase = f32::from(phase) / PHASES;
        for (source, glyph) in shaped {
            let x = glyph.x.mul_add(fit, pen) + phase;
            let y = -glyph.y.mul_add(fit, raise);
            let image = Render::new(&[
                Source::ColorOutline(0),
                Source::ColorBitmap(StrikeWith::BestFit),
                Source::Outline,
            ])
            // Bake subpixel coverage into the outline instead of shifting a
            // pre-rasterized bitmap through nearest-neighbor texture sampling.
            .offset(swash::zeno::Vector::new(
                x.rem_euclid(1.0),
                -y.rem_euclid(1.0),
            ))
            .render(&mut scaler, glyph.id);
            // A glyph with no image takes its advance and shows nothing.
            if let Some(image) = image {
                bytes += image.data.len();
                if bytes > MAX_CELL_BITMAP_BYTES {
                    break;
                }
                let format = match image.content {
                    Content::Color => BitmapFormat::Rgba,
                    // Only `Format::Alpha` is asked for: subpixel masks never occur.
                    Content::Mask | Content::SubpixelMask => BitmapFormat::Mask,
                };
                glyphs.push(GlyphBitmap {
                    source,
                    glyph_id: glyph.id,
                    missing: glyph.id == 0,
                    x: x.floor(),
                    y: y.floor(),
                    left: image.placement.left,
                    top: image.placement.top,
                    width: image.placement.width,
                    height: image.placement.height,
                    format,
                    pixels: image.data,
                });
            }
            pen += glyph.advance * fit;
        }
        glyphs.shrink_to_fit();
        Ok(self.cache.insert(
            key,
            RasterizedCell {
                columns,
                source_bytes,
                glyphs,
            },
        ))
    }
}

const RECORD: &str = "\u{23fa}";
/// Takes as many bytes, so source ranges stay as they are.
const CIRCLE: &str = "\u{25cf}";

/// How much smaller a glyph of this advance is drawn to fit `room`. A little too wide is left
/// alone: what sticks out then is the space beside the glyph.
fn fit(advance: f32, room: f32) -> f32 {
    if room > 0.0 && advance > room * 1.1 {
        room / advance
    } else {
        1.0
    }
}

/// Positions within a pixel a cell is rasterized at. Cells of whole-pixel width all start at
/// the first; others at four, each at most an eighth of a pixel off.
const PHASES: f32 = 4.0;

/// The pixel a cell starting at `x` starts in, and where in it, in quarters (the `phase` of
/// [`TextRasterizer::cached_cell`]). Only coverage is quantized, never the cell's allocation.
pub(crate) fn raster_origin(x: f32) -> (f32, u8) {
    let quarters = (x * PHASES).round();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0, 1, 2 or 3.
    let phase = quarters.rem_euclid(PHASES) as u8;
    ((quarters / PHASES).floor(), phase)
}

fn face_metrics(face: &Face, pixel_size: f32) -> Result<CellMetrics, TextError> {
    validate_size(pixel_size)?;
    let font = face.font();
    let metrics = font.metrics(&[]).scale(pixel_size);
    let advance = font
        .glyph_metrics(&[])
        .scale(pixel_size)
        .advance_width(font.charmap().map('M'));
    Ok(CellMetrics {
        advance,
        ascent: metrics.ascent,
        descent: metrics.descent.abs(),
        leading: metrics.leading,
    })
}

fn validate_size(size: f32) -> Result<(), TextError> {
    if size.is_finite() && (MIN_RASTER_PIXEL_SIZE..=MAX_RASTER_PIXEL_SIZE).contains(&size) {
        Ok(())
    } else {
        Err(TextError::InvalidPixelSize)
    }
}

#[cfg(test)]
#[path = "typography_tests.rs"]
mod typography_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_bitmap_and_metrics_are_real() {
        let mut raster = TextRasterizer::bundled().unwrap();
        let metrics = raster.metrics(18.0).unwrap();
        assert!(metrics.advance > 0.0 && metrics.ascent > 0.0);
        let cell = raster
            .rasterize_cell("M", 1, TextStyle::default(), 18.0)
            .unwrap();
        assert_eq!(cell.columns, 1);
        assert!(
            cell.glyphs
                .iter()
                .any(|g| !g.missing && g.pixels.iter().any(|&p| p != 0))
        );
        let again = raster
            .rasterize_cell("M", 1, TextStyle::default(), 18.0)
            .unwrap();
        assert!(Arc::ptr_eq(&cell, &again));
    }

    #[test]
    fn combining_wide_and_emoji_preserve_authoritative_columns_and_utf8() {
        let mut raster = TextRasterizer::bundled().unwrap();
        for (text, columns) in [
            ("a\u{301}", 1),
            ("界", 2),
            ("👩\u{200d}💻", 2),
            ("\u{301}", 0),
            ("אב", 2),
        ] {
            let cell = raster
                .rasterize_cell(text, columns, TextStyle::default(), 18.0)
                .unwrap();
            assert_eq!(cell.columns, columns);
            assert_eq!(cell.source_bytes, text.len());
            for glyph in &cell.glyphs {
                assert!(text.is_char_boundary(glyph.source.start));
                assert!(text.is_char_boundary(glyph.source.end));
                assert!(glyph.source.start <= glyph.source.end && glyph.source.end <= text.len());
                let channels = if glyph.format == BitmapFormat::Mask {
                    1
                } else {
                    4
                };
                assert_eq!(
                    glyph.pixels.len(),
                    glyph.width as usize * glyph.height as usize * channels
                );
            }
        }
    }

    #[test]
    fn baseline_workload_cells_rasterize_at_scale_two() {
        // Match 16 logical pixels at scale 2, but keep each retained cell's
        // cluster intact. Separate bundled/system passes identify host fallback
        // involvement without retrying failed glyphs in the presentation path.
        for (font_set, mut raster) in [
            ("bundled", TextRasterizer::bundled().unwrap()),
            ("system", TextRasterizer::with_system_fonts().unwrap()),
        ] {
            for text in [
                "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "r", "e", "v", "=", "f", "n",
                "d", "(", ")", "{", "t", "a", "i", "x", "}", "c", "é", "e\u{301}", "界",
            ] {
                let columns = if text == "界" { 2 } else { 1 };
                let face = raster.fonts.select(text, TextStyle::default(), columns);
                let font = raster.fonts.get(face).font();
                let table = |tag| font.table(swash::tag_from_bytes(tag));
                let metric_count = |tag| {
                    table(tag)
                        .and_then(|data| data.get(34..36))
                        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
                };
                eprintln!(
                    "baseline {font_set} cell={text:?} face={face} offset={} bytes={} hhea={:?} hmtx={:?} vhea={:?} vmtx={:?}",
                    font.offset,
                    font.data.len(),
                    metric_count(b"hhea"),
                    table(b"hmtx").map(<[u8]>::len),
                    metric_count(b"vhea"),
                    table(b"vmtx").map(<[u8]>::len),
                );
                assert!(
                    metric_count(b"hhea").is_some_and(|count| count > 0),
                    "{font_set} cell {text:?} selected face {face} without valid horizontal metrics"
                );
                if table(b"vmtx").is_some() {
                    assert!(
                        metric_count(b"vhea").is_some_and(|count| count > 0),
                        "{font_set} cell {text:?} selected face {face} without valid vertical metrics"
                    );
                }
                let has_coverage = text.chars().all(|ch| font.charmap().map(ch) != 0);
                let cell = raster
                    .rasterize_cell(text, columns, TextStyle::default(), 32.0)
                    .unwrap_or_else(|error| {
                        panic!("{font_set} baseline cell {text:?} at 32px: {error}")
                    });
                assert_eq!(cell.columns, columns);
                assert_eq!(cell.source_bytes, text.len());
                // Font installations without CJK are still valid test hosts.
                // When the selected face covers the cell, require a real glyph.
                if has_coverage {
                    assert!(
                        cell.glyphs.iter().all(|glyph| !glyph.missing),
                        "system CJK fallback must paint the supported glyph, not .notdef"
                    );
                }
                assert!(
                    cell.glyphs
                        .iter()
                        .any(|glyph| glyph.pixels.iter().any(|&p| p != 0)),
                    "{font_set} baseline cell {text:?} produced no visible bitmap"
                );
                let cached = raster
                    .rasterize_cell(text, columns, TextStyle::default(), 32.0)
                    .unwrap();
                assert!(Arc::ptr_eq(&cell, &cached));
            }
        }
    }

    #[test]
    fn bundled_emoji_fallback_is_not_a_missing_glyph() {
        let mut raster = TextRasterizer::bundled().unwrap();
        let cell = raster
            .rasterize_cell("😀", 2, TextStyle::default(), 20.0)
            .unwrap();
        assert!(!cell.glyphs.is_empty());
        assert!(cell.glyphs.iter().all(|glyph| !glyph.missing));
        assert!(
            cell.glyphs
                .iter()
                .any(|glyph| glyph.pixels.iter().any(|&p| p != 0))
        );
    }

    #[test]
    fn rejects_unbounded_work_and_invalid_sizes() {
        let raster = TextRasterizer::bundled().unwrap();
        for size in [0.0, -1.0, f32::NAN, f32::INFINITY, 2049.0] {
            assert_eq!(
                raster.metrics(size).unwrap_err(),
                TextError::InvalidPixelSize
            );
        }
    }

    #[test]
    fn a_cell_with_too_much_text_draws_what_fits() {
        let mut raster = TextRasterizer::bundled().unwrap();
        // 2,001 bytes: a letter under a thousand combining marks. The cut falls inside one.
        let text = format!("a{}", "\u{301}".repeat(1000));
        assert!(!text.is_char_boundary(MAX_CLUSTER_BYTES));
        let stacked = raster
            .rasterize_cell(&text, 1, TextStyle::default(), 18.0)
            .unwrap();
        assert_eq!(stacked.source_bytes, MAX_CLUSTER_BYTES - 1);
        assert!(stacked.glyphs.iter().any(|glyph| glyph.source.start == 0));
        assert!(
            stacked
                .glyphs
                .iter()
                .any(|glyph| glyph.pixels.iter().any(|&pixel| pixel != 0))
        );
        // Kept, so the next frame does not shape it again.
        let again = raster
            .rasterize_cell(&text, 1, TextStyle::default(), 18.0)
            .unwrap();
        assert!(Arc::ptr_eq(&stacked, &again));
        // Glyphs over the cell's bitmap budget are left out: the largest size, 1,024 of them.
        let large = raster
            .rasterize_cell(
                &"W".repeat(MAX_CLUSTER_BYTES),
                1,
                TextStyle::default(),
                MAX_RASTER_PIXEL_SIZE,
            )
            .unwrap();
        let bytes: usize = large.glyphs.iter().map(|glyph| glyph.pixels.len()).sum();
        assert!(!large.glyphs.is_empty() && large.glyphs.len() < MAX_CLUSTER_BYTES);
        assert!(bytes <= MAX_CELL_BITMAP_BYTES);
    }

    /// Left, top, right and bottom of what `text` paints, from its cell's baseline origin.
    fn ink(raster: &mut TextRasterizer, text: &str, columns: u16) -> [f32; 4] {
        let cell = raster
            .rasterize_cell(text, columns, TextStyle::default(), 32.0)
            .unwrap();
        assert!(!cell.glyphs.is_empty() && cell.glyphs.iter().all(|glyph| !glyph.missing));
        cell.glyphs.iter().fold(
            [f32::MAX, f32::MAX, f32::MIN, f32::MIN],
            |[left, top, right, bottom], glyph| {
                #[allow(clippy::cast_precision_loss)] // Pixels of one cell.
                let [x, y, width, height] = [
                    glyph.x + glyph.left as f32,
                    glyph.y - glyph.top as f32,
                    glyph.width as f32,
                    glyph.height as f32,
                ];
                [
                    left.min(x),
                    top.min(y),
                    right.max(x + width),
                    bottom.max(y + height),
                ]
            },
        )
    }

    #[test]
    fn symbols_in_one_cell_are_not_cut_off() {
        for mut raster in [
            TextRasterizer::bundled().unwrap(),
            TextRasterizer::with_system_fonts().unwrap(),
        ] {
            let metrics = raster.metrics(32.0).unwrap();
            let [width, up, down] = [metrics.advance, metrics.ascent, metrics.descent];
            for text in ["✳", "✢", "☑", "✔", "⚙", "⬆", "⏸", "☀"] {
                if !raster.fonts.covered(text) {
                    continue;
                }
                let [left, top, right, bottom] = ink(&mut raster, text, 1);
                assert!(
                    left >= -2.0 && right <= width + 2.0 && top >= -up && bottom <= down,
                    "{text}: {left} to {right} of {width}, {top} to {bottom}"
                );
                // About the middle of the line, not down at the baseline.
                let off = f32::midpoint(top, bottom) + (up - down) / 2.0;
                assert!(off.abs() < 6.0, "{text}: {off} off the middle");
            }
        }
    }

    #[test]
    fn a_record_symbol_in_one_cell_is_a_round_dot() {
        let mut raster = TextRasterizer::bundled().unwrap();
        let pixels = |raster: &mut TextRasterizer, text: &str, columns| {
            let cell = raster.rasterize_cell(text, columns, TextStyle::default(), 32.0);
            cell.unwrap().glyphs[0].pixels.clone()
        };
        let dot = pixels(&mut raster, "●", 1);
        assert_eq!(pixels(&mut raster, "⏺", 1), dot);
        assert_eq!(pixels(&mut raster, "⏺\u{fe0e}", 1), dot);
        assert_ne!(pixels(&mut raster, "⏺\u{fe0f}", 2), dot, "an emoji");
    }
}
