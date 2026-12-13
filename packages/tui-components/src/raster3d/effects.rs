//! Point sprites (small squares facing the camera: sparks, smoke, glows) and point lights
//! added to a drawn frame through its depth buffer.

use bmux_color::Rgb;

use super::frame::FrameBuffer;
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
        }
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
            frame.resize(view.cells());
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
        let (radius_x, radius_y) = (
            size * 0.5 * lens.fx * inverse,
            size * 0.5 * lens.fy * inverse,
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
                    *pixel = sprite.color;
                }
                if let Some(tag) = frame.tags.get_mut(index) {
                    *tag = sprite.tag;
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
    /// `c · (1 + sum / ambient)`, clamped. The ambient is taken as at least `0.05`. A light
    /// only visits the pixels its sphere of reach can cover on screen, so many small lights
    /// stay cheap; the sum is kept in this rasterizer's scratch, sized once.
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
        let pixels = frame.pixels();
        self.gathered.clear();
        self.gathered.resize(
            usize::from(pixels.width) * usize::from(pixels.height),
            [0.0; 3],
        );
        let mut any = false;
        for light in lights {
            any |= gather(&mut self.gathered, frame, view, light);
        }
        if !any {
            return;
        }
        for ((pixel, sum), &inverse) in frame.color.iter_mut().zip(&self.gathered).zip(&frame.depth)
        {
            if inverse <= 0.0 || sum.iter().all(|value| *value <= 0.0) {
                continue;
            }
            let lit = |channel: u8, sum: f64| {
                let value = f64::from(channel) * (sum / ambient + 1.0);
                // Clamped into 0..=255 first.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let byte = value.round().clamp(0.0, 255.0) as u8;
                byte
            };
            *pixel = Rgb::new(
                lit(pixel.r, sum[0]),
                lit(pixel.g, sum[1]),
                lit(pixel.b, sum[2]),
            );
        }
    }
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

/// Add what `light` gives each covered pixel of `frame` within its reach to `gathered`;
/// whether it gave any.
fn gather(gathered: &mut [[f64; 3]], frame: &FrameBuffer, view: &View, light: &PointLight) -> bool {
    let radius = light.radius;
    if !(radius.is_finite() && radius > 0.0 && light.intensity.is_finite())
        || light.intensity <= 0.0
    {
        return false;
    }
    let camera = view.camera();
    let center = view.to_camera(light.position);
    if !center.iter().all(|value| value.is_finite())
        || center[2] + radius < camera.near
        || center[2] - radius > camera.far
    {
        return false;
    }
    let spot = light.spot.and_then(|spot| {
        let tip = view.to_camera(light.position + spot.direction);
        let axis =
            Vec3::new(tip[0] - center[0], tip[1] - center[1], tip[2] - center[2]).normalized()?;
        Some((axis, spot.inner, spot.outer))
    });
    let Some((x0, x1, y0, y1)) = reach_rect(view, center, radius) else {
        return false;
    };
    let lens = view.lens();
    let width = usize::from(frame.pixels().width);
    let scale = [light.color.r, light.color.g, light.color.b]
        .map(|channel| light.intensity * f64::from(channel) / 255.0);
    let reach = radius * radius;
    let mut any = false;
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
                any = true;
            }
        }
    }
    any
}
