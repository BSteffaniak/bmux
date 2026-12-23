//! Point sprites (small squares facing the camera: sparks, smoke, glows), streaks (strokes
//! between two points: rain, trails) and point lights added to a drawn frame through its
//! depth buffer.

use bmux_color::Rgb;

use super::frame::{FrameBuffer, pack, unpack};
use super::raster::{Rasterizer, screen_door};
use super::view::{Environment, View};
use crate::world::Vec3;

/// A square (or a disc) facing the camera at a point, of one colour: a particle, a glow, a
/// distant lamp.
///
/// It is drawn at the depth of its centre (every pixel it covers has that depth), unlit (its
/// colour is what shows, before fog), and covers at least the one pixel its centre falls in, so
/// a sprite far away stays a dot instead of vanishing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sprite {
    /// Its centre in the world.
    pub center: Vec3,
    /// Its width and height in world units.
    pub size: f64,
    /// Its colour.
    pub color: Rgb,
    /// The share of its pixels drawn (screen-door transparency, as
    /// [`Rasterizer::draw_dithered`]): `1` all, `0` none.
    pub coverage: f64,
    /// The tag written into its pixels ([`FrameBuffer::tag`]).
    pub tag: u32,
    /// Whether it is a disc (the pixels whose centres lie within its radius) rather than a
    /// square.
    pub round: bool,
    /// The fewest pixels across it covers however far it is (`0`: one pixel, its centre's).
    pub min_pixels: f64,
}

impl Sprite {
    /// A sprite of `size` world units at `center`, fully covered, tagged `0`.
    #[must_use]
    pub const fn new(center: Vec3, size: f64, color: Rgb) -> Self {
        Self {
            center,
            size,
            color,
            coverage: 1.0,
            tag: 0,
            round: false,
            min_pixels: 0.0,
        }
    }

    /// Return this sprite covering at least `pixels` pixels across however far it is, so a
    /// spark or a flash still reads from afar.
    #[must_use]
    pub const fn at_least(mut self, pixels: f64) -> Self {
        self.min_pixels = pixels;
        self
    }

    /// Return this sprite as a disc (or a square).
    #[must_use]
    pub const fn round(mut self, round: bool) -> Self {
        self.round = round;
        self
    }

    /// Return this sprite drawing `coverage` of its pixels.
    #[must_use]
    pub const fn coverage(mut self, coverage: f64) -> Self {
        self.coverage = coverage;
        self
    }

    /// Return this sprite writing `tag` into its pixels.
    #[must_use]
    pub const fn tagged(mut self, tag: u32) -> Self {
        self.tag = tag;
        self
    }
}

/// A short stroke between two points in the world, drawn flat on the screen: a rain drop's
/// streak, a spark's trail, anything whose motion should read as a line.
///
/// It covers the pixels whose centres lie within half its width of the segment between its
/// two ends as projected (a capsule), at the depth interpolated along it (`1 / z` is affine on
/// the screen, so a streak receding from the camera is depth tested correctly along its
/// length), its colour going from `tail` at `from` to `color` at `to`. Unlit, as sprites are;
/// fog applies in [`Rasterizer::finish`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Streak {
    /// Where it starts (its tail).
    pub from: Vec3,
    /// Where it ends (its head).
    pub to: Vec3,
    /// Its width in world units.
    pub width: f64,
    /// The fewest pixels wide it is however far (`1` by default, so it never breaks up).
    pub min_pixels: f64,
    /// The colour at its head.
    pub color: Rgb,
    /// The colour at its tail.
    pub tail: Rgb,
    /// The share of its pixels drawn (screen-door transparency).
    pub coverage: f64,
    /// The tag written into its pixels.
    pub tag: u32,
}

impl Streak {
    /// A streak of `color` from `from` to `to`, `width` world units wide (at least a pixel),
    /// fully covered, tagged `0`.
    #[must_use]
    pub const fn new(from: Vec3, to: Vec3, width: f64, color: Rgb) -> Self {
        Self {
            from,
            to,
            width,
            min_pixels: 1.0,
            color,
            tail: color,
            coverage: 1.0,
            tag: 0,
        }
    }

    /// Return this streak fading to `tail` at its start.
    #[must_use]
    pub const fn tail(mut self, tail: Rgb) -> Self {
        self.tail = tail;
        self
    }

    /// Return this streak at least `pixels` wide however far it is.
    #[must_use]
    pub const fn at_least(mut self, pixels: f64) -> Self {
        self.min_pixels = pixels;
        self
    }

    /// Return this streak drawing `coverage` of its pixels.
    #[must_use]
    pub const fn coverage(mut self, coverage: f64) -> Self {
        self.coverage = coverage;
        self
    }

    /// Return this streak writing `tag` into its pixels.
    #[must_use]
    pub const fn tagged(mut self, tag: u32) -> Self {
        self.tag = tag;
        self
    }
}

/// A projected streak end: pixel position, `1 / z` and half its width in pixels.
#[derive(Debug, Clone, Copy)]
struct StreakEnd {
    x: f64,
    y: f64,
    inverse: f64,
    half: f64,
}

/// A cone a [`PointLight`] shines into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    /// The direction of the cone's axis (need not be unit length).
    pub direction: Vec3,
    /// The cosine of the angle from the axis inside which the light is at full strength.
    pub inner: f64,
    /// The cosine of the angle from the axis beyond which it gives nothing (smaller than
    /// `inner`; in between the strength falls smoothly).
    pub outer: f64,
}

/// A light at a point that brightens what lies within `radius` of it: a street lamp's pool,
/// a car's headlights (with a [`Spot`]).
///
/// It is applied after the scene is drawn ([`Rasterizer::light`]), per covered pixel, from the
/// pixel's position (found from its depth): there are no normals or shadows, only distance
/// and the cone, which is what light pools on a ground and on walls need.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointLight {
    /// Where it is.
    pub position: Vec3,
    /// Its colour.
    pub color: Rgb,
    /// How far it reaches (world units); nothing beyond is lit.
    pub radius: f64,
    /// Its strength at the light itself (`1`: the light's colour at full ambient-relative
    /// strength; see [`Rasterizer::light`]).
    pub intensity: f64,
    /// The cone it shines into, or every direction.
    pub spot: Option<Spot>,
    /// How many levels its strength is rounded to (`0`: smooth). A few bands give flat rings
    /// of light: a look of their own, and far fewer distinct colours for a terminal to send
    /// than a smooth falloff, whose every cell differs from its neighbours.
    pub bands: u32,
}

impl PointLight {
    /// A light of `color` at `position` reaching `radius`, of intensity `1`, in every
    /// direction.
    #[must_use]
    pub const fn new(position: Vec3, color: Rgb, radius: f64) -> Self {
        Self {
            position,
            color,
            radius,
            intensity: 1.0,
            spot: None,
            bands: 0,
        }
    }

    /// Return this light with its strength rounded to `bands` levels (`0`: smooth).
    #[must_use]
    pub const fn bands(mut self, bands: u32) -> Self {
        self.bands = bands;
        self
    }

    /// Return this light with `intensity`.
    #[must_use]
    pub const fn intensity(mut self, intensity: f64) -> Self {
        self.intensity = intensity;
        self
    }

    /// Return this light shining into a cone along `direction`, at full strength within
    /// `inner` radians of its axis and fading to nothing at `outer` radians (`libm::cos`).
    #[must_use]
    pub fn spot(mut self, direction: Vec3, inner: f64, outer: f64) -> Self {
        let (inner, outer) = if inner <= outer {
            (inner, outer)
        } else {
            (outer, inner)
        };
        self.spot = Some(Spot {
            direction,
            inner: libm::cos(inner),
            outer: libm::cos(outer),
        });
        self
    }
}

/// A projected sprite's pixel range along one axis: pixels whose centres lie within `radius`
/// of `center`, or the one containing `center` when none does; `None` when outside `0..size`.
fn span(center: f64, radius: f64, size: u16) -> Option<(u16, u16)> {
    let (first, last) = (
        (center - radius - 0.5).ceil(),
        (center + radius - 0.5).floor(),
    );
    let (first, last) = if first > last {
        (center.floor(), center.floor())
    } else {
        (first, last)
    };
    let limit = f64::from(size) - 1.0;
    if !(first.is_finite() && last.is_finite()) || last < 0.0 || first > limit {
        return None;
    }
    // Clamped into 0..size first.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let range = (first.max(0.0) as u16, last.min(limit) as u16);
    Some(range)
}

/// `t` eased from `0` at `low` to `1` at `high` (a smoothstep).
fn smooth(low: f64, high: f64, t: f64) -> f64 {
    if high <= low {
        return if t >= high { 1.0 } else { 0.0 };
    }
    let t = ((t - low) / (high - low)).clamp(0.0, 1.0);
    t * t * 2.0f64.mul_add(-t, 3.0)
}

impl Rasterizer {
    /// Draw `sprite` into `frame` with a depth test at its centre's depth (see [`Sprite`]); it
    /// is skipped whole when its centre lies outside the near and far planes or its square
    /// misses the buffer. Fog applies to it in [`Self::finish`] as to everything else.
    ///
    /// `view` should be the one given to [`Self::begin`], as for [`Self::draw`].
    pub fn draw_sprite(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        sprite: &Sprite,
    ) {
        if frame.pixels() != view.pixels() {
            frame.resize_pixels(view.pixels());
            frame.clear(environment.sky);
        }
        let [right, up, depth] = view.to_camera(sprite.center);
        let camera = view.camera();
        let size = if sprite.size.is_finite() {
            sprite.size.max(0.0)
        } else {
            0.0
        };
        let in_view =
            right.is_finite() && up.is_finite() && depth >= camera.near && depth <= camera.far;
        if !in_view || sprite.coverage.is_nan() || sprite.coverage <= 0.0 {
            self.stats.instances_culled += 1;
            return;
        }
        let lens = view.lens();
        let inverse = 1.0 / depth;
        let (x, y) = (
            (lens.fx * right).mul_add(inverse, lens.cx),
            (-lens.fy * up).mul_add(inverse, lens.cy),
        );
        let pixels = frame.pixels();
        let least = if sprite.min_pixels.is_finite() {
            sprite.min_pixels.max(0.0) * 0.5
        } else {
            0.0
        };
        let (radius_x, radius_y) = (
            (size * 0.5 * lens.fx * inverse).max(least),
            (size * 0.5 * lens.fy * inverse).max(least),
        );
        let (Some((x0, x1)), Some((y0, y1))) = (
            span(x, radius_x, pixels.width),
            span(y, radius_y, pixels.height),
        ) else {
            self.stats.instances_culled += 1;
            return;
        };
        self.stats.instances_drawn += 1;
        let width = usize::from(pixels.width);
        // A disc keeps the pixels whose centres lie within it (always the one under its
        // centre, so a small one stays a dot).
        let round = sprite.round && x1 > x0 && y1 > y0;
        for py in y0..=y1 {
            for px in x0..=x1 {
                if round {
                    let (dx, dy) = (
                        (f64::from(px) + 0.5 - x) / radius_x.max(0.5),
                        (f64::from(py) + 0.5 - y) / radius_y.max(0.5),
                    );
                    if dx.mul_add(dx, dy * dy) > 1.0 {
                        continue;
                    }
                }
                if !screen_door(px, py, sprite.coverage) {
                    continue;
                }
                let index = usize::from(py) * width + usize::from(px);
                let Some(stored) = frame.depth.get_mut(index) else {
                    continue;
                };
                if inverse <= *stored {
                    continue;
                }
                *stored = inverse;
                if let Some(pixel) = frame.color.get_mut(index) {
                    *pixel = pack(sprite.color);
                }
                if let Some(tag) = frame.tags.get_mut(index) {
                    *tag = sprite.tag;
                }
                self.stats.pixels_written += 1;
            }
        }
    }

    /// Draw `streak` into `frame` with a depth test along it (see [`Streak`]). The part of it
    /// behind the near plane or beyond the far plane is cut off; a streak wholly outside, or
    /// missing the buffer, draws nothing. Its two ends may be the same point: it is then a
    /// dot of its width.
    ///
    /// `view` should be the one given to [`Self::begin`], as for [`Self::draw`].
    pub fn draw_streak(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        streak: &Streak,
    ) {
        if frame.pixels() != view.pixels() {
            frame.resize_pixels(view.pixels());
            frame.clear(environment.sky);
        }
        let Some((tail, head)) = streak_ends(view, streak) else {
            self.stats.instances_culled += 1;
            return;
        };
        let pixels = frame.pixels();
        let reach = tail.half.max(head.half);
        let (Some((x0, x1)), Some((y0, y1))) = (
            span(
                f64::midpoint(tail.x.min(head.x), tail.x.max(head.x)),
                (tail.x - head.x).abs().mul_add(0.5, reach),
                pixels.width,
            ),
            span(
                f64::midpoint(tail.y.min(head.y), tail.y.max(head.y)),
                (tail.y - head.y).abs().mul_add(0.5, reach),
                pixels.height,
            ),
        ) else {
            self.stats.instances_culled += 1;
            return;
        };
        self.stats.instances_drawn += 1;
        let (dx, dy) = (head.x - tail.x, head.y - tail.y);
        let length = dx.mul_add(dx, dy * dy);
        let width = usize::from(pixels.width);
        let colors =
            [streak.tail, streak.color].map(|color| [color.r, color.g, color.b].map(f64::from));
        // The pixel under the head is always drawn, so a streak never vanishes.
        let head_pixel = (head.x.floor(), head.y.floor());
        for py in y0..=y1 {
            let cy = f64::from(py) + 0.5;
            for px in x0..=x1 {
                let cx = f64::from(px) + 0.5;
                // Where along the stroke the pixel's centre lies nearest, `0` at the tail.
                let t = if length > 0.0 {
                    ((cx - tail.x).mul_add(dx, (cy - tail.y) * dy) / length).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let (nx, ny) = (dx.mul_add(t, tail.x), dy.mul_add(t, tail.y));
                let half = (head.half - tail.half).mul_add(t, tail.half);
                let (ex, ey) = (cx - nx, cy - ny);
                let inside = ex.mul_add(ex, ey * ey) <= half * half
                    || (f64::from(px), f64::from(py)) == head_pixel;
                if !inside || !screen_door(px, py, streak.coverage) {
                    continue;
                }
                let inverse = (head.inverse - tail.inverse).mul_add(t, tail.inverse);
                let index = usize::from(py) * width + usize::from(px);
                let Some(stored) = frame.depth.get_mut(index) else {
                    continue;
                };
                if inverse <= *stored {
                    continue;
                }
                *stored = inverse;
                if let Some(pixel) = frame.color.get_mut(index) {
                    let channel = |k: usize| {
                        let value = (colors[1][k] - colors[0][k]).mul_add(t, colors[0][k]);
                        // Between two channels' values.
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let byte = value.round().clamp(0.0, 255.0) as u8;
                        byte
                    };
                    *pixel = pack(Rgb::new(channel(0), channel(1), channel(2)));
                }
                if let Some(tag) = frame.tags.get_mut(index) {
                    *tag = streak.tag;
                }
                self.stats.pixels_written += 1;
            }
        }
    }

    /// Add `lights` to every covered pixel of `frame` within their reach, from the position
    /// its depth gives (pixels nothing covered, the sky, are left alone). Call it after the
    /// scene is drawn and before [`Self::finish`], so fog falls on lit pixels too.
    ///
    /// A pixel's colour is taken as its surface lit by the environment's ambient term alone
    /// (as on a dark scene, where the directional light is faint), so light adds the surface's
    /// colour times the light's: each light gives a pixel `k · light / 255`, with `k` the
    /// light's intensity times a smooth falloff `(1 − d² / radius²)²` with the distance `d`,
    /// times the cone's smooth edge for a [`Spot`] (rounded to the light's
    /// [`bands`](PointLight::bands), if any); what the lights give a pixel is summed (in the
    /// order given, so the lights add rather than compound), and each channel `c` becomes
    /// `c · (1 + sum / ambient)`, clamped. The ambient is taken as at least `0.05`.
    ///
    /// Many lights over many pixels stay cheap: each light is bounded on screen by the
    /// projection of what it can reach (its sphere, or for a narrow cone the smaller sphere
    /// around the cone's sector), the buffer is visited in square tiles of
    /// [`LIGHT_TILE`] pixels, and a tile takes only the lights whose bounds meet both its
    /// rectangle and the box its covered pixels' positions span (from their nearest to their
    /// farthest depth). Each pixel's depth is inverted once, its sum lives in the tile, and
    /// tiles no light reaches are not touched. The result is exactly that of visiting every
    /// pixel for every light. The scratch is this rasterizer's, sized once.
    pub fn light(
        &mut self,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        lights: &[PointLight],
    ) {
        if frame.pixels() != view.pixels() || lights.is_empty() {
            return;
        }
        let ambient = if environment.ambient.is_finite() {
            environment.ambient.max(0.05)
        } else {
            1.0
        };
        let scratch = &mut self.lighting;
        scratch.prepared.clear();
        scratch
            .prepared
            .extend(lights.iter().filter_map(|light| prepare(view, light)));
        if scratch.prepared.is_empty() {
            return;
        }
        let pixels = frame.pixels();
        let lens = view.lens();
        scratch.rays_x.clear();
        scratch
            .rays_x
            .extend((0..pixels.width).map(|px| (f64::from(px) + 0.5 - lens.cx) / lens.fx));
        scratch.rays_y.clear();
        scratch
            .rays_y
            .extend((0..pixels.height).map(|py| -(f64::from(py) + 0.5 - lens.cy) / lens.fy));
        let tile = u16::try_from(LIGHT_TILE).unwrap_or(u16::MAX);
        for top in (0..pixels.height).step_by(LIGHT_TILE) {
            let bottom = top.saturating_add(tile - 1).min(pixels.height - 1);
            for left in (0..pixels.width).step_by(LIGHT_TILE) {
                let right = left.saturating_add(tile - 1).min(pixels.width - 1);
                light_tile(scratch, frame, (left, right, top, bottom), ambient);
            }
        }
    }
}

/// Pixels per side of the square tiles [`Rasterizer::light`] visits the buffer in.
pub const LIGHT_TILE: usize = 16;

/// [`Rasterizer::light`]'s scratch: the lights in camera space, the rays through each pixel
/// column and row, and one tile's depths, sums and lights.
#[derive(Debug, Clone)]
pub(super) struct LightScratch {
    prepared: Vec<Prepared>,
    rays_x: Vec<f64>,
    rays_y: Vec<f64>,
    binned: Vec<usize>,
    depth: [f64; LIGHT_TILE * LIGHT_TILE],
    sums: [[f64; LIGHT_TILE * LIGHT_TILE]; 3],
}

impl Default for LightScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl LightScratch {
    pub(super) const fn new() -> Self {
        Self {
            prepared: Vec::new(),
            rays_x: Vec::new(),
            rays_y: Vec::new(),
            binned: Vec::new(),
            depth: [0.0; LIGHT_TILE * LIGHT_TILE],
            sums: [[0.0; LIGHT_TILE * LIGHT_TILE]; 3],
        }
    }
}

/// The most bands whose strengths [`Rasterizer::light`] looks up in a table.
const STEPS: usize = 16;

/// A light in camera space, with what bounds it.
#[derive(Debug, Clone, Copy)]
struct Prepared {
    center: [f64; 3],
    reach: f64,
    spot: Option<(Vec3, f64, f64)>,
    scale: [f64; 3],
    bands: u32,
    /// `n / bands` for every whole `n` up to [`STEPS`] (the strengths a banded light rounds
    /// to, looked up rather than divided for each pixel).
    steps: [f64; STEPS + 1],
    /// The pixels it can light (`x0, x1, y0, y1`, inclusive).
    rect: (u16, u16, u16, u16),
    /// A sphere holding every point it can light (its own, or the one around its cone).
    bound: ([f64; 3], f64),
}

/// `light` in camera space with its bounds, or `None` when it lights nothing in `view`.
fn prepare(view: &View, light: &PointLight) -> Option<Prepared> {
    let radius = light.radius;
    if !(radius.is_finite() && radius > 0.0 && light.intensity.is_finite())
        || light.intensity <= 0.0
    {
        return None;
    }
    let camera = view.camera();
    let center = view.to_camera(light.position);
    if !center.iter().all(|value| value.is_finite())
        || center[2] + radius < camera.near
        || center[2] - radius > camera.far
    {
        return None;
    }
    let spot = light.spot.and_then(|spot| {
        let tip = view.to_camera(light.position + spot.direction);
        let axis =
            Vec3::new(tip[0] - center[0], tip[1] - center[1], tip[2] - center[2]).normalized()?;
        Some((axis, spot.inner, spot.outer))
    });
    // Rounding in the per-pixel arithmetic is far below this share of the radius.
    let pad = radius * 1e-6;
    // With bands, a strength under half a band rounds to nothing: the falloff must reach
    // `sqrt(0.5 / bands)`, so nothing beyond `radius · sqrt(1 − sqrt(0.5 / bands))` is lit.
    let lit = if light.bands > 0 {
        radius
            * (1.0 - (0.5 / f64::from(light.bands)).sqrt())
                .max(0.0)
                .sqrt()
    } else {
        radius
    };
    let bound = spot
        .and_then(|(axis, inner, outer)| {
            // Nothing outside the cone of the smaller cosine is lit. A sector of half-angle
            // `a` (at most 60°) and radius `r` lies within the sphere of radius
            // `r / (2 cos a)` centred that far along its axis.
            let cosine = inner.min(outer);
            (cosine.is_finite() && cosine >= 0.5).then(|| {
                let half = lit / (2.0 * cosine);
                (
                    [
                        axis.x.mul_add(half, center[0]),
                        axis.y.mul_add(half, center[1]),
                        axis.z.mul_add(half, center[2]),
                    ],
                    half + pad,
                )
            })
        })
        .unwrap_or((center, lit + pad));
    let whole = reach_rect(view, center, lit + pad)?;
    let cone = reach_rect(view, bound.0, bound.1)?;
    let rect = (
        whole.0.max(cone.0),
        whole.1.min(cone.1),
        whole.2.max(cone.2),
        whole.3.min(cone.3),
    );
    if rect.0 > rect.1 || rect.2 > rect.3 {
        return None;
    }
    let scale = [light.color.r, light.color.g, light.color.b]
        .map(|channel| light.intensity * f64::from(channel) / 255.0);
    let levels = f64::from(light.bands);
    let steps = std::array::from_fn(|n| {
        // At most `STEPS`.
        #[allow(clippy::cast_precision_loss)]
        let n = n as f64;
        n / levels
    });
    Some(Prepared {
        center,
        reach: radius * radius,
        spot,
        scale,
        bands: light.bands,
        steps,
        rect,
        bound,
    })
}

/// The squared distance from `point` to the box `[low, high]`.
fn box_distance(point: [f64; 3], low: [f64; 3], high: [f64; 3]) -> f64 {
    let mut sum = 0.0;
    for axis in 0..3 {
        let outside = (low[axis] - point[axis])
            .max(point[axis] - high[axis])
            .max(0.0);
        sum = outside.mul_add(outside, sum);
    }
    sum
}

/// Light the tile `(x0, x1, y0, y1)` (inclusive) of `frame` with the scratch's lights.
fn light_tile(
    scratch: &mut LightScratch,
    frame: &mut FrameBuffer,
    (x0, x1, y0, y1): (u16, u16, u16, u16),
    ambient: f64,
) {
    let LightScratch {
        prepared,
        rays_x,
        rays_y,
        binned,
        depth,
        sums,
    } = scratch;
    binned.clear();
    binned.extend(prepared.iter().enumerate().filter_map(|(index, light)| {
        let (lx0, lx1, ly0, ly1) = light.rect;
        (lx0 <= x1 && lx1 >= x0 && ly0 <= y1 && ly1 >= y0).then_some(index)
    }));
    if binned.is_empty() {
        return;
    }
    let width = usize::from(frame.pixels().width);
    let columns = usize::from(x1 - x0) + 1;
    // Each covered pixel's depth, once; the sky's is 0.
    let (mut near, mut far) = (f64::INFINITY, 0.0_f64);
    for py in y0..=y1 {
        let row = usize::from(py) * width;
        let local = usize::from(py - y0) * LIGHT_TILE;
        let inverse = &frame.depth[row + usize::from(x0)..=row + usize::from(x1)];
        for (out, &inverse) in depth[local..local + columns].iter_mut().zip(inverse) {
            *out = if inverse > 0.0 {
                let z = 1.0 / inverse;
                near = near.min(z);
                far = far.max(z);
                z
            } else {
                0.0
            };
        }
    }
    if far <= 0.0 {
        return;
    }
    // The box every covered pixel's position lies in: `x = ray · z` is extreme at the corners.
    let corners = |low: f64, high: f64| {
        let values = [low * near, low * far, high * near, high * far];
        (
            values.iter().copied().fold(f64::INFINITY, f64::min),
            values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    let (left, right) = corners(rays_x[usize::from(x0)], rays_x[usize::from(x1)]);
    let (down, up) = corners(rays_y[usize::from(y1)], rays_y[usize::from(y0)]);
    let low = [left, down, near];
    let high = [right, up, far];
    binned.retain(|&index| {
        let light = &prepared[index];
        let (center, radius) = light.bound;
        box_distance(center, low, high) < radius * radius
    });
    if binned.is_empty() {
        return;
    }
    let used = usize::from(y1 - y0) * LIGHT_TILE + columns;
    for channel in sums.iter_mut() {
        channel[..used].fill(0.0);
    }
    let mut rays = [0.0; LIGHT_TILE];
    rays[..columns].copy_from_slice(&rays_x[usize::from(x0)..=usize::from(x1)]);
    for &index in binned.iter() {
        let light = &prepared[index];
        let (lx0, lx1, ly0, ly1) = light.rect;
        let lanes = (usize::from(x0.max(lx0) - x0), usize::from(x1.min(lx1) - x0));
        for py in y0.max(ly0)..=y1.min(ly1) {
            let local = usize::from(py - y0) * LIGHT_TILE;
            light_row(
                light,
                &rays,
                rays_y[usize::from(py)],
                &depth[local..local + LIGHT_TILE],
                lanes,
                sums,
                local,
            );
        }
    }
    for py in y0..=y1 {
        let row = usize::from(py) * width;
        let local = usize::from(py - y0) * LIGHT_TILE;
        let colors = &mut frame.color[row + usize::from(x0)..=row + usize::from(x1)];
        for (lane, (pixel, &z)) in colors
            .iter_mut()
            .zip(&depth[local..local + columns])
            .enumerate()
        {
            let sum = [0, 1, 2].map(|channel| sums[channel][local + lane]);
            if z <= 0.0 || sum.iter().all(|value| *value <= 0.0) {
                continue;
            }
            *pixel = pack(brightened(unpack(*pixel), &sum, ambient));
        }
    }
}

/// Add what `light` gives one row of a tile (`depth`: its pixels' view depths, `0` for the
/// sky; `rays`: their columns' rays) to `sums` from `offset`, in lanes `first..=last`.
///
/// Every lane is computed the same way and those that get nothing are masked to `0` at the
/// end (which adds nothing to a sum), so the loop has no branches to keep it from being
/// vectorized. The arithmetic is exactly that of testing each pixel on its own (as
/// `light_naive` does in tests): a pixel at least `radius` away in depth is at least
/// `radius` away, so the distance test alone decides.
#[allow(clippy::too_many_arguments)] // One row: the light, its rays and depths, and the sums.
#[inline]
fn light_row(
    light: &Prepared,
    rays: &[f64; LIGHT_TILE],
    ray_y: f64,
    depth: &[f64],
    (first, last): (usize, usize),
    sums: &mut [[f64; LIGHT_TILE * LIGHT_TILE]; 3],
    offset: usize,
) {
    let center = light.center;
    let reach = light.reach;
    let levels = f64::from(light.bands);
    let mut ks = [0.0; LIGHT_TILE];
    for (lane, (k, (&z, &ray_x))) in ks.iter_mut().zip(depth.iter().zip(rays)).enumerate() {
        let delta = Vec3::new(
            ray_x.mul_add(z, -center[0]),
            ray_y.mul_add(z, -center[1]),
            z - center[2],
        );
        let distance = delta.dot(delta);
        let falloff = 1.0 - distance / reach;
        let mut value = falloff * falloff;
        if let Some((axis, inner, outer)) = light.spot {
            let length = distance.sqrt();
            let cosine = if length > 0.0 {
                delta.dot(axis) / length
            } else {
                1.0
            };
            value *= smooth(outer, inner, cosine);
        }
        if light.bands > 0 {
            let level = (value * levels).round();
            // A lit pixel's strength is at most 1, so its level at most the bands; anything
            // else here is masked below.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let index = (level as usize).min(STEPS);
            value = if light.bands as usize <= STEPS {
                light.steps[index]
            } else {
                level / levels
            };
        }
        let inside = z > 0.0 && distance < reach && lane >= first && lane <= last;
        *k = if inside && value > 0.0 { value } else { 0.0 };
    }
    for (channel, scale) in sums.iter_mut().zip(light.scale) {
        for (sum, k) in channel[offset..offset + LIGHT_TILE].iter_mut().zip(ks) {
            *sum = k.mul_add(scale, *sum);
        }
    }
}

/// `pixel` brightened by the light `sum` gathered over `ambient`.
fn brightened(pixel: Rgb, sum: &[f64; 3], ambient: f64) -> Rgb {
    let lit = |channel: u8, sum: f64| {
        let value = f64::from(channel) * (sum / ambient + 1.0);
        // Clamped into 0..=255 first.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let byte = value.round().clamp(0.0, 255.0) as u8;
        byte
    };
    Rgb::new(
        lit(pixel.r, sum[0]),
        lit(pixel.g, sum[1]),
        lit(pixel.b, sum[2]),
    )
}

/// A streak's two ends projected, cut to the near and far planes; `None` when nothing of it
/// lies between them or it is not finite.
fn streak_ends(view: &View, streak: &Streak) -> Option<(StreakEnd, StreakEnd)> {
    if streak.coverage.is_nan() || streak.coverage <= 0.0 {
        return None;
    }
    let camera = view.camera();
    let mut a = view.to_camera(streak.from);
    let mut b = view.to_camera(streak.to);
    if !a.iter().chain(&b).all(|value| value.is_finite()) {
        return None;
    }
    // Cut to `near ≤ z ≤ far`, moving the end outside along the segment.
    for (limit, keep_above) in [(camera.near, true), (camera.far, false)] {
        let outside = |point: &[f64; 3]| {
            if keep_above {
                point[2] < limit
            } else {
                point[2] > limit
            }
        };
        match (outside(&a), outside(&b)) {
            (true, true) => return None,
            (false, false) => {}
            (a_out, _) => {
                let (from, to) = if a_out { (b, a) } else { (a, b) };
                let t = (limit - from[2]) / (to[2] - from[2]);
                let cut = std::array::from_fn(|k| (to[k] - from[k]).mul_add(t, from[k]));
                if a_out {
                    a = cut;
                } else {
                    b = cut;
                }
            }
        }
    }
    let lens = view.lens();
    let width = if streak.width.is_finite() {
        streak.width.max(0.0)
    } else {
        0.0
    };
    let least = if streak.min_pixels.is_finite() {
        streak.min_pixels.max(0.0)
    } else {
        1.0
    };
    let project = |[right, up, depth]: [f64; 3]| {
        let inverse = 1.0 / depth;
        StreakEnd {
            x: (lens.fx * right).mul_add(inverse, lens.cx),
            y: (-lens.fy * up).mul_add(inverse, lens.cy),
            inverse,
            half: (width * lens.fx * inverse).max(least) * 0.5,
        }
    };
    let (tail, head) = (project(a), project(b));
    // Far outside the buffer a pixel position stops being exact; nothing there shows.
    let bound = f64::from(1_u32 << 24);
    [tail.x, tail.y, head.x, head.y]
        .iter()
        .all(|value| value.abs() < bound)
        .then_some((tail, head))
}

/// The pixel rectangle (`x0, x1, y0, y1`, inclusive) a sphere at camera-space `center` of
/// `radius` can cover: its bounding box's projection, or every pixel when it reaches the
/// near plane; `None` when it misses the buffer.
fn reach_rect(view: &View, center: [f64; 3], radius: f64) -> Option<(u16, u16, u16, u16)> {
    let lens = view.lens();
    let pixels = view.pixels();
    let near = center[2] - radius;
    if near <= view.camera().near {
        return Some((0, pixels.width - 1, 0, pixels.height - 1));
    }
    let project = |offset: f64, focal: f64, principal: f64, sign: f64| {
        let a = sign * focal * offset / near;
        let b = sign * focal * offset / (center[2] + radius);
        (principal + a.min(b), principal + a.max(b))
    };
    let (left, _) = project(center[0] - radius, lens.fx, lens.cx, 1.0);
    let (_, right) = project(center[0] + radius, lens.fx, lens.cx, 1.0);
    let (top, _) = project(center[1] + radius, lens.fy, lens.cy, -1.0);
    let (_, bottom) = project(center[1] - radius, lens.fy, lens.cy, -1.0);
    let (x0, x1) = span(
        f64::midpoint(left, right),
        (right - left) * 0.5,
        pixels.width,
    )?;
    let (y0, y1) = span(
        f64::midpoint(top, bottom),
        (bottom - top) * 0.5,
        pixels.height,
    )?;
    Some((x0, x1, y0, y1))
}

/// [`Rasterizer::light`] the plain way, for tests: every light visits every pixel of its
/// sphere's rectangle, summing into a buffer the size of the frame.
#[cfg(test)]
pub(super) fn light_naive(
    frame: &mut FrameBuffer,
    view: &View,
    environment: &Environment,
    lights: &[PointLight],
) {
    if frame.pixels() != view.pixels() || lights.is_empty() {
        return;
    }
    let ambient = if environment.ambient.is_finite() {
        environment.ambient.max(0.05)
    } else {
        1.0
    };
    let pixels = frame.pixels();
    let mut gathered = vec![[0.0; 3]; usize::from(pixels.width) * usize::from(pixels.height)];
    for light in lights {
        gather(&mut gathered, frame, view, light);
    }
    for ((pixel, sum), &inverse) in frame.color.iter_mut().zip(&gathered).zip(&frame.depth) {
        if inverse <= 0.0 || sum.iter().all(|value| *value <= 0.0) {
            continue;
        }
        *pixel = pack(brightened(unpack(*pixel), sum, ambient));
    }
}

/// Add what `light` gives each covered pixel of `frame` within its reach to `gathered`.
#[cfg(test)]
fn gather(gathered: &mut [[f64; 3]], frame: &FrameBuffer, view: &View, light: &PointLight) {
    let radius = light.radius;
    if !(radius.is_finite() && radius > 0.0 && light.intensity.is_finite())
        || light.intensity <= 0.0
    {
        return;
    }
    let camera = view.camera();
    let center = view.to_camera(light.position);
    if !center.iter().all(|value| value.is_finite())
        || center[2] + radius < camera.near
        || center[2] - radius > camera.far
    {
        return;
    }
    let spot = light.spot.and_then(|spot| {
        let tip = view.to_camera(light.position + spot.direction);
        let axis =
            Vec3::new(tip[0] - center[0], tip[1] - center[1], tip[2] - center[2]).normalized()?;
        Some((axis, spot.inner, spot.outer))
    });
    let Some((x0, x1, y0, y1)) = reach_rect(view, center, radius) else {
        return;
    };
    let lens = view.lens();
    let width = usize::from(frame.pixels().width);
    let scale = [light.color.r, light.color.g, light.color.b]
        .map(|channel| light.intensity * f64::from(channel) / 255.0);
    let reach = radius * radius;
    for py in y0..=y1 {
        let ray_y = -(f64::from(py) + 0.5 - lens.cy) / lens.fy;
        for px in x0..=x1 {
            let index = usize::from(py) * width + usize::from(px);
            let inverse = frame.depth.get(index).copied().unwrap_or(0.0);
            if inverse <= 0.0 {
                continue;
            }
            let z = 1.0 / inverse;
            if (z - center[2]).abs() >= radius {
                continue;
            }
            let ray_x = (f64::from(px) + 0.5 - lens.cx) / lens.fx;
            let delta = Vec3::new(
                ray_x.mul_add(z, -center[0]),
                ray_y.mul_add(z, -center[1]),
                z - center[2],
            );
            let distance = delta.dot(delta);
            if distance >= reach {
                continue;
            }
            let falloff = 1.0 - distance / reach;
            let mut k = falloff * falloff;
            if let Some((axis, inner, outer)) = spot {
                let length = libm::sqrt(distance);
                let cosine = if length > 0.0 {
                    delta.dot(axis) / length
                } else {
                    1.0
                };
                k *= smooth(outer, inner, cosine);
            }
            if light.bands > 0 {
                let levels = f64::from(light.bands);
                k = (k * levels).round() / levels;
            }
            if k <= 0.0 {
                continue;
            }
            if let Some(sum) = gathered.get_mut(index) {
                for (sum, scale) in sum.iter_mut().zip(scale) {
                    *sum = k.mul_add(scale, *sum);
                }
            }
        }
    }
}
