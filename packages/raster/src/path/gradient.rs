//! Linear and two-point conical (radial) gradient shaders with pad / reflect / repeat
//! spread, for [`Paint::Shader`](super::Paint::Shader).
//!
//! Colours are interpolated in straight (unpremultiplied) sRGB and premultiplied on
//! output, as Skia, Chrome and Firefox do for SVG and Canvas gradients. Each gradient
//! precomputes a 1024-entry colour table, so evaluation is a transform, a parameter
//! solve and a table lookup.

use super::{Point, Transform};
use crate::lanes::round_positive;

/// How a gradient continues outside its 0..=1 parameter range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Spread {
    /// Extend the end colours.
    #[default]
    Pad,
    /// Mirror back and forth.
    Reflect,
    /// Start over.
    Repeat,
}

/// A colour stop: offset in 0..=1 and a straight-alpha RGBA colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    /// Position along the gradient.
    pub offset: f32,
    /// Straight-alpha RGBA.
    pub color: [f32; 4],
}

/// The gradient geometry in gradient space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientShape {
    /// Along the line from `start` (t = 0) to `end` (t = 1).
    Linear {
        /// Start point.
        start: Point,
        /// End point.
        end: Point,
    },
    /// Interpolating circles from (`start`, `start_radius`) at t = 0 to (`end`,
    /// `end_radius`) at t = 1 (the Canvas / SVG 2 two-point conical gradient).
    Radial {
        /// Start (focal) centre.
        start: Point,
        /// Start radius.
        start_radius: f32,
        /// End centre.
        end: Point,
        /// End radius.
        end_radius: f32,
    },
}

const LUT_SIZE: usize = 1024;

/// The colour space gradient stops are interpolated in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Interpolation {
    /// Gamma-encoded sRGB (the default).
    #[default]
    Srgb,
    /// Linear-light RGB.
    LinearRgb,
}

fn to_linear(c: f32) -> f32 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        libm::powf((c + 0.055) / 1.055, 2.4)
    }
}

fn to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055f32.mul_add(libm::powf(c, 1.0 / 2.4), -0.055)
    }
}

/// A gradient ready to evaluate at device pixels.
#[derive(Debug, Clone)]
pub struct Gradient {
    shape: GradientShape,
    spread: Spread,
    /// Device space to gradient space.
    inverse: Transform,
    /// The colours along the gradient, and transparent for where it is undefined.
    lut: Vec<[u8; 4]>,
}

impl Gradient {
    /// A gradient whose geometry is mapped to device space by `transform`. Returns `None`
    /// without stops or with a non-invertible transform.
    #[must_use]
    pub fn new(
        shape: GradientShape,
        stops: &[GradientStop],
        spread: Spread,
        transform: &Transform,
    ) -> Option<Self> {
        Self::with_interpolation(shape, stops, spread, transform, Interpolation::Srgb)
    }

    /// Like [`Gradient::new`], interpolating colours in the given space (SVG
    /// `color-interpolation`).
    #[must_use]
    pub fn with_interpolation(
        shape: GradientShape,
        stops: &[GradientStop],
        spread: Spread,
        transform: &Transform,
        interpolation: Interpolation,
    ) -> Option<Self> {
        if stops.is_empty() {
            return None;
        }
        let inverse = transform.invert()?;
        let linear = interpolation == Interpolation::LinearRgb;
        let converted: Vec<GradientStop> = if linear {
            stops
                .iter()
                .map(|s| GradientStop {
                    offset: s.offset,
                    color: [
                        to_linear(s.color[0]),
                        to_linear(s.color[1]),
                        to_linear(s.color[2]),
                        s.color[3],
                    ],
                })
                .collect()
        } else {
            stops.to_vec()
        };
        let mut lut = Vec::with_capacity(LUT_SIZE + 1);
        for i in 0..LUT_SIZE {
            #[allow(clippy::cast_precision_loss)] // Table indices are small.
            let t = i as f32 / (LUT_SIZE - 1) as f32;
            let mut c = sample(&converted, t);
            if linear {
                c = [to_srgb(c[0]), to_srgb(c[1]), to_srgb(c[2]), c[3]];
            }
            lut.push(premultiplied(c));
        }
        lut.push([0; 4]);
        Some(Self {
            shape,
            spread,
            inverse,
            lut,
        })
    }

    /// The premultiplied colour at the device point (`x`, `y`) (transparent where a
    /// conical gradient is undefined).
    #[must_use]
    pub fn color_at(&self, x: f32, y: f32) -> [u8; 4] {
        self.lut[self.index_at(x, y) as usize]
    }

    /// The colours at the device points from (`x`, `y`) on, one apart.
    pub(super) fn row(&self, x: f32, y: f32, out: &mut [[u8; 4]]) {
        color_row(self, x, y, out);
    }

    /// The place in `lut` of the colour at the device point (`x`, `y`).
    #[inline(always)]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn index_at(&self, x: f32, y: f32) -> u32 {
        let (gx, gy) = self.inverse.apply(x, y);
        let t = self.parameter(gx, gy);
        let t = match self.spread {
            Spread::Pad => t.clamp(0.0, 1.0),
            Spread::Repeat => t - t.floor(),
            Spread::Reflect => {
                let m = t.rem_euclid(2.0);
                if m > 1.0 { 2.0 - m } else { m }
            }
        };
        if t.is_finite() {
            (round_positive(t * (LUT_SIZE - 1) as f32) as u32).min(LUT_SIZE as u32 - 1)
        } else {
            LUT_SIZE as u32
        }
    }

    /// The gradient parameter at a point in gradient space, NaN where it is undefined.
    #[inline(always)]
    fn parameter(&self, x: f32, y: f32) -> f32 {
        match self.shape {
            GradientShape::Linear { start, end } => {
                let (dx, dy) = (end.x - start.x, end.y - start.y);
                let len2 = dx.mul_add(dx, dy * dy);
                if len2 <= f32::EPSILON {
                    return 1.0;
                }
                (x - start.x).mul_add(dx, (y - start.y) * dy) / len2
            }
            GradientShape::Radial {
                start,
                start_radius,
                end,
                end_radius,
            } => {
                let (cdx, cdy) = (f64::from(end.x - start.x), f64::from(end.y - start.y));
                let (pdx, pdy) = (f64::from(x - start.x), f64::from(y - start.y));
                let r0 = f64::from(start_radius);
                let dr = f64::from(end_radius - start_radius);
                let a = cdx.mul_add(cdx, cdy * cdy) - dr * dr;
                let b = pdx.mul_add(cdx, pdy * cdy) + r0 * dr;
                let c = pdx.mul_add(pdx, pdy * pdy) - r0 * r0;
                let radius_ok = |t: f64| dr.mul_add(t, r0) >= 0.0;
                #[allow(clippy::cast_possible_truncation)]
                if a.abs() < 1e-9 {
                    if b.abs() < 1e-12 {
                        return f32::NAN;
                    }
                    let t = c / (2.0 * b);
                    return if radius_ok(t) { t as f32 } else { f32::NAN };
                }
                let disc = b.mul_add(b, -(a * c));
                if disc < 0.0 {
                    return f32::NAN;
                }
                let s = disc.sqrt();
                let (t1, t2) = ((b + s) / a, (b - s) / a);
                let (hi, lo) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
                #[allow(clippy::cast_possible_truncation)]
                if radius_ok(hi) {
                    hi as f32
                } else if radius_ok(lo) {
                    lo as f32
                } else {
                    f32::NAN
                }
            }
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// [`Gradient::row`].
    fn color_row(gradient: &Gradient, x: f32, y: f32, out: &mut [[u8; 4]]) {
        const LANES: usize = 8;
        let lut = gradient.lut.as_slice();
        // The places first, side by side, then the look-ups.
        let mut places = [0; LANES];
        #[allow(clippy::cast_precision_loss)] // Pixel coordinates are small.
        for (n, out) in out.chunks_mut(LANES).enumerate() {
            for (i, place) in places.iter_mut().enumerate() {
                *place = gradient.index_at(x + (n * LANES + i) as f32, y);
            }
            for (out, &place) in out.iter_mut().zip(&places) {
                *out = lut[place as usize];
            }
        }
    }
}

fn sample(stops: &[GradientStop], t: f32) -> [f32; 4] {
    let first = stops[0];
    if t <= first.offset {
        return first.color;
    }
    for w in stops.windows(2) {
        let (a, b) = (w[0], w[1]);
        if t <= b.offset {
            let span = b.offset - a.offset;
            if span <= f32::EPSILON {
                return b.color;
            }
            let f = (t - a.offset) / span;
            return std::array::from_fn(|i| (b.color[i] - a.color[i]).mul_add(f, a.color[i]));
        }
    }
    stops[stops.len() - 1].color
}

fn premultiplied(c: [f32; 4]) -> [u8; 4] {
    let a = c[3].clamp(0.0, 1.0);
    // Clamped to 0..=255 before conversion.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [q(c[0] * a), q(c[1] * a), q(c[2] * a), q(a)]
}

#[cfg(test)]
mod tests {
    use bmux_cpu_dispatch::testing::assert_tiers_equal;

    use super::*;

    fn stops() -> Vec<GradientStop> {
        vec![
            GradientStop {
                offset: 0.0,
                color: [1.0, 0.0, 0.0, 1.0],
            },
            GradientStop {
                offset: 1.0,
                color: [0.0, 0.0, 1.0, 1.0],
            },
        ]
    }

    #[test]
    fn every_tier_colors_a_row_alike() {
        let circles = |x, y, start_radius, end_radius| GradientShape::Radial {
            start: Point::new(x, y),
            start_radius,
            end: Point::new(40.0, 30.0),
            end_radius,
        };
        let shapes = [
            GradientShape::Linear {
                start: Point::new(11.0, 7.0),
                end: Point::new(60.0, 31.0),
            },
            GradientShape::Linear {
                start: Point::new(3.0, 3.0),
                end: Point::new(3.0, 3.0),
            },
            circles(30.0, 28.0, 2.0, 35.0),
            // A cone, undefined outside; a strip; nothing at all.
            circles(5.0, 5.0, 1.0, 9.0),
            circles(5.0, 5.0, 9.0, 9.0),
            circles(40.0, 30.0, 9.0, 9.0),
        ];
        let transform = Transform {
            m: [1.3, 0.2, -0.4, 0.9, 5.0, -3.0],
        };
        let gradients = shapes.into_iter().flat_map(|shape| {
            [Spread::Pad, Spread::Reflect, Spread::Repeat]
                .map(|spread| Gradient::new(shape, &stops(), spread, &transform).unwrap())
        });
        assert_tiers_equal(
            |gradient| {
                let mut colors = Vec::new();
                for y in 0..60_u8 {
                    let y = f32::from(y) * 1.7 + 0.5;
                    let mut row = [[0; 4]; 99];
                    gradient.row(-20.5, y, &mut row);
                    for (x, color) in (0..99_u8).zip(row) {
                        assert_eq!(color, gradient.color_at(f32::from(x) - 20.5, y));
                    }
                    colors.extend(row);
                }
                colors
            },
            gradients,
        );
    }

    #[test]
    fn linear_gradient_interpolates_and_spreads() {
        let shape = GradientShape::Linear {
            start: Point::new(0.0, 0.0),
            end: Point::new(10.0, 0.0),
        };
        let g = Gradient::new(shape, &stops(), Spread::Pad, &Transform::IDENTITY).unwrap();
        assert_eq!(g.color_at(0.0, 0.0), [255, 0, 0, 255]);
        assert_eq!(g.color_at(-5.0, 3.0), [255, 0, 0, 255]);
        assert_eq!(g.color_at(20.0, 0.0), [0, 0, 255, 255]);
        let mid = g.color_at(5.0, 0.0);
        assert!(mid[0].abs_diff(128) <= 1 && mid[2].abs_diff(128) <= 1);
        let r = Gradient::new(shape, &stops(), Spread::Reflect, &Transform::IDENTITY).unwrap();
        assert_eq!(r.color_at(20.0, 0.0), [255, 0, 0, 255]);
        let p = Gradient::new(shape, &stops(), Spread::Repeat, &Transform::IDENTITY).unwrap();
        assert_eq!(p.color_at(10.0001, 0.0)[0], 255);
    }

    #[test]
    fn radial_gradient_matches_circles() {
        let shape = GradientShape::Radial {
            start: Point::new(0.0, 0.0),
            start_radius: 0.0,
            end: Point::new(0.0, 0.0),
            end_radius: 10.0,
        };
        let g = Gradient::new(shape, &stops(), Spread::Pad, &Transform::IDENTITY).unwrap();
        assert_eq!(g.color_at(0.0, 0.0), [255, 0, 0, 255]);
        let edge = g.color_at(10.0, 0.0);
        assert_eq!(edge, [0, 0, 255, 255]);
        let half = g.color_at(0.0, 5.0);
        assert!(half[0].abs_diff(128) <= 1);
    }
}
