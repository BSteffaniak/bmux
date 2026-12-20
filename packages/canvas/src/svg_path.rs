//! SVG path data (`d`) parsing into a [`Path2D`] (SVG 2 path grammar), including the
//! endpoint-to-centre conversion of elliptical arcs.

use crate::matrix::Matrix;
use crate::path::{Path2D, Point};

struct Lexer<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    const fn skip_space(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
        {
            self.pos += 1;
        }
    }

    fn skip_comma_space(&mut self) {
        self.skip_space();
        if self.bytes.get(self.pos) == Some(&b',') {
            self.pos += 1;
            self.skip_space();
        }
    }

    fn at_number(&mut self) -> bool {
        self.skip_space();
        matches!(
            self.bytes.get(self.pos),
            Some(b'0'..=b'9' | b'.' | b'-' | b'+')
        )
    }

    fn number(&mut self) -> Option<f64> {
        self.skip_space();
        let start = self.pos;
        if matches!(self.bytes.get(self.pos), Some(b'-' | b'+')) {
            self.pos += 1;
        }
        let mut digits = 0;
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
            digits += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            self.pos = start;
            return None;
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            let mark = self.pos;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'-' | b'+')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                self.pos = mark;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        let value = text.parse::<f64>().ok()?;
        self.skip_comma_space();
        value.is_finite().then_some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        self.skip_space();
        let value = match self.bytes.get(self.pos)? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.pos += 1;
        self.skip_comma_space();
        Some(value)
    }

    fn numbers<const N: usize>(&mut self) -> Option<[f64; N]> {
        let mut out = [0.0; N];
        for slot in &mut out {
            *slot = self.number()?;
        }
        Some(out)
    }
}

/// Parse `data` into `path`, stopping at the first error.
#[allow(clippy::too_many_lines)] // One arm per path command.
#[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
pub fn parse_into(data: &str, path: &mut Path2D) {
    let m = Matrix::IDENTITY;
    let mut lexer = Lexer {
        bytes: data.as_bytes(),
        pos: 0,
    };
    let mut current = Point::default();
    let mut start = Point::default();
    // The previous command's control point for S / T reflection.
    let mut last_cubic: Option<Point> = None;
    let mut last_quad: Option<Point> = None;
    let mut first = true;
    loop {
        lexer.skip_space();
        let Some(&byte) = lexer.bytes.get(lexer.pos) else {
            return;
        };
        let command = byte;
        if !command.is_ascii_alphabetic() {
            return;
        }
        lexer.pos += 1;
        if first && !matches!(command, b'M' | b'm') {
            return;
        }
        first = false;
        let relative = command.is_ascii_lowercase();
        let base = |current: Point| if relative { current } else { Point::default() };
        let upper = command.to_ascii_uppercase();
        if upper == b'Z' {
            path.close_path();
            current = start;
            last_cubic = None;
            last_quad = None;
            continue;
        }
        let mut repeat = false;
        loop {
            if repeat && !lexer.at_number() {
                break;
            }
            match upper {
                b'M' => {
                    let Some([x, y]) = lexer.numbers::<2>() else {
                        return;
                    };
                    let b = base(current);
                    current = Point::new(b.x + x, b.y + y);
                    if repeat {
                        path.line_to_with(&m, current.x, current.y);
                    } else {
                        path.move_to_with(&m, current.x, current.y);
                        start = current;
                    }
                    last_cubic = None;
                    last_quad = None;
                }
                b'L' => {
                    let Some([x, y]) = lexer.numbers::<2>() else {
                        return;
                    };
                    let b = base(current);
                    current = Point::new(b.x + x, b.y + y);
                    path.line_to_with(&m, current.x, current.y);
                    last_cubic = None;
                    last_quad = None;
                }
                b'H' => {
                    let Some(x) = lexer.number() else {
                        return;
                    };
                    current.x = if relative { current.x + x } else { x };
                    path.line_to_with(&m, current.x, current.y);
                    last_cubic = None;
                    last_quad = None;
                }
                b'V' => {
                    let Some(y) = lexer.number() else {
                        return;
                    };
                    current.y = if relative { current.y + y } else { y };
                    path.line_to_with(&m, current.x, current.y);
                    last_cubic = None;
                    last_quad = None;
                }
                b'C' | b'S' => {
                    let b = base(current);
                    let (c1, rest) = if upper == b'C' {
                        let Some([x1, y1, x2, y2, x, y]) = lexer.numbers::<6>() else {
                            return;
                        };
                        (Point::new(b.x + x1, b.y + y1), [x2, y2, x, y])
                    } else {
                        let Some(rest) = lexer.numbers::<4>() else {
                            return;
                        };
                        let c1 = last_cubic.map_or(current, |c| {
                            Point::new(
                                2.0f64.mul_add(current.x, -c.x),
                                2.0f64.mul_add(current.y, -c.y),
                            )
                        });
                        (c1, rest)
                    };
                    let c2 = Point::new(b.x + rest[0], b.y + rest[1]);
                    let end = Point::new(b.x + rest[2], b.y + rest[3]);
                    path.bezier_curve_to_with(&m, [c1.x, c1.y, c2.x, c2.y, end.x, end.y]);
                    current = end;
                    last_cubic = Some(c2);
                    last_quad = None;
                }
                b'Q' | b'T' => {
                    let b = base(current);
                    let (c, end) = if upper == b'Q' {
                        let Some([x1, y1, x, y]) = lexer.numbers::<4>() else {
                            return;
                        };
                        (Point::new(b.x + x1, b.y + y1), Point::new(b.x + x, b.y + y))
                    } else {
                        let Some([x, y]) = lexer.numbers::<2>() else {
                            return;
                        };
                        let c = last_quad.map_or(current, |c| {
                            Point::new(
                                2.0f64.mul_add(current.x, -c.x),
                                2.0f64.mul_add(current.y, -c.y),
                            )
                        });
                        (c, Point::new(b.x + x, b.y + y))
                    };
                    path.quadratic_curve_to_with(&m, c.x, c.y, end.x, end.y);
                    current = end;
                    last_quad = Some(c);
                    last_cubic = None;
                }
                b'A' => {
                    let (
                        Some(rx),
                        Some(ry),
                        Some(angle),
                        Some(large),
                        Some(sweep),
                        Some(x),
                        Some(y),
                    ) = (
                        lexer.number(),
                        lexer.number(),
                        lexer.number(),
                        lexer.flag(),
                        lexer.flag(),
                        lexer.number(),
                        lexer.number(),
                    )
                    else {
                        return;
                    };
                    let b = base(current);
                    let end = Point::new(b.x + x, b.y + y);
                    arc_to_point(path, current, end, (rx, ry), angle, large, sweep);
                    current = end;
                    last_cubic = None;
                    last_quad = None;
                }
                _ => return,
            }
            repeat = true;
        }
    }
}

/// An SVG elliptical arc from `from` to `to` (SVG 2 implementation notes, B.2.4).
fn arc_to_point(
    path: &mut Path2D,
    from: Point,
    to: Point,
    radii: (f64, f64),
    angle_degrees: f64,
    large: bool,
    sweep: bool,
) {
    let m = Matrix::IDENTITY;
    let (mut rx, mut ry) = (radii.0.abs(), radii.1.abs());
    if from == to {
        return;
    }
    if rx == 0.0 || ry == 0.0 {
        path.line_to_with(&m, to.x, to.y);
        return;
    }
    let phi = angle_degrees.rem_euclid(360.0).to_radians();
    let (sin, cos) = (libm::sin(phi), libm::cos(phi));
    let dx = (from.x - to.x) / 2.0;
    let dy = (from.y - to.y) / 2.0;
    let x1 = cos.mul_add(dx, sin * dy);
    let y1 = (-sin).mul_add(dx, cos * dy);
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = (rx * rx).mul_add(
        ry * ry,
        f64::mul_add(ry * ry * x1, -x1, -(rx * rx * y1 * y1)),
    );
    let den = (rx * rx).mul_add(y1 * y1, ry * ry * x1 * x1);
    let mut coef = if den == 0.0 {
        0.0
    } else {
        (num / den).max(0.0).sqrt()
    };
    if large == sweep {
        coef = -coef;
    }
    let cx1 = coef * rx * y1 / ry;
    let cy1 = -coef * ry * x1 / rx;
    let cx = cos.mul_add(cx1, -(sin * cy1)) + f64::midpoint(from.x, to.x);
    let cy = sin.mul_add(cx1, cos * cy1) + f64::midpoint(from.y, to.y);
    let start = libm::atan2((y1 - cy1) / ry, (x1 - cx1) / rx);
    let end = libm::atan2((-y1 - cy1) / ry, (-x1 - cx1) / rx);
    let mut delta = end - start;
    if sweep && delta < 0.0 {
        delta += core::f64::consts::TAU;
    } else if !sweep && delta > 0.0 {
        delta -= core::f64::consts::TAU;
    }
    // A sweep of exactly zero or a full turn cannot arise here (from != to).
    let _ = path.ellipse_with(&m, (cx, cy), (rx, ry), phi, start, start + delta, !sweep);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::Segment;

    #[test]
    fn parses_commands_and_stops_at_errors() {
        let p = Path2D::from_svg("M10 10 h 20 v20 H10 z m 5,5 l1 1 2 2");
        let n = p.segments().len();
        assert!(n >= 8, "{:?}", p.segments());
        assert_eq!(p.segments()[0], Segment::MoveTo(Point::new(10.0, 10.0)));
        assert_eq!(p.segments()[1], Segment::LineTo(Point::new(30.0, 10.0)));
        let bad = Path2D::from_svg("M0 0 L10 10 L 5 x L 20 20");
        assert_eq!(bad.segments().len(), 2);
        assert!(Path2D::from_svg("L 10 10").is_empty());
        let arc = Path2D::from_svg("M0 0 A 10 10 0 0 1 20 0");
        assert!(arc.segments().len() > 2);
        let Some(Segment::CubicTo(_, _, end)) = arc.segments().last() else {
            panic!("{:?}", arc.segments());
        };
        assert!((end.x - 20.0).abs() < 1e-9 && end.y.abs() < 1e-9);
        let curves = Path2D::from_svg("M0,0C1,1,2,2,3,3S5,5,6,6Q7,7,8,8T9,9");
        assert_eq!(curves.segments().len(), 5);
    }
}
