//! Deterministic geometry helpers: trigonometry without the platform math library, line /
//! outline intersection, and B-spline to Bézier conversion.

use crate::scene::{NodeShape, Point, Rect};

/// π.
pub const PI: f64 = std::f64::consts::PI;

/// Sine computed with range reduction and a Taylor series (bit-identical on every platform).
#[must_use]
pub fn sine(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    // Reduce to [-π, π].
    let mut x = x % (2.0 * PI);
    if x > PI {
        x = 2.0f64.mul_add(-PI, x);
    } else if x < -PI {
        x = 2.0f64.mul_add(PI, x);
    }
    // Reduce to [-π/2, π/2] using sin(π - x) = sin(x).
    if x > PI / 2.0 {
        x = PI - x;
    } else if x < -PI / 2.0 {
        x = -PI - x;
    }
    let x2 = x * x;
    let mut term = x;
    let mut sum = x;
    for n in 1..12 {
        let k = f64::from(2 * n);
        term *= -x2 / (k * (k + 1.0));
        sum += term;
    }
    sum
}

/// Cosine (see [`sine`]).
#[must_use]
pub fn cosine(x: f64) -> f64 {
    sine(x + PI / 2.0)
}

/// Distance between points.
#[must_use]
#[allow(clippy::imprecise_flops)] // `hypot` is the platform's: its last bits differ between systems.
pub fn distance(a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    dx.mul_add(dx, dy * dy).sqrt()
}

/// Polygon approximating a node outline, for clipping edges.
#[must_use]
#[allow(clippy::many_single_char_names)] // Geometry reads best as x, y, w, h.
pub fn outline_polygon(shape: NodeShape, r: Rect) -> Vec<Point> {
    let (x, y, w, h) = (r.x, r.y, r.width, r.height);
    let (right, bottom) = (r.right(), r.bottom());
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let p = Point::new;
    match shape {
        NodeShape::Diamond => vec![p(cx, y), p(right, cy), p(cx, bottom), p(x, cy)],
        NodeShape::Hexagon => {
            let m = (h / 4.0).min(w / 4.0);
            vec![
                p(x + m, y),
                p(right - m, y),
                p(right, cy),
                p(right - m, bottom),
                p(x + m, bottom),
                p(x, cy),
            ]
        }
        NodeShape::LeanRight => {
            let s = (h / 2.0).min(w / 4.0);
            vec![p(x + s, y), p(right, y), p(right - s, bottom), p(x, bottom)]
        }
        NodeShape::LeanLeft => {
            let s = (h / 2.0).min(w / 4.0);
            vec![p(x, y), p(right - s, y), p(right, bottom), p(x + s, bottom)]
        }
        NodeShape::Trapezoid => {
            let s = (h / 2.0).min(w / 4.0);
            vec![p(x + s, y), p(right - s, y), p(right, bottom), p(x, bottom)]
        }
        NodeShape::TrapezoidTop => {
            let s = (h / 2.0).min(w / 4.0);
            vec![p(x, y), p(right, y), p(right - s, bottom), p(x + s, bottom)]
        }
        NodeShape::Triangle => vec![p(cx, y), p(right, bottom), p(x, bottom)],
        NodeShape::FlippedTriangle => vec![p(x, y), p(right, y), p(cx, bottom)],
        shape if shape.is_round() || shape == NodeShape::Cloud || shape == NodeShape::Bang => (0
            ..32)
            .map(|i| {
                let angle = f64::from(i) * PI / 16.0;
                p(
                    (w / 2.0).mul_add(cosine(angle), cx),
                    (h / 2.0).mul_add(sine(angle), cy),
                )
            })
            .collect(),
        _ => vec![p(x, y), p(right, y), p(right, bottom), p(x, bottom)],
    }
}

/// Where the segment from `outside` toward `center` first crosses `polygon`; `center` if
/// it never does.
#[must_use]
pub fn clip_to_polygon(polygon: &[Point], outside: Point, center: Point) -> Point {
    let mut best: Option<(f64, Point)> = None;
    for i in 0..polygon.len() {
        let a = polygon[i];
        let b = polygon[(i + 1) % polygon.len()];
        if let Some((t, point)) = segment_intersection(outside, center, a, b)
            && best.is_none_or(|(bt, _)| t < bt)
        {
            best = Some((t, point));
        }
    }
    best.map_or(center, |(_, point)| point)
}

#[allow(clippy::many_single_char_names)] // The standard p + t·r = q + u·s formulation.
fn segment_intersection(p: Point, p2: Point, q: Point, q2: Point) -> Option<(f64, Point)> {
    let r = Point::new(p2.x - p.x, p2.y - p.y);
    let s = Point::new(q2.x - q.x, q2.y - q.y);
    let denom = r.y.mul_add(-s.x, r.x * s.y);
    if denom.abs() < 1e-12 {
        return None;
    }
    let qp = Point::new(q.x - p.x, q.y - p.y);
    let t = qp.y.mul_add(-s.x, qp.x * s.y) / denom;
    let u = qp.y.mul_add(-r.x, qp.x * r.y) / denom;
    if (-1e-9..=1.0 + 1e-9).contains(&t) && (-1e-9..=1.0 + 1e-9).contains(&u) {
        Some((t, Point::new(r.x.mul_add(t, p.x), r.y.mul_add(t, p.y))))
    } else {
        None
    }
}

/// Clip a route's ends to the outlines of its endpoint shapes.
pub fn clip_route(
    points: &mut [Point],
    start: Option<(NodeShape, Rect)>,
    end: Option<(NodeShape, Rect)>,
) {
    let n = points.len();
    if n < 2 {
        return;
    }
    if let Some((shape, rect)) = start {
        let polygon = outline_polygon(shape, rect);
        let inner = points[0];
        let next = first_outside(points, &rect, false).unwrap_or(points[1]);
        points[0] = clip_to_polygon(&polygon, next, inner);
    }
    if let Some((shape, rect)) = end {
        let polygon = outline_polygon(shape, rect);
        let inner = points[n - 1];
        let prev = first_outside(points, &rect, true).unwrap_or(points[n - 2]);
        points[n - 1] = clip_to_polygon(&polygon, prev, inner);
    }
}

fn first_outside(points: &[Point], rect: &Rect, from_end: bool) -> Option<Point> {
    let inside =
        |p: &Point| p.x > rect.x && p.x < rect.right() && p.y > rect.y && p.y < rect.bottom();
    if from_end {
        points[..points.len() - 1]
            .iter()
            .rev()
            .find(|p| !inside(p))
            .copied()
    } else {
        points[1..].iter().find(|p| !inside(p)).copied()
    }
}

/// SVG path data for a uniform cubic B-spline through `points` (d3's `curveBasis`).
#[must_use]
pub fn basis_path(points: &[Point]) -> String {
    use std::fmt::Write as _;
    let mut d = String::new();
    match points.len() {
        0 => return d,
        1 => {
            let _ = write!(d, "M{},{}", fmt(points[0].x), fmt(points[0].y));
            return d;
        }
        2 => {
            let _ = write!(
                d,
                "M{},{}L{},{}",
                fmt(points[0].x),
                fmt(points[0].y),
                fmt(points[1].x),
                fmt(points[1].y)
            );
            return d;
        }
        _ => {}
    }
    let mut x0 = points[0].x;
    let mut y0 = points[0].y;
    let mut x1 = points[1].x;
    let mut y1 = points[1].y;
    let _ = write!(d, "M{},{}", fmt(x0), fmt(y0));
    let _ = write!(
        d,
        "L{},{}",
        fmt(5.0f64.mul_add(x0, x1) / 6.0),
        fmt(5.0f64.mul_add(y0, y1) / 6.0)
    );
    let bezier = |d: &mut String, x0: f64, y0: f64, x1: f64, y1: f64, x: f64, y: f64| {
        let _ = write!(
            d,
            "C{},{},{},{},{},{}",
            fmt(2.0f64.mul_add(x0, x1) / 3.0),
            fmt(2.0f64.mul_add(y0, y1) / 3.0),
            fmt(2.0f64.mul_add(x1, x0) / 3.0),
            fmt(2.0f64.mul_add(y1, y0) / 3.0),
            fmt((4.0f64.mul_add(x1, x0) + x) / 6.0),
            fmt((4.0f64.mul_add(y1, y0) + y) / 6.0)
        );
    };
    for p in &points[2..] {
        bezier(&mut d, x0, y0, x1, y1, p.x, p.y);
        x0 = x1;
        y0 = y1;
        x1 = p.x;
        y1 = p.y;
    }
    bezier(&mut d, x0, y0, x1, y1, x1, y1);
    let _ = write!(d, "L{},{}", fmt(x1), fmt(y1));
    d
}

/// SVG path data for a polyline.
#[must_use]
pub fn linear_path(points: &[Point]) -> String {
    let mut d = String::new();
    for (i, p) in points.iter().enumerate() {
        d.push(if i == 0 { 'M' } else { 'L' });
        d.push_str(&fmt(p.x));
        d.push(',');
        d.push_str(&fmt(p.y));
    }
    d
}

/// SVG path data for orthogonal steps through `points`.
#[must_use]
pub fn step_path(points: &[Point]) -> String {
    let mut stepped = Vec::new();
    for (i, p) in points.iter().enumerate() {
        if i > 0 {
            let prev = points[i - 1];
            let mid = f64::midpoint(prev.x, p.x);
            stepped.push(Point::new(mid, prev.y));
            stepped.push(Point::new(mid, p.y));
        }
        stepped.push(*p);
    }
    linear_path(&stepped)
}

/// Format a coordinate compactly and deterministically (two decimals, trimmed).
#[must_use]
pub fn fmt(value: f64) -> String {
    let value = if value.is_finite() { value } else { 0.0 };
    let rounded = (value * 100.0).round() / 100.0;
    let rounded = if rounded == 0.0 { 0.0 } else { rounded };
    let mut text = format!("{rounded:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trig_is_accurate() {
        for i in -20..=20 {
            let x = f64::from(i) * 0.7;
            assert!((sine(x) - x.sin()).abs() < 1e-12, "{x}");
            assert!((cosine(x) - x.cos()).abs() < 1e-12, "{x}");
        }
    }

    #[test]
    fn clipping_hits_rect_border() {
        let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
        let p = clip_to_polygon(
            &outline_polygon(NodeShape::Rect, rect),
            Point::new(5.0, 30.0),
            Point::new(5.0, 5.0),
        );
        assert!((p.y - 10.0).abs() < 1e-9);
        assert_eq!(fmt(1.005), "1");
        assert_eq!(fmt(-0.0001), "0");
        assert_eq!(fmt(12.5), "12.5");
    }
}
