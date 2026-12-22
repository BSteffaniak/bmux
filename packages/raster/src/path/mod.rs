//! Vector paths and their anti-aliased rasterization, independent of fonts.
//!
//! - Geometry: [`Point`], [`Path`] (lines, quadratic and cubic Béziers), [`Transform`] and
//!   the [`PathSink`] trait producers draw into.
//! - [`fill`]: a scanline rasterizer producing coverage [`Mask`]s with non-zero or even-odd
//!   fill and sub-pixel positioning.
//! - [`stroke`]: a path to path stroker (joins, caps, miter limit, dashes).
//! - [`composite`]: premultiplied RGBA8 pixmaps, solid and shader paints, clip masks and the
//!   Porter-Duff operators.
//! - [`gradient`]: linear and two-point conical gradient shaders with spread methods.

/// A point in font units or pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f32,
    /// Vertical coordinate (font space: y up).
    pub y: f32,
}

impl Point {
    /// A point.
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    fn lerp(self, other: Self, t: f32) -> Self {
        Self::new(
            (other.x - self.x).mul_add(t, self.x),
            (other.y - self.y).mul_add(t, self.y),
        )
    }
}

/// One path command.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathCommand {
    /// Start a new contour.
    MoveTo(Point),
    /// Straight line.
    LineTo(Point),
    /// Quadratic Bézier: control, end.
    QuadTo(Point, Point),
    /// Cubic Bézier: control 1, control 2, end.
    CurveTo(Point, Point, Point),
    /// Close the current contour.
    Close,
}

/// Receives outline commands.
pub trait PathSink {
    /// Start a contour.
    fn move_to(&mut self, x: f32, y: f32);
    /// Line to a point.
    fn line_to(&mut self, x: f32, y: f32);
    /// Quadratic curve.
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32);
    /// Cubic curve.
    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32);
    /// Close the contour.
    fn close(&mut self);
}

/// An affine transform `[a b c d e f]`: `x' = a x + c y + e`, `y' = b x + d y + f`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    /// Matrix entries.
    pub m: [f32; 6],
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Transform {
    /// The identity.
    pub const IDENTITY: Self = Self {
        m: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
    };

    /// A scale.
    #[must_use]
    pub const fn scale(sx: f32, sy: f32) -> Self {
        Self {
            m: [sx, 0.0, 0.0, sy, 0.0, 0.0],
        }
    }

    /// A translation.
    #[must_use]
    pub const fn translate(tx: f32, ty: f32) -> Self {
        Self {
            m: [1.0, 0.0, 0.0, 1.0, tx, ty],
        }
    }

    /// `self` applied after `inner` (`self * inner`).
    #[allow(clippy::many_single_char_names)] // Affine matrix entries are conventionally a..f.
    #[must_use]
    pub fn then(&self, outer: &Self) -> Self {
        let [a, b, c, d, e, f] = self.m;
        let [oa, ob, oc, od, oe, of] = outer.m;
        Self {
            m: [
                oa.mul_add(a, oc * b),
                ob.mul_add(a, od * b),
                oa.mul_add(c, oc * d),
                ob.mul_add(c, od * d),
                oa.mul_add(e, oc * f) + oe,
                ob.mul_add(e, od * f) + of,
            ],
        }
    }

    /// Apply to a point.
    #[allow(clippy::many_single_char_names)] // Affine matrix entries are conventionally a..f.
    #[must_use]
    #[inline(always)] // Into the row kernels of shaders.
    pub const fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        let [a, b, c, d, e, f] = self.m;
        (a.mul_add(x, c.mul_add(y, e)), b.mul_add(x, d.mul_add(y, f)))
    }

    /// The inverse, if the matrix is invertible.
    #[allow(clippy::many_single_char_names)] // Affine matrix entries are conventionally a..f.
    #[must_use]
    pub fn invert(&self) -> Option<Self> {
        let [a, b, c, d, e, f] = self.m;
        let det = a.mul_add(d, -(b * c));
        if det.abs() < 1e-12 {
            return None;
        }
        let inv = 1.0 / det;
        Some(Self {
            m: [
                d * inv,
                -b * inv,
                -c * inv,
                a * inv,
                c.mul_add(f, -(d * e)) * inv,
                b.mul_add(e, -(a * f)) * inv,
            ],
        })
    }
}

/// A recorded outline.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Path {
    /// The commands in order.
    pub commands: Vec<PathCommand>,
    open: bool,
}

impl Path {
    /// An empty path.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            commands: Vec::new(),
            open: false,
        }
    }

    /// Whether the path has no drawing commands.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// A copy transformed by `t`.
    #[allow(clippy::many_single_char_names)] // Point mapping closure.
    #[must_use]
    pub fn transformed(&self, t: &Transform) -> Self {
        let p = |p: Point| {
            let (x, y) = t.apply(p.x, p.y);
            Point::new(x, y)
        };
        Self {
            commands: self
                .commands
                .iter()
                .map(|c| match *c {
                    PathCommand::MoveTo(a) => PathCommand::MoveTo(p(a)),
                    PathCommand::LineTo(a) => PathCommand::LineTo(p(a)),
                    PathCommand::QuadTo(a, b) => PathCommand::QuadTo(p(a), p(b)),
                    PathCommand::CurveTo(a, b, c) => PathCommand::CurveTo(p(a), p(b), p(c)),
                    PathCommand::Close => PathCommand::Close,
                })
                .collect(),
            open: false,
        }
    }

    /// Replay into another sink.
    pub fn replay(&self, sink: &mut impl PathSink) {
        for c in &self.commands {
            match *c {
                PathCommand::MoveTo(a) => sink.move_to(a.x, a.y),
                PathCommand::LineTo(a) => sink.line_to(a.x, a.y),
                PathCommand::QuadTo(a, b) => sink.quad_to(a.x, a.y, b.x, b.y),
                PathCommand::CurveTo(a, b, c) => sink.curve_to(a.x, a.y, b.x, b.y, c.x, c.y),
                PathCommand::Close => sink.close(),
            }
        }
    }

    /// The control-point bounding box `[x_min, y_min, x_max, y_max]`, if not empty.
    #[must_use]
    pub fn control_bounds(&self) -> Option<[f32; 4]> {
        let mut b: Option<[f32; 4]> = None;
        let mut add = |p: Point| {
            let r = b.get_or_insert([p.x, p.y, p.x, p.y]);
            r[0] = r[0].min(p.x);
            r[1] = r[1].min(p.y);
            r[2] = r[2].max(p.x);
            r[3] = r[3].max(p.y);
        };
        for c in &self.commands {
            match *c {
                PathCommand::MoveTo(a) | PathCommand::LineTo(a) => add(a),
                PathCommand::QuadTo(a, z) => {
                    add(a);
                    add(z);
                }
                PathCommand::CurveTo(a, m, z) => {
                    add(a);
                    add(m);
                    add(z);
                }
                PathCommand::Close => {}
            }
        }
        b
    }

    /// Flatten into polylines (one per contour, implicitly closed) with the given tolerance.
    #[must_use]
    pub fn flatten(&self, tolerance: f32) -> Vec<Vec<Point>> {
        self.flatten_subpaths(tolerance)
            .into_iter()
            .map(|(p, _)| p)
            .collect()
    }

    /// Flatten into polylines with whether each was explicitly closed (for stroking).
    #[allow(clippy::many_single_char_names)] // Bezier control points.
    #[must_use]
    pub fn flatten_subpaths(&self, tolerance: f32) -> Vec<(Vec<Point>, bool)> {
        let tolerance = tolerance.max(1e-3);
        let mut out: Vec<(Vec<Point>, bool)> = Vec::new();
        let mut current = Point::default();
        for c in &self.commands {
            match *c {
                PathCommand::MoveTo(a) => {
                    out.push((vec![a], false));
                    current = a;
                }
                PathCommand::LineTo(a) => {
                    if out.is_empty() {
                        out.push((vec![current], false));
                    }
                    if let Some((poly, _)) = out.last_mut() {
                        poly.push(a);
                    }
                    current = a;
                }
                PathCommand::QuadTo(c1, z) => {
                    if out.is_empty() {
                        out.push((vec![current], false));
                    }
                    let dd = libm::hypotf(
                        current.x - 2.0f32.mul_add(c1.x, -z.x),
                        current.y - 2.0f32.mul_add(c1.y, -z.y),
                    );
                    let n = segments(dd, tolerance);
                    if let Some((poly, _)) = out.last_mut() {
                        for i in 1..=n {
                            #[allow(clippy::cast_precision_loss)] // n is at most 256.
                            let t = i as f32 / n as f32;
                            poly.push(current.lerp(c1, t).lerp(c1.lerp(z, t), t));
                        }
                    }
                    current = z;
                }
                PathCommand::CurveTo(c1, c2, z) => {
                    if out.is_empty() {
                        out.push((vec![current], false));
                    }
                    let d1 = libm::hypotf(
                        current.x - 2.0f32.mul_add(c1.x, -c2.x),
                        current.y - 2.0f32.mul_add(c1.y, -c2.y),
                    );
                    let d2 = libm::hypotf(
                        c1.x - 2.0f32.mul_add(c2.x, -z.x),
                        c1.y - 2.0f32.mul_add(c2.y, -z.y),
                    );
                    let n = segments(d1.max(d2) * 1.5, tolerance);
                    if let Some((poly, _)) = out.last_mut() {
                        for i in 1..=n {
                            #[allow(clippy::cast_precision_loss)] // n is at most 256.
                            let t = i as f32 / n as f32;
                            let a = current.lerp(c1, t);
                            let b = c1.lerp(c2, t);
                            let c = c2.lerp(z, t);
                            poly.push(a.lerp(b, t).lerp(b.lerp(c, t), t));
                        }
                    }
                    current = z;
                }
                PathCommand::Close => {
                    if let Some((poly, closed)) = out.last_mut() {
                        *closed = true;
                        if let Some(&first) = poly.first() {
                            current = first;
                        }
                    }
                }
            }
        }
        out.retain(|(p, _)| p.len() > 1);
        out
    }
}

/// Segments needed so a curve with second difference `dd` stays within `tolerance`.
fn segments(dd: f32, tolerance: f32) -> usize {
    let n = (dd / (8.0 * tolerance)).sqrt().ceil();
    if n.is_finite() {
        // Bounded to 1..=256 before conversion.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = n.clamp(1.0, 256.0) as usize;
        n
    } else {
        1
    }
}

impl PathSink for Path {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.open {
            self.commands.push(PathCommand::Close);
        }
        self.commands.push(PathCommand::MoveTo(Point::new(x, y)));
        self.open = true;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.commands.push(PathCommand::LineTo(Point::new(x, y)));
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.commands
            .push(PathCommand::QuadTo(Point::new(cx, cy), Point::new(x, y)));
    }
    fn curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        self.commands.push(PathCommand::CurveTo(
            Point::new(c1x, c1y),
            Point::new(c2x, c2y),
            Point::new(x, y),
        ));
    }
    fn close(&mut self) {
        if self.open {
            self.commands.push(PathCommand::Close);
            self.open = false;
        }
    }
}

pub mod blur;
pub mod composite;
pub mod fill;
pub mod gradient;
pub mod stroke;

pub use crate::lanes::round_positive;
pub use composite::{BlendMode, Paint, Pixmap};
pub use fill::{FillRule, Mask, rasterize, rasterize_in};
pub use gradient::{Gradient, GradientShape, GradientStop, Interpolation, Spread};
pub use stroke::{LineCap, LineJoin, Stroke, stroke};
