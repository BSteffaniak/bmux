//! Path to path stroking: the outline of a stroke as a path to fill with
//! [`FillRule::NonZero`](super::FillRule::NonZero).
//!
//! The stroke is built as a union of positively oriented pieces (one quadrilateral per
//! flattened segment, plus join and cap shapes), so a non-zero fill of the result paints
//! exactly the stroked area. Curves are flattened at the given tolerance first.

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

/// Split polylines into dashes.
fn dash(polys: Vec<(Vec<Point>, bool)>, dashes: &[f32], offset: f32) -> Vec<(Vec<Point>, bool)> {
    let total: f32 = dashes.iter().sum();
    if dashes.is_empty() || total <= 0.0 || dashes.iter().any(|d| *d < 0.0 || !d.is_finite()) {
        return polys;
    }
    let mut out = Vec::new();
    for (mut poly, closed) in polys {
        if closed && let Some(&first) = poly.first() {
            poly.push(first);
        }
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
        let mut current: Vec<Point> = Vec::new();
        let mut on = index.is_multiple_of(2);
        if on {
            current.push(poly[0]);
        }
        for w in poly.windows(2) {
            let (mut a, b) = (w[0], w[1]);
            let mut seg = len(sub(b, a));
            while seg > 0.0 {
                if seg < remaining {
                    remaining -= seg;
                    if on {
                        current.push(b);
                    }
                    seg = 0.0;
                } else {
                    let t = remaining / seg;
                    let p = add(a, scale(sub(b, a), t));
                    if on {
                        current.push(p);
                        out.push((std::mem::take(&mut current), false));
                    } else {
                        current = vec![p];
                    }
                    on = !on;
                    seg -= remaining;
                    a = p;
                    index = (index + 1) % dashes.len();
                    remaining = dashes[index];
                }
            }
        }
        if on && current.len() > 1 {
            out.push((current, false));
        }
    }
    out
}

/// The outline of `path` stroked with `style`, flattening curves within `tolerance`.
#[must_use]
pub fn stroke(path: &Path, style: &Stroke, tolerance: f32) -> Path {
    let mut out = Path::new();
    let half = style.width * 0.5;
    if !(half > 0.0 && half.is_finite()) {
        return out;
    }
    let tolerance = tolerance.max(1e-3);
    let polys = dash(
        path.flatten_subpaths(tolerance),
        &style.dashes,
        style.dash_offset,
    );
    for (raw, closed) in polys {
        let mut poly: Vec<Point> = Vec::with_capacity(raw.len());
        for p in raw {
            if poly.last().is_none_or(|&q| len(sub(p, q)) > 1e-6) {
                poly.push(p);
            }
        }
        if closed && poly.len() > 1 && len(sub(poly[0], poly[poly.len() - 1])) <= 1e-6 {
            poly.pop();
        }
        let closed = closed && poly.len() >= 3;
        if poly.len() == 1 {
            // A zero-length subpath draws only round or square caps.
            match style.cap {
                LineCap::Round => circle(&mut out, poly[0], half, tolerance),
                LineCap::Square => {
                    let p = poly[0];
                    emit(
                        &mut out,
                        &[
                            Point::new(p.x - half, p.y - half),
                            Point::new(p.x + half, p.y - half),
                            Point::new(p.x + half, p.y + half),
                            Point::new(p.x - half, p.y + half),
                        ],
                    );
                }
                LineCap::Butt => {}
            }
            continue;
        }
        let n = poly.len();
        let segs = if closed { n } else { n - 1 };
        let normal = |i: usize| {
            let (a, b) = (poly[i], poly[(i + 1) % n]);
            let d = sub(b, a);
            let l = len(d);
            Point::new(-d.y / l * half, d.x / l * half)
        };
        for i in 0..segs {
            let (a, b) = (poly[i], poly[(i + 1) % n]);
            let nv = normal(i);
            emit(&mut out, &[add(a, nv), add(b, nv), sub(b, nv), sub(a, nv)]);
        }
        // Joins.
        let joins: Vec<usize> = if closed {
            (0..n).collect()
        } else {
            (1..n - 1).collect()
        };
        for v in joins {
            let prev = (v + segs - 1) % segs;
            let (n1, n2) = (normal(prev), normal(v % segs));
            let p = poly[v];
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
            for (end, toward) in [(poly[0], poly[1]), (poly[n - 1], poly[n - 2])] {
                let d = sub(end, toward);
                let l = len(d);
                let dir = scale(d, half / l);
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
    use crate::path::{FillRule, Transform, rasterize};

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
}
