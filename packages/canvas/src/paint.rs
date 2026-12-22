//! Fill and stroke styles: colours, `CanvasGradient` (linear, radial, conic) and
//! `CanvasPattern`, and their evaluation as per-pixel shaders.

use std::sync::Arc;

use crate::color::Rgba;
use crate::error::CanvasError;
use crate::image::{Filter, Image, Region, Wrap};
use crate::matrix::Matrix;

/// The geometry of a gradient.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientKind {
    /// `createLinearGradient(x0, y0, x1, y1)`.
    Linear {
        /// Start point.
        from: (f64, f64),
        /// End point.
        to: (f64, f64),
    },
    /// `createRadialGradient(x0, y0, r0, x1, y1, r1)`.
    Radial {
        /// Start circle centre.
        from: (f64, f64),
        /// Start circle radius.
        r0: f64,
        /// End circle centre.
        to: (f64, f64),
        /// End circle radius.
        r1: f64,
    },
    /// `createConicGradient(startAngle, x, y)`.
    Conic {
        /// Start angle in radians (0 points along +x, increasing clockwise).
        angle: f64,
        /// Centre.
        center: (f64, f64),
    },
}

/// A `CanvasGradient`.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasGradient {
    kind: GradientKind,
    stops: Vec<(f64, Rgba)>,
    /// A stop used a non-legacy colour: interpolate in premultiplied Oklab.
    oklab: bool,
}

impl CanvasGradient {
    /// A gradient without colour stops.
    #[must_use]
    pub const fn new(kind: GradientKind) -> Self {
        Self {
            kind,
            stops: Vec::new(),
            oklab: false,
        }
    }

    /// The geometry.
    #[must_use]
    pub const fn kind(&self) -> GradientKind {
        self.kind
    }

    /// The colour stops in order.
    #[must_use]
    pub fn stops(&self) -> &[(f64, Rgba)] {
        &self.stops
    }

    /// `addColorStop(offset, color)`; stops at equal offsets keep insertion order.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] when `offset` is outside 0..=1 (or not finite), and
    /// [`CanvasError::Syntax`] when `color` does not parse.
    pub fn add_color_stop(&mut self, offset: f64, color: &str) -> Result<(), CanvasError> {
        if !(0.0..=1.0).contains(&offset) {
            return Err(CanvasError::IndexSize);
        }
        let (color, legacy) = Rgba::parse_legacy(color, Rgba::BLACK).ok_or(CanvasError::Syntax)?;
        self.add_color_stop_rgba(offset, color)?;
        self.oklab |= !legacy;
        Ok(())
    }

    /// `addColorStop` with an already parsed colour.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] when `offset` is outside 0..=1.
    pub fn add_color_stop_rgba(&mut self, offset: f64, color: Rgba) -> Result<(), CanvasError> {
        if !(0.0..=1.0).contains(&offset) {
            return Err(CanvasError::IndexSize);
        }
        let index = self.stops.partition_point(|(o, _)| *o <= offset);
        self.stops.insert(index, (offset, color));
        Ok(())
    }

    /// The premultiplied colour at gradient position `t` (stops interpolate unpremultiplied,
    /// as canvases do; positions outside 0..1 take the end colours).
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    #[must_use]
    pub fn color_at(&self, t: f64) -> [f32; 4] {
        let (Some(first), Some(last)) = (self.stops.first(), self.stops.last()) else {
            return [0.0; 4];
        };
        let color = if t <= first.0 {
            to_f32(first.1)
        } else if t >= last.0 {
            to_f32(last.1)
        } else {
            let index = self.stops.partition_point(|(o, _)| *o <= t);
            let (o0, c0) = self.stops[index - 1];
            let (o1, c1) = self.stops[index];
            let span = o1 - o0;
            #[allow(clippy::cast_possible_truncation)] // A 0..1 ratio.
            let f = if span > 0.0 {
                ((t - o0) / span) as f32
            } else {
                1.0
            };
            if self.oklab {
                return oklab_mix(c0, c1, f);
            }
            let (a, b) = (to_f32(c0), to_f32(c1));
            let mix = |k: usize| (b[k] - a[k]).mul_add(f, a[k]);
            // Not `from_fn`, which is not always inlined.
            [mix(0), mix(1), mix(2), mix(3)]
        };
        [
            color[0] * color[3],
            color[1] * color[3],
            color[2] * color[3],
            color[3],
        ]
    }

    /// The gradient position at a point in gradient space, `None` where nothing is painted.
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    #[must_use]
    pub fn position(&self, x: f64, y: f64) -> Option<f64> {
        match self.kind {
            GradientKind::Linear { from, to } => {
                let (dx, dy) = (to.0 - from.0, to.1 - from.1);
                let len2 = dx.mul_add(dx, dy * dy);
                if len2 == 0.0 {
                    return None;
                }
                Some((x - from.0).mul_add(dx, (y - from.1) * dy) / len2)
            }
            GradientKind::Radial { from, r0, to, r1 } => radial_position(from, r0, to, r1, x, y),
            GradientKind::Conic { angle, center } => {
                let theta = libm::atan2(y - center.1, x - center.0) - angle;
                Some((theta / core::f64::consts::TAU).rem_euclid(1.0))
            }
        }
    }

    /// Whether the gradient paints nothing anywhere.
    #[must_use]
    pub fn is_degenerate(&self) -> bool {
        if self.stops.is_empty() {
            return true;
        }
        match self.kind {
            GradientKind::Linear { from, to } => same_point(from, to),
            GradientKind::Radial { from, r0, to, r1 } => {
                same_point(from, to) && (r0 - r1).abs() <= 0.0
            }
            GradientKind::Conic { .. } => false,
        }
    }
}

/// Interpolate two colours in premultiplied Oklab (CSS Color 4), returning premultiplied
/// sRGB.
fn oklab_mix(from: Rgba, to: Rgba, fraction: f32) -> [f32; 4] {
    use bmux_css::values::color::{AbsoluteColor, ColorSpace};
    let lab = |color: Rgba| {
        let alpha = f64::from(color.a) / 255.0;
        let oklab =
            AbsoluteColor::from_rgba8(color.r, color.g, color.b, alpha).to_space(ColorSpace::Oklab);
        let [l, a, b] = oklab.components.map(|k| k.unwrap_or(0.0) * alpha);
        [l, a, b, alpha]
    };
    let (start, end) = (lab(from), lab(to));
    let fraction = f64::from(fraction);
    let mixed: [f64; 4] = std::array::from_fn(|k| (end[k] - start[k]).mul_add(fraction, start[k]));
    let alpha = mixed[3];
    if alpha <= 0.0 {
        return [0.0; 4];
    }
    let color = AbsoluteColor {
        space: ColorSpace::Oklab,
        components: [
            Some(mixed[0] / alpha),
            Some(mixed[1] / alpha),
            Some(mixed[2] / alpha),
        ],
        alpha: Some(alpha),
        legacy: false,
    };
    #[allow(clippy::cast_possible_truncation)] // Channels in 0..1.
    let srgb = color.to_srgb().map(|v| v as f32);
    [
        srgb[0] * srgb[3],
        srgb[1] * srgb[3],
        srgb[2] * srgb[3],
        srgb[3],
    ]
}

fn same_point(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= 0.0 && (a.1 - b.1).abs() <= 0.0
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn to_f32(c: Rgba) -> [f32; 4] {
    [
        f32::from(c.r) / 255.0,
        f32::from(c.g) / 255.0,
        f32::from(c.b) / 255.0,
        f32::from(c.a) / 255.0,
    ]
}

/// The largest ω whose circle passes through (`x`, `y`) with a non-negative radius.
#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
#[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
fn radial_position(
    c0: (f64, f64),
    r0: f64,
    c1: (f64, f64),
    r1: f64,
    x: f64,
    y: f64,
) -> Option<f64> {
    let (cdx, cdy) = (c1.0 - c0.0, c1.1 - c0.1);
    let (pdx, pdy) = (x - c0.0, y - c0.1);
    let dr = r1 - r0;
    let a = cdx.mul_add(cdx, cdy.mul_add(cdy, -(dr * dr)));
    let b = pdx.mul_add(cdx, pdy.mul_add(cdy, r0 * dr));
    let c = pdx.mul_add(pdx, pdy.mul_add(pdy, -(r0 * r0)));
    let radius_ok = |w: f64| dr.mul_add(w, r0) >= 0.0;
    if a.abs() < 1e-12 {
        if b == 0.0 {
            return None;
        }
        let w = c / (2.0 * b);
        return radius_ok(w).then_some(w);
    }
    let disc = b.mul_add(b, -(a * c));
    if disc < 0.0 {
        return None;
    }
    let root = disc.sqrt();
    let (w1, w2) = ((b + root) / a, (b - root) / a);
    let (hi, lo) = if w1 >= w2 { (w1, w2) } else { (w2, w1) };
    if radius_ok(hi) {
        Some(hi)
    } else if radius_ok(lo) {
        Some(lo)
    } else {
        None
    }
}

/// `CanvasPattern` repetition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Repetition {
    /// `repeat` (or the empty string).
    #[default]
    Repeat,
    /// `repeat-x`.
    RepeatX,
    /// `repeat-y`.
    RepeatY,
    /// `no-repeat`.
    NoRepeat,
}

impl Repetition {
    /// Parse the repetition argument of `createPattern`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Syntax`] for anything else.
    pub fn parse(text: &str) -> Result<Self, CanvasError> {
        match text {
            "" | "repeat" => Ok(Self::Repeat),
            "repeat-x" => Ok(Self::RepeatX),
            "repeat-y" => Ok(Self::RepeatY),
            "no-repeat" => Ok(Self::NoRepeat),
            _ => Err(CanvasError::Syntax),
        }
    }
}

/// A `CanvasPattern`.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasPattern {
    image: Image,
    repetition: Repetition,
    transform: Matrix,
}

impl CanvasPattern {
    /// A pattern of `image`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::InvalidState`] for an empty image.
    pub fn new(image: Image, repetition: Repetition) -> Result<Self, CanvasError> {
        if image.is_empty() {
            return Err(CanvasError::InvalidState);
        }
        Ok(Self {
            image,
            repetition,
            transform: Matrix::IDENTITY,
        })
    }

    /// `setTransform(matrix)`; non-finite matrices are ignored.
    pub const fn set_transform(&mut self, m: Matrix) {
        if m.is_finite() {
            self.transform = m;
        }
    }

    /// The pattern matrix.
    #[must_use]
    pub const fn transform(&self) -> Matrix {
        self.transform
    }

    /// The repetition.
    #[must_use]
    pub const fn repetition(&self) -> Repetition {
        self.repetition
    }

    /// The image.
    #[must_use]
    pub const fn image(&self) -> &Image {
        &self.image
    }
}

/// A fill or stroke style.
#[derive(Debug, Clone, PartialEq)]
pub enum Style {
    /// A solid colour.
    Color(Rgba),
    /// A gradient.
    Gradient(Arc<CanvasGradient>),
    /// A pattern.
    Pattern(Arc<CanvasPattern>),
}

impl Default for Style {
    fn default() -> Self {
        Self::Color(Rgba::BLACK)
    }
}

/// A style resolved for one drawing operation: maps device pixel centres to premultiplied
/// colours (0..1).
pub(crate) enum Shader<'a> {
    Solid([f32; 4]),
    Gradient(&'a CanvasGradient, Matrix),
    Pattern {
        image: &'a Image,
        inverse: Matrix,
        filter: Filter,
        wrap: (Wrap, Wrap),
        region: Region,
    },
    Image {
        image: Image,
        inverse: Matrix,
        filter: Filter,
        region: Region,
    },
    None,
}

impl Shader<'_> {
    /// The shader for `style` drawn under the current transform `ctm`.
    pub(crate) fn new<'s>(style: &'s Style, ctm: &Matrix, filter: Filter) -> Shader<'s> {
        match style {
            Style::Color(c) => Shader::Solid(to_premultiplied(*c)),
            Style::Gradient(g) => {
                if g.is_degenerate() {
                    return Shader::None;
                }
                ctm.invert()
                    .map_or(Shader::None, |inv| Shader::Gradient(g, inv))
            }
            Style::Pattern(p) => {
                let Some(inverse) = ctm.multiply(&p.transform).invert() else {
                    return Shader::None;
                };
                let (w, h) = (i64::from(p.image.width()), i64::from(p.image.height()));
                let wrap = match p.repetition {
                    Repetition::Repeat => (Wrap::Repeat, Wrap::Repeat),
                    Repetition::RepeatX => (Wrap::Repeat, Wrap::Transparent),
                    Repetition::RepeatY => (Wrap::Transparent, Wrap::Repeat),
                    Repetition::NoRepeat => (Wrap::Transparent, Wrap::Transparent),
                };
                Shader::Pattern {
                    image: &p.image,
                    inverse,
                    filter,
                    wrap,
                    region: Region {
                        x0: 0,
                        y0: 0,
                        x1: w,
                        y1: h,
                    },
                }
            }
        }
    }

    pub(crate) const fn is_none(&self) -> bool {
        matches!(self, Shader::None)
    }

    /// The colour at device pixel centre (`x`, `y`).
    #[allow(clippy::inline_always)] // Compiled into the row kernels.
    #[inline(always)]
    fn at(&self, x: f64, y: f64) -> [f32; 4] {
        match self {
            Shader::Solid(c) => *c,
            Shader::Gradient(g, inv) => {
                let (gx, gy) = inv.apply(x, y);
                // Not `map_or`, whose closure is not always inlined.
                let Some(t) = g.position(gx, gy) else {
                    return [0.0; 4];
                };
                g.color_at(t)
            }
            Shader::Pattern {
                image,
                inverse,
                filter,
                wrap,
                region,
            } => {
                let (u, v) = inverse.apply(x, y);
                image.sample(u, v, *filter, *region, *wrap)
            }
            Shader::Image {
                image,
                inverse,
                filter,
                region,
            } => {
                let (u, v) = inverse.apply(x, y);
                image.sample(u, v, *filter, *region, (Wrap::Clamp, Wrap::Clamp))
            }
            Shader::None => [0.0; 4],
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// Paint a row of a layer with `shader` by its coverage, from device pixel `start` on.
    pub(crate) fn paint_row(
        shader: &Shader<'_>,
        start: i32,
        y: f64,
        cover: &[u8],
        out: &mut [[f32; 4]],
    ) {
        if let Shader::Solid(color) = shader {
            // No coverage leaves the layer's zeros.
            for (out, &cover) in out.iter_mut().zip(cover) {
                let k = f32::from(cover) / 255.0;
                *out = color.map(|v| v * k);
            }
            return;
        }
        for ((x, out), &cover) in (0_u32..).zip(out).zip(cover) {
            if cover != 0 {
                let k = f32::from(cover) / 255.0;
                *out = shader.at(f64::from(start) + f64::from(x) + 0.5, y).map(|v| v * k);
            }
        }
    }
}

pub(crate) fn to_premultiplied(c: Rgba) -> [f32; 4] {
    let a = f32::from(c.a) / 255.0;
    [
        f32::from(c.r) / 255.0 * a,
        f32::from(c.g) / 255.0 * a,
        f32::from(c.b) / 255.0 * a,
        a,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradient_stops_and_positions() {
        let mut g = CanvasGradient::new(GradientKind::Linear {
            from: (0.0, 0.0),
            to: (100.0, 0.0),
        });
        assert!(g.is_degenerate());
        assert_eq!(g.add_color_stop(1.5, "red"), Err(CanvasError::IndexSize));
        assert_eq!(g.add_color_stop(0.5, "bogus"), Err(CanvasError::Syntax));
        g.add_color_stop(0.0, "#f00").unwrap();
        g.add_color_stop(1.0, "#00f").unwrap();
        assert!((g.position(25.0, 40.0).unwrap() - 0.25).abs() < 1e-12);
        let c = g.color_at(0.25);
        assert!((c[0] - 0.75).abs() < 1e-6 && (c[2] - 0.25).abs() < 1e-6);
        // Equal offsets: the later stop wins past the offset.
        g.add_color_stop(0.5, "#0f0").unwrap();
        g.add_color_stop(0.5, "#fff").unwrap();
        assert_eq!(g.color_at(0.5)[0], 1.0);
        let radial = CanvasGradient::new(GradientKind::Radial {
            from: (0.0, 0.0),
            r0: 0.0,
            to: (0.0, 0.0),
            r1: 10.0,
        });
        assert!((radial.position(5.0, 0.0).unwrap() - 0.5).abs() < 1e-12);
        let conic = CanvasGradient::new(GradientKind::Conic {
            angle: 0.0,
            center: (0.0, 0.0),
        });
        assert!((conic.position(0.0, 1.0).unwrap() - 0.25).abs() < 1e-12);
        assert_eq!(Repetition::parse("x"), Err(CanvasError::Syntax));
    }
}
