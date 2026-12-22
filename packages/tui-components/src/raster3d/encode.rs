//! Pixels to terminal cells: which glyph and which two colours show a cell's pixels best.
//!
//! [`CellEncoder`] documents the algorithm.

// Kernels are compiled once per tier: what they call must be inlined into them.
#![allow(clippy::inline_always)]

use bmux_color::Rgb;
use bmux_tui::geometry::Size;
use bmux_tui::style::Color;

use super::backend::RenderError;
use super::frame::{ColorHold, Inks, PaintOptions, held, pack, quantize, unpack};
use super::output::{CellEncoding, CellFrame, CellOptions, Dither, RasterCell};

/// The most pixels a cell shows.
pub(super) const MOST: usize = 8;

/// A cell's pixels, packed ([`pack`]), row by row; those past its encoding's are not used.
pub(super) type CellPixels = [u32; MOST];

/// How many pixels of a row, or cells, are worked on at a time.
const RUN: usize = 64;

/// A cell's grid: the pixels it shows, and the samples each is the mean of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Grid {
    /// Pixels per cell: columns and rows.
    pub density: [usize; 2],
    /// Samples per pixel: columns and rows, powers of two.
    pub samples: [usize; 2],
}

impl Grid {
    /// The grid of `encoding` with `samples` to a pixel.
    pub(super) fn new(encoding: CellEncoding, samples: [u16; 2]) -> Self {
        Self {
            density: encoding.density().map(usize::from),
            samples: samples.map(usize::from),
        }
    }

    /// Pixels by themselves, with `samples` each.
    pub(super) fn pixels_of(samples: [u16; 2]) -> Self {
        Self {
            density: [1, 1],
            samples: samples.map(usize::from),
        }
    }

    /// Samples per cell: columns and rows.
    pub(super) const fn cell(&self) -> [usize; 2] {
        [
            self.density[0] * self.samples[0],
            self.density[1] * self.samples[1],
        ]
    }

    /// Pixels per cell.
    pub(super) const fn pixels(&self) -> usize {
        self.density[0] * self.density[1]
    }

    /// The tags of the cell whose top left sample is at `start` of `tags`, `stride` per row.
    pub(super) fn tags(&self, tags: &[u32], stride: usize, start: usize) -> [u32; 2] {
        let [width, height] = self.cell();
        [height / 4, height * 3 / 4].map(|row| tags[start + row * stride + width / 2])
    }
}

/// Two channels of a packed colour, 16 bits each: 16 samples of 255 and a half fit.
const PAIR: u32 = 0x00ff_00ff;

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Average the samples of one row of cells (`from`, `stride` per row, the first cell's top
    /// left first) into the cells' pixels `out`.
    pub(super) fn resolve_row(from: &[u32], stride: usize, grid: Grid, out: &mut [CellPixels]) {
        let [dx, dy] = grid.density;
        let [sx, sy] = grid.samples;
        let count = out.len() * dx;
        let shift = (sx * sy).trailing_zeros();
        let half = (1_u32 << shift >> 1) * 0x0001_0001;
        let mut sums = [[0_u32; RUN]; 2];
        for row in 0..dy {
            // A chunk of cells at a time, as many as the sums hold.
            for (chunk, first) in out
                .chunks_mut(RUN / dx)
                .zip((0..count).step_by(RUN / dx * dx))
            {
                let count = chunk.len() * dx;
                if sx * sy == 1 {
                    let line = &from[row * stride + first..][..count];
                    for (cell, line) in chunk.iter_mut().zip(line.chunks_exact(dx)) {
                        cell[row * dx..(row + 1) * dx].copy_from_slice(line);
                    }
                    continue;
                }
                let [low, high] = &mut sums;
                let (low, high) = (&mut low[..count], &mut high[..count]);
                low.fill(half);
                high.fill(half);
                for sample in 0..sy {
                    let start = (row * sy + sample) * stride + first * sx;
                    let line = &from[start..start + count * sx];
                    for ((low, high), line) in
                        low.iter_mut().zip(high.iter_mut()).zip(line.chunks_exact(sx))
                    {
                        for &color in line {
                            *low += color & PAIR;
                            *high += (color >> 8) & PAIR;
                        }
                    }
                }
                for (cell, (low, high)) in chunk
                    .iter_mut()
                    .zip(low.chunks_exact(dx).zip(high.chunks_exact(dx)))
                {
                    for (out, (&low, &high)) in
                        cell[row * dx..].iter_mut().zip(low.iter().zip(high))
                    {
                        *out = ((low >> shift) & PAIR) | (((high >> shift) & PAIR) << 8);
                    }
                }
            }
        }
    }
}

/// A cell's pattern and the packed colours of its two sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fit {
    pub pattern: u8,
    pub foreground: u32,
    pub background: u32,
}

/// The weights `w(a)` of every pattern of `K` pixels that leaves out the last.
const fn weights<const HALF: usize>(pixels: u32, multiple: u32) -> [i32; HALF] {
    let mut weights = [0; HALF];
    let mut pattern = 1;
    while pattern < HALF {
        let count = pattern.count_ones();
        weights[pattern] = (multiple / (count * (pixels - count))).cast_signed();
        pattern += 1;
    }
    weights
}

const WEIGHTS_4: [i32; 8] = weights(4, 12);
const WEIGHTS_6: [i32; 32] = weights(6, 360);
const WEIGHTS_8: [i32; 128] = weights(8, 1680);

/// How many patterns are scored side by side.
const LANES: usize = 8;

/// The best pattern of the first `K` of `pixels`, of the `HALF = 2^(K-1)` that leave out the
/// last.
// Everything here is below 2^31.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
#[inline(always)]
fn best<const K: usize, const HALF: usize>(
    pixels: &CellPixels,
    weights: &[i32; HALF],
    shift: u32,
) -> u8 {
    // D of every pattern of the first three pixels, and of the others by themselves.
    let mut low = [[0_i32; LANES]; 3];
    let mut offsets = [[0_i32; MOST]; 3];
    for (channel, (low, offsets)) in low.iter_mut().zip(&mut offsets).enumerate() {
        let value = |pixel: u32| ((pixel >> (channel * 8)) & 0xff) as i32;
        let mut sum = 0;
        for &pixel in &pixels[..K] {
            sum += value(pixel);
        }
        for (offset, &pixel) in offsets.iter_mut().zip(&pixels[..K]) {
            *offset = value(pixel) * K as i32 - sum;
        }
        for (pattern, out) in low.iter_mut().enumerate() {
            for (bit, offset) in offsets[..3].iter().enumerate() {
                *out += offset * ((pattern >> bit) & 1) as i32;
            }
        }
    }
    let mut scores = [0_i32; LANES];
    let mut patterns = [0_i32; LANES];
    for (block, weights) in weights.as_chunks::<LANES>().0.iter().enumerate() {
        let mut high = [0_i32; 3];
        for (high, offsets) in high.iter_mut().zip(&offsets) {
            for (bit, offset) in offsets[3..K].iter().enumerate() {
                *high += offset * ((block >> bit) & 1) as i32;
            }
        }
        for lane in 0..LANES {
            let mut square = 0;
            for channel in 0..3 {
                let sum = low[channel][lane] + high[channel];
                square += sum * sum;
            }
            let score = (square >> shift) * weights[lane];
            let better = score > scores[lane];
            scores[lane] = if better { score } else { scores[lane] };
            let pattern = (block * LANES + lane) as i32;
            patterns[lane] = if better { pattern } else { patterns[lane] };
        }
    }
    let (mut score, mut pattern) = (0, 0);
    for (&lane, &found) in scores.iter().zip(&patterns) {
        if lane > score || (lane == score && lane > 0 && found < pattern) {
            (score, pattern) = (lane, found);
        }
    }
    pattern as u8
}

/// The mean of the first `K` of `pixels` that are in `pattern` (at least one).
#[inline(always)]
fn mean<const K: usize>(pixels: &CellPixels, pattern: u8) -> u32 {
    let count = pattern.count_ones();
    let mut sums = [0_u32; 3];
    for (bit, &pixel) in pixels[..K].iter().enumerate() {
        let mask = 0_u32.wrapping_sub(u32::from(pattern >> bit) & 1);
        for (channel, sum) in sums.iter_mut().enumerate() {
            *sum += (pixel >> (channel * 8)) & 0xff & mask;
        }
    }
    let [red, green, blue] = sums.map(|sum| (sum + count / 2) / count);
    0xff00_0000 | blue << 16 | green << 8 | red
}

#[inline(always)]
fn fit<const K: usize, const HALF: usize>(
    cells: &[CellPixels],
    out: &mut [Fit],
    weights: &[i32; HALF],
    shift: u32,
    dots: bool,
) {
    let all = u8::MAX >> (MOST - K);
    for (pixels, out) in cells.iter().zip(out) {
        let last = pixels[K - 1];
        if pixels[..K].iter().all(|&pixel| pixel == last) {
            *out = Fit {
                pattern: 0,
                foreground: last,
                background: last,
            };
            continue;
        }
        let mut pattern = best::<K, HALF>(pixels, weights, shift);
        if dots && pattern.count_ones() as usize > K / 2 {
            pattern ^= all;
        }
        *out = Fit {
            pattern,
            foreground: mean::<K>(pixels, pattern),
            background: mean::<K>(pixels, pattern ^ all),
        };
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Fit every one of `cells` in `encoding`, into `out`.
    pub(super) fn fit_cells(encoding: CellEncoding, cells: &[CellPixels], out: &mut [Fit]) {
        match encoding {
            CellEncoding::HalfBlocks => {
                for (&[upper, lower, ..], out) in cells.iter().zip(out) {
                    *out = Fit {
                        pattern: 1,
                        foreground: upper,
                        background: lower,
                    };
                }
            }
            CellEncoding::Quadrants => fit::<4, 8>(cells, out, &WEIGHTS_4, 0, false),
            CellEncoding::Sextants => fit::<6, 32>(cells, out, &WEIGHTS_6, 0, false),
            CellEncoding::Octants => fit::<8, 128>(cells, out, &WEIGHTS_8, 2, false),
            CellEncoding::Braille => fit::<8, 128>(cells, out, &WEIGHTS_8, 2, true),
        }
    }
}

/// How a frame's cells are coloured, worked out once.
#[derive(Debug, Clone, Copy)]
pub(super) struct Coloring {
    pub paint: PaintOptions,
    pub inks: Inks,
    /// None where the palette has every colour.
    pub dither: Dither,
}

impl Coloring {
    pub(super) fn new(options: &CellOptions) -> Self {
        let (inks, dither) = options.inks();
        Self {
            paint: options.paint,
            inks,
            dither,
        }
    }

    /// `color` as step 3 leaves the pixel at `(x, y)`.
    fn ordered(&self, color: Rgb, x: usize, y: usize) -> Rgb {
        let color = quantize(color, self.paint.quantize);
        self.inks.nearest(self.inks.shifted(color, x, y)).1
    }

    /// The cell colour of a side of colour `color`.
    fn side(&self, color: u32) -> Color {
        let color = unpack(color);
        let color = if self.dither == Dither::None {
            quantize(color, self.paint.quantize)
        } else {
            color
        };
        self.inks.nearest(color).0
    }
}

/// Dither (ordered) the cells `cells` of a row, whose first is cell `(column, row)`.
pub(super) fn dither_row(
    cells: &mut [CellPixels],
    grid: Grid,
    [column, row]: [usize; 2],
    coloring: &Coloring,
) {
    let [dx, dy] = grid.density;
    for (cell, column) in cells.iter_mut().zip(column..) {
        for (index, pixel) in cell[..dx * dy].iter_mut().enumerate() {
            let (x, y) = (column * dx + index % dx, row * dy + index / dx);
            *pixel = pack(coloring.ordered(unpack(*pixel), x, y));
        }
    }
}

/// Give `cells` the glyphs and colours of `fits`.
pub(super) fn color_row(fits: &[Fit], coloring: &Coloring, cells: &mut [RasterCell]) {
    for (fit, cell) in fits.iter().zip(cells) {
        cell.background = coloring.side(fit.background);
        cell.foreground = if fit.foreground == fit.background {
            cell.background
        } else {
            coloring.side(fit.foreground)
        };
        cell.pattern = if cell.foreground == cell.background {
            0
        } else {
            fit.pattern
        };
    }
}

/// Keep what each of `cells` showed before where that is close enough.
pub(super) fn hold_row(cells: &mut [CellPixels], pixels: usize, shown: &mut [u32], threshold: u8) {
    for (cell, shown) in cells.iter_mut().zip(shown.chunks_exact_mut(pixels)) {
        held(shown, threshold, &mut cell[..pixels]);
    }
}

/// Encode the resolved (and held) pixels of a row of cells: the first is cell `at`.
pub(super) fn encode_row(
    encoding: CellEncoding,
    grid: Grid,
    pixels: &mut [CellPixels],
    at: [usize; 2],
    coloring: &Coloring,
    cells: &mut [RasterCell],
) {
    if coloring.dither == Dither::Ordered {
        dither_row(pixels, grid, at, coloring);
    }
    let mut fits = [Fit {
        pattern: 0,
        foreground: 0,
        background: 0,
    }; RUN];
    for (pixels, cells) in pixels.chunks(RUN).zip(cells.chunks_mut(RUN)) {
        let fits = &mut fits[..pixels.len()];
        fit_cells(encoding, pixels, fits);
        color_row(fits, coloring, cells);
    }
}

/// Error diffusion's scratch: what the pixels of this row and of the next are owed, in
/// sixteenths, with one more on each side.
#[derive(Debug, Default)]
pub(super) struct Diffusion {
    rows: [Vec<[i32; 3]>; 2],
}

impl Diffusion {
    /// Dither the pixels of a whole view, `columns` cells wide, in place: Floyd and Steinberg's
    /// weights, each row left to right, the rows top to bottom.
    ///
    /// A pixel's value is its colour (quantized) plus `(owed + 8) >> 4` (an arithmetic shift),
    /// clamped to `0..=255`. It becomes the nearest colour of the palette, and the difference
    /// `e` between the two is owed: `7e` to the pixel right of it, `3e`, `5e` and `e` to those
    /// below left, below and below right.
    pub(super) fn dither(
        &mut self,
        pixels: &mut [CellPixels],
        columns: usize,
        grid: Grid,
        coloring: &Coloring,
    ) {
        let [dx, dy] = grid.density;
        let width = columns * dx;
        for row in &mut self.rows {
            row.clear();
            row.resize(width + 2, [0; 3]);
        }
        let [this, next] = &mut self.rows;
        for cells in pixels.chunks_exact_mut(columns.max(1)) {
            for y in 0..dy {
                for x in 0..width {
                    let pixel = &mut cells[x / dx][y * dx + x % dx];
                    let color = quantize(unpack(*pixel), coloring.paint.quantize);
                    let owed = this[x + 1];
                    let mut value = [color.r, color.g, color.b].map(i32::from);
                    for (value, owed) in value.iter_mut().zip(owed) {
                        *value = (*value + ((owed + 8) >> 4)).clamp(0, 255);
                    }
                    // Clamped above.
                    let [r, g, b] = value.map(|value| u8::try_from(value).unwrap_or(0));
                    let shown = coloring.inks.nearest(Rgb::new(r, g, b)).1;
                    *pixel = pack(shown);
                    let shown = [shown.r, shown.g, shown.b].map(i32::from);
                    for channel in 0..3 {
                        let error = value[channel] - shown[channel];
                        this[x + 2][channel] += error * 7;
                        next[x][channel] += error * 3;
                        next[x + 1][channel] += error * 5;
                        next[x + 2][channel] += error;
                    }
                }
                std::mem::swap(this, next);
                next.fill([0; 3]);
            }
        }
    }
}

/// What was drawn of a view for cells: its samples, row by row.
///
/// Each cell is the encoding's [density](CellEncoding::density) of pixels, each pixel `samples`
/// samples ([`RenderSpec::samples`](super::RenderSpec::samples)).
#[derive(Debug, Clone, Copy)]
pub struct DrawnView<'v> {
    /// The colours, after the scene's [`Finish`](super::Finish): each `u32`'s bytes, from the
    /// lowest, are red, green, blue and `255`, as in
    /// [`FrameBuffer::buffers_mut`](super::FrameBuffer::buffers_mut).
    pub colors: &'v [u32],
    /// The tags.
    pub tags: &'v [u32],
    /// The viewport in cells.
    pub cells: Size,
    /// Samples per pixel, across and down.
    pub samples: [u16; 2],
}

/// Encodes drawn pixels as cells: what [`CpuBackend`](super::CpuBackend) makes cells with, for
/// pixels drawn elsewhere (read back from a GPU, or to compare another encoder with).
///
/// Caller-owned: it keeps its scratch.
///
/// # The algorithm
///
/// Everything is integer arithmetic with one answer, so any processor (and a GPU's compute
/// shader, for which every value fits 32 bits) gives the same cells for the same pixels. For
/// each cell of an encoding of `dx × dy` pixels ([`CellEncoding::density`]), `K = dx · dy`:
///
/// 1. **Resolve.** With `sx × sy` samples to a pixel
///    ([`RenderSpec::samples`](super::RenderSpec::samples), powers of two), `n = sx · sy`, each
///    channel of pixel `i` is `(Σ samples + n / 2) >> log2(n)`, of the sRGB values as they are.
///    The squared error of one colour over a pixel's samples is that over their mean, `n`
///    times, and a rest no choice changes: the best fit of the means is the best of the samples.
/// 2. **Hold** ([`CellOptions::hold`]). If each channel of each of the `K` pixels is within the
///    threshold of what the cell showed last, those older pixels take their place; otherwise
///    these are remembered.
/// 3. **Dither**, for a palette of fixed colours and [`Dither::Ordered`] or
///    [`Dither::ErrorDiffusion`]: each pixel is quantized ([`PaintOptions::quantize`]) and
///    becomes the colour of the palette [`Dither`] picks.
/// 4. **Fit.** With two pixels (half blocks) the upper is the foreground and the lower the
///    background. With more, of all patterns `A` that leave out the last pixel (`1` to
///    `2^(K-1) - 1`; a pattern and its inverse are one choice), the one whose two sides,
///    each shown in its mean colour, leave the least squared error over the pixels. By the
///    usual split of a sum of squares that is the one with the greatest
///    `|D(A)|² / (a · (K - a))`, where `a` is how many pixels `A` has, `d_i = K · p_i - Σ p` per
///    channel and `D(A) = Σ d_i` over `A`. In integers: the greatest
///    `score(A) = (|D(A)|² >> SHIFT) · w(a)`, `w(a) = LCM / (a · (K - a))`, with `LCM` and `SHIFT`
///    `12, 0` for four pixels, `360, 0` for six and `1680, 2` for eight (the shift keeps
///    scores within 31 bits). Of equal scores the lowest pattern wins. If all scores are `0`
///    the pixels are all one colour, and the pattern is `0`.
/// 5. **Colours.** Foreground and background are the means of the pixels in `A` and of the others:
///    `(Σ + a / 2) / a` per channel, rounded down. For braille, whose dots leave most of a cell
///    to the background, the smaller side is the foreground: a pattern of more than four dots
///    is inverted and the two change places.
/// 6. **Palette.** Each becomes a cell colour: quantized (unless step 3 did), then the nearest
///    of the palette. If both are now one colour the pattern is `0`.
///
/// A cell's two tags are those of the samples in its column `w / 2`, rows `h / 4` and `3h / 4`
/// (rounded down), of its `w × h` samples: the middle of its upper and of its lower half.
#[derive(Debug, Default)]
pub struct CellEncoder {
    pixels: Vec<CellPixels>,
    diffusion: Diffusion,
}

/// Whether pixels may have `samples`.
pub(super) fn samples_supported(samples: [u16; 2]) -> Result<(), RenderError> {
    if samples.iter().all(|samples| matches!(samples, 1 | 2 | 4)) {
        return Ok(());
    }
    let [across, down] = samples;
    Err(RenderError::Unsupported(format!(
        "{across} x {down} samples per pixel: expected 1, 2 or 4 each way"
    )))
}

impl CellEncoder {
    /// An encoder without scratch yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Encode `view` into `out`. `hold` is what the stream's cells showed before, for
    /// [`CellOptions::hold`]; without it nothing is held.
    ///
    /// # Errors
    ///
    /// * [`RenderError::Unsupported`] if the view's samples are not 1, 2 or 4 each way, or its
    ///   slices are not of its size
    pub fn encode(
        &mut self,
        view: &DrawnView<'_>,
        options: &CellOptions,
        mut hold: Option<&mut ColorHold>,
        out: &mut CellFrame,
    ) -> Result<(), RenderError> {
        let &DrawnView {
            colors,
            tags,
            cells,
            samples,
        } = view;
        let encoding = options.encoding;
        samples_supported(samples)?;
        let grid = Grid::new(encoding, samples);
        let [width, height] = grid.cell();
        let stride = usize::from(cells.width) * width;
        let count = stride * usize::from(cells.height) * height;
        if colors.len() != count || tags.len() != count {
            return Err(RenderError::Unsupported(format!(
                "{} colours and {} tags for {count} samples",
                colors.len(),
                tags.len()
            )));
        }
        let columns = usize::from(cells.width);
        let out = out.reset(cells, encoding);
        if out.is_empty() {
            return Ok(());
        }
        let coloring = Coloring::new(options);
        self.pixels.clear();
        self.pixels.resize(out.len(), [0; MOST]);
        if let Some(hold) = &mut hold {
            hold.resize_for(cells, grid.pixels());
        }
        for (row, (pixels, out)) in self
            .pixels
            .chunks_exact_mut(columns)
            .zip(out.chunks_exact_mut(columns))
            .enumerate()
        {
            let start = row * height * stride;
            resolve_row(&colors[start..], stride, grid, pixels);
            for (column, out) in out.iter_mut().enumerate() {
                out.tags = grid.tags(tags, stride, start + column * width);
            }
            if let Some(hold) = &mut hold {
                let threshold = hold.threshold();
                let per_row = columns * grid.pixels();
                let shown = &mut hold.pixels_mut()[row * per_row..(row + 1) * per_row];
                hold_row(pixels, grid.pixels(), shown, threshold);
            }
        }
        finish(
            &mut self.pixels,
            &mut self.diffusion,
            encoding,
            grid,
            columns,
            &coloring,
            out,
        );
        Ok(())
    }
}

/// Encode a whole view's resolved `pixels`, `columns` cells wide.
pub(super) fn finish(
    pixels: &mut [CellPixels],
    diffusion: &mut Diffusion,
    encoding: CellEncoding,
    grid: Grid,
    columns: usize,
    coloring: &Coloring,
    out: &mut [RasterCell],
) {
    if coloring.dither == Dither::ErrorDiffusion {
        diffusion.dither(pixels, columns, grid, coloring);
    }
    let columns = columns.max(1);
    for (row, (pixels, out)) in pixels
        .chunks_exact_mut(columns)
        .zip(out.chunks_exact_mut(columns))
        .enumerate()
    {
        encode_row(encoding, grid, pixels, [0, row], coloring, out);
    }
}
