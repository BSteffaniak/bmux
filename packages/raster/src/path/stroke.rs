//! Path to path stroking: the outline of a stroke as a path to fill with
//! [`FillRule::NonZero`](super::FillRule::NonZero).
//!
//! The stroke is built as a union of positively oriented pieces (two triangles per
//! flattened segment, plus join and cap shapes), so a non-zero fill of the result paints
//! exactly the stroked area. Curves are sampled at the given tolerance with their exact
//! tangents, so stroke edges and caps follow the true curve normals.

use super::{Path, PathSink, Point};

/// How segments meet at a corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineJoin {
    /// Extend the outer edges to a point, falling back to bevel past the miter limit.
    #[default]
    Miter,
    /// A circular arc.
    Round,
    /// A straight cut across the corner.
    Bevel,
}

/// How open subpaths end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineCap {
    /// Flush with the end point.
    #[default]
    Butt,
    /// A semicircle.
    Round,
    /// A half-square extension.
    Square,
}

/// Stroke parameters (the SVG / Canvas 2D model).
#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    /// Line width.
    pub width: f32,
    /// Corner joins.
    pub join: LineJoin,
    /// End caps.
    pub cap: LineCap,
    /// Miter length limit as a multiple of the width.
    pub miter_limit: f32,
    /// Dash pattern (alternating on / off lengths); empty for solid.
    pub dashes: Vec<f32>,
    /// Offset into the dash pattern.
    pub dash_offset: f32,
}

impl Default for Stroke {
    fn default() -> Self {
        Self {
            width: 1.0,
            join: LineJoin::Miter,
            cap: LineCap::Butt,
            miter_limit: 4.0,
            dashes: Vec::new(),
            dash_offset: 0.0,
        }
    }
}

fn sub(a: Point, b: Point) -> Point {
    Point::new(a.x - b.x, a.y - b.y)
}

fn add(a: Point, b: Point) -> Point {
    Point::new(a.x + b.x, a.y + b.y)
}

fn scale(a: Point, s: f32) -> Point {
    Point::new(a.x * s, a.y * s)
}

fn len(a: Point) -> f32 {
    libm::hypotf(a.x, a.y)
}

/// Emit `poly` as a closed contour with positive (counter-clockwise in y-up) orientation.
fn emit(out: &mut Path, poly: &[Point]) {
    if poly.len() < 3 {
        return;
    }
    let mut area = 0.0f32;
    for (i, a) in poly.iter().enumerate() {
        let b = poly[(i + 1) % poly.len()];
        area += a.x.mul_add(b.y, -(b.x * a.y));
    }
    let mut points: Vec<Point> = poly.to_vec();
    if area < 0.0 {
        points.reverse();
    }
    out.move_to(points[0].x, points[0].y);
    for p in &points[1..] {
        out.line_to(p.x, p.y);
    }
    out.close();
}

fn circle(out: &mut Path, c: Point, r: f32, tolerance: f32) {
    if r <= 0.0 {
        return;
    }
    let n = segments_for_arc(r, tolerance);
    #[allow(clippy::cast_precision_loss)] // n is small.
    let poly: Vec<Point> = (0..n)
        .map(|i| {
            let a = i as f32 / n as f32 * core::f32::consts::TAU;
            Point::new(libm::cosf(a).mul_add(r, c.x), libm::sinf(a).mul_add(r, c.y))
        })
        .collect();
    emit(out, &poly);
}

fn segments_for_arc(r: f32, tolerance: f32) -> usize {
    let ratio = (1.0 - tolerance / r).clamp(-1.0, 1.0);
    let step = 2.0 * libm::acosf(ratio);
    let n = if step > 0.0 {
        (core::f32::consts::TAU / step).ceil()
    } else {
        64.0
    };
    // Clamped to 8..=256.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = n.clamp(8.0, 256.0) as usize;
    n
}

/// A flattened subpath with the exact tangents of the source geometry at each vertex.
#[derive(Debug, Clone, Default)]
struct Polyline {
    points: Vec<Point>,
    /// Unit direction arriving at each vertex.
    tin: Vec<Point>,
    /// Unit direction leaving each vertex.
    tout: Vec<Point>,
    /// Whether the vertex lies inside a curve (no join is drawn there).
    smooth: Vec<bool>,
    closed: bool,
}

impl Polyline {
    fn push(&mut self, p: Point, tin: Point, smooth: bool) {
        self.points.push(p);
        self.tin.push(tin);
        self.tout.push(tin);
        self.smooth.push(smooth);
    }

    fn len(&self) -> usize {
        self.points.len()
    }
}

fn unit(d: Point) -> Option<Point> {
    let l = len(d);
    (l > 1e-9 && l.is_finite()).then(|| scale(d, 1.0 / l))
}

fn lerp(a: Point, b: Point, t: f32) -> Point {
    Point::new((b.x - a.x).mul_add(t, a.x), (b.y - a.y).mul_add(t, a.y))
}

/// Samples needed so the offset curves stay within `tolerance` of the true stroke edges.
fn curve_segments(dd: f32, chord: f32, half: f32, tolerance: f32) -> usize {
    let curvature = if chord > 1e-6 {
        6.0 * dd / (chord * chord)
    } else {
        0.0
    };
    let factor = half.mul_add(curvature, 1.0).min(1e4);
    let n = (dd * factor / (8.0 * tolerance)).sqrt().ceil() * 1.5;
    if n.is_finite() {
        // Bounded to 1..=1024 before conversion.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = n.clamp(1.0, 1024.0) as usize;
        n
    } else {
        1
    }
}

/// Flatten `path` into polylines that remember curve tangents. Zero-length segments are
/// dropped.
#[allow(clippy::too_many_lines)] // One arm per command.
fn flatten(path: &Path, half: f32, tolerance: f32) -> Vec<Polyline> {
    use super::PathCommand;
    let mut out: Vec<Polyline> = Vec::new();
    let mut current = Point::default();
    let mut start = Point::default();
    let begin = |out: &mut Vec<Polyline>, p: Point| {
        let mut poly = Polyline::default();
        poly.push(p, Point::default(), false);
        out.push(poly);
    };
    for command in &path.commands {
        match *command {
            PathCommand::MoveTo(p) => {
                begin(&mut out, p);
                current = p;
                start = p;
            }
            PathCommand::LineTo(p) => {
                if out.last().is_none_or(|poly| poly.closed) {
                    begin(&mut out, current);
                }
                if let (Some(d), Some(poly)) = (unit(sub(p, current)), out.last_mut()) {
                    let last = poly.len() - 1;
                    poly.tout[last] = d;
                    poly.push(p, d, false);
                }
                current = p;
            }
            PathCommand::QuadTo(c, e) => {
                if out.last().is_none_or(|poly| poly.closed) {
                    begin(&mut out, current);
                }
                let p0 = current;
                let dd = len(sub(add(p0, e), scale(c, 2.0)));
                let n = curve_segments(dd, len(sub(e, p0)), half, tolerance);
                let deriv = |t: f32| add(scale(sub(c, p0), 1.0 - t), scale(sub(e, c), t));
                if let Some(poly) = out.last_mut() {
                    let fallback = unit(sub(e, p0));
                    let last = poly.len() - 1;
                    if let Some(d) = unit(deriv(0.0)).or(fallback) {
                        poly.tout[last] = d;
                    }
                    for i in 1..=n {
                        #[allow(clippy::cast_precision_loss)] // n is at most 1024.
                        let t = i as f32 / n as f32;
                        let p = lerp(lerp(p0, c, t), lerp(c, e, t), t);
                        let Some(d) = unit(deriv(t)).or(fallback) else {
                            continue;
                        };
                        if len(sub(p, poly.points[poly.len() - 1])) <= 1e-6 {
                            continue;
                        }
                        poly.push(p, d, i < n);
                    }
                }
                current = e;
            }
            PathCommand::CurveTo(c1, c2, e) => {
                if out.last().is_none_or(|poly| poly.closed) {
                    begin(&mut out, current);
                }
                let p0 = current;
                let d1 = len(sub(add(p0, c2), scale(c1, 2.0)));
                let d2 = len(sub(add(c1, e), scale(c2, 2.0)));
                let n = curve_segments(d1.max(d2), len(sub(e, p0)), half, tolerance);
                let deriv = |t: f32| {
                    let a = lerp(sub(c1, p0), sub(c2, c1), t);
                    let b = lerp(sub(c2, c1), sub(e, c2), t);
                    lerp(a, b, t)
                };
                if let Some(poly) = out.last_mut() {
                    let fallback = unit(sub(c2, p0)).or_else(|| unit(sub(e, p0)));
                    let end_fallback = unit(sub(e, c1)).or_else(|| unit(sub(e, p0)));
                    let last = poly.len() - 1;
                    if let Some(d) = unit(deriv(0.0)).or(fallback) {
                        poly.tout[last] = d;
                    }
                    for i in 1..=n {
                        #[allow(clippy::cast_precision_loss)] // n is at most 1024.
                        let t = i as f32 / n as f32;
                        let a = lerp(p0, c1, t);
                        let b = lerp(c1, c2, t);
                        let cc = lerp(c2, e, t);
                        let p = lerp(lerp(a, b, t), lerp(b, cc, t), t);
                        let Some(d) =
                            unit(deriv(t)).or(if i == n { end_fallback } else { fallback })
                        else {
                            continue;
                        };
                        if len(sub(p, poly.points[poly.len() - 1])) <= 1e-6 {
                            continue;
                        }
                        poly.push(p, d, i < n);
                    }
                }
                current = e;
            }
            PathCommand::Close => {
                if let Some(poly) = out.last_mut()
                    && !poly.closed
                {
                    poly.closed = true;
                    let n = poly.len();
                    if n > 1 && len(sub(poly.points[n - 1], poly.points[0])) <= 1e-6 {
                        // The last vertex coincides with the first: merge them.
                        poly.tin[0] = poly.tin[n - 1];
                        poly.points.pop();
                        poly.tin.pop();
                        poly.tout.pop();
                        poly.smooth.pop();
                    } else if let Some(d) = unit(sub(poly.points[0], poly.points[n - 1])) {
                        poly.tout[n - 1] = d;
                        poly.tin[0] = d;
                    }
                }
                current = start;
            }
        }
    }
    for poly in &mut out {
        if !poly.closed && poly.len() > 0 {
            poly.tin[0] = poly.tout[0];
            let last = poly.len() - 1;
            poly.tout[last] = poly.tin[last];
        }
        if poly.closed && poly.len() < 2 {
            poly.closed = false;
        }
    }
    out
}

/// Split polylines into dashes, keeping tangents (cut points take their segment's
/// direction). A dash that a closed polyline ends in goes on into the one it starts with.
fn dash(polys: Vec<Polyline>, dashes: &[f32], offset: f32) -> Vec<Polyline> {
    let total: f32 = dashes.iter().sum();
    if dashes.is_empty() || total <= 0.0 || dashes.iter().any(|d| *d < 0.0 || !d.is_finite()) {
        return polys;
    }
    let mut out = Vec::new();
    for poly in polys {
        let n = poly.len();
        if n < 2 {
            continue;
        }
        let segs = if poly.closed { n } else { n - 1 };
        let mut index = 0usize;
        let mut remaining = dashes[0];
        let mut phase = offset.rem_euclid(total);
        while phase > 0.0 {
            if phase >= remaining {
                phase -= remaining;
                index = (index + 1) % dashes.len();
                remaining = dashes[index];
            } else {
                remaining -= phase;
                phase = 0.0;
            }
        }
        let mut on = index.is_multiple_of(2);
        let mut current = Polyline::default();
        if on {
            current.push(poly.points[0], poly.tout[0], false);
        }
        let first = out.len();
        let starts_on = on;
        let mut cuts = 0_usize;
        for i in 0..segs {
            let j = (i + 1) % n;
            let (mut a, b) = (poly.points[i], poly.points[j]);
            let dir = unit(sub(b, a)).unwrap_or(poly.tout[i]);
            let mut seg = len(sub(b, a));
            if on && let Some(tout) = current.tout.last_mut() {
                // A dash turns with the corner, wherever it ends.
                *tout = poly.tout[i];
            }
            while seg > 0.0 {
                if seg < remaining {
                    remaining -= seg;
                    if on {
                        let last = current.len() - 1;
                        current.tout[last] = poly.tout[i];
                        current.push(b, poly.tin[j], poly.smooth[j]);
                    }
                    seg = 0.0;
                } else {
                    let p = add(a, scale(sub(b, a), remaining / seg));
                    if on {
                        current.push(p, dir, false);
                        let last = current.len() - 1;
                        current.tout[last] = dir;
                        current.tin[0] = current.tout[0];
                        out.push(std::mem::take(&mut current));
                    } else {
                        current = Polyline::default();
                        current.push(p, dir, false);
                    }
                    cuts += 1;
                    on = !on;
                    seg -= remaining;
                    a = p;
                    index = (index + 1) % dashes.len();
                    remaining = dashes[index];
                }
            }
        }
        if poly.closed && starts_on && on {
            if cuts == 0 {
                out.push(poly);
                continue;
            }
            if current.len() > 1 {
                let start = std::mem::take(&mut out[first]);
                let last = current.len() - 1;
                current.tin[0] = current.tout[0];
                current.tout[last] = start.tout[0];
                current.points.extend(&start.points[1..]);
                current.tin.extend(&start.tin[1..]);
                current.tout.extend(&start.tout[1..]);
                current.smooth.extend(&start.smooth[1..]);
                out[first] = current;
                continue;
            }
        }
        if on && current.len() > 1 {
            let last = current.len() - 1;
            current.tout[last] = current.tin[last];
            current.tin[0] = current.tout[0];
            out.push(current);
        }
    }
    out
}

/// The proper intersection of segments `p1p2` and `q1q2`, if any.
fn crossing(p1: Point, p2: Point, q1: Point, q2: Point) -> Option<Point> {
    let r = sub(p2, p1);
    let s = sub(q2, q1);
    let denom = r.x.mul_add(s.y, -(r.y * s.x));
    if denom.abs() < 1e-12 {
        return None;
    }
    let qp = sub(q1, p1);
    let t = qp.x.mul_add(s.y, -(qp.y * s.x)) / denom;
    let u = qp.x.mul_add(r.y, -(qp.y * r.x)) / denom;
    (t > 0.0 && t < 1.0 && u > 0.0 && u < 1.0).then(|| add(p1, scale(r, t)))
}

fn perp(d: Point, half: f32) -> Point {
    Point::new(-d.y * half, d.x * half)
}

/// The outline of `path` stroked with `style`, flattening curves within `tolerance`.
///
/// Curves are sampled with their exact normals, so caps and the stroke edges follow the
/// true tangents; joins are drawn only where segments meet at corners (not inside curves).
/// A closed subpath of two distinct points strokes as a there-and-back line with joins.
#[must_use]
pub fn stroke(path: &Path, style: &Stroke, tolerance: f32) -> Path {
    let mut out = Path::new();
    let half = style.width * 0.5;
    if !(half > 0.0 && half.is_finite()) {
        return out;
    }
    let tolerance = tolerance.max(1e-3);
    let polys = dash(
        flatten(path, half, tolerance),
        &style.dashes,
        style.dash_offset,
    );
    for poly in polys {
        let n = poly.len();
        if n == 0 {
            continue;
        }
        if n == 1 {
            // A zero-length subpath draws only round or square caps.
            let p = poly.points[0];
            match style.cap {
                LineCap::Round => circle(&mut out, p, half, tolerance),
                LineCap::Square => {
                    let d = if len(poly.tout[0]) > 0.5 {
                        poly.tout[0]
                    } else {
                        Point::new(1.0, 0.0)
                    };
                    let (along, across) = (scale(d, half), perp(d, half));
                    emit(
                        &mut out,
                        &[
                            add(sub(p, along), across),
                            add(add(p, along), across),
                            sub(add(p, along), across),
                            sub(sub(p, along), across),
                        ],
                    );
                }
                LineCap::Butt => {}
            }
            continue;
        }
        let closed = poly.closed;
        let segs = if closed { n } else { n - 1 };
        for i in 0..segs {
            let j = (i + 1) % n;
            let (a, b) = (poly.points[i], poly.points[j]);
            let (na, nb) = (perp(poly.tout[i], half), perp(poly.tin[j], half));
            let (a1, b1, b2, a2) = (add(a, na), add(b, nb), sub(b, nb), sub(a, na));
            // Where the stroke is wider than the curvature radius the end edges cross and
            // the piece is a bow tie: emit its two lobes, each oriented positively, so
            // nothing cancels.
            if let Some(x) = crossing(b1, b2, a2, a1) {
                emit(&mut out, &[a1, b1, x]);
                emit(&mut out, &[x, b2, a2]);
            } else {
                emit(&mut out, &[a1, b1, b2, a2]);
            }
        }
        // Joins.
        let joins: Vec<usize> = if closed {
            (0..n).collect()
        } else {
            (1..n - 1).collect()
        };
        for v in joins {
            if poly.smooth[v] {
                continue;
            }
            let (n1, n2) = (perp(poly.tin[v], half), perp(poly.tout[v], half));
            let p = poly.points[v];
            let cross = n1.x.mul_add(n2.y, -(n1.y * n2.x));
            if cross.abs() < 1e-9 && n1.x.mul_add(n2.x, n1.y * n2.y) > 0.0 {
                continue;
            }
            // The outer side is where the normals diverge.
            let (o1, o2) = if cross > 0.0 {
                (scale(n1, -1.0), scale(n2, -1.0))
            } else {
                (n1, n2)
            };
            match style.join {
                LineJoin::Round => circle(&mut out, p, half, tolerance),
                LineJoin::Bevel => emit(&mut out, &[p, add(p, o1), add(p, o2)]),
                LineJoin::Miter => {
                    let bisector = add(o1, o2);
                    let bl = len(bisector);
                    let cos_half = if bl > 0.0 { bl / (2.0 * half) } else { 0.0 };
                    let miter = if cos_half > 0.0 {
                        half / cos_half
                    } else {
                        f32::INFINITY
                    };
                    if miter / half <= style.miter_limit.max(1.0) && bl > 0.0 {
                        let tip = add(p, scale(bisector, miter / bl));
                        emit(&mut out, &[p, add(p, o1), tip, add(p, o2)]);
                    } else {
                        emit(&mut out, &[p, add(p, o1), add(p, o2)]);
                    }
                }
            }
        }
        // Caps.
        if !closed {
            for (end, d) in [
                (poly.points[0], scale(poly.tout[0], -1.0)),
                (poly.points[n - 1], poly.tin[n - 1]),
            ] {
                let dir = scale(d, half);
                let nv = Point::new(-dir.y, dir.x);
                match style.cap {
                    LineCap::Butt => {}
                    LineCap::Round => circle(&mut out, end, half, tolerance),
                    LineCap::Square => emit(
                        &mut out,
                        &[
                            add(end, nv),
                            add(add(end, nv), dir),
                            add(sub(end, nv), dir),
                            sub(end, nv),
                        ],
                    ),
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::{FillRule, Transform, rasterize, rasterize_in};

    fn line(x0: f32, y0: f32, x1: f32, y1: f32) -> Path {
        let mut p = Path::new();
        p.move_to(x0, y0);
        p.line_to(x1, y1);
        p
    }

    #[test]
    fn horizontal_line_strokes_to_a_rectangle() {
        let s = stroke(
            &line(1.0, 4.0, 9.0, 4.0),
            &Stroke {
                width: 2.0,
                ..Stroke::default()
            },
            0.1,
        );
        let m = rasterize(&s, &Transform::IDENTITY, FillRule::NonZero);
        assert_eq!((m.left, m.top, m.width, m.height), (1, 3, 8, 2));
        assert!(m.data.iter().all(|&v| v == 255));
    }

    #[test]
    fn caps_extend_the_line() {
        let style = Stroke {
            width: 2.0,
            cap: LineCap::Square,
            ..Stroke::default()
        };
        let m = rasterize(
            &stroke(&line(1.0, 4.0, 9.0, 4.0), &style, 0.1),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        assert_eq!((m.left, m.width), (0, 10));
    }

    /// Dashes meet at the corners of a closed path, its first point included, as they do inside a
    /// line: each covers its whole length and the corner's miter.
    #[test]
    fn dashes_turn_with_corners() {
        let mut path = Path::new();
        path.move_to(10.0, 10.0);
        path.line_to(50.0, 10.0);
        path.line_to(50.0, 40.0);
        path.line_to(10.0, 40.0);
        path.close();
        // 140 around: on for 15 from 15, 35, 55, ..., 135, the last one going on at the start.
        let style = Stroke {
            width: 4.0,
            dashes: vec![15.0, 5.0],
            dash_offset: 5.0,
            ..Stroke::default()
        };
        let outline = stroke(&path, &style, 0.1);
        let covered = |x: usize, y: usize| {
            let area = Some([0, 0, 60, 60]);
            let mask = rasterize_in(&outline, &Transform::IDENTITY, FillRule::NonZero, area);
            let (x, y) = (x as i32 - mask.left, y as i32 - mask.top);
            mask.get(x as usize, y as usize)
        };
        // The dash over the first corner: 5 up the left side and 10 along the top.
        for (x, y) in [(8, 8), (11, 8), (8, 11), (8, 14), (19, 11)] {
            assert_eq!(covered(x, y), 255, "{x}, {y}");
        }
        // The dash over the second: 5 along the top and 10 down the right side.
        for (x, y) in [(46, 8), (48, 8), (51, 8), (51, 11), (48, 14), (51, 18)] {
            assert_eq!(covered(x, y), 255, "{x}, {y}");
        }
        for (x, y) in [(8, 17), (22, 11), (12, 14)] {
            assert_eq!(covered(x, y), 0, "{x}, {y}");
        }
    }

    #[test]
    fn dashes_split_the_line() {
        let style = Stroke {
            width: 2.0,
            dashes: vec![2.0, 2.0],
            ..Stroke::default()
        };
        let m = rasterize(
            &stroke(&line(0.0, 4.0, 8.0, 4.0), &style, 0.1),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        let row: Vec<u8> = (0..m.width).map(|x| m.get(x, 0)).collect();
        assert_eq!(row, vec![255, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn closed_square_has_filled_corners() {
        let mut p = Path::new();
        p.move_to(2.0, 2.0);
        p.line_to(8.0, 2.0);
        p.line_to(8.0, 8.0);
        p.line_to(2.0, 8.0);
        p.close();
        let m = rasterize(
            &stroke(
                &p,
                &Stroke {
                    width: 2.0,
                    ..Stroke::default()
                },
                0.1,
            ),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        assert_eq!((m.left, m.top, m.width, m.height), (1, 1, 8, 8));
        assert_eq!(m.get(0, 0), 255);
        assert_eq!(m.get(4, 4), 0);
    }

    #[test]
    fn curve_caps_follow_the_true_tangent() {
        // A half circle (two quarter cubics) ending on the x axis, stroked wide with butt
        // caps: nothing may be painted above the end points' tangent line y = 50.
        let k = 0.552_284_8_f32 * 50.0;
        let mut p = Path::new();
        p.move_to(100.0, 50.0);
        p.curve_to(100.0, 50.0 + k, 50.0 + k, 100.0, 50.0, 100.0);
        p.curve_to(50.0 - k, 100.0, 0.0, 50.0 + k, 0.0, 50.0);
        let style = Stroke {
            width: 50.0,
            ..Stroke::default()
        };
        let m = rasterize(
            &stroke(&p, &style, 0.1),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        assert!(m.top >= 49, "stroke reaches y = {}", m.top);
    }

    #[test]
    fn closed_two_point_subpaths_draw_joins_not_caps() {
        let mut p = line(10.0, 10.0, 20.0, 10.0);
        p.close();
        let style = Stroke {
            width: 4.0,
            cap: LineCap::Square,
            join: LineJoin::Bevel,
            ..Stroke::default()
        };
        let m = rasterize(
            &stroke(&p, &style, 0.1),
            &Transform::IDENTITY,
            FillRule::NonZero,
        );
        // Bevel joins at a 180-degree turn add nothing: the outline stays within the line.
        assert_eq!((m.left, m.width), (10, 10));
    }
}
