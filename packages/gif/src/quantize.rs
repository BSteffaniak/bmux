//! Colour quantization: palettes of at most 256 colours for RGB pixels, and
//! mapping pixels onto a palette with optional dithering.
//!
//! - [`exact_palette`]: every distinct colour, when there are few enough.
//! - [`Quantizer::Wu`]: Xiaolin Wu's variance-minimizing box cuts over a 32-level
//!   colour histogram (Graphics Gems II, 1991): fast and deterministic.
//! - [`Quantizer::NeuQuant`]: Dekker's self-organizing network, slower, often
//!   better on photographs.
//! - [`ColorMap`]: nearest palette entry by squared RGB distance (ties to the
//!   lowest index), memoized.
//! - [`Dither`]: none, Floyd–Steinberg error diffusion, or an 8x8 ordered
//!   (Bayer) pattern, which stays still from frame to frame.
//!
//! Pixels are `u32` from little-endian RGBA bytes with alpha 255 (opaque);
//! zero is a transparent pixel, which quantization skips and mapping leaves to
//! the caller. Everything but NeuQuant is integer arithmetic, and that is IEEE
//! arithmetic without fused operations, so results are the same on every system.
//!
//! [`Histogram`] and [`ColorMap::map_row`] do the same in pieces, for callers that
//! stop between them or build a palette from some of the colours.

use super::neuquant::NeuQuant;

/// How a palette is built when a frame has too many colours to keep them all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quantizer {
    /// Wu's quantizer: fast, deterministic, good on flat and anti-aliased colour.
    Wu,
    /// NeuQuant trained on every `sample_factor`-th pixel (1 to 30).
    NeuQuant { sample_factor: i32 },
}

/// How pixels between palette colours are approximated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dither {
    /// Each pixel takes its nearest colour.
    #[default]
    None,
    /// Floyd–Steinberg error diffusion (7/16 right, 3/16, 5/16, 1/16 below).
    FloydSteinberg,
    /// An 8x8 Bayer threshold pattern spanning `strength` levels around each
    /// pixel (about the spacing between palette colours: 32 suits most
    /// 256-colour palettes); fixed to the screen, so still areas stay still.
    Ordered { strength: u8 },
}

/// Pack opaque RGB into the pixel form used here.
#[must_use]
pub const fn opaque(r: u8, g: u8, b: u8) -> u32 {
    u32::from_le_bytes([r, g, b, 0xff])
}

const fn rgb(pixel: u32) -> [u8; 3] {
    let [r, g, b, _] = pixel.to_le_bytes();
    [r, g, b]
}

/// The distinct opaque colours of `pixels` in ascending (r, g, b) order, or
/// `None` when there are more than `limit`.
#[must_use]
pub fn exact_palette(pixels: &[u32], limit: usize) -> Option<Vec<[u8; 3]>> {
    let mut set = super::anim::ColorSet::default();
    if !set.collect(pixels, limit) {
        return None;
    }
    Some(set.sorted().map(rgb).collect())
}

impl Quantizer {
    /// A palette of at most `colors` (1 to 256) entries for the opaque `pixels`.
    #[must_use]
    pub fn palette(self, pixels: &[u32], colors: usize) -> Vec<[u8; 3]> {
        let colors = colors.clamp(1, 256);
        match self {
            Self::Wu => {
                let mut histogram = Histogram::new();
                histogram.add(pixels);
                histogram.palette(colors)
            }
            Self::NeuQuant { sample_factor } => {
                let opaque: Vec<u8> = pixels
                    .iter()
                    .filter(|&&pixel| pixel != 0)
                    .flat_map(|pixel| pixel.to_le_bytes())
                    .collect();
                if opaque.is_empty() {
                    return vec![[0; 3]];
                }
                // NeuQuant needs at least 64 neurons; extra entries are harmless.
                let quant = NeuQuant::new(sample_factor.clamp(1, 30), colors.max(64), &opaque);
                quant
                    .color_map_rgb()
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .take(colors)
                    .copied()
                    .collect()
            }
        }
    }
}

/// Histogram levels per channel (the top five bits), plus a zero plane.
const SIDE: usize = 33;

fn at(r: usize, g: usize, b: usize) -> usize {
    (r * SIDE + g) * SIDE + b
}

/// How often each of 32 x 32 x 32 blocks of colours occurs, and the sums that give
/// their mean colours: what [`Quantizer::Wu`] builds a palette from. Its size does not
/// depend on the number of pixels.
#[derive(Clone)]
pub struct Histogram(Moments);

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    /// No pixels yet.
    #[must_use]
    pub fn new() -> Self {
        let cells = SIDE * SIDE * SIDE;
        Self(Moments {
            weight: vec![0; cells],
            red: vec![0; cells],
            green: vec![0; cells],
            blue: vec![0; cells],
            squares: vec![0; cells],
        })
    }

    /// Count the opaque `pixels`.
    pub fn add(&mut self, pixels: &[u32]) {
        for run in pixels.chunk_by(|a, b| a == b) {
            self.add_run(run[0], run.len());
        }
    }

    /// Count `count` pixels of one colour, if it is opaque.
    pub fn add_run(&mut self, pixel: u32, count: usize) {
        if pixel == 0 {
            return;
        }
        let [r, g, b] = rgb(pixel);
        let index = at(
            usize::from(r >> 3) + 1,
            usize::from(g >> 3) + 1,
            usize::from(b >> 3) + 1,
        );
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        let (r, g, b) = (i64::from(r), i64::from(g), i64::from(b));
        let moments = &mut self.0;
        moments.weight[index] += count;
        moments.red[index] += r * count;
        moments.green[index] += g * count;
        moments.blue[index] += b * count;
        moments.squares[index] += (r * r + g * g + b * b) * count;
    }

    /// The mean colour and number of pixels of each block that has any, in ascending
    /// (r, g, b) order of the blocks.
    pub fn blocks(&self) -> impl Iterator<Item = ([u8; 3], u64)> {
        let moments = &self.0;
        (0..moments.weight.len())
            .filter(|&index| moments.weight[index] > 0)
            .map(|index| {
                let weight = moments.weight[index];
                let mean = |sums: &[i64]| channel_mean(sums[index], weight);
                (
                    [
                        mean(&moments.red),
                        mean(&moments.green),
                        mean(&moments.blue),
                    ],
                    weight.unsigned_abs(),
                )
            })
    }

    /// Forget the blocks whose mean colour and number of pixels `keep` refuses.
    pub fn retain(&mut self, mut keep: impl FnMut([u8; 3], u64) -> bool) {
        let moments = &mut self.0;
        for index in 0..moments.weight.len() {
            let weight = moments.weight[index];
            if weight == 0 {
                continue;
            }
            let mean = [
                channel_mean(moments.red[index], weight),
                channel_mean(moments.green[index], weight),
                channel_mean(moments.blue[index], weight),
            ];
            if !keep(mean, weight.unsigned_abs()) {
                moments.weight[index] = 0;
                moments.red[index] = 0;
                moments.green[index] = 0;
                moments.blue[index] = 0;
                moments.squares[index] = 0;
            }
        }
    }

    /// A palette of at most `colors` (1 to 256) entries: [`Quantizer::Wu`]'s.
    #[must_use]
    pub fn palette(self, colors: usize) -> Vec<[u8; 3]> {
        let mut moments = self.0;
        moments.accumulate();
        wu(&moments, colors.clamp(1, 256))
    }
}

fn channel_mean(sum: i64, weight: i64) -> u8 {
    u8::try_from((sum + weight / 2) / weight).unwrap_or(u8::MAX)
}

/// `sum`² / `weight`, rounded down.
fn squared_over(sum: i64, weight: i64) -> i64 {
    if let Ok(small) = u32::try_from(sum) {
        let square = u64::from(small) * u64::from(small);
        return i64::try_from(square / weight.unsigned_abs()).unwrap_or(i64::MAX);
    }
    i64::try_from(i128::from(sum) * i128::from(sum) / i128::from(weight)).unwrap_or(i64::MAX)
}

/// Moments over the colour cube, then cumulative ones: counts, channel sums, and
/// the sum of squared magnitudes.
#[derive(Clone)]
struct Moments {
    weight: Vec<i64>,
    red: Vec<i64>,
    green: Vec<i64>,
    blue: Vec<i64>,
    squares: Vec<i64>,
}

/// A box of histogram cells: lower bounds exclusive, upper inclusive.
#[derive(Clone, Copy, Default)]
struct Cube {
    r0: usize,
    r1: usize,
    g0: usize,
    g1: usize,
    b0: usize,
    b1: usize,
}

impl Cube {
    const fn volume(&self) -> usize {
        (self.r1 - self.r0) * (self.g1 - self.g0) * (self.b1 - self.b0)
    }
}

#[derive(Clone, Copy)]
enum Axis {
    Red,
    Green,
    Blue,
}

impl Moments {
    /// Turn cell values into sums over the box from the origin.
    fn accumulate(&mut self) {
        for r in 1..SIDE {
            let mut area = [0_i64; SIDE];
            let mut area_r = [0_i64; SIDE];
            let mut area_g = [0_i64; SIDE];
            let mut area_b = [0_i64; SIDE];
            let mut area_2 = [0_i64; SIDE];
            for g in 1..SIDE {
                let (mut line, mut line_r, mut line_g, mut line_b, mut line_2) =
                    (0_i64, 0_i64, 0_i64, 0_i64, 0_i64);
                for b in 1..SIDE {
                    let index = at(r, g, b);
                    line += self.weight[index];
                    line_r += self.red[index];
                    line_g += self.green[index];
                    line_b += self.blue[index];
                    line_2 += self.squares[index];
                    area[b] += line;
                    area_r[b] += line_r;
                    area_g[b] += line_g;
                    area_b[b] += line_b;
                    area_2[b] += line_2;
                    let below = at(r - 1, g, b);
                    self.weight[index] = self.weight[below] + area[b];
                    self.red[index] = self.red[below] + area_r[b];
                    self.green[index] = self.green[below] + area_g[b];
                    self.blue[index] = self.blue[below] + area_b[b];
                    self.squares[index] = self.squares[below] + area_2[b];
                }
            }
        }
    }

    /// The sum of `values` over `cube`, by inclusion–exclusion.
    fn volume<T>(cube: &Cube, values: &[T]) -> T
    where
        T: Copy + core::ops::Add<Output = T> + core::ops::Sub<Output = T>,
    {
        let v = |r, g, b| values[at(r, g, b)];
        v(cube.r1, cube.g1, cube.b1) - v(cube.r1, cube.g1, cube.b0) - v(cube.r1, cube.g0, cube.b1)
            + v(cube.r1, cube.g0, cube.b0)
            - v(cube.r0, cube.g1, cube.b1)
            + v(cube.r0, cube.g1, cube.b0)
            + v(cube.r0, cube.g0, cube.b1)
            - v(cube.r0, cube.g0, cube.b0)
    }

    /// The part of the sum over `cube` below its lower face along `axis`.
    fn bottom(cube: &Cube, axis: Axis, values: &[i64]) -> i64 {
        let v = |r, g, b| values[at(r, g, b)];
        match axis {
            Axis::Red => {
                -v(cube.r0, cube.g1, cube.b1)
                    + v(cube.r0, cube.g1, cube.b0)
                    + v(cube.r0, cube.g0, cube.b1)
                    - v(cube.r0, cube.g0, cube.b0)
            }
            Axis::Green => {
                -v(cube.r1, cube.g0, cube.b1)
                    + v(cube.r1, cube.g0, cube.b0)
                    + v(cube.r0, cube.g0, cube.b1)
                    - v(cube.r0, cube.g0, cube.b0)
            }
            Axis::Blue => {
                -v(cube.r1, cube.g1, cube.b0)
                    + v(cube.r1, cube.g0, cube.b0)
                    + v(cube.r0, cube.g1, cube.b0)
                    - v(cube.r0, cube.g0, cube.b0)
            }
        }
    }

    /// The sum over `cube` cut at `position` along `axis` (the part below).
    fn top(cube: &Cube, axis: Axis, position: usize, values: &[i64]) -> i64 {
        let v = |r, g, b| values[at(r, g, b)];
        match axis {
            Axis::Red => {
                v(position, cube.g1, cube.b1)
                    - v(position, cube.g1, cube.b0)
                    - v(position, cube.g0, cube.b1)
                    + v(position, cube.g0, cube.b0)
            }
            Axis::Green => {
                v(cube.r1, position, cube.b1)
                    - v(cube.r1, position, cube.b0)
                    - v(cube.r0, position, cube.b1)
                    + v(cube.r0, position, cube.b0)
            }
            Axis::Blue => {
                v(cube.r1, cube.g1, position)
                    - v(cube.r1, cube.g0, position)
                    - v(cube.r0, cube.g1, position)
                    + v(cube.r0, cube.g0, position)
            }
        }
    }

    /// The weighted variance of `cube` (sum of squares minus squared sum over count).
    fn variance(&self, cube: &Cube) -> i64 {
        let weight = Self::volume(cube, &self.weight);
        if weight == 0 {
            return 0;
        }
        [&self.red, &self.green, &self.blue]
            .into_iter()
            .fold(Self::volume(cube, &self.squares), |rest, sums| {
                rest - squared_over(Self::volume(cube, sums), weight)
            })
    }

    /// The best cut of `cube` along `axis` in `first..last`: the position and
    /// the between-part sum it maximizes.
    fn maximize(&self, cube: &Cube, axis: Axis, first: usize, last: usize) -> (Option<usize>, i64) {
        let whole = [
            Self::volume(cube, &self.red),
            Self::volume(cube, &self.green),
            Self::volume(cube, &self.blue),
            Self::volume(cube, &self.weight),
        ];
        let base = [
            Self::bottom(cube, axis, &self.red),
            Self::bottom(cube, axis, &self.green),
            Self::bottom(cube, axis, &self.blue),
            Self::bottom(cube, axis, &self.weight),
        ];
        let mut best = (None, 0);
        for position in first..last {
            let half = [
                base[0] + Self::top(cube, axis, position, &self.red),
                base[1] + Self::top(cube, axis, position, &self.green),
                base[2] + Self::top(cube, axis, position, &self.blue),
                base[3] + Self::top(cube, axis, position, &self.weight),
            ];
            if half[3] == 0 {
                continue;
            }
            let rest = [
                whole[0] - half[0],
                whole[1] - half[1],
                whole[2] - half[2],
                whole[3] - half[3],
            ];
            if rest[3] == 0 {
                continue;
            }
            let score = |part: [i64; 4]| {
                squared_over(part[0], part[3])
                    + squared_over(part[1], part[3])
                    + squared_over(part[2], part[3])
            };
            let total = score(half) + score(rest);
            if total > best.1 {
                best = (Some(position), total);
            }
        }
        best
    }

    /// Split `cube` where it gains most, into it and `next`; `false` if it cannot.
    fn cut(&self, cube: &mut Cube, next: &mut Cube) -> bool {
        let (red, red_score) = self.maximize(cube, Axis::Red, cube.r0 + 1, cube.r1);
        let (green, green_score) = self.maximize(cube, Axis::Green, cube.g0 + 1, cube.g1);
        let (blue, blue_score) = self.maximize(cube, Axis::Blue, cube.b0 + 1, cube.b1);
        let (axis, position) = if red_score >= green_score && red_score >= blue_score {
            (Axis::Red, red)
        } else if green_score >= blue_score {
            (Axis::Green, green)
        } else {
            (Axis::Blue, blue)
        };
        let Some(position) = position else {
            return false;
        };
        *next = *cube;
        match axis {
            Axis::Red => {
                cube.r1 = position;
                next.r0 = position;
            }
            Axis::Green => {
                cube.g1 = position;
                next.g0 = position;
            }
            Axis::Blue => {
                cube.b1 = position;
                next.b0 = position;
            }
        }
        true
    }

    /// The mean colour of `cube`, rounded.
    fn mean(&self, cube: &Cube) -> [u8; 3] {
        let weight = Self::volume(cube, &self.weight).max(1);
        let channel = |values: &[i64]| channel_mean(Self::volume(cube, values), weight);
        [
            channel(&self.red),
            channel(&self.green),
            channel(&self.blue),
        ]
    }
}

/// Wu's quantizer: cut the colour cube into at most `colors` boxes, each time
/// splitting the box of greatest variance where the split reduces it most.
fn wu(moments: &Moments, colors: usize) -> Vec<[u8; 3]> {
    let mut cubes = vec![Cube {
        r1: SIDE - 1,
        g1: SIDE - 1,
        b1: SIDE - 1,
        ..Cube::default()
    }];
    let mut variances = vec![0_i64];
    let mut next = 0;
    while cubes.len() < colors {
        let mut new = Cube::default();
        if moments.cut(&mut cubes[next], &mut new) {
            let old = cubes[next];
            variances[next] = if old.volume() > 1 {
                moments.variance(&old)
            } else {
                0
            };
            variances.push(if new.volume() > 1 {
                moments.variance(&new)
            } else {
                0
            });
            cubes.push(new);
        } else {
            variances[next] = 0;
        }
        // The box with the greatest variance is cut next; the first of equals.
        let mut best = (0, 0);
        for (index, &variance) in variances.iter().enumerate() {
            if variance > best.1 {
                best = (index, variance);
            }
        }
        if best.1 <= 0 {
            break;
        }
        next = best.0;
    }
    let mut palette: Vec<[u8; 3]> = cubes
        .iter()
        .filter(|cube| Moments::volume(cube, &moments.weight) > 0)
        .map(|cube| moments.mean(cube))
        .collect();
    if palette.is_empty() {
        palette.push([0; 3]);
    }
    palette
}

/// The squared RGB distance.
fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
    let square = |channel: usize| u32::from(a[channel].abs_diff(b[channel])).pow(2);
    square(0) + square(1) + square(2)
}

/// Nearest palette entries, memoized in a direct-mapped cache.
#[derive(Clone)]
pub struct ColorMap {
    palette: Vec<[u8; 3]>,
    /// The palette's colours and indices in ascending order of green.
    by_green: Vec<([u8; 3], u8)>,
    /// For each green, how many of `by_green` have less.
    starts: Vec<u16>,
    keys: Vec<u32>,
    values: Vec<u8>,
    /// The entry found last by [`Self::index_of`]: the next pixel's is often the same.
    last: u8,
    /// For each entry, its squared distance from the nearest other one; made when first needed.
    apart: Vec<u32>,
}

impl ColorMap {
    const SLOTS: usize = 1 << 15;

    /// A map onto `palette` (1 to 256 colours).
    #[must_use]
    pub fn new(palette: &[[u8; 3]]) -> Self {
        let mut palette = palette.to_vec();
        palette.truncate(256);
        if palette.is_empty() {
            palette.push([0; 3]);
        }
        let mut by_green: Vec<_> = (0..=u8::MAX)
            .zip(&palette)
            .map(|(index, &color)| (color, index))
            .collect();
        by_green.sort_unstable_by_key(|&([_, green, _], index)| (green, index));
        let mut starts = Vec::with_capacity(256);
        let mut below = 0_u16;
        for green in 0..=u8::MAX {
            while by_green
                .get(usize::from(below))
                .is_some_and(|&([_, entry, _], _)| entry < green)
            {
                below += 1;
            }
            starts.push(below);
        }
        Self {
            palette,
            by_green,
            starts,
            keys: vec![0; Self::SLOTS],
            values: vec![0; Self::SLOTS],
            last: 0,
            apart: Vec::new(),
        }
    }

    /// The palette mapped onto.
    #[must_use]
    pub fn palette(&self) -> &[[u8; 3]] {
        &self.palette
    }

    /// The index of the nearest entry to an opaque pixel (squared RGB distance;
    /// the lowest index among equals).
    pub fn index_of(&mut self, pixel: u32) -> u8 {
        let slot = (pixel.wrapping_mul(0x9e37_79b1) >> 17) as usize;
        if self.keys[slot] == pixel && pixel != 0 {
            return self.values[slot];
        }
        let color = rgb(pixel);
        let distance = distance(self.palette[usize::from(self.last)], color);
        if self.apart.is_empty() {
            self.apart = (0..=u8::MAX)
                .zip(&self.palette)
                .map(|(index, &entry)| self.search(entry, (index, u32::MAX), Some(index)).1)
                .collect();
        }
        // Less than half way to the nearest other entry, no other is as near.
        let index = if distance < self.apart[usize::from(self.last)].div_ceil(4) {
            self.last
        } else {
            self.search(color, (self.last, distance), None).0
        };
        self.last = index;
        self.keys[slot] = pixel;
        self.values[slot] = index;
        index
    }

    /// The index of the nearest entry to `color`, as [`Self::index_of`] gives it, and its squared
    /// distance. Nothing is memoized.
    #[must_use]
    pub fn nearest(&self, color: [u8; 3]) -> (u8, u32) {
        self.search(color, (u8::MAX, u32::MAX), None)
    }

    /// The nearest entry to `color` other than `except`, or `best` (an entry and its squared
    /// distance) if none is nearer, or as near with a lower index.
    ///
    /// The search goes from the color's green both ways, until green alone is further than the
    /// best entry.
    fn search(&self, color: [u8; 3], mut best: (u8, u32), except: Option<u8>) -> (u8, u32) {
        let mut closer = |&(entry, index): &([u8; 3], u8)| {
            if u32::from(entry[1].abs_diff(color[1])).pow(2) > best.1 {
                return false;
            }
            let distance = distance(entry, color);
            if (distance < best.1 || (distance == best.1 && index < best.0))
                && except != Some(index)
            {
                best = (index, distance);
            }
            true
        };
        let (below, above) = self
            .by_green
            .split_at(usize::from(self.starts[usize::from(color[1])]));
        let (mut below, mut above) = (below.iter().rev(), above.iter());
        let (mut down, mut up) = (true, true);
        while down || up {
            up = up && above.next().is_some_and(&mut closer);
            down = down && below.next().is_some_and(&mut closer);
        }
        best
    }

    /// Map opaque pixels of a `width`-wide image to indices, dithering as asked;
    /// transparent pixels (zero) become `transparent`.
    pub fn map(
        &mut self,
        pixels: &[u32],
        width: usize,
        dither: Dither,
        transparent: u8,
        out: &mut Vec<u8>,
    ) {
        out.clear();
        out.reserve(pixels.len());
        let mut diffusion = Diffusion::default();
        for (y, row) in pixels.chunks(width.max(1)).enumerate() {
            self.map_row(row, y, dither, &mut diffusion, transparent, out);
        }
    }

    /// Map row `y` of an image as [`Self::map`] does, adding to `out`. `diffusion` carries
    /// errors from row to row: rows come in order from the top, all of one width.
    pub fn map_row(
        &mut self,
        row: &[u32],
        y: usize,
        dither: Dither,
        diffusion: &mut Diffusion,
        transparent: u8,
        out: &mut Vec<u8>,
    ) {
        match dither {
            Dither::None => {
                let mut last = (0, transparent);
                out.extend(row.iter().map(|&pixel| {
                    if pixel != last.0 {
                        let index = if pixel == 0 {
                            transparent
                        } else {
                            self.index_of(pixel)
                        };
                        last = (pixel, index);
                    }
                    last.1
                }));
            }
            Dither::Ordered { strength } => {
                for (x, &pixel) in row.iter().enumerate() {
                    if pixel == 0 {
                        out.push(transparent);
                        continue;
                    }
                    let threshold = i32::from(BAYER[y % 8][x % 8]) * 2 - 63;
                    let offset = threshold * i32::from(strength) / 128;
                    let [r, g, b] = rgb(pixel);
                    let shift = |channel: u8| {
                        u8::try_from((i32::from(channel) + offset).clamp(0, 255)).unwrap_or(0)
                    };
                    out.push(self.index_of(opaque(shift(r), shift(g), shift(b))));
                }
            }
            Dither::FloydSteinberg => self.diffuse_row(row, diffusion, transparent, out),
        }
    }

    /// Error diffusion in sixteenths, kept for this row and the next.
    fn diffuse_row(
        &mut self,
        row: &[u32],
        Diffusion { current, below }: &mut Diffusion,
        transparent: u8,
        out: &mut Vec<u8>,
    ) {
        current.resize(row.len() + 2, [0; 3]);
        below.clear();
        below.resize(row.len() + 2, [0; 3]);
        for (x, &pixel) in row.iter().enumerate() {
            if pixel == 0 {
                out.push(transparent);
                continue;
            }
            let source = rgb(pixel);
            let mut wanted = [0_u8; 3];
            for channel in 0..3 {
                let value = i32::from(source[channel]) + current[x + 1][channel] / 16;
                wanted[channel] = u8::try_from(value.clamp(0, 255)).unwrap_or(0);
            }
            let index = self.index_of(opaque(wanted[0], wanted[1], wanted[2]));
            out.push(index);
            let got = self.palette[usize::from(index)];
            for channel in 0..3 {
                let error = i32::from(wanted[channel]) - i32::from(got[channel]);
                current[x + 2][channel] += error * 7;
                below[x][channel] += error * 3;
                below[x + 1][channel] += error * 5;
                below[x + 2][channel] += error;
            }
        }
        core::mem::swap(current, below);
    }
}

/// The errors [`Dither::FloydSteinberg`] still has to give to the next row.
#[derive(Clone, Debug, Default)]
pub struct Diffusion {
    current: Vec<[i32; 3]>,
    below: Vec<[i32; 3]>,
}

/// The 8x8 Bayer matrix, values 0 to 63.
const BAYER: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

#[cfg(test)]
mod tests {
    use super::{ColorMap, Dither, Quantizer, exact_palette, opaque};

    /// Deterministic pseudo-random pixels from a few colour clusters.
    fn clustered(count: usize, clusters: &[[u8; 3]], seed: u64) -> Vec<u32> {
        let mut state = seed | 1;
        (0..count)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let [pick, dr, dg, db, ..] = state.to_le_bytes();
                let center = clusters[usize::from(pick) % clusters.len()];
                let jitter = |c: u8, d: u8| c.saturating_add(d % 5).saturating_sub(2);
                opaque(
                    jitter(center[0], dr),
                    jitter(center[1], dg),
                    jitter(center[2], db),
                )
            })
            .collect()
    }

    #[test]
    fn exact_palettes_hold_every_colour_or_refuse() {
        let pixels: Vec<u32> = (0..300_u32)
            .map(|i| opaque((i % 256) as u8, (i / 256) as u8, 7))
            .collect();
        assert!(exact_palette(&pixels, 299).is_none());
        let palette = exact_palette(&pixels, 300).unwrap();
        assert_eq!(palette.len(), 300);
        assert!(palette.windows(2).all(|pair| pair[0] < pair[1]));
        // Transparent pixels are not colours.
        assert_eq!(
            exact_palette(&[0, 0, opaque(1, 2, 3)], 1).unwrap(),
            vec![[1, 2, 3]]
        );
    }

    #[test]
    fn wu_finds_separated_clusters_and_is_deterministic() {
        let centers = [
            [10, 10, 10],
            [240, 20, 20],
            [20, 240, 20],
            [20, 20, 240],
            [200, 200, 200],
        ];
        let pixels = clustered(20_000, &centers, 7);
        let palette = Quantizer::Wu.palette(&pixels, 5);
        assert_eq!(palette.len(), 5);
        assert_eq!(palette, Quantizer::Wu.palette(&pixels, 5));
        for center in centers {
            let nearest = palette
                .iter()
                .map(|entry| {
                    (0..3)
                        .map(|c| u32::from(entry[c].abs_diff(center[c])))
                        .max()
                        .unwrap()
                })
                .min()
                .unwrap();
            assert!(nearest <= 4, "{center:?} not found in {palette:?}");
        }
        // Fewer distinct colours than asked for: no empty boxes.
        let few = [opaque(1, 2, 3), opaque(200, 100, 0)].repeat(50);
        assert_eq!(Quantizer::Wu.palette(&few, 256).len(), 2);
        assert_eq!(Quantizer::Wu.palette(&[], 16), vec![[0, 0, 0]]);
    }

    #[test]
    fn quantizers_bound_the_error_on_smooth_gradients() {
        let pixels: Vec<u32> = (0..64_u32 * 64)
            .map(|i| opaque((i % 64 * 4) as u8, (i / 64 * 4) as u8, 128))
            .collect();
        // Wu's boxes split the gradient evenly; NeuQuant's network leaves a few
        // wider gaps.
        for (quantizer, bound) in [
            (Quantizer::Wu, 12),
            (Quantizer::NeuQuant { sample_factor: 1 }, 32),
        ] {
            let palette = quantizer.palette(&pixels, 256);
            let mut map = ColorMap::new(&palette);
            let mut indices = Vec::new();
            map.map(&pixels, 64, Dither::None, 0, &mut indices);
            let worst = pixels
                .iter()
                .zip(&indices)
                .map(|(&pixel, &index)| {
                    let [r, g, b, _] = pixel.to_le_bytes();
                    let entry = palette[usize::from(index)];
                    [r, g, b]
                        .iter()
                        .zip(entry)
                        .map(|(&a, b)| a.abs_diff(b))
                        .max()
                        .unwrap()
                })
                .max()
                .unwrap();
            // 4096 colours in 256 entries: steps of 4 in two channels.
            assert!(worst <= bound, "{quantizer:?}: worst channel error {worst}");
        }
    }

    #[test]
    fn the_nearest_entry_is_what_a_search_of_all_finds() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |mask: u8| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let [_, r, g, b, ..] = state.to_le_bytes();
            [r & mask, g & mask, b & mask]
        };
        // Coarse colours have many ties and repeats.
        for (len, mask) in [(1, 0xff), (7, 0xc0), (200, 0xe0), (256, 0xff), (256, 0x3c)] {
            let palette: Vec<_> = (0..len).map(|_| next(mask)).collect();
            let mut map = ColorMap::new(&palette);
            for _ in 0..4_000 {
                let color = next(0xff);
                let all = palette.iter().zip(0..=u8::MAX).map(|(entry, index)| {
                    let distance: u32 = (0..3)
                        .map(|c| u32::from(entry[c].abs_diff(color[c])).pow(2))
                        .sum();
                    (distance, index)
                });
                let (distance, index) = all.min().unwrap();
                assert_eq!(map.nearest(color), (index, distance), "{color:?}");
                // Whatever was found before it, and for a colour near an entry too.
                let [r, g, b] = color;
                assert_eq!(map.index_of(opaque(r, g, b)), index, "{color:?}");
            }
        }
    }

    #[test]
    fn mapping_is_nearest_and_dithering_keeps_the_mean() {
        let palette = [[0, 0, 0], [255, 255, 255], [128, 128, 128]];
        let mut map = ColorMap::new(&palette);
        assert_eq!(map.index_of(opaque(10, 10, 10)), 0);
        assert_eq!(map.index_of(opaque(120, 140, 128)), 2);
        assert_eq!(map.index_of(opaque(250, 250, 250)), 1);
        // A flat 25% grey: undithered it all maps to one entry, dithered it
        // averages back to about 25%.
        let grey = vec![opaque(64, 64, 64); 32 * 32];
        let black_white = [[0, 0, 0], [255, 255, 255]];
        let mut map = ColorMap::new(&black_white);
        for (dither, expect_mixed) in [
            (Dither::None, false),
            (Dither::FloydSteinberg, true),
            (Dither::Ordered { strength: 255 }, true),
        ] {
            let mut indices = Vec::new();
            map.map(&grey, 32, dither, 9, &mut indices);
            let white = indices.iter().filter(|&&index| index == 1).count();
            if expect_mixed {
                let share = white * 100 / indices.len();
                assert!((15..=35).contains(&share), "{dither:?}: {share}% white");
            } else {
                assert_eq!(white, 0);
            }
        }
        // Transparent pixels take the given index.
        let mut indices = Vec::new();
        map.map(
            &[0, opaque(255, 255, 255)],
            2,
            Dither::FloydSteinberg,
            9,
            &mut indices,
        );
        assert_eq!(indices, [9, 1]);
    }
}
