//! The font renderer: each terminal row is its own small SVG, drawn alone into
//! a layer, and the frame is kept between calls so only changed rows are
//! composited again.
//!
//! A row's SVG does not depend on where the row is (its elements start at
//! y = 0), so a line scrolling up the screen is parsed, laid out and drawn
//! once. Layers are cached by their SVG, with the pixel rows they paint (glyphs
//! may overhang their cell).
//!
//! A frame is defined as: start transparent, then composite every row's layer
//! at its row's offset, in row order (later rows over earlier rows' overhang),
//! source over destination in premultiplied RGBA. [`RowRenderer::render`]
//! produces exactly that frame: for each band of pixel rows a changed row
//! touches (where it painted before and paints now), it clears the band and
//! composites, in order, every row that paints there. Compositing is integer
//! arithmetic per pixel, so a band reproduces the whole-frame result exactly.
//!
//! Rows not in the cache are parsed and drawn on the export's worker pool. A
//! row's layer depends on its SVG alone, and layers are composited in row order
//! on the calling thread, so the frame is the same for any number of workers.

use super::{
    ExportPalette, RenderOptions, TextRun, TextStyle, composite_with_backdrop,
    compute_font_grid_metrics, dim_rgb, font_preset_for_options, resolve_grid_color,
    resolved_grid_cell_colors, svg_font_family_list, svg_style_attrs, xml_escape_attr,
    xml_escape_text,
};
use bmux_error::{Context, Result};
use bmux_raster::gif::WorkerPool;
use resvg::{tiny_skia, usvg};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

/// A row drawn alone: the pixel rows it paints, relative to its row's top,
/// and those rows' premultiplied RGBA pixels.
struct CachedRow {
    top: i32,
    bottom: i32,
    layer: Vec<u8>,
}

/// Parsed rows by SVG, least recently used evicted first.
struct RowCache {
    rows: HashMap<String, (Arc<CachedRow>, u64)>,
    bytes: usize,
    clock: u64,
    max_entries: usize,
}

impl RowCache {
    const MAX_BYTES: usize = 96 * 1024 * 1024;

    fn get(&mut self, key: &str) -> Option<Arc<CachedRow>> {
        self.clock += 1;
        let clock = self.clock;
        self.rows.get_mut(key).map(|(row, used)| {
            *used = clock;
            Arc::clone(row)
        })
    }

    fn insert(&mut self, key: String, row: Arc<CachedRow>) {
        self.clock += 1;
        self.bytes += Self::size(&key, &row);
        self.rows.insert(key, (row, self.clock));
        if self.rows.len() > self.max_entries || self.bytes > Self::MAX_BYTES {
            // Drop the older half at once, so eviction stays amortized O(1).
            let mut ages: Vec<u64> = self.rows.values().map(|(_, used)| *used).collect();
            let middle = ages.len() / 2;
            let (_, &mut cutoff, _) = ages.select_nth_unstable(middle);
            let mut bytes = 0;
            self.rows.retain(|key, (row, used)| {
                let keep = *used >= cutoff;
                if keep {
                    bytes += Self::size(key, row);
                }
                keep
            });
            self.bytes = bytes;
        }
    }

    fn size(key: &str, row: &CachedRow) -> usize {
        key.len() + row.layer.len()
    }
}

/// What the renderer drew last at one row.
#[derive(Clone)]
struct DrawnRow {
    key: String,
    row: Arc<CachedRow>,
}

/// Draws a row alone, from its SVG.
struct RowDrawer {
    width: usize,
    height: usize,
    cell_height: usize,
    /// `<svg ...><g ...>` opening every row's document.
    header: String,
    options_usvg: usvg::Options<'static>,
}

pub(super) struct RowRenderer {
    width: usize,
    height: usize,
    cell_width: usize,
    cell_height: usize,
    background_opacity: f32,
    backdrop_rgb: (u8, u8, u8),
    top_to_baseline: f32,
    /// Draws rows; shared with the pool's workers.
    drawer: Arc<RowDrawer>,
    pool: Arc<WorkerPool>,
    cache: RowCache,
    /// The frame as last rendered (premultiplied RGBA; opaque where drawn).
    frame: tiny_skia::Pixmap,
    drawn: Vec<DrawnRow>,
    drawn_size: Option<(u16, u16)>,
}

impl RowDrawer {
    /// Parse a row's SVG and draw it alone over the pixel rows it paints.
    fn draw(&self, source: &str) -> Result<CachedRow> {
        let document = format!("{}{source}</g></svg>", self.header);
        let tree = usvg::Tree::from_str(&document, &self.options_usvg)
            .context("failed parsing row SVG")?;
        let cell_height = i32::try_from(self.cell_height).unwrap_or(i32::MAX);
        let limit = i32::try_from(self.height).unwrap_or(i32::MAX);
        // Coverage of a pixel row comes from geometry inside it, so the rows
        // painted are those the bounding box touches (at least the cell, and
        // never more than a frame beyond it).
        #[allow(clippy::cast_possible_truncation)] // Clamped to a frame-sized range.
        let (top, bottom) = tree
            .root()
            .abs_layer_bounding_box()
            .map_or((0, 0), |bounds| {
                (
                    (bounds.top().floor() as i32).clamp(-limit, 0),
                    (bounds.bottom().ceil() as i32).clamp(cell_height, cell_height + limit),
                )
            });
        let top = top.min(0);
        let rows = u32::try_from(bottom - top).context("row layer height")?;
        let mut pixmap = tiny_skia::Pixmap::new(
            u32::try_from(self.width.max(1)).context("render width exceeds u32")?,
            rows.max(1),
        )
        .context("failed allocating a row layer")?;
        #[allow(clippy::cast_precision_loss)] // Layer offsets are far below 2^24.
        let transform = tiny_skia::Transform::from_translate(0.0, -top as f32);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        Ok(CachedRow {
            top,
            bottom,
            layer: pixmap.take(),
        })
    }
}

impl RowRenderer {
    /// A renderer for a `width` x `height` frame of up to `max_rows` rows,
    /// drawing new rows on `pool`.
    pub(super) fn new(
        width: usize,
        height: usize,
        max_rows: u16,
        cell_w: u16,
        cell_h: u16,
        options: &RenderOptions,
        pool: Arc<WorkerPool>,
    ) -> Result<Self> {
        let width_u32 = u32::try_from(width).context("render width exceeds u32")?;
        let height_u32 = u32::try_from(height).context("render height exceeds u32")?;
        let preset = font_preset_for_options(options);
        let mut families = if options.font_families.is_empty() {
            bmux_fonts::default_families_for_preset(preset)
        } else {
            options.font_families.clone()
        };
        if families.is_empty() {
            families.push("monospace".to_string());
        }
        let metrics = compute_font_grid_metrics(cell_w, cell_h, options);
        let font_size = options
            .font_size_px
            .or_else(|| metrics.as_ref().map(|value| value.font_size_px))
            .unwrap_or_else(|| (f32::from(cell_h) * 0.9).max(8.0));
        let top_to_baseline = metrics
            .as_ref()
            .map_or_else(|| f32::from(cell_h) * 0.8, |value| value.top_to_baseline_px);
        let font_family_attr = svg_font_family_list(&families);
        let font_family = families
            .first()
            .cloned()
            .unwrap_or_else(|| "monospace".to_string());
        let mut options_usvg = usvg::Options {
            font_family,
            font_size,
            ..usvg::Options::default()
        };
        let fontdb = options_usvg.fontdb_mut();
        for font in bmux_fonts::bundled_fonts_for_preset(preset) {
            fontdb.load_font_data(font.data.to_vec());
        }
        fontdb.load_system_fonts();
        for path in &options.font_paths {
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            if meta.is_dir() {
                fontdb.load_fonts_dir(path);
            } else if meta.is_file() {
                let _ = fontdb.load_font_file(path);
            }
        }
        // Without this, laying out text opens and maps a font file for every
        // run, and font fallback does so for each candidate face.
        let ids: Vec<_> = fontdb.faces().map(|face| face.id).collect();
        for id in ids {
            // SAFETY: each font file stays mapped for the renderer's lifetime.
            // Font files are not rewritten while an export runs; one that were
            // could garble glyphs or fault, as with any mapped file.
            unsafe {
                fontdb.make_shared_face_data(id);
            }
        }
        let mut header = String::new();
        write!(
            &mut header,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">\
             <g font-family=\"{}\" font-size=\"{font_size:.3}\" text-rendering=\"optimizeLegibility\" dominant-baseline=\"alphabetic\" font-kerning=\"none\" font-variant-ligatures=\"none\">",
            xml_escape_attr(&font_family_attr),
        )
        .expect("svg write cannot fail");
        let frame = tiny_skia::Pixmap::new(width_u32.max(1), height_u32.max(1))
            .context("failed allocating the export frame")?;
        Ok(Self {
            width,
            height,
            cell_width: usize::from(cell_w),
            cell_height: usize::from(cell_h),
            background_opacity: options.background_opacity,
            backdrop_rgb: options.backdrop_rgb,
            top_to_baseline,
            drawer: Arc::new(RowDrawer {
                width,
                height,
                cell_height: usize::from(cell_h),
                header,
                options_usvg,
            }),
            pool,
            cache: RowCache {
                rows: HashMap::new(),
                bytes: 0,
                clock: 0,
                // At least two screens of distinct rows.
                max_entries: (usize::from(max_rows) * 4).max(512),
            },
            frame,
            drawn: Vec::new(),
            drawn_size: None,
        })
    }

    /// The frame last rendered: `width * height` RGBA pixels.
    pub(super) fn pixels(&self) -> &[u8] {
        &self.frame.data()[..self.width * self.height * 4]
    }

    /// Render the grid and return the bands of pixel rows (half-open, ascending,
    /// disjoint) that may differ from the previous frame.
    pub(super) fn render(
        &mut self,
        grid: &bmux_terminal_grid::TerminalGrid,
        rows: u16,
        cols: u16,
        palette: &ExportPalette,
    ) -> Result<Vec<(usize, usize)>> {
        let display_rows = grid.display_rows(0, usize::from(rows));
        let keys: Vec<String> = (0..usize::from(rows))
            .map(|row| self.row_source(grid, display_rows.get(row), cols, palette))
            .collect();
        let layers = self.layers(&keys)?;
        let next: Vec<DrawnRow> = keys
            .into_iter()
            .zip(layers)
            .map(|(key, row)| DrawnRow { key, row })
            .collect();

        // Bands touched by a changed row: what it painted before and paints now.
        let size = Some((rows, cols));
        let mut bands = Vec::new();
        if self.drawn_size == size {
            for (index, (old, new)) in self.drawn.iter().zip(&next).enumerate() {
                if old.key != new.key {
                    bands.push(self.extent(index, &old.row));
                    bands.push(self.extent(index, &new.row));
                }
            }
        } else {
            bands.push((0, self.height));
        }
        let bands = merge(bands);
        for &(top, bottom) in &bands {
            self.draw_band(&next, top, bottom);
        }
        self.drawn = next;
        self.drawn_size = size;
        Ok(bands)
    }

    /// The layer of every row in `keys`: cached, or drawn on the pool now.
    fn layers(&mut self, keys: &[String]) -> Result<Vec<Arc<CachedRow>>> {
        let mut layers: Vec<Option<Arc<CachedRow>>> =
            keys.iter().map(|key| self.cache.get(key)).collect();
        // Each missing row once, in row order, with where it was first seen.
        let mut missing: Vec<&String> = Vec::new();
        let mut places: HashMap<&String, usize> = HashMap::new();
        for (key, layer) in keys.iter().zip(&layers) {
            if layer.is_none() && !places.contains_key(key) {
                places.insert(key, missing.len());
                missing.push(key);
            }
        }
        let drawer = Arc::clone(&self.drawer);
        let drawn = self
            .pool
            .map(
                missing.iter().map(|key| (*key).clone()).collect(),
                move |source: String| drawer.draw(&source).map(Arc::new),
            )
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        for (key, row) in missing.iter().zip(&drawn) {
            self.cache.insert((*key).clone(), Arc::clone(row));
        }
        for (key, layer) in keys.iter().zip(&mut layers) {
            if layer.is_none() {
                *layer = Some(Arc::clone(&drawn[places[key]]));
            }
        }
        Ok(layers.into_iter().flatten().collect())
    }

    /// Pixel rows `index`'s row paints, clamped to the frame.
    fn extent(&self, index: usize, row: &CachedRow) -> (usize, usize) {
        let origin = i64::try_from(index * self.cell_height).unwrap_or(i64::MAX);
        let clamp = |value: i64| usize::try_from(value.max(0)).unwrap_or(0).min(self.height);
        (
            clamp(origin + i64::from(row.top)),
            clamp(origin + i64::from(row.bottom)),
        )
    }

    /// Clear pixel rows `top..bottom` and composite every row that paints there.
    fn draw_band(&mut self, rows: &[DrawnRow], top: usize, bottom: usize) {
        let stride = self.width * 4;
        let frame = &mut self.frame.data_mut()[..self.height * stride];
        frame[top * stride..bottom * stride].fill(0);
        for (index, drawn) in rows.iter().enumerate() {
            composite(
                frame,
                stride,
                index * self.cell_height,
                &drawn.row,
                top,
                bottom,
            );
        }
    }

    /// A row's SVG elements, with y relative to the row's top.
    #[allow(clippy::cast_precision_loss)]
    fn row_source(
        &self,
        grid: &bmux_terminal_grid::TerminalGrid,
        grid_row: Option<&bmux_terminal_grid::PhysicalRow>,
        cols: u16,
        palette: &ExportPalette,
    ) -> String {
        let mut svg = String::new();
        let mut runs = Vec::<TextRun>::new();
        let mut current = None::<TextRun>;
        for col in 0..cols {
            let cell = grid_row.and_then(|grid_row| grid_row.cells().get(usize::from(col)));
            let grid_style = cell
                .map(|cell| grid.palette().get(cell.style()))
                .unwrap_or_default();
            let (mut fg_rgb, bg_rgb) = cell.map_or_else(
                || {
                    (
                        resolve_grid_color(None, true, palette),
                        resolve_grid_color(None, false, palette),
                    )
                },
                |cell| resolved_grid_cell_colors(grid, cell, palette),
            );
            if grid_style.dim {
                fg_rgb = dim_rgb(fg_rgb);
            }
            let bg_rgb =
                composite_with_backdrop(bg_rgb, self.background_opacity, self.backdrop_rgb);
            let x0 = usize::from(col) * self.cell_width;
            write!(
                &mut svg,
                "<rect x=\"{x0}\" y=\"0\" width=\"{}\" height=\"{}\" fill=\"rgb({},{},{})\"/>",
                self.cell_width, self.cell_height, bg_rgb.0, bg_rgb.1, bg_rgb.2
            )
            .expect("svg write cannot fail");
            let cell_text = cell
                .filter(|cell| !cell.is_wide_continuation() && !cell.text().is_empty())
                .map_or(" ", bmux_terminal_grid::Cell::text);
            let style = TextStyle {
                fg_rgb,
                bold: grid_style.bold,
                italic: grid_style.italic,
                underline: grid_style.underline,
            };
            match current.take() {
                Some(mut run) if run.style == style => {
                    run.text.push_str(cell_text);
                    run.cell_count = run.cell_count.saturating_add(1);
                    current = Some(run);
                }
                previous => {
                    runs.extend(previous);
                    current = Some(TextRun {
                        start_col: col,
                        text: cell_text.to_string(),
                        cell_count: 1,
                        style,
                    });
                }
            }
        }
        runs.extend(current);
        for run in runs {
            // Blank runs draw nothing.
            if run.text.chars().all(|ch| ch == ' ') && !run.style.underline {
                continue;
            }
            let x0 = usize::from(run.start_col) * self.cell_width;
            let text_length = usize::from(run.cell_count) * self.cell_width;
            write!(
                &mut svg,
                "<text x=\"{x0}\" y=\"{:.3}\" fill=\"rgb({},{},{})\" xml:space=\"preserve\" textLength=\"{text_length}\" lengthAdjust=\"spacingAndGlyphs\"{}>{}</text>",
                self.top_to_baseline,
                run.style.fg_rgb.0,
                run.style.fg_rgb.1,
                run.style.fg_rgb.2,
                svg_style_attrs(run.style),
                xml_escape_text(&run.text)
            )
            .expect("svg write cannot fail");
        }
        svg
    }

    /// Render the grid from scratch, without the cache or the kept frame: the
    /// definition [`Self::render`] must match.
    #[cfg(test)]
    pub(super) fn render_from_scratch(
        &self,
        grid: &bmux_terminal_grid::TerminalGrid,
        rows: u16,
        cols: u16,
        palette: &ExportPalette,
    ) -> Result<Vec<u8>> {
        let stride = self.width * 4;
        let mut frame = vec![0; self.height * stride];
        let display_rows = grid.display_rows(0, usize::from(rows));
        for row in 0..usize::from(rows) {
            let source = self.row_source(grid, display_rows.get(row), cols, palette);
            let parsed = self.drawer.draw(&source)?;
            composite(
                &mut frame,
                stride,
                row * self.cell_height,
                &parsed,
                0,
                self.height,
            );
        }
        Ok(frame)
    }
}

/// Composite a row's layer (its row starting at pixel row `origin`) over the
/// frame, source over destination in premultiplied RGBA, within pixel rows
/// `top..bottom`.
fn composite(
    frame: &mut [u8],
    stride: usize,
    origin: usize,
    row: &CachedRow,
    top: usize,
    bottom: usize,
) {
    let height = frame.len() / stride.max(1);
    for (offset, source) in row.layer.chunks_exact(stride.max(1)).enumerate() {
        let Some(y) = (origin + offset).checked_sub(usize::try_from(-row.top).unwrap_or(0)) else {
            continue;
        };
        if y < top || y >= bottom || y >= height {
            continue;
        }
        let target = &mut frame[y * stride..(y + 1) * stride];
        for (out, pixel) in target
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(source.as_chunks::<4>().0)
        {
            match pixel[3] {
                0 => {}
                255 => *out = *pixel,
                alpha => {
                    let keep = 255 - u16::from(alpha);
                    for channel in 0..4 {
                        let under = (u16::from(out[channel]) * keep + 127) / 255;
                        out[channel] =
                            pixel[channel].saturating_add(u8::try_from(under).unwrap_or(u8::MAX));
                    }
                }
            }
        }
    }
}

/// Sort and merge overlapping or touching bands; drop empty ones.
fn merge(mut bands: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    bands.retain(|(top, bottom)| top < bottom);
    bands.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(bands.len());
    for (top, bottom) in bands {
        match merged.last_mut() {
            Some(last) if top <= last.1 => last.1 = last.1.max(bottom),
            _ => merged.push((top, bottom)),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::{Arc, RowRenderer, WorkerPool};
    use crate::export::{ExportPalette, RecordingRenderMode, build_render_options};
    use std::fmt::Write as _;

    /// Screen updates covering plain, coloured, bold, italic, underlined,
    /// dim, inverse, wide and combining text, scrolling, clears and resizes.
    const UPDATES: &[&[u8]] = &[
        b"hello\r\nworld",
        b"\x1b[1;1Hhello",
        b"\x1b[31mred\x1b[0m \x1b[1;32mbold green\x1b[0m",
        b"\r\n\x1b[3mitalic\x1b[0m \x1b[4munder\x1b[0m \x1b[2mdim\x1b[0m \x1b[7minv\x1b[0m",
        "\r\n界e\u{301} café ✓ λ→".as_bytes(),
        b"\r\nscroll 1\r\nscroll 2\r\nscroll 3",
        b"\x1b[2;3H\x1b[44mX\x1b[0m",
        b"\x1b[1mgjpqy|_\x1b[0m\r\n\x1b[4mgjpqy\x1b[0m",
        b"\x1b[2J\x1b[Hplain",
        b"\r\nscroll 4\r\nscroll 5",
    ];

    /// Lines of random words in random styles, some scrolling the screen.
    fn random_updates(count: usize, seed: u64) -> Vec<Vec<u8>> {
        const WORDS: &[&str] = &[
            "ls", "gjpq", "Ţest", "界面", "→", "λx", "__", "|||", "e\u{301}",
        ];
        const STYLES: &[&str] = &[
            "",
            "\x1b[1m",
            "\x1b[3m",
            "\x1b[4m",
            "\x1b[2m",
            "\x1b[7m",
            "\x1b[31;44m",
            "\x1b[1;3;4m",
        ];
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).unwrap()
        };
        (0..count)
            .map(|_| {
                let mut update = String::new();
                if next(3) == 0 {
                    update.push_str("\r\n");
                } else {
                    let _ = write!(update, "\x1b[{};{}H", 1 + next(4), 1 + next(10));
                }
                for _ in 0..=next(4) {
                    update.push_str(STYLES[next(STYLES.len())]);
                    update.push_str(WORDS[next(WORDS.len())]);
                    update.push_str("\x1b[0m ");
                }
                update.into_bytes()
            })
            .collect()
    }

    #[test]
    fn incremental_frames_match_frames_drawn_from_scratch_and_damage_covers_changes() {
        let options =
            build_render_options(None, RecordingRenderMode::Font, None, None, None, &[]).unwrap();
        let palette = ExportPalette::xterm();
        for (threads, cols, rows, cell_w, cell_h) in [
            (0, 12, 3, 8, 16),
            (2, 12, 3, 8, 16),
            (7, 20, 5, 9, 19),
            (1, 7, 4, 17, 34),
        ] {
            let pool = Arc::new(WorkerPool::new(threads, None));
            let (width, height) = (usize::from(cols * cell_w), usize::from(rows * cell_h));
            let mut renderer =
                RowRenderer::new(width, height, rows, cell_w, cell_h, &options, pool).unwrap();
            let mut stream = bmux_terminal_grid::TerminalGridStream::new(
                cols,
                rows,
                bmux_terminal_grid::GridLimits::default(),
            )
            .unwrap();
            let mut previous: Option<Vec<u8>> = None;
            let (mut current_cols, mut current_rows) = (cols, rows);
            let random = random_updates(40, u64::from(cols));
            let updates = UPDATES
                .iter()
                .copied()
                .chain(random.iter().map(Vec::as_slice))
                .chain(UPDATES.iter().copied());
            for (step, bytes) in updates.enumerate() {
                if step == UPDATES.len() + random.len() {
                    // Shrink, then keep going at the smaller size.
                    current_cols = cols - 2;
                    current_rows = rows - 1;
                    stream.resize(current_cols, current_rows).unwrap();
                }
                stream.process(bytes);
                let bands = renderer
                    .render(stream.grid(), current_rows, current_cols, &palette)
                    .unwrap();
                let scratch = renderer
                    .render_from_scratch(stream.grid(), current_rows, current_cols, &palette)
                    .unwrap();
                assert!(
                    renderer.pixels() == scratch.as_slice(),
                    "{threads} threads, {cols}x{rows} cells of {cell_w}x{cell_h}: step {step} differs from scratch"
                );
                if let Some(previous) = previous {
                    let stride = width * 4;
                    for (y, (old, new)) in previous
                        .chunks_exact(stride)
                        .zip(scratch.chunks_exact(stride))
                        .enumerate()
                    {
                        if old != new {
                            assert!(
                                bands
                                    .iter()
                                    .any(|&(top, bottom)| (top..bottom).contains(&y)),
                                "step {step}: pixel row {y} changed outside {bands:?}"
                            );
                        }
                    }
                }
                previous = Some(scratch);
            }
            // Scrolled lines are drawn once and reused.
            assert!(renderer.cache.clock > renderer.cache.rows.len() as u64 * 2);
        }
    }
}
