//! Point sprites (small squares facing the camera: sparks, smoke, glows), streaks (strokes
//! between two points: rain, trails) and point lights added to a drawn frame through its
//! depth buffer.

// The light's kernels are compiled with the features of the tier that runs them, which only
// inlining into the dispatched one does (see `bmux_cpu_dispatch`'s documentation).
#![allow(clippy::inline_always)]

use bmux_color::Rgb;

use super::fill::{
    BLOCK, Bounds, Disc, Look, Prim, Stroke, StrokeEnd, Target, array, brighten, map, mask,
    rounded, select,
};
use super::frame::{FrameBuffer, pack};
use super::raster::{Geometry, Rasterizer};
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
#[inline(always)]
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

/// The samples a sprite or streak may cover along one axis, `samples` to a pixel: those whose
/// centres lie within `radius` of `center` (both in pixels), or all of the pixel containing
/// `center` when no pixel's centre does; `None` when outside `0..size` samples. With one sample
/// to a pixel this is [`span`].
#[inline(always)]
fn covered(center: f64, radius: f64, size: u16, samples: u16) -> Option<(u16, u16)> {
    let scale = f64::from(samples);
    let dot = (center - radius - 0.5).ceil() > (center + radius - 0.5).floor();
    if samples == 1 || !dot {
        return span(center * scale, radius * scale, size);
    }
    // Between the centres of the pixel's first and last samples.
    let half = scale * 0.5;
    span(center.floor().mul_add(scale, half), half - 0.5, size)
}

/// `t` eased from `0` at `low` to `1` at `high` (a smoothstep).
#[inline(always)]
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
        Self::fit(frame, view, environment);
        self.geometry.clear();
        prepare_sprite(&mut self.geometry, view, sprite);
        self.fill(frame, None);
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
        Self::fit(frame, view, environment);
        self.geometry.clear();
        prepare_streak(&mut self.geometry, view, streak);
        self.fill(frame, None);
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
        if frame.pixels() != view.pixels() {
            return;
        }
        let LightScratch { lights: all, tile } = &mut self.lighting;
        if all.prepare(view, environment, lights)
            && let Some(mut target) = frame.target()
        {
            light_window(all, tile, &mut target);
        }
    }
}

/// Prepare `sprite`.
#[inline(always)]
pub(super) fn prepare_sprite(geometry: &mut Geometry, view: &View, sprite: &Sprite) {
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
        geometry.stats.instances_culled += 1;
        return;
    }
    let lens = view.lens();
    let inverse = 1.0 / depth;
    let (x, y) = (
        (lens.fx * right).mul_add(inverse, lens.cx),
        (-lens.fy * up).mul_add(inverse, lens.cy),
    );
    let (pixels, samples) = (view.pixels(), view.samples());
    let scale = samples.map(f64::from);
    // Sizes in pixels are the same however many samples a pixel has.
    let (x, y) = (x / scale[0], y / scale[1]);
    let least = if sprite.min_pixels.is_finite() {
        sprite.min_pixels.max(0.0) * 0.5
    } else {
        0.0
    };
    let (radius_x, radius_y) = (
        (size * 0.5 * lens.fx * inverse / scale[0]).max(least),
        (size * 0.5 * lens.fy * inverse / scale[1]).max(least),
    );
    let (Some((x0, x1)), Some((y0, y1))) = (
        covered(x, radius_x, pixels.width, samples[0]),
        covered(y, radius_y, pixels.height, samples[1]),
    ) else {
        geometry.stats.instances_culled += 1;
        return;
    };
    geometry.stats.instances_drawn += 1;
    let disc = Disc {
        x: x * scale[0],
        y: y * scale[1],
        radius_x: radius_x.max(0.5) * scale[0],
        radius_y: radius_y.max(0.5) * scale[1],
        inverse,
        // A disc keeps the pixels whose centres lie within it (always the one under its
        // centre, so a small one stays a dot).
        round: sprite.round && x1 - x0 >= samples[0] && y1 - y0 >= samples[1],
        coverage: sprite.coverage,
        tag: sprite.tag,
    };
    let bounds = Bounds { x0, x1, y0, y1 };
    geometry.push(Prim::other(bounds, pack(sprite.color)), Look::Disc(disc));
}

/// Prepare `streak`.
#[inline(always)]
pub(super) fn prepare_streak(geometry: &mut Geometry, view: &View, streak: &Streak) {
    let Some((tail, head)) = streak_ends(view, streak) else {
        geometry.stats.instances_culled += 1;
        return;
    };
    let (pixels, samples) = (view.pixels(), view.samples());
    let reach = tail.half.max(head.half);
    let (Some((x0, x1)), Some((y0, y1))) = (
        covered(
            f64::midpoint(tail.x.min(head.x), tail.x.max(head.x)),
            (tail.x - head.x).abs().mul_add(0.5, reach),
            pixels.width,
            samples[0],
        ),
        covered(
            f64::midpoint(tail.y.min(head.y), tail.y.max(head.y)),
            (tail.y - head.y).abs().mul_add(0.5, reach),
            pixels.height,
            samples[1],
        ),
    ) else {
        geometry.stats.instances_culled += 1;
        return;
    };
    geometry.stats.instances_drawn += 1;
    let stroke = Stroke {
        tail,
        head,
        colors: [streak.tail, streak.color].map(|color| [color.r, color.g, color.b].map(f64::from)),
        coverage: streak.coverage,
        tag: streak.tag,
        sample: samples.map(|samples| 1.0 / f64::from(samples)),
    };
    let bounds = Bounds { x0, x1, y0, y1 };
    geometry.push(Prim::other(bounds, 0), Look::Stroke(stroke));
}

/// Pixels per side of the square tiles [`Rasterizer::light`] visits the buffer in.
pub const LIGHT_TILE: usize = 16;

/// [`Rasterizer::light`]'s scratch.
#[derive(Debug, Clone, Default)]
pub(super) struct LightScratch {
    lights: Lights,
    tile: LightTile,
}

impl LightScratch {
    pub(super) const fn new() -> Self {
        Self {
            lights: Lights::new(),
            tile: LightTile::new(),
        }
    }
}

/// A frame's lights in camera space, and the rays through each pixel column and row.
#[derive(Debug, Clone, Default)]
pub(super) struct Lights {
    prepared: Vec<Prepared>,
    rays_x: Vec<f64>,
    rays_y: Vec<f64>,
    ambient: f64,
}

impl Lights {
    const fn new() -> Self {
        Self {
            prepared: Vec::new(),
            rays_x: Vec::new(),
            rays_y: Vec::new(),
            ambient: 1.0,
        }
    }

    /// Take the `lights` of a frame seen through `view`; whether any may light it.
    pub(super) fn prepare(
        &mut self,
        view: &View,
        environment: &Environment,
        lights: &[PointLight],
    ) -> bool {
        self.prepared.clear();
        self.prepared
            .extend(lights.iter().filter_map(|light| prepare(view, light)));
        if self.prepared.is_empty() {
            return false;
        }
        self.ambient = if environment.ambient.is_finite() {
            environment.ambient.max(0.05)
        } else {
            1.0
        };
        let (pixels, lens) = (view.pixels(), view.lens());
        self.rays_x.clear();
        self.rays_x
            .extend((0..pixels.width).map(|px| (f64::from(px) + 0.5 - lens.cx) / lens.fx));
        self.rays_y.clear();
        self.rays_y
            .extend((0..pixels.height).map(|py| -(f64::from(py) + 0.5 - lens.cy) / lens.fy));
        true
    }
}

/// One tile's lights, depths and sums.
#[derive(Debug, Clone)]
pub(super) struct LightTile {
    binned: Vec<usize>,
    depth: [f64; LIGHT_TILE * LIGHT_TILE],
    sums: [[f64; LIGHT_TILE * LIGHT_TILE]; 3],
}

impl Default for LightTile {
    fn default() -> Self {
        Self::new()
    }
}

impl LightTile {
    const fn new() -> Self {
        Self {
            binned: Vec::new(),
            depth: [0.0; LIGHT_TILE * LIGHT_TILE],
            sums: [[0.0; LIGHT_TILE * LIGHT_TILE]; 3],
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma];
    /// Light the pixels of `target`, whose top left lies at a multiple of [`LIGHT_TILE`].
    pub(super) fn light_window(lights: &Lights, tile: &mut LightTile, target: &mut Target<'_>) {
        let side = u16::try_from(LIGHT_TILE).unwrap_or(u16::MAX);
        for top in (0..target.height).step_by(LIGHT_TILE) {
            let bottom = top.saturating_add(side - 1).min(target.height - 1);
            for left in (0..target.width).step_by(LIGHT_TILE) {
                let right = left.saturating_add(side - 1).min(target.width - 1);
                light_tile(lights, tile, target, (left, right, top, bottom));
            }
        }
    }
}

/// A light in camera space, with what bounds it.
#[derive(Debug, Clone, Copy)]
struct Prepared {
    center: [f64; 3],
    reach: f64,
    spot: Option<(Vec3, f64, f64)>,
    scale: [f64; 3],
    bands: u32,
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
    Some(Prepared {
        center,
        reach: radius * radius,
        spot,
        scale,
        bands: light.bands,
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

/// Light the pixels `(left, right, top, bottom)` (inclusive) of `target`, a tile of them.
#[inline(always)]
fn light_tile(
    lights: &Lights,
    tile: &mut LightTile,
    target: &mut Target<'_>,
    (left, right, top, bottom): (u16, u16, u16, u16),
) {
    let LightTile {
        binned,
        depth,
        sums,
    } = tile;
    let prepared = &lights.prepared;
    let (x0, x1) = (target.x + left, target.x + right);
    let (y0, y1) = (target.y + top, target.y + bottom);
    binned.clear();
    binned.extend(prepared.iter().enumerate().filter_map(|(index, light)| {
        let (lx0, lx1, ly0, ly1) = light.rect;
        (lx0 <= x1 && lx1 >= x0 && ly0 <= y1 && ly1 >= y0).then_some(index)
    }));
    if binned.is_empty() {
        return;
    }
    let columns = usize::from(right - left) + 1;
    // Each covered pixel's depth, once; the sky's is 0.
    let (mut near, mut far) = (f64::INFINITY, 0.0_f64);
    for (py, out) in (top..=bottom).zip(depth.as_chunks_mut::<LIGHT_TILE>().0) {
        let start = usize::from(py) * target.stride + usize::from(left);
        let inverse = &target.depth[start..start + columns];
        for (out, &inverse) in out.iter_mut().zip(inverse) {
            let covered = mask(inverse > 0.0);
            let z = 1.0 / inverse;
            let (low, high) = (select(covered, z, f64::INFINITY), select(covered, z, 0.0));
            *out = high;
            near = select(mask(low < near), low, near);
            far = select(mask(high > far), high, far);
        }
        out[columns..].fill(0.0);
    }
    if far <= 0.0 {
        return;
    }
    let (rays_x, rays_y) = (&lights.rays_x, &lights.rays_y);
    // The box every covered pixel's position lies in: `x = ray · z` is extreme at the corners.
    let corners = |low: f64, high: f64| {
        let values = [low * near, low * far, high * near, high * far];
        (
            values.iter().copied().fold(f64::INFINITY, f64::min),
            values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    };
    let (west, east) = corners(rays_x[usize::from(x0)], rays_x[usize::from(x1)]);
    let (down, up) = corners(rays_y[usize::from(y1)], rays_y[usize::from(y0)]);
    let low = [west, down, near];
    let high = [east, up, far];
    binned.retain(|&index| {
        let (center, radius) = prepared[index].bound;
        box_distance(center, low, high) < radius * radius
    });
    if binned.is_empty() {
        return;
    }
    let used = (usize::from(bottom - top) + 1) * LIGHT_TILE;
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
                &depth.as_chunks::<LIGHT_TILE>().0[local / LIGHT_TILE],
                lanes,
                sums,
                local,
            );
        }
    }
    let rows = (left, right, top, bottom);
    show_light(sums, lights.ambient, target, rows);
}

/// Brighten the pixels `(left, right, top, bottom)` of `target` by a tile's `sums`.
#[inline(always)]
fn show_light(
    sums: &[[f64; LIGHT_TILE * LIGHT_TILE]; 3],
    ambient: f64,
    target: &mut Target<'_>,
    (left, right, top, bottom): (u16, u16, u16, u16),
) {
    let columns = usize::from(right - left) + 1;
    for (row, py) in (top..=bottom).enumerate() {
        let start = usize::from(py) * target.stride + usize::from(left);
        let colors = &mut target.color[start..start + columns];
        // What nothing covers got no light, and no light changes nothing.
        let sums = |block: usize| {
            map([0, 1, 2], |channel: usize| {
                sums[channel].as_chunks::<BLOCK>().0[row * LIGHT_TILE / BLOCK + block]
            })
        };
        let (blocks, rest) = colors.as_chunks_mut::<BLOCK>();
        let last = blocks.len();
        for (block, colors) in blocks.iter_mut().enumerate() {
            brighten(colors, sums(block), ambient);
        }
        if !rest.is_empty() {
            let mut colors = [0; BLOCK];
            colors[..rest.len()].copy_from_slice(rest);
            brighten(&mut colors, sums(last), ambient);
            rest.copy_from_slice(&colors[..rest.len()]);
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
#[inline(always)]
fn light_row(
    light: &Prepared,
    rays: &[f64; LIGHT_TILE],
    ray_y: f64,
    depth: &[f64; LIGHT_TILE],
    (first, last): (usize, usize),
    sums: &mut [[f64; LIGHT_TILE * LIGHT_TILE]; 3],
    offset: usize,
) {
    // Which kind of light it is, once for all its pixels.
    let ks = match (light.spot, light.bands > 0) {
        (None, false) => strengths(light, rays, ray_y, depth, |_, _| 1.0, |value| value),
        (None, true) => strengths(light, rays, ray_y, depth, |_, _| 1.0, banded(light.bands)),
        (Some(spot), false) => strengths(light, rays, ray_y, depth, cone(spot), |value| value),
        (Some(spot), true) => strengths(light, rays, ray_y, depth, cone(spot), banded(light.bands)),
    };
    let ks: [f64; LIGHT_TILE] =
        array(|lane| select(mask(lane >= first) & mask(lane <= last), ks[lane], 0.0));
    for (channel, scale) in sums.iter_mut().zip(light.scale) {
        for (sum, k) in channel[offset..offset + LIGHT_TILE].iter_mut().zip(ks) {
            *sum = k.mul_add(scale, *sum);
        }
    }
}

/// A strength rounded to one of `bands` levels. (One at most 1; anything else is masked.)
#[inline(always)]
fn banded(bands: u32) -> impl Fn(f64) -> f64 {
    let levels = f64::from(bands);
    move |value| rounded(value * levels) / levels
}

/// How much of a spot's light goes along `delta` (`distance` long, squared).
#[inline(always)]
fn cone((axis, inner, outer): (Vec3, f64, f64)) -> impl Fn(Vec3, f64) -> f64 {
    move |delta, distance| {
        let length = distance.sqrt();
        let cosine = select(mask(length > 0.0), delta.dot(axis) / length, 1.0);
        smooth(outer, inner, cosine)
    }
}

/// How strongly `light` lights each pixel of a row: `edge` of its falloff, through `round`.
#[inline(always)]
fn strengths(
    light: &Prepared,
    rays: &[f64; LIGHT_TILE],
    ray_y: f64,
    depth: &[f64; LIGHT_TILE],
    edge: impl Fn(Vec3, f64) -> f64,
    round: impl Fn(f64) -> f64,
) -> [f64; LIGHT_TILE] {
    let center = light.center;
    array(|lane| {
        let z = depth[lane];
        let delta = Vec3::new(
            rays[lane].mul_add(z, -center[0]),
            ray_y.mul_add(z, -center[1]),
            z - center[2],
        );
        let distance = delta.dot(delta);
        let falloff = 1.0 - distance / light.reach;
        let value = round(falloff * falloff * edge(delta, distance));
        select(
            mask(z > 0.0) & mask(distance < light.reach) & mask(value > 0.0),
            value,
            0.0,
        )
    })
}

/// `pixel` brightened by the light `sum` gathered over `ambient`.
#[cfg(test)]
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
#[inline(always)]
fn streak_ends(view: &View, streak: &Streak) -> Option<(StrokeEnd, StrokeEnd)> {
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
                let cut = array(|k| (to[k] - from[k]).mul_add(t, from[k]));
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
    let [across, down] = view.samples().map(f64::from);
    let project = |[right, up, depth]: [f64; 3]| {
        let inverse = 1.0 / depth;
        StrokeEnd {
            x: (lens.fx * right).mul_add(inverse, lens.cx) / across,
            y: (-lens.fy * up).mul_add(inverse, lens.cy) / down,
            inverse,
            half: (width * lens.fx * inverse / across).max(least) * 0.5,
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
        *pixel = pack(brightened(super::frame::unpack(*pixel), sum, ambient));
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
