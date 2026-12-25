//! The kernels that write pixels: prepared triangles, sprites and streaks into a window of the
//! view, compiled for each instruction tier.
//!
//! A row is drawn in blocks of [`BLOCK`] pixels, every pixel of a block the same way and the
//! ones that show nothing masked at the end, so the compiler turns a block into a few vector
//! instructions. Each pixel's arithmetic is that of drawing it alone, so the blocks, the window
//! and the tier never show in the result.

// Everything here must be compiled with the features of the tier that runs it, which only
// inlining into the dispatched kernel does (see `bmux_cpu_dispatch`'s documentation).
#![allow(clippy::inline_always)]

use bmux_color::Rgb;

use super::texture::{Texture, Wrap};
use super::view::Fog;

/// Pixels drawn together. A window's rows start at a multiple of it.
pub(super) const BLOCK: usize = 8;
const BLOCK_16: u16 = 8;

/// Sub-pixel precision of projected vertices: 1/256 pixel.
const SUBPIXEL: f64 = 256.0;
const UNIT: i64 = 256;
const HALF_PIXEL: i64 = 128;

/// A rectangle of the view's pixels being drawn, its rows `stride` apart in each buffer.
///
/// Its left edge is at a multiple of [`BLOCK`] pixels (and of 4, for the screen door).
pub(super) struct Target<'t> {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub color: &'t mut [u32],
    pub depth: &'t mut [f64],
    pub tags: &'t mut [u32],
}

/// Pixels of the view, inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Bounds {
    pub x0: u16,
    pub x1: u16,
    pub y0: u16,
    pub y1: u16,
}

impl Target<'_> {
    /// The part of `bounds` inside this window.
    #[inline(always)]
    fn cut(&self, bounds: Bounds) -> Option<Bounds> {
        let cut = Bounds {
            x0: bounds.x0.max(self.x),
            x1: bounds.x1.min(self.x.saturating_add(self.width - 1)),
            y0: bounds.y0.max(self.y),
            y1: bounds.y1.min(self.y.saturating_add(self.height - 1)),
        };
        (cut.x0 <= cut.x1 && cut.y0 <= cut.y1).then_some(cut)
    }

    /// The index of pixel `(x, y)` of the view, which lies in this window.
    #[inline(always)]
    fn index(&self, x: u16, y: u16) -> usize {
        usize::from(y - self.y) * self.stride + usize::from(x - self.x)
    }

    /// Write one pixel if it is nearer than what is there; how many were written.
    #[inline(always)]
    #[allow(clippy::neg_cmp_op_on_partial_ord)] // Not at most, so that a NaN writes.
    fn put(&mut self, index: usize, inverse: f64, color: u32, tag: u32) -> u64 {
        if !(inverse <= self.depth[index]) {
            self.depth[index] = inverse;
            self.color[index] = color;
            self.tags[index] = tag;
            return 1;
        }
        0
    }
}

/// One thing to draw: a triangle in fixed point, or a sprite or streak (in its [`Look`]).
#[derive(Debug, Clone, Copy)]
pub(super) struct Prim {
    /// The pixels whose centres it may cover.
    pub bounds: Bounds,
    /// A triangle's corners, in 1/256 pixel.
    x: [i32; 3],
    y: [i32; 3],
    /// `1 / z` at its corners.
    depth: [f64; 3],
    /// Its colour (packed), if it has one alone.
    color: u32,
    /// Its look among the others prepared with it; [`PLAIN`] for one colour, every pixel.
    look: u32,
}

/// [`Prim::look`] of a triangle of one colour that keeps every pixel and tags them `0`: nearly
/// all of them.
const PLAIN: u32 = u32::MAX;

/// What a [`Prim`] that is not plain looks like.
#[derive(Debug, Clone, Copy)]
pub(super) enum Look {
    /// The prim's colour on `coverage` of the pixels.
    Dithered { coverage: f64, tag: u32 },
    /// Colours over `z` at the corners, on `coverage` of the pixels.
    Blended {
        colors: [[f64; 3]; 3],
        coverage: f64,
        tag: u32,
    },
    /// A texture.
    Textured(TexturedLook),
    /// A sprite.
    Disc(Disc),
    /// A streak.
    Stroke(Stroke),
}

/// How a textured triangle's pixels look.
#[derive(Debug, Clone, Copy)]
pub(super) struct TexturedLook {
    /// Which texture, as whoever prepared the prim numbered it.
    pub texture: u32,
    /// Texture coordinates over `z` at the corners.
    pub uv: [[f64; 2]; 3],
    pub wrap: Wrap,
    /// The light per channel, multiplied into each texel.
    pub factor: [f64; 3],
    /// The factor `1 / z` is multiplied by for the depth test, and what is added after.
    pub scale: f64,
    pub offset: f64,
    pub tag: u32,
}

/// A projected sprite.
#[derive(Debug, Clone, Copy)]
pub(super) struct Disc {
    pub x: f64,
    pub y: f64,
    pub radius_x: f64,
    pub radius_y: f64,
    pub inverse: f64,
    /// Keep only the pixels whose centres lie within the radii (half a view's pixel at least).
    pub round: bool,
    pub coverage: f64,
    pub tag: u32,
}

/// An end of a projected streak, in pixels of the view, however many samples each has.
#[derive(Debug, Clone, Copy)]
pub(super) struct StrokeEnd {
    pub x: f64,
    pub y: f64,
    pub inverse: f64,
    /// Half the stroke's width, in pixels.
    pub half: f64,
}

/// A projected streak.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stroke {
    pub tail: StrokeEnd,
    pub head: StrokeEnd,
    /// The tail's and the head's colour.
    pub colors: [[f64; 3]; 2],
    pub coverage: f64,
    pub tag: u32,
    /// A sample's width and height, in pixels.
    pub sample: [f64; 2],
}

impl Prim {
    /// The triangle with corners at pixel positions `points` and `1 / z` of `depth`, in a view
    /// `width × height`; `None` when it covers no pixel centre there.
    #[inline(always)]
    pub(super) fn triangle(
        points: [[f64; 2]; 3],
        depth: [f64; 3],
        [width, height]: [u16; 2],
    ) -> Option<Self> {
        let triangle = FixedTriangle::snap(points)?;
        if triangle.area() == 0 {
            return None;
        }
        let bounds = triangle.bounds(width, height)?;
        Some(Self {
            bounds,
            x: triangle.x,
            y: triangle.y,
            depth,
            color: 0,
            look: PLAIN,
        })
    }

    /// Something else that covers pixels of `bounds`, in `color`.
    pub(super) const fn other(bounds: Bounds, color: u32) -> Self {
        Self {
            bounds,
            x: [0; 3],
            y: [0; 3],
            depth: [0.0; 3],
            color,
            look: PLAIN,
        }
    }

    /// This prim in `color` (packed).
    #[inline(always)]
    pub(super) const fn colored(mut self, color: u32) -> Self {
        self.color = color;
        self
    }

    /// This prim with a look added to `looks`.
    #[inline(always)]
    pub(super) fn looking(mut self, looks: &mut Vec<Look>, look: Look) -> Self {
        self.look = u32::try_from(looks.len()).unwrap_or(PLAIN);
        looks.push(look);
        self
    }
}

/// A projected triangle in fixed point: pixel positions in 1/256 pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FixedTriangle {
    x: [i32; 3],
    y: [i32; 3],
}

impl FixedTriangle {
    /// Snap pixel positions to the fixed-point grid; `None` for a non-finite or far-out point.
    #[inline(always)]
    pub(super) fn snap(points: [[f64; 2]; 3]) -> Option<Self> {
        // Far beyond any guard band, small enough that edge values never overflow.
        let limit = f64::from(1_u32 << 26);
        let snap = |value: f64| {
            let scaled = (value * SUBPIXEL).round();
            // Bounded by the check just made.
            #[allow(clippy::cast_possible_truncation)]
            (scaled.is_finite() && scaled.abs() < limit).then_some(scaled as i32)
        };
        let mut x = [0; 3];
        let mut y = [0; 3];
        for (index, point) in points.iter().enumerate() {
            x[index] = snap(point[0])?;
            y[index] = snap(point[1])?;
        }
        Some(Self { x, y })
    }

    /// Twice the signed area, in square subpixels: positive when the triangle turns clockwise on
    /// screen (`y` down).
    #[inline(always)]
    fn area(&self) -> i64 {
        let (x, y) = (map(self.x, i64::from), map(self.y, i64::from));
        (x[1] - x[0]) * (y[2] - y[0]) - (y[1] - y[0]) * (x[2] - x[0])
    }

    /// The pixels of a view `width × height` whose centres lie within the triangle's bounds.
    #[inline(always)]
    fn bounds(&self, width: u16, height: u16) -> Option<Bounds> {
        let range = |values: [i32; 3], size: u16| {
            let low = i64::from(values[0].min(values[1]).min(values[2]));
            let high = i64::from(values[0].max(values[1]).max(values[2]));
            // Pixels whose centres p · 256 + 128 lie between them (shifts divide rounding down).
            let first = ((low - HALF_PIXEL + UNIT - 1) >> 8).max(0);
            let last = ((high - HALF_PIXEL) >> 8).min(i64::from(size) - 1);
            // Within 0..size.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            (first <= last).then_some((first as u16, last as u16))
        };
        let (x0, x1) = range(self.x, width)?;
        let (y0, y1) = range(self.y, height)?;
        Some(Bounds { x0, x1, y0, y1 })
    }
}

/// A block's worth of one value, of one weight per corner, and of all-ones or all-zero masks.
type Lanes = [f64; BLOCK];
type Weights = [Lanes; 3];
type Mask = [u64; BLOCK];

/// The array of what `value` gives for each index.
///
/// As [`std::array::from_fn`] and `<[T; N]>::map` (see [`map`]), whose insides the compiler
/// leaves outside a kernel, and so without its features.
#[inline(always)]
pub(super) fn array<T: Copy + Default, const N: usize>(value: impl Fn(usize) -> T) -> [T; N] {
    let mut out = [T::default(); N];
    for (index, out) in out.iter_mut().enumerate() {
        *out = value(index);
    }
    out
}

/// `values` through `change`: see [`array`].
#[inline(always)]
pub(super) fn map<A: Copy, B: Copy + Default, const N: usize>(
    values: [A; N],
    change: impl Fn(A) -> B,
) -> [B; N] {
    let mut out = [B::default(); N];
    for (out, value) in out.iter_mut().zip(values) {
        *out = change(value);
    }
    out
}

/// The number of each pixel of a block.
const LANES: Lanes = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];

/// All ones if `on`, else none.
#[inline(always)]
pub(super) const fn mask(on: bool) -> u64 {
    (on as u64).wrapping_neg()
}

/// `yes` where `on` (a [`mask`]), else `no`: both are worked out, so there is no branch to keep
/// a block's pixels from being done together.
#[inline(always)]
pub(super) const fn select(on: u64, yes: f64, no: f64) -> f64 {
    f64::from_bits((yes.to_bits() & on) | (no.to_bits() & !on))
}

/// `values` (0–255 per channel; clamped, rounded, NaN is 0) as packed pixels.
#[inline(always)]
fn packed(values: [Lanes; 3]) -> [u32; BLOCK] {
    let [red, green, blue] = map(values, bytes);
    array(|lane| red[lane] | (green[lane] << 8) | (blue[lane] << 16) | (u32::from(u8::MAX) << 24))
}

#[inline(always)]
fn bytes(values: Lanes) -> [u32; BLOCK] {
    array(|lane| byte(values[lane]))
}

/// 2^52: a double from here on has no fraction.
const WHOLE: f64 = 4_503_599_627_370_496.0;

/// `value`, from 0 to 2^51, rounded as [`f64::round`] does: see [`byte`].
#[inline(always)]
pub(super) const fn rounded(value: f64) -> f64 {
    let whole = value + WHOLE - WHOLE;
    let half = mask((value - whole).to_bits() == 0.5_f64.to_bits());
    whole + select(half, 1.0, 0.0)
}

/// `value` clamped to `0..=255` (NaN is 0) and rounded, halves up, as [`f64::round`] does.
///
/// Adding 2^52 ([`WHOLE`]) rounds to a whole number, found in the
/// low bits; an exact half goes to the even one and is put right. Unlike a cast or a call to
/// round, every instruction set does this to many pixels at once.
#[inline(always)]
pub(super) fn byte(value: f64) -> u32 {
    let value = select(mask(value > 0.0), value, 0.0);
    let value = select(mask(value < 255.0), value, 255.0);
    let sum = value + WHOLE;
    let half = (value - (sum - WHOLE)).to_bits() == 0.5_f64.to_bits();
    // The low 32 bits are what is wanted.
    #[allow(clippy::cast_possible_truncation)]
    let low = sum.to_bits() as u32;
    low + u32::from(half)
}

/// A colour of channels 0–255 (clamped, rounded, NaN is 0), packed.
#[inline(always)]
pub(super) fn packed_color(color: [f64; 3]) -> u32 {
    let [red, green, blue] = map(color, byte);
    red | (green << 8) | (blue << 16) | (u32::from(u8::MAX) << 24)
}

/// What decides a triangle's pixels once its weights are known.
trait Shade {
    /// The tag it writes.
    fn tag(&self) -> u32;

    /// Which pixels of a block's row are kept, by the screen door.
    fn kept(&self, y: u16) -> Mask;

    /// The depth tested and stored for `inverse`.
    fn depth(&self, inverse: Lanes) -> Lanes;

    /// The colours of the pixels in `pass`; may take pixels out of it.
    fn colors(
        &self,
        weights: &Weights,
        scale: f64,
        inverse: &Lanes,
        pass: &mut Mask,
    ) -> [u32; BLOCK];
}

const ALL: Mask = [u64::MAX; BLOCK];

/// The screen door's row `y` over a block (whose first pixel's number is a multiple of 4).
#[inline(always)]
fn screen_door_row(y: u16, coverage: f64) -> Mask {
    if coverage >= 1.0 {
        return ALL;
    }
    let row = BAYER[usize::from(y % 4)];
    array(|lane| mask((f64::from(row[lane % 4]) + 0.5) / 16.0 < coverage))
}

const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// Whether pixel `(x, y)` is kept at `coverage` (screen-door transparency): its threshold in
/// the 4 × 4 Bayer pattern, `(level + 0.5) / 16`, lies below the coverage. Every pixel is kept
/// at `1` and none at `0`.
#[inline(always)]
fn screen_door(x: u16, y: u16, coverage: f64) -> bool {
    coverage >= 1.0
        || (f64::from(BAYER[usize::from(y % 4)][usize::from(x % 4)]) + 0.5) / 16.0 < coverage
}

struct Plain {
    color: u32,
}

impl Shade for Plain {
    #[inline(always)]
    fn tag(&self) -> u32 {
        0
    }

    #[inline(always)]
    fn kept(&self, _y: u16) -> Mask {
        ALL
    }

    #[inline(always)]
    fn depth(&self, inverse: Lanes) -> Lanes {
        inverse
    }

    #[inline(always)]
    fn colors(&self, _: &Weights, _: f64, _: &Lanes, _: &mut Mask) -> [u32; BLOCK] {
        [self.color; BLOCK]
    }
}

struct Dithered {
    color: u32,
    coverage: f64,
    tag: u32,
}

impl Shade for Dithered {
    #[inline(always)]
    fn tag(&self) -> u32 {
        self.tag
    }

    #[inline(always)]
    fn kept(&self, y: u16) -> Mask {
        screen_door_row(y, self.coverage)
    }

    #[inline(always)]
    fn depth(&self, inverse: Lanes) -> Lanes {
        inverse
    }

    #[inline(always)]
    fn colors(&self, _: &Weights, _: f64, _: &Lanes, _: &mut Mask) -> [u32; BLOCK] {
        [self.color; BLOCK]
    }
}

struct Blended<'l> {
    colors: &'l [[f64; 3]; 3],
    coverage: f64,
    tag: u32,
}

/// Attribute values `corners` (over `z`) at each pixel of a block, `z` being `1 / inverse`.
#[inline(always)]
fn interpolate(weights: &Weights, corners: [f64; 3], scale: f64, inverse: &Lanes) -> Lanes {
    array(|lane| {
        let [w0, w1, w2] = [weights[0][lane], weights[1][lane], weights[2][lane]];
        w0.mul_add(corners[0], w1.mul_add(corners[1], w2 * corners[2]))
            * scale
            * (1.0 / inverse[lane])
    })
}

impl Shade for Blended<'_> {
    #[inline(always)]
    fn tag(&self) -> u32 {
        self.tag
    }

    #[inline(always)]
    fn kept(&self, y: u16) -> Mask {
        screen_door_row(y, self.coverage)
    }

    #[inline(always)]
    fn depth(&self, inverse: Lanes) -> Lanes {
        inverse
    }

    #[inline(always)]
    fn colors(&self, weights: &Weights, scale: f64, inverse: &Lanes, _: &mut Mask) -> [u32; BLOCK] {
        packed(map([0, 1, 2], |channel| {
            let corners = map([0, 1, 2], |corner: usize| self.colors[corner][channel]);
            interpolate(weights, corners, scale, inverse)
        }))
    }
}

struct Textured<'l> {
    look: &'l TexturedLook,
    texture: &'l Texture,
}

impl Shade for Textured<'_> {
    #[inline(always)]
    fn tag(&self) -> u32 {
        self.look.tag
    }

    #[inline(always)]
    fn kept(&self, _y: u16) -> Mask {
        ALL
    }

    #[inline(always)]
    fn depth(&self, inverse: Lanes) -> Lanes {
        map(inverse, |inverse| {
            inverse.mul_add(self.look.scale, self.look.offset)
        })
    }

    #[inline(always)]
    fn colors(
        &self,
        weights: &Weights,
        scale: f64,
        inverse: &Lanes,
        pass: &mut Mask,
    ) -> [u32; BLOCK] {
        let [u, v] = map([0, 1], |axis| {
            let corners = map([0, 1, 2], |corner: usize| self.look.uv[corner][axis]);
            interpolate(weights, corners, scale, inverse)
        });
        let mut texels = [[0.0; BLOCK]; 3];
        for (lane, pass) in pass.iter_mut().enumerate() {
            if *pass == 0 {
                continue;
            }
            if let Some(texel) = self.texture.sample(u[lane], v[lane], self.look.wrap) {
                let texel = map([texel.r, texel.g, texel.b], f64::from);
                for ((out, value), factor) in texels.iter_mut().zip(texel).zip(self.look.factor) {
                    out[lane] = value * factor;
                }
            } else {
                *pass = 0;
            }
        }
        packed(texels)
    }
}

/// Draw the triangle `prim`; how many pixels were written.
#[inline(always)]
fn triangle(target: &mut Target<'_>, prim: &Prim, shade: &impl Shade) -> u64 {
    let Some(bounds) = target.cut(prim.bounds) else {
        return 0;
    };
    let (mut x, mut y) = (map(prim.x, i64::from), map(prim.y, i64::from));
    let mut area = (x[1] - x[0]) * (y[2] - y[0]) - (y[1] - y[0]) * (x[2] - x[0]);
    // Make the winding positive; the weights are put back in the prim's order below.
    let swapped = area < 0;
    if swapped {
        x.swap(1, 2);
        y.swap(1, 2);
        area = -area;
    }
    let first = usize::from(bounds.x0 - target.x) / BLOCK;
    let last = usize::from(bounds.x1 - target.x) / BLOCK;
    // The centre of the first block's first pixel.
    let start_x = i64::from(bounds.x0 - (bounds.x0 - target.x) % BLOCK_16) * UNIT + HALF_PIXEL;
    let start_y = i64::from(bounds.y0) * UNIT + HALF_PIXEL;
    // Edge `i` runs from corner `i + 1` to corner `i + 2` (opposite corner `i`), so its value
    // is corner `i`'s weight. E(p) = (bx − ax)(py − ay) − (by − ay)(px − ax). All are whole
    // numbers a double holds exactly, whichever way they are added up.
    let mut row = [0.0; 3];
    let mut step_x = [0.0; 3];
    let mut step_y = [0.0; 3];
    let mut floor = [0.0; 3];
    for edge in 0..3 {
        let (a, b) = ((edge + 1) % 3, (edge + 2) % 3);
        let (dx, dy) = (x[b] - x[a], y[b] - y[a]);
        // Top edge: horizontal, going right; left edge: going up (clockwise on a `y`-down
        // screen). Other edges own no pixel centre exactly on them.
        let top_left = (dy == 0 && dx > 0) || dy < 0;
        let out = if swapped { (3 - edge) % 3 } else { edge };
        #[allow(clippy::cast_precision_loss)] // Far below 2^53 inside the guard band.
        {
            row[out] = (dx * (start_y - y[a]) - dy * (start_x - x[a])) as f64;
            step_x[out] = (-dy * UNIT) as f64;
            step_y[out] = (dx * UNIT) as f64;
        }
        floor[out] = if top_left { 0.0 } else { 1.0 };
    }
    #[allow(clippy::cast_precision_loss)] // As above.
    let scale = 1.0 / area as f64;
    let edges = Edges {
        row,
        step_x,
        step_y,
        floor,
        scale,
        corners: prim.depth,
    };
    // Only a block that reaches past the window's rows needs care: most windows have none, and
    // the loop without is much the shorter.
    if (last + 1) * BLOCK > usize::from(target.width) {
        rows::<true>(target, bounds, [first, last], edges, shade)
    } else {
        rows::<false>(target, bounds, [first, last], edges, shade)
    }
}

/// A triangle's edges over a window: each corner's weight at the centre of the first block's
/// first pixel in the row, its steps per pixel and row, and the least weight that is inside.
struct Edges {
    row: [f64; 3],
    step_x: [f64; 3],
    step_y: [f64; 3],
    floor: [f64; 3],
    /// What makes the weights add up to one.
    scale: f64,
    /// `1 / z` at the corners.
    corners: [f64; 3],
}

impl Edges {
    /// Of the row's blocks `0..=blocks`, those the edges may not leave empty. An edge crosses
    /// zero at `−value / step` pixels; a pixel of slack covers the rounding, and the pixels
    /// themselves are tested after.
    #[inline(always)]
    fn reach(&self, blocks: usize, slopes: &[f64; 3]) -> Option<[usize; 2]> {
        #[allow(clippy::cast_precision_loss)] // A row's pixels.
        let (mut left, mut right) = (0.0_f64, ((blocks + 1) * BLOCK) as f64);
        for (edge, slope) in slopes.iter().enumerate() {
            let value = self.row[edge] - self.floor[edge];
            let crossing = -value * slope;
            if self.step_x[edge] > 0.0 {
                left = left.max(crossing - 1.0);
            } else if self.step_x[edge] < 0.0 {
                right = right.min(crossing + 1.0);
            } else if value < 0.0 {
                return None;
            }
        }
        if left > right {
            return None;
        }
        // Between 0 and the row's pixels.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some([
            left as usize / BLOCK,
            (right.max(0.0) as usize / BLOCK).min(blocks),
        ])
    }
}

/// Draw the rows of a triangle over the window's blocks `first..=last`. With `PARTIAL`, the
/// last may reach past the window's rows.
#[inline(always)]
fn rows<const PARTIAL: bool>(
    target: &mut Target<'_>,
    bounds: Bounds,
    [first, last]: [usize; 2],
    mut edges: Edges,
    shade: &impl Shade,
) -> u64 {
    let blocks = last - first;
    let slopes = map(edges.step_x, |step| 1.0 / step);
    // A lane's offset from its block's first pixel, and a block's from the last: whole numbers.
    let lanes: Weights = map(edges.step_x, |step| map(LANES, |lane| lane * step));
    #[allow(clippy::cast_precision_loss)] // 8.
    let next = map(edges.step_x, |step| step * BLOCK as f64);
    let width = usize::from(target.width);
    let tag = shade.tag();
    let mut written = 0;
    for py in bounds.y0..=bounds.y1 {
        let reach = if blocks > 1 {
            edges.reach(blocks, &slopes)
        } else {
            Some([0, blocks])
        };
        let Some([from, to]) = reach.filter(|[from, to]| from <= to) else {
            for (value, step) in edges.row.iter_mut().zip(edges.step_y) {
                *value += step;
            }
            continue;
        };
        let kept = shade.kept(py);
        let line = usize::from(py - target.y) * target.stride;
        let at = line + (first + from) * BLOCK;
        let end = line + ((first + to + 1) * BLOCK).min(width);
        let (depths, last_depth) = target.depth[at..end].as_chunks_mut::<BLOCK>();
        let (colors, last_color) = target.color[at..end].as_chunks_mut::<BLOCK>();
        let (tags, last_tag) = target.tags[at..end].as_chunks_mut::<BLOCK>();
        #[allow(clippy::cast_precision_loss)] // A row's pixels.
        let offset = (from * BLOCK) as f64;
        let mut weights: Weights = array(|edge| {
            let moved = offset * edges.step_x[edge];
            let start = moved + edges.row[edge];
            map(lanes[edge], |lane| lane + start)
        });
        for ((depth, color), tags) in depths.iter_mut().zip(colors).zip(tags) {
            written += block(&weights, &edges, &kept, shade, tag, depth, color, tags);
            for (weights, next) in weights.iter_mut().zip(next) {
                *weights = map(*weights, |weight| weight + next);
            }
        }
        if PARTIAL && !last_depth.is_empty() {
            // Nothing is nearer than infinity (and a NaN, which writes, writes only here).
            let rest = last_depth.len();
            let (mut depth, mut color, mut tags) = ([f64::INFINITY; BLOCK], [0; BLOCK], [0; BLOCK]);
            depth[..rest].copy_from_slice(last_depth);
            color[..rest].copy_from_slice(last_color);
            tags[..rest].copy_from_slice(last_tag);
            let kept = array(|lane| kept[lane] & mask(lane < rest));
            written += block(
                &weights, &edges, &kept, shade, tag, &mut depth, &mut color, &mut tags,
            );
            last_depth.copy_from_slice(&depth[..rest]);
            last_color.copy_from_slice(&color[..rest]);
            last_tag.copy_from_slice(&tags[..rest]);
        }
        for (value, step) in edges.row.iter_mut().zip(edges.step_y) {
            *value += step;
        }
    }
    written
}

/// Draw the pixels of a block that are `kept` and whose `weights` are all inside `edges`, where
/// nearer than `stored`; how many were.
#[inline(always)]
#[allow(clippy::too_many_arguments)] // One block of one row of one triangle.
fn block(
    weights: &Weights,
    edges: &Edges,
    kept: &Mask,
    shade: &impl Shade,
    tag: u32,
    stored: &mut Lanes,
    color: &mut [u32; BLOCK],
    tags: &mut [u32; BLOCK],
) -> u64 {
    let (floor, corners) = (&edges.floor, &edges.corners);
    let inverse: Lanes = array(|lane| {
        weights[0][lane].mul_add(
            corners[0],
            weights[1][lane].mul_add(corners[1], weights[2][lane] * corners[2]),
        ) * edges.scale
    });
    let depth = shade.depth(inverse);
    #[allow(clippy::neg_cmp_op_on_partial_ord)] // Not at most, so that a NaN writes.
    let mut pass: Mask = array(|lane| {
        mask(weights[0][lane] >= floor[0])
            & mask(weights[1][lane] >= floor[1])
            & mask(weights[2][lane] >= floor[2])
            & mask(!(depth[lane] <= stored[lane]))
            & kept[lane]
    });
    if pass.iter().fold(0, |any, lane| any | lane) == 0 {
        return 0;
    }
    let colors = shade.colors(weights, edges.scale, &inverse, &mut pass);
    for (lane, out) in stored.iter_mut().enumerate() {
        *out = f64::from_bits((depth[lane].to_bits() & pass[lane]) | (out.to_bits() & !pass[lane]));
    }
    // All ones or none, so either half says it.
    #[allow(clippy::cast_possible_truncation)]
    let narrow = map(pass, |pass| pass as u32);
    for (lane, out) in color.iter_mut().enumerate() {
        *out = (colors[lane] & narrow[lane]) | (*out & !narrow[lane]);
    }
    for (lane, out) in tags.iter_mut().enumerate() {
        *out = (tag & narrow[lane]) | (*out & !narrow[lane]);
    }
    pass.iter().fold(0, |count, lane| count + (lane & 1))
}

/// Draw a sprite; how many pixels were written.
#[inline(always)]
fn disc(target: &mut Target<'_>, bounds: Bounds, color: u32, disc: &Disc) -> u64 {
    let Some(cut) = target.cut(bounds) else {
        return 0;
    };
    let mut written = 0;
    for py in cut.y0..=cut.y1 {
        for px in cut.x0..=cut.x1 {
            if disc.round {
                let (dx, dy) = (
                    (f64::from(px) + 0.5 - disc.x) / disc.radius_x,
                    (f64::from(py) + 0.5 - disc.y) / disc.radius_y,
                );
                if dx.mul_add(dx, dy * dy) > 1.0 {
                    continue;
                }
            }
            if screen_door(px, py, disc.coverage) {
                let index = target.index(px, py);
                written += target.put(index, disc.inverse, color, disc.tag);
            }
        }
    }
    written
}

/// Draw a streak; how many pixels were written.
#[inline(always)]
fn stroke(target: &mut Target<'_>, bounds: Bounds, stroke: &Stroke) -> u64 {
    let Some(cut) = target.cut(bounds) else {
        return 0;
    };
    let Stroke {
        tail,
        head,
        sample: [across, down],
        ..
    } = stroke;
    let (dx, dy) = (head.x - tail.x, head.y - tail.y);
    let length = dx.mul_add(dx, dy * dy);
    // The pixel under the head is always drawn, so a streak never vanishes.
    let head_pixel = (head.x.floor(), head.y.floor());
    let mut written = 0;
    for py in cut.y0..=cut.y1 {
        let cy = (f64::from(py) + 0.5) * down;
        for px in cut.x0..=cut.x1 {
            let cx = (f64::from(px) + 0.5) * across;
            // Where along the stroke the pixel's centre lies nearest, `0` at the tail.
            let t = if length > 0.0 {
                ((cx - tail.x).mul_add(dx, (cy - tail.y) * dy) / length).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let (nx, ny) = (dx.mul_add(t, tail.x), dy.mul_add(t, tail.y));
            let half = (head.half - tail.half).mul_add(t, tail.half);
            let (ex, ey) = (cx - nx, cy - ny);
            let inside =
                ex.mul_add(ex, ey * ey) <= half * half || (cx.floor(), cy.floor()) == head_pixel;
            if !inside || !screen_door(px, py, stroke.coverage) {
                continue;
            }
            let inverse = (head.inverse - tail.inverse).mul_add(t, tail.inverse);
            let [from, to] = &stroke.colors;
            let color = packed_color(array(|k| (to[k] - from[k]).mul_add(t, from[k])));
            let index = target.index(px, py);
            written += target.put(index, inverse, color, stroke.tag);
        }
    }
    written
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Draw the `order`ed ones of `prims` (with their `looks`, and the textures `texture` finds
    /// by number) into `target`, each pixel keeping the nearest, the first of equals. Returns
    /// how many pixels were written.
    pub(super) fn draw<'t, F: Fn(u32) -> Option<&'t Texture>>(
        target: &mut Target<'_>,
        prims: &[Prim],
        looks: &[Look],
        order: impl Iterator<Item = usize>,
        texture: F,
    ) -> u64 {
        let mut written = 0;
        for index in order {
            let Some(prim) = prims.get(index) else {
                continue;
            };
            let color = prim.color;
            if prim.look == PLAIN {
                written += triangle(target, prim, &Plain { color });
                continue;
            }
            written += match looks.get(prim.look as usize) {
                Some(&Look::Dithered { coverage, tag }) => {
                    triangle(target, prim, &Dithered { color, coverage, tag })
                }
                Some(&Look::Blended { ref colors, coverage, tag }) => {
                    triangle(target, prim, &Blended { colors, coverage, tag })
                }
                Some(Look::Textured(look)) => texture(look.texture).map_or(0, |texture| {
                    triangle(target, prim, &Textured { look, texture })
                }),
                Some(Look::Disc(look)) => disc(target, prim.bounds, color, look),
                Some(Look::Stroke(look)) => stroke(target, prim.bounds, look),
                None => 0,
            };
        }
        written
    }
}

/// Mix one row or more toward the sky, each pixel by `amount` of its depth.
#[inline(always)]
fn mix_rows(colors: &mut [u32], depth: &[f64], sky: [f64; 3], amount: impl Fn(f64) -> f64) {
    let (blocks, rest) = colors.as_chunks_mut::<BLOCK>();
    let (depths, last) = depth.as_chunks::<BLOCK>();
    for (colors, depth) in blocks.iter_mut().zip(depths) {
        mix_block(colors, depth, sky, &amount);
    }
    if !rest.is_empty() {
        let (mut colors, mut depth) = ([0; BLOCK], [0.0; BLOCK]);
        colors[..rest.len()].copy_from_slice(rest);
        depth[..last.len()].copy_from_slice(last);
        mix_block(&mut colors, &depth, sky, &amount);
        rest.copy_from_slice(&colors[..rest.len()]);
    }
}

#[inline(always)]
fn mix_block(
    colors: &mut [u32; BLOCK],
    depth: &Lanes,
    sky: [f64; 3],
    amount: &impl Fn(f64) -> f64,
) {
    let covered = map(*depth, |inverse| mask(inverse > 0.0));
    if covered.iter().fold(0, |any, lane| any | lane) == 0 {
        return;
    }
    let amounts = map(*depth, |inverse| {
        // Of a pixel nothing covers, none: mixing it by 0 leaves it as it is.
        let amount = amount(1.0 / inverse);
        let amount = select(mask(amount < 1.0), amount, 1.0);
        select(mask(inverse > 0.0) & mask(amount > 0.0), amount, 0.0)
    });
    // Nearer than where the fog starts, as much of a frame is, nothing changes.
    if map(amounts, f64::to_bits)
        .iter()
        .fold(0, |any, lane| any | lane)
        == 0
    {
        return;
    }
    let mixed = map([0_u32, 8, 16], |shift| {
        let sky = sky[shift as usize / 8];
        array(|lane| {
            let base = channel(colors[lane], shift);
            (sky - base).mul_add(amounts[lane], base)
        })
    });
    *colors = packed(mixed);
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Mix every covered pixel of `colors` toward the sky by the fog at its depth.
    pub(super) fn fog(colors: &mut [u32], depth: &[f64], fog: Fog, sky: Rgb) {
        let sky = map([sky.r, sky.g, sky.b], f64::from);
        match fog {
            Fog::Linear { start, end } if start.is_finite() && end.is_finite() && end > start => {
                let length = end - start;
                mix_rows(colors, depth, sky, |z| (z - start) / length);
            }
            Fog::None => {}
            Fog::Linear { .. } | Fog::Exponential { .. } => {
                mix_rows(colors, depth, sky, |z| fog.amount(z));
            }
        }
    }
}

/// The channel of the packed `color` at bit `shift`.
#[inline(always)]
fn channel(color: u32, shift: u32) -> f64 {
    f64::from((color >> shift) & 0xff)
}

/// Light added to a block of pixels: each brightened by what `sums` gathered over `ambient`.
#[inline(always)]
pub(super) fn brighten(colors: &mut [u32; BLOCK], sums: [Lanes; 3], ambient: f64) {
    let [red, green, blue] = sums;
    let from = *colors;
    *colors = packed([
        array(|lane| channel(from[lane], 0) * (red[lane] / ambient + 1.0)),
        array(|lane| channel(from[lane], 8) * (green[lane] / ambient + 1.0)),
        array(|lane| channel(from[lane], 16) * (blue[lane] / ambient + 1.0)),
    ]);
}

/// Every pixel of a `width × height` view the triangle `points` covers.
#[cfg(test)]
pub(super) fn covered(
    points: [[f64; 2]; 3],
    width: u16,
    height: u16,
    mut visit: impl FnMut(u16, u16),
) {
    let count = usize::from(width) * usize::from(height);
    let (mut color, mut depth, mut tags) = (vec![0; count], vec![0.0; count], vec![0; count]);
    let Some(prim) = Prim::triangle(points, [1.0; 3], [width, height]) else {
        return;
    };
    let mut target = Target {
        x: 0,
        y: 0,
        width,
        height,
        stride: usize::from(width),
        color: &mut color,
        depth: &mut depth,
        tags: &mut tags,
    };
    let prims = [prim.colored(u32::MAX)];
    let written = draw(&mut target, &prims, &[], 0..1, |_| None);
    assert_eq!(
        written,
        color.iter().filter(|&&color| color != 0).count() as u64
    );
    for y in 0..height {
        for x in 0..width {
            if color[usize::from(y) * usize::from(width) + usize::from(x)] != 0 {
                visit(x, y);
            }
        }
    }
}
