//! `Path2D` and the path-building methods shared with the context's current default path
//! (`CanvasPath`): subpaths, arcs, `arcTo`, ellipses, rectangles and rounded rectangles.
//!
//! Points are kept in double precision. The context's current default path stores points
//! already mapped by the transformation matrix in effect when each was added (as the HTML
//! Standard specifies); a `Path2D` stores its own coordinates and is mapped when drawn.

use bmux_raster::path::{Path as RasterPath, PathCommand, Point as RasterPoint};

use crate::error::CanvasError;
use crate::matrix::Matrix;

/// A point in path space.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f64,
    /// Vertical coordinate.
    pub y: f64,
}

impl Point {
    /// A point.
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    const fn map(self, m: &Matrix) -> Self {
        let (x, y) = m.apply(self.x, self.y);
        Self::new(x, y)
    }
}

/// One path segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Segment {
    /// Start a subpath.
    MoveTo(Point),
    /// Straight line.
    LineTo(Point),
    /// Quadratic Bézier: control, end.
    QuadTo(Point, Point),
    /// Cubic Bézier: control 1, control 2, end.
    CubicTo(Point, Point, Point),
    /// Close the current subpath.
    Close,
}

/// A corner radius of `roundRect`: a number (circular) or a `DOMPointInit` (elliptical).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Radius {
    /// Equal horizontal and vertical radius.
    Circular(f64),
    /// Horizontal and vertical radius.
    Elliptical(f64, f64),
}

impl From<f64> for Radius {
    fn from(value: f64) -> Self {
        Self::Circular(value)
    }
}

/// A path object (`Path2D`), also used for the context's current default path.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Path2D {
    segments: Vec<Segment>,
    /// First point of the current subpath.
    start: Option<Point>,
    /// Last point of the current subpath, `None` when there is no subpath.
    current: Option<Point>,
    /// The subpath was closed: the next segment starts a new subpath at `start`.
    reopen: bool,
}

/// Cubic Bézier handle length for a quarter circle.
const KAPPA: f64 = 0.552_284_749_830_793_4;

fn finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}

impl Path2D {
    /// An empty path.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            segments: Vec::new(),
            start: None,
            current: None,
            reopen: false,
        }
    }

    /// A path from SVG path data (`new Path2D(d)`). Parsing stops at the first error and
    /// keeps the segments before it, as SVG error handling specifies.
    #[must_use]
    pub fn from_svg(data: &str) -> Self {
        let mut path = Self::new();
        crate::svg_path::parse_into(data, &mut path);
        path
    }

    /// The segments.
    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// Whether the path has no segments.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// The last point of the current subpath.
    #[must_use]
    pub const fn current_point(&self) -> Option<Point> {
        self.current
    }

    /// Remove every subpath.
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    fn begin_segment(&mut self) {
        if self.reopen {
            self.reopen = false;
            if let Some(start) = self.start {
                self.segments.push(Segment::MoveTo(start));
            }
        }
    }

    fn push_move(&mut self, p: Point) {
        self.reopen = false;
        self.segments.push(Segment::MoveTo(p));
        self.start = Some(p);
        self.current = Some(p);
    }

    fn push_line(&mut self, p: Point) {
        if self.current.is_none() {
            self.push_move(p);
            return;
        }
        self.begin_segment();
        self.segments.push(Segment::LineTo(p));
        self.current = Some(p);
    }

    /// Ensure there is a subpath for `p` (already mapped).
    fn ensure(&mut self, p: Point) {
        if self.current.is_none() {
            self.push_move(p);
        }
    }

    // ---- mapped builders (points transformed by `m`) ----

    pub(crate) fn move_to_with(&mut self, m: &Matrix, x: f64, y: f64) {
        if finite(&[x, y]) {
            self.push_move(Point::new(x, y).map(m));
        }
    }

    pub(crate) fn line_to_with(&mut self, m: &Matrix, x: f64, y: f64) {
        if finite(&[x, y]) {
            self.push_line(Point::new(x, y).map(m));
        }
    }

    pub(crate) fn quadratic_curve_to_with(&mut self, m: &Matrix, cx: f64, cy: f64, x: f64, y: f64) {
        if !finite(&[cx, cy, x, y]) {
            return;
        }
        let c = Point::new(cx, cy).map(m);
        self.ensure(c);
        self.begin_segment();
        let end = Point::new(x, y).map(m);
        self.segments.push(Segment::QuadTo(c, end));
        self.current = Some(end);
    }

    pub(crate) fn bezier_curve_to_with(&mut self, m: &Matrix, c: [f64; 6]) {
        if !finite(&c) {
            return;
        }
        let c1 = Point::new(c[0], c[1]).map(m);
        self.ensure(c1);
        self.begin_segment();
        let c2 = Point::new(c[2], c[3]).map(m);
        let end = Point::new(c[4], c[5]).map(m);
        self.segments.push(Segment::CubicTo(c1, c2, end));
        self.current = Some(end);
    }

    pub(crate) fn close_path(&mut self) {
        if self.current.is_some() && !self.reopen {
            self.segments.push(Segment::Close);
            self.current = self.start;
            self.reopen = true;
        }
    }

    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub(crate) fn rect_with(&mut self, m: &Matrix, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        self.push_move(Point::new(x, y).map(m));
        self.segments
            .push(Segment::LineTo(Point::new(x + w, y).map(m)));
        self.segments
            .push(Segment::LineTo(Point::new(x + w, y + h).map(m)));
        self.segments
            .push(Segment::LineTo(Point::new(x, y + h).map(m)));
        self.segments.push(Segment::Close);
        self.push_move(Point::new(x, y).map(m));
    }

    /// `roundRect` with the transform `m`.
    #[allow(clippy::too_many_lines)] // The HTML Standard's steps, corner by corner.
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub(crate) fn round_rect_with(
        &mut self,
        m: &Matrix,
        rect: [f64; 4],
        radii: &[Radius],
    ) -> Result<(), CanvasError> {
        let [x, y, w, h] = rect;
        if !finite(&rect) {
            return Ok(());
        }
        if radii.is_empty() || radii.len() > 4 {
            return Err(CanvasError::Range);
        }
        let mut normalized = Vec::with_capacity(radii.len());
        for radius in radii {
            let (rx, ry) = match *radius {
                Radius::Circular(r) => (r, r),
                Radius::Elliptical(rx, ry) => (rx, ry),
            };
            if !finite(&[rx, ry]) {
                return Ok(());
            }
            if rx < 0.0 || ry < 0.0 {
                return Err(CanvasError::Range);
            }
            normalized.push(Point::new(rx, ry));
        }
        let (mut ul, mut ur, mut lr, mut ll) = match normalized.as_slice() {
            [r] => (*r, *r, *r, *r),
            [a, b] => (*a, *b, *a, *b),
            [a, b, c] => (*a, *b, *c, *b),
            [a, b, c, d] => (*a, *b, *c, *d),
            _ => return Err(CanvasError::Range),
        };
        let (aw, ah) = (w.abs(), h.abs());
        let scale = [
            aw / (ul.x + ur.x),
            ah / (ur.y + lr.y),
            aw / (lr.x + ll.x),
            ah / (ul.y + ll.y),
        ]
        .into_iter()
        .filter(|s| s.is_finite())
        .fold(1.0f64, f64::min);
        if scale < 1.0 {
            for r in [&mut ul, &mut ur, &mut lr, &mut ll] {
                r.x *= scale;
                r.y *= scale;
            }
        }
        // Radii follow the drawing order from (x, y): with a negative width or height the
        // first radius still rounds the corner at (x, y), as browsers draw it.
        let (sx, sy) = (w.signum(), h.signum());
        let p = |px: f64, py: f64| Point::new(px, py).map(m);
        let corner = |path: &mut Self, from: Point, corner: Point, to: Point| {
            let c1 = Point::new(
                (corner.x - from.x).mul_add(KAPPA, from.x),
                (corner.y - from.y).mul_add(KAPPA, from.y),
            );
            let c2 = Point::new(
                (corner.x - to.x).mul_add(KAPPA, to.x),
                (corner.y - to.y).mul_add(KAPPA, to.y),
            );
            path.segments
                .push(Segment::CubicTo(c1.map(m), c2.map(m), to.map(m)));
        };
        self.push_move(p(sx.mul_add(ul.x, x), y));
        self.segments
            .push(Segment::LineTo(p((-sx).mul_add(ur.x, x + w), y)));
        corner(
            self,
            Point::new((-sx).mul_add(ur.x, x + w), y),
            Point::new(x + w, y),
            Point::new(x + w, sy.mul_add(ur.y, y)),
        );
        self.segments
            .push(Segment::LineTo(p(x + w, (-sy).mul_add(lr.y, y + h))));
        corner(
            self,
            Point::new(x + w, (-sy).mul_add(lr.y, y + h)),
            Point::new(x + w, y + h),
            Point::new((-sx).mul_add(lr.x, x + w), y + h),
        );
        self.segments
            .push(Segment::LineTo(p(sx.mul_add(ll.x, x), y + h)));
        corner(
            self,
            Point::new(sx.mul_add(ll.x, x), y + h),
            Point::new(x, y + h),
            Point::new(x, (-sy).mul_add(ll.y, y + h)),
        );
        self.segments
            .push(Segment::LineTo(p(x, sy.mul_add(ul.y, y))));
        corner(
            self,
            Point::new(x, sy.mul_add(ul.y, y)),
            Point::new(x, y),
            Point::new(sx.mul_add(ul.x, x), y),
        );
        self.segments.push(Segment::Close);
        self.push_move(p(x, y));
        Ok(())
    }

    /// `ellipse` / `arc` with the transform `m`.
    #[allow(clippy::too_many_arguments)] // Mirrors the Web IDL signature.
    pub(crate) fn ellipse_with(
        &mut self,
        m: &Matrix,
        center: (f64, f64),
        radii: (f64, f64),
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), CanvasError> {
        let (cx, cy) = center;
        let (rx, ry) = radii;
        if !finite(&[cx, cy, rx, ry, rotation, start, end]) {
            return Ok(());
        }
        if rx < 0.0 || ry < 0.0 {
            return Err(CanvasError::IndexSize);
        }
        let sweep = arc_sweep(start, end, ccw);
        let local = m
            .multiply(&Matrix::translation(cx, cy))
            .multiply(&Matrix::rotation(rotation))
            .multiply(&Matrix::scaling(rx, ry));
        let unit = |angle: f64| Point::new(libm::cos(angle), libm::sin(angle));
        // Reduce the start angle so huge angles keep their precision.
        let start = start % core::f64::consts::TAU;
        let first = unit(start).map(&local);
        if self.current.is_some() {
            self.push_line(first);
        } else {
            self.push_move(first);
        }
        if sweep == 0.0 {
            return Ok(());
        }
        self.begin_segment();
        // At most a quarter turn per cubic.
        let pieces = (sweep.abs() / core::f64::consts::FRAC_PI_2).ceil().max(1.0);
        let step = sweep / pieces;
        let k = 4.0 / 3.0 * libm::tan(step / 4.0);
        let mut angle = start;
        // `pieces` is at most 4 plus rounding for |sweep| <= 2π.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        for _ in 0..pieces as usize {
            let next = angle + step;
            let (a, b) = (unit(angle), unit(next));
            let c1 = Point::new(k.mul_add(-a.y, a.x), k.mul_add(a.x, a.y));
            let c2 = Point::new(k.mul_add(b.y, b.x), k.mul_add(-b.x, b.y));
            self.segments.push(Segment::CubicTo(
                c1.map(&local),
                c2.map(&local),
                b.map(&local),
            ));
            angle = next;
        }
        self.current = Some(unit(start + sweep).map(&local));
        Ok(())
    }

    /// `arcTo` with the transform `m`. `inverse` maps the current point back to user space.
    pub(crate) fn arc_to_with(
        &mut self,
        m: &Matrix,
        p1: (f64, f64),
        p2: (f64, f64),
        radius: f64,
    ) -> Result<(), CanvasError> {
        let ((x1, y1), (x2, y2)) = (p1, p2);
        if !finite(&[x1, y1, x2, y2, radius]) {
            return Ok(());
        }
        if radius < 0.0 {
            return Err(CanvasError::IndexSize);
        }
        let Some(current) = self.current else {
            self.push_move(Point::new(x1, y1).map(m));
            return Ok(());
        };
        let Some(inverse) = m.invert() else {
            return Ok(());
        };
        let p0 = current.map(&inverse);
        let (p1, p2) = (Point::new(x1, y1), Point::new(x2, y2));
        let same = |a: Point, b: Point| (a.x - b.x).abs() <= 0.0 && (a.y - b.y).abs() <= 0.0;
        let (v1x, v1y) = (p0.x - p1.x, p0.y - p1.y);
        let (v2x, v2y) = (p2.x - p1.x, p2.y - p1.y);
        let cross = v1x.mul_add(v2y, -(v1y * v2x));
        let (l1, l2) = (libm::hypot(v1x, v1y), libm::hypot(v2x, v2y));
        if same(p0, p1) || same(p1, p2) || radius == 0.0 || cross.abs() <= 1e-12 * l1 * l2 {
            self.push_line(p1.map(m));
            return Ok(());
        }
        let cos = (v1x.mul_add(v2x, v1y * v2y) / (l1 * l2)).clamp(-1.0, 1.0);
        let angle = libm::acos(cos);
        let tangent = radius / libm::tan(angle / 2.0);
        let t1 = Point::new(
            v1x.mul_add(tangent / l1, p1.x),
            v1y.mul_add(tangent / l1, p1.y),
        );
        let t2 = Point::new(
            v2x.mul_add(tangent / l2, p1.x),
            v2y.mul_add(tangent / l2, p1.y),
        );
        let (bx, by) = (v1x / l1 + v2x / l2, v1y / l1 + v2y / l2);
        let bl = libm::hypot(bx, by);
        let distance = radius / libm::sin(angle / 2.0);
        let center = Point::new(
            bx.mul_add(distance / bl, p1.x),
            by.mul_add(distance / bl, p1.y),
        );
        let a0 = libm::atan2(t1.y - center.y, t1.x - center.x);
        let a1 = libm::atan2(t2.y - center.y, t2.x - center.x);
        // Turning left (negative cross in y-down space) draws counter-clockwise.
        let ccw = cross > 0.0;
        self.push_line(t1.map(m));
        self.ellipse_with(m, (center.x, center.y), (radius, radius), 0.0, a0, a1, ccw)
    }

    /// Append `other`, mapped by `m` (`addPath`).
    pub fn add_path(&mut self, other: &Self, m: Option<&Matrix>) {
        let m = m.copied().unwrap_or(Matrix::IDENTITY);
        if !m.is_finite() {
            return;
        }
        for segment in &other.segments {
            self.segments.push(match *segment {
                Segment::MoveTo(p) => Segment::MoveTo(p.map(&m)),
                Segment::LineTo(p) => Segment::LineTo(p.map(&m)),
                Segment::QuadTo(a, b) => Segment::QuadTo(a.map(&m), b.map(&m)),
                Segment::CubicTo(a, b, c) => Segment::CubicTo(a.map(&m), b.map(&m), c.map(&m)),
                Segment::Close => Segment::Close,
            });
        }
        if !other.segments.is_empty() {
            self.start = other.start.map(|p| p.map(&m));
            self.current = other.current.map(|p| p.map(&m));
            self.reopen = other.reopen;
        }
    }

    // ---- public Path2D API (untransformed) ----

    /// `moveTo(x, y)`.
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.move_to_with(&Matrix::IDENTITY, x, y);
    }

    /// `lineTo(x, y)`.
    pub fn line_to(&mut self, x: f64, y: f64) {
        self.line_to_with(&Matrix::IDENTITY, x, y);
    }

    /// `quadraticCurveTo(cpx, cpy, x, y)`.
    pub fn quadratic_curve_to(&mut self, cx: f64, cy: f64, x: f64, y: f64) {
        self.quadratic_curve_to_with(&Matrix::IDENTITY, cx, cy, x, y);
    }

    /// `bezierCurveTo(cp1x, cp1y, cp2x, cp2y, x, y)`.
    pub fn bezier_curve_to(&mut self, c1x: f64, c1y: f64, c2x: f64, c2y: f64, x: f64, y: f64) {
        self.bezier_curve_to_with(&Matrix::IDENTITY, [c1x, c1y, c2x, c2y, x, y]);
    }

    /// `closePath()`.
    pub fn close(&mut self) {
        self.close_path();
    }

    /// `rect(x, y, w, h)`.
    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.rect_with(&Matrix::IDENTITY, x, y, w, h);
    }

    /// `roundRect(x, y, w, h, radii)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Range`] for an empty or over-long radii list or a negative radius.
    pub fn round_rect(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        radii: &[Radius],
    ) -> Result<(), CanvasError> {
        self.round_rect_with(&Matrix::IDENTITY, [x, y, w, h], radii)
    }

    /// `arc(x, y, radius, startAngle, endAngle, counterclockwise)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a negative radius.
    pub fn arc(
        &mut self,
        x: f64,
        y: f64,
        radius: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), CanvasError> {
        self.ellipse_with(
            &Matrix::IDENTITY,
            (x, y),
            (radius, radius),
            0.0,
            start,
            end,
            ccw,
        )
    }

    /// `ellipse(x, y, radiusX, radiusY, rotation, startAngle, endAngle, counterclockwise)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a negative radius.
    #[allow(clippy::too_many_arguments)] // Mirrors the Web IDL signature.
    pub fn ellipse(
        &mut self,
        x: f64,
        y: f64,
        rx: f64,
        ry: f64,
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), CanvasError> {
        self.ellipse_with(
            &Matrix::IDENTITY,
            (x, y),
            (rx, ry),
            rotation,
            start,
            end,
            ccw,
        )
    }

    /// `arcTo(x1, y1, x2, y2, radius)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a negative radius.
    pub fn arc_to(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        radius: f64,
    ) -> Result<(), CanvasError> {
        self.arc_to_with(&Matrix::IDENTITY, (x1, y1), (x2, y2), radius)
    }

    /// The path mapped by `m` as a rasterizer path.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)] // Rasterized in f32.
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub fn to_raster(&self, m: &Matrix) -> RasterPath {
        let p = |p: Point| {
            let (x, y) = m.apply(p.x, p.y);
            RasterPoint::new(x as f32, y as f32)
        };
        let mut out = RasterPath::new();
        out.commands = self
            .segments
            .iter()
            .map(|s| match *s {
                Segment::MoveTo(a) => PathCommand::MoveTo(p(a)),
                Segment::LineTo(a) => PathCommand::LineTo(p(a)),
                Segment::QuadTo(a, b) => PathCommand::QuadTo(p(a), p(b)),
                Segment::CubicTo(a, b, c) => PathCommand::CurveTo(p(a), p(b), p(c)),
                Segment::Close => PathCommand::Close,
            })
            .collect();
        out
    }

    /// The path mapped by `m`.
    #[must_use]
    pub fn transformed(&self, m: &Matrix) -> Self {
        let mut out = Self::new();
        out.add_path(self, Some(m));
        out
    }
}

/// The signed sweep of an arc from `start` to `end`, following the normalization the
/// HTML Standard describes (a full turn when the difference reaches 2π).
fn arc_sweep(start: f64, end: f64, ccw: bool) -> f64 {
    let tau = core::f64::consts::TAU;
    if !ccw && end - start >= tau {
        return tau;
    }
    if ccw && start - end >= tau {
        return -tau;
    }
    // Otherwise the arc runs from the start angle to the end angle in the given
    // direction; coinciding angles a whole number of turns apart (other than equal ones)
    // make a full turn, as browsers draw them.
    if !ccw && start > end {
        tau - (start - end) % tau
    } else if ccw && start < end {
        -(tau - (end - start) % tau)
    } else {
        end - start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subpath_rules() {
        let mut p = Path2D::new();
        p.line_to(1.0, 2.0);
        assert_eq!(p.segments(), &[Segment::MoveTo(Point::new(1.0, 2.0))]);
        p.line_to(5.0, 2.0);
        p.close();
        p.line_to(9.0, 9.0);
        assert_eq!(
            p.segments()[2..],
            [
                Segment::Close,
                Segment::MoveTo(Point::new(1.0, 2.0)),
                Segment::LineTo(Point::new(9.0, 9.0))
            ]
        );
        p.move_to(f64::NAN, 0.0);
        assert_eq!(p.segments().len(), 5);
    }

    #[test]
    fn arc_sweeps() {
        let tau = core::f64::consts::TAU;
        assert!((arc_sweep(0.0, tau, false) - tau).abs() < 1e-12);
        assert!((arc_sweep(0.0, 1.0, false) - 1.0).abs() < 1e-12);
        assert!((arc_sweep(0.0, 1.0, true) - (1.0 - tau)).abs() < 1e-12);
        assert!((arc_sweep(1.0, 0.0, false) - (tau - 1.0)).abs() < 1e-12);
        assert!(arc_sweep(0.0, 0.0, false).abs() < 1e-12);
        let mut p = Path2D::new();
        p.arc(0.0, 0.0, 10.0, 0.0, tau, false).unwrap();
        assert_eq!(p.segments().len(), 5);
        assert_eq!(
            p.arc(0.0, 0.0, -1.0, 0.0, 1.0, false),
            Err(CanvasError::IndexSize)
        );
    }

    #[test]
    fn round_rect_validates_radii() {
        let mut p = Path2D::new();
        assert_eq!(
            p.round_rect(0.0, 0.0, 10.0, 10.0, &[]),
            Err(CanvasError::Range)
        );
        assert_eq!(
            p.round_rect(0.0, 0.0, 10.0, 10.0, &[Radius::Circular(-1.0)]),
            Err(CanvasError::Range)
        );
        p.round_rect(0.0, 0.0, 10.0, 10.0, &[Radius::Circular(20.0)])
            .unwrap();
        assert!(!p.is_empty());
    }
}
