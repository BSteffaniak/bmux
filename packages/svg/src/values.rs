//! Attribute value grammars: numbers, lengths, colours, paints, transforms, view boxes,
//! `preserveAspectRatio`, IRIs and path data (including elliptical arcs).

use bmux_css::syntax::Cursor;
use bmux_css::syntax::parser::parse_component_values;
use bmux_css::values::AbsoluteColor;
use bmux_css::values::color::Color as CssColor;
use bmux_css::values::color::ColorContext;
use bmux_raster::path::{Path, PathSink, Transform};

/// A byte stream over attribute text with SVG number and separator rules.
pub struct Stream<'a> {
    s: &'a [u8],
    pub pos: usize,
}

impl<'a> Stream<'a> {
    pub const fn new(s: &'a str) -> Self {
        Self {
            s: s.as_bytes(),
            pos: 0,
        }
    }

    pub const fn at_end(&self) -> bool {
        self.pos >= self.s.len()
    }

    pub fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    pub fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')) {
            self.pos += 1;
        }
    }

    /// Skip whitespace, an optional comma, and whitespace.
    pub fn skip_sep(&mut self) {
        self.skip_ws();
        if self.peek() == Some(b',') {
            self.pos += 1;
            self.skip_ws();
        }
    }

    pub fn rest(&self) -> &'a str {
        std::str::from_utf8(self.s.get(self.pos..).unwrap_or(&[])).unwrap_or("")
    }

    /// An SVG number (sign, digits, fraction, exponent), without surrounding separators.
    pub fn number(&mut self) -> Option<f32> {
        let start = self.pos;
        let mut i = self.pos;
        let s = self.s;
        if matches!(s.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let digits_start = i;
        while s.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let mut any = i > digits_start;
        if s.get(i) == Some(&b'.') {
            let frac = i + 1;
            let mut j = frac;
            while s.get(j).is_some_and(u8::is_ascii_digit) {
                j += 1;
            }
            if j > frac {
                any = true;
                i = j;
            } else if any {
                i = frac;
            }
        }
        if !any {
            self.pos = start;
            return None;
        }
        if matches!(s.get(i), Some(b'e' | b'E')) {
            // Not the start of a unit like `em` / `ex`.
            let mut j = i + 1;
            if matches!(s.get(j), Some(b'+' | b'-')) {
                j += 1;
            }
            if s.get(j).is_some_and(u8::is_ascii_digit) {
                while s.get(j).is_some_and(u8::is_ascii_digit) {
                    j += 1;
                }
                i = j;
            }
        }
        let text = std::str::from_utf8(&s[start..i]).ok()?;
        let v: f64 = text.parse().ok()?;
        self.pos = i;
        #[allow(clippy::cast_possible_truncation)] // SVG numbers are single precision.
        let v = v as f32;
        v.is_finite().then_some(v)
    }

    /// A number followed by an optional separator.
    pub fn list_number(&mut self) -> Option<f32> {
        self.skip_ws();
        let n = self.number()?;
        self.skip_sep();
        Some(n)
    }

    /// An arc flag (`0` or `1`, possibly without a following separator).
    fn flag(&mut self) -> Option<bool> {
        self.skip_ws();
        let v = match self.peek()? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.pos += 1;
        self.skip_sep();
        Some(v)
    }
}

/// Parse a whole string as one number.
pub fn parse_number(s: &str) -> Option<f32> {
    let mut st = Stream::new(s.trim());
    let n = st.number()?;
    st.at_end().then_some(n)
}

/// A list of numbers separated by whitespace and / or commas.
pub fn parse_number_list(s: &str) -> Vec<f32> {
    let mut st = Stream::new(s);
    let mut out = Vec::new();
    st.skip_ws();
    while !st.at_end() {
        let Some(n) = st.list_number() else { break };
        out.push(n);
    }
    out
}

/// Length units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    None,
    Px,
    Em,
    Ex,
    In,
    Cm,
    Mm,
    Pt,
    Pc,
    Percent,
}

/// A length as written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Length {
    pub n: f32,
    pub unit: Unit,
}

impl Length {
    pub const fn new(n: f32, unit: Unit) -> Self {
        Self { n, unit }
    }

    pub const fn zero() -> Self {
        Self::new(0.0, Unit::None)
    }
}

impl Stream<'_> {
    pub fn length(&mut self) -> Option<Length> {
        self.skip_ws();
        let n = self.number()?;
        let rest = self.rest().as_bytes();
        let lower = |i: usize| rest.get(i).map(u8::to_ascii_lowercase);
        let (unit, len) = match (lower(0), lower(1)) {
            (Some(b'%'), _) => (Unit::Percent, 1),
            (Some(b'p'), Some(b'x')) => (Unit::Px, 2),
            (Some(b'e'), Some(b'm')) => (Unit::Em, 2),
            (Some(b'e'), Some(b'x')) => (Unit::Ex, 2),
            (Some(b'i'), Some(b'n')) => (Unit::In, 2),
            (Some(b'c'), Some(b'm')) => (Unit::Cm, 2),
            (Some(b'm'), Some(b'm')) => (Unit::Mm, 2),
            (Some(b'p'), Some(b't')) => (Unit::Pt, 2),
            (Some(b'p'), Some(b'c')) => (Unit::Pc, 2),
            _ => (Unit::None, 0),
        };
        self.pos += len;
        Some(Length::new(n, unit))
    }
}

/// Parse a whole string as one length.
pub fn parse_length(s: &str) -> Option<Length> {
    let mut st = Stream::new(s.trim());
    let l = st.length()?;
    st.at_end().then_some(l)
}

/// A list of lengths.
pub fn parse_length_list(s: &str) -> Vec<Length> {
    let mut st = Stream::new(s);
    let mut out = Vec::new();
    st.skip_ws();
    while !st.at_end() {
        let Some(l) = st.length() else { break };
        out.push(l);
        st.skip_sep();
    }
    out
}

/// A straight-alpha colour with alpha in 0..=1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f32,
}

impl Color {
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 1.0,
    };
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0.0,
    };

    /// Premultiplied RGBA8 with an extra opacity factor.
    #[must_use]
    pub fn premultiplied(self, opacity: f32) -> [u8; 4] {
        let a = (self.a * opacity).clamp(0.0, 1.0);
        let m = |c: u8| to_u8(f32::from(c) * a);
        [m(self.r), m(self.g), m(self.b), to_u8(a * 255.0)]
    }
}

/// Round and clamp to a byte.
#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
pub fn to_u8(v: f32) -> u8 {
    // Clamped to 0..=255 first.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let b = bmux_raster::path::round_positive(v.clamp(0.0, 255.0)) as u8;
    b
}

#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
fn from_absolute(c: &AbsoluteColor) -> Color {
    let [r, g, b, a] = c.to_rgba8();
    #[allow(clippy::cast_possible_truncation)] // Alpha in 0..=1.
    let alpha = c.alpha_value().clamp(0.0, 1.0) as f32;
    let _ = a;
    Color { r, g, b, a: alpha }
}

/// A parsed colour value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColorValue {
    Color(Color),
    CurrentColor,
}

/// Parse a CSS colour (`currentColor` included). A trailing `icc-color(...)` is ignored.
pub fn parse_color(s: &str) -> Option<ColorValue> {
    let mut s = s.trim();
    if let Some(i) = s.find("icc-color(") {
        s = s[..i].trim();
    }
    if s.eq_ignore_ascii_case("currentcolor") {
        return Some(ColorValue::CurrentColor);
    }
    let values = parse_component_values(s);
    let mut cursor = Cursor::new(&values);
    cursor.skip_whitespace();
    let color = CssColor::parse(&mut cursor).ok()?;
    cursor.skip_whitespace();
    if !cursor.is_exhausted() {
        return None;
    }
    if color.depends_on_current_color() {
        if matches!(color, CssColor::CurrentColor) {
            return Some(ColorValue::CurrentColor);
        }
        return None;
    }
    let resolved = color.resolve(&ColorContext {
        current_color: AbsoluteColor::from_rgba8(0, 0, 0, 1.0),
        dark: false,
    });
    Some(ColorValue::Color(from_absolute(&resolved)))
}

/// A paint as written.
#[derive(Debug, Clone, PartialEq)]
pub enum PaintValue {
    None,
    Color(ColorValue),
    /// `url(#id)` with an optional fallback.
    Url(String, Option<Box<Self>>),
    ContextFill,
    ContextStroke,
}

pub fn parse_paint(s: &str) -> Option<PaintValue> {
    let s = s.trim();
    match s {
        "none" => return Some(PaintValue::None),
        "context-fill" => return Some(PaintValue::ContextFill),
        "context-stroke" => return Some(PaintValue::ContextStroke),
        _ => {}
    }
    if s.starts_with("url(") {
        let end = s.find(')')?;
        let id = parse_iri(&s[..=end])?.to_owned();
        let rest = s[end + 1..].trim();
        let fallback = if rest.is_empty() {
            None
        } else {
            Some(Box::new(parse_paint(rest)?))
        };
        return Some(PaintValue::Url(id, fallback));
    }
    parse_color(s).map(PaintValue::Color)
}

/// The id in `url(#id)`, `url("#id")` or `#id`.
pub fn parse_iri(s: &str) -> Option<&str> {
    let s = s.trim();
    let inner = if let Some(rest) = s.strip_prefix("url(") {
        let end = rest.find(')')?;
        rest[..end].trim().trim_matches(['"', '\''])
    } else {
        s
    };
    let id = inner.trim().strip_prefix('#')?;
    (!id.is_empty()).then_some(id)
}

/// Rotation by `deg` degrees.
pub fn rotate(deg: f32) -> Transform {
    let r = f64::from(deg).to_radians();
    #[allow(clippy::cast_possible_truncation)]
    let (s, c) = (libm::sin(r) as f32, libm::cos(r) as f32);
    Transform {
        m: [c, s, -s, c, 0.0, 0.0],
    }
}

fn tan_deg(deg: f32) -> f32 {
    #[allow(clippy::cast_possible_truncation)]
    let t = libm::tan(f64::from(deg).to_radians()) as f32;
    t
}

/// `inner` then `outer`: the matrix product `outer * inner`.
pub fn concat(outer: &Transform, inner: &Transform) -> Transform {
    inner.then(outer)
}

/// An angle with an optional unit, in degrees.
pub fn parse_angle_in(st: &mut Stream<'_>) -> Option<f32> {
    st.skip_ws();
    let n = st.number()?;
    let rest = st.rest();
    let (factor, len) = if rest.starts_with("deg") {
        (1.0, 3)
    } else if rest.starts_with("grad") {
        (0.9, 4)
    } else if rest.starts_with("rad") {
        (180.0 / std::f32::consts::PI, 3)
    } else if rest.starts_with("turn") {
        (360.0, 4)
    } else {
        (1.0, 0)
    };
    st.pos += len;
    Some(n * factor)
}

/// Parse a whole string as an angle in degrees.
pub fn parse_angle(s: &str) -> Option<f32> {
    let mut st = Stream::new(s.trim());
    let a = parse_angle_in(&mut st)?;
    st.at_end().then_some(a)
}

/// A transform list (SVG 1.1 syntax plus CSS transform functions with units). Returns
/// `None` when the list is invalid (the attribute is then ignored).
#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
pub fn parse_transform(s: &str) -> Option<Transform> {
    let mut st = Stream::new(s);
    let mut ts = Transform::IDENTITY;
    st.skip_ws();
    if st.rest().trim() == "none" {
        return Some(ts);
    }
    loop {
        st.skip_sep();
        if st.at_end() {
            return Some(ts);
        }
        let rest = st.rest();
        let name_len = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        let name = rest[..name_len].to_ascii_lowercase();
        st.pos += name_len;
        st.skip_ws();
        if st.peek() != Some(b'(') {
            return None;
        }
        st.pos += 1;
        let mut args: Vec<f32> = Vec::new();
        loop {
            st.skip_ws();
            if st.peek() == Some(b')') {
                st.pos += 1;
                break;
            }
            let v = if name.starts_with("rotate") || name.starts_with("skew") {
                parse_angle_in(&mut st)?
            } else {
                let n = st.number()?;
                if st.rest().starts_with("px") {
                    st.pos += 2;
                }
                n
            };
            args.push(v);
            st.skip_sep();
            if args.len() > 6 {
                return None;
            }
        }
        let t = match (name.as_str(), args.as_slice()) {
            ("matrix", &[a, b, c, d, e, f]) => Transform {
                m: [a, b, c, d, e, f],
            },
            ("translate" | "translatex", &[x]) => Transform::translate(x, 0.0),
            ("translate", &[x, y]) => Transform::translate(x, y),
            ("translatey", &[y]) => Transform::translate(0.0, y),
            ("scale", &[x]) => Transform::scale(x, x),
            ("scale", &[x, y]) => Transform::scale(x, y),
            ("scalex", &[x]) => Transform::scale(x, 1.0),
            ("scaley", &[y]) => Transform::scale(1.0, y),
            ("rotate", &[a]) => rotate(a),
            ("rotate", &[a, cx, cy]) => concat(
                &Transform::translate(cx, cy),
                &concat(&rotate(a), &Transform::translate(-cx, -cy)),
            ),
            ("skewx" | "skew", &[a]) => Transform {
                m: [1.0, 0.0, tan_deg(a), 1.0, 0.0, 0.0],
            },
            ("skewy", &[a]) => Transform {
                m: [1.0, tan_deg(a), 0.0, 1.0, 0.0, 0.0],
            },
            ("skew", &[a, b]) => Transform {
                m: [1.0, tan_deg(b), tan_deg(a), 1.0, 0.0, 0.0],
            },
            _ => return None,
        };
        ts = concat(&ts, &t);
    }
}

/// A rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    #[must_use]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    #[must_use]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.w > 0.0 && self.h > 0.0 && self.w.is_finite() && self.h.is_finite()
    }

    /// The bounding box of this rectangle mapped by `ts`.
    #[must_use]
    pub fn transform(&self, ts: &Transform) -> Self {
        let pts = [
            ts.apply(self.x, self.y),
            ts.apply(self.right(), self.y),
            ts.apply(self.x, self.bottom()),
            ts.apply(self.right(), self.bottom()),
        ];
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in pts {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        Self::new(x0, y0, x1 - x0, y1 - y0)
    }

    #[must_use]
    pub fn union(&self, o: &Self) -> Self {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        Self::new(
            x0,
            y0,
            self.right().max(o.right()) - x0,
            self.bottom().max(o.bottom()) - y0,
        )
    }

    #[must_use]
    pub fn intersect(&self, o: &Self) -> Option<Self> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.right().min(o.right());
        let y1 = self.bottom().min(o.bottom());
        (x1 > x0 && y1 > y0).then(|| Self::new(x0, y0, x1 - x0, y1 - y0))
    }

    #[must_use]
    pub fn to_path(self) -> Path {
        let mut p = Path::new();
        p.move_to(self.x, self.y);
        p.line_to(self.right(), self.y);
        p.line_to(self.right(), self.bottom());
        p.line_to(self.x, self.bottom());
        p.close();
        p
    }
}

/// `viewBox`: four numbers with a positive width and height.
pub fn parse_view_box(s: &str) -> Option<Rect> {
    let n = parse_number_list(s);
    if n.len() != 4 {
        return None;
    }
    let r = Rect::new(n[0], n[1], n[2], n[3]);
    r.is_valid().then_some(r)
}

/// `preserveAspectRatio` alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    None,
    XMinYMin,
    XMidYMin,
    XMaxYMin,
    XMinYMid,
    #[default]
    XMidYMid,
    XMaxYMid,
    XMinYMax,
    XMidYMax,
    XMaxYMax,
}

/// `preserveAspectRatio`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AspectRatio {
    pub align: Align,
    pub slice: bool,
}

pub fn parse_aspect(s: &str) -> AspectRatio {
    let mut words = s.split_ascii_whitespace();
    let mut first = words.next().unwrap_or("");
    if first == "defer" {
        first = words.next().unwrap_or("");
    }
    let align = match first {
        "none" => Align::None,
        "xMinYMin" => Align::XMinYMin,
        "xMidYMin" => Align::XMidYMin,
        "xMaxYMin" => Align::XMaxYMin,
        "xMinYMid" => Align::XMinYMid,
        "xMaxYMid" => Align::XMaxYMid,
        "xMinYMax" => Align::XMinYMax,
        "xMidYMax" => Align::XMidYMax,
        "xMaxYMax" => Align::XMaxYMax,
        _ => Align::XMidYMid,
    };
    let slice = words.next() == Some("slice");
    AspectRatio { align, slice }
}

/// The transform mapping `view_box` into a `width` x `height` viewport.
pub fn view_box_transform(
    view_box: Rect,
    aspect: AspectRatio,
    width: f32,
    height: f32,
) -> Transform {
    let sx = width / view_box.w;
    let sy = height / view_box.h;
    if aspect.align == Align::None {
        return concat(
            &Transform::scale(sx, sy),
            &Transform::translate(-view_box.x, -view_box.y),
        );
    }
    let s = if aspect.slice { sx.max(sy) } else { sx.min(sy) };
    let (ax, ay) = match aspect.align {
        Align::XMinYMin => (0.0, 0.0),
        Align::XMidYMin => (0.5, 0.0),
        Align::XMaxYMin => (1.0, 0.0),
        Align::XMinYMid => (0.0, 0.5),
        Align::None | Align::XMidYMid => (0.5, 0.5),
        Align::XMaxYMid => (1.0, 0.5),
        Align::XMinYMax => (0.0, 1.0),
        Align::XMidYMax => (0.5, 1.0),
        Align::XMaxYMax => (1.0, 1.0),
    };
    let dx = view_box.w.mul_add(-s, width) * ax;
    let dy = view_box.h.mul_add(-s, height) * ay;
    concat(
        &Transform {
            m: [s, 0.0, 0.0, s, dx, dy],
        },
        &Transform::translate(-view_box.x, -view_box.y),
    )
}

/// One absolute path segment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    Cubic(f32, f32, f32, f32, f32, f32),
    Quad(f32, f32, f32, f32),
    Close,
}

/// Absolute segments (arcs converted to cubics) from path data. Parsing stops at the
/// first error, keeping the segments before it (SVG 2 §9.5.4).
#[allow(clippy::too_many_lines)] // The path-data grammar, one arm per command.
pub fn parse_path_data(d: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut st = Stream::new(d);
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    // The previous control point for smooth curves.
    let mut last_cubic: Option<(f32, f32)> = None;
    let mut last_quad: Option<(f32, f32)> = None;
    let mut cmd: Option<u8> = None;
    let mut first = true;
    loop {
        st.skip_ws();
        if st.at_end() {
            break;
        }
        let c = st.peek().unwrap_or(0);
        if c.is_ascii_alphabetic() {
            st.pos += 1;
            cmd = Some(c);
        } else if cmd.is_none() || matches!(cmd, Some(b'z' | b'Z')) {
            break;
        }
        let Some(c) = cmd else { break };
        if first && !matches!(c, b'M' | b'm') {
            break;
        }
        first = false;
        let rel = c.is_ascii_lowercase();
        let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
        let mut cubic_ctrl = None;
        let mut quad_ctrl = None;
        macro_rules! num {
            () => {
                match st.list_number() {
                    Some(n) => n,
                    None => break,
                }
            };
        }
        match c.to_ascii_uppercase() {
            b'M' => {
                let x = num!() + ox;
                let y = num!() + oy;
                out.push(Seg::Move(x, y));
                (cx, cy, sx, sy) = (x, y, x, y);
                // Subsequent pairs are implicit line-tos.
                cmd = Some(if rel { b'l' } else { b'L' });
            }
            b'L' => {
                let x = num!() + ox;
                let y = num!() + oy;
                out.push(Seg::Line(x, y));
                (cx, cy) = (x, y);
            }
            b'H' => {
                let x = num!() + ox;
                out.push(Seg::Line(x, cy));
                cx = x;
            }
            b'V' => {
                let y = num!() + oy;
                out.push(Seg::Line(cx, y));
                cy = y;
            }
            b'C' => {
                let x1 = num!() + ox;
                let y1 = num!() + oy;
                let x2 = num!() + ox;
                let y2 = num!() + oy;
                let x = num!() + ox;
                let y = num!() + oy;
                out.push(Seg::Cubic(x1, y1, x2, y2, x, y));
                cubic_ctrl = Some((x2, y2));
                (cx, cy) = (x, y);
            }
            b'S' => {
                let x2 = num!() + ox;
                let y2 = num!() + oy;
                let x = num!() + ox;
                let y = num!() + oy;
                let (x1, y1) = last_cubic.map_or((cx, cy), |(px, py)| {
                    (2.0f32.mul_add(cx, -px), 2.0f32.mul_add(cy, -py))
                });
                out.push(Seg::Cubic(x1, y1, x2, y2, x, y));
                cubic_ctrl = Some((x2, y2));
                (cx, cy) = (x, y);
            }
            b'Q' => {
                let x1 = num!() + ox;
                let y1 = num!() + oy;
                let x = num!() + ox;
                let y = num!() + oy;
                out.push(Seg::Quad(x1, y1, x, y));
                quad_ctrl = Some((x1, y1));
                (cx, cy) = (x, y);
            }
            b'T' => {
                let x = num!() + ox;
                let y = num!() + oy;
                let (x1, y1) = last_quad.map_or((cx, cy), |(px, py)| {
                    (2.0f32.mul_add(cx, -px), 2.0f32.mul_add(cy, -py))
                });
                out.push(Seg::Quad(x1, y1, x, y));
                quad_ctrl = Some((x1, y1));
                (cx, cy) = (x, y);
            }
            b'A' => {
                let rx = num!();
                let ry = num!();
                let angle = num!();
                let Some(large) = st.flag() else { break };
                let Some(sweep) = st.flag() else { break };
                let x = num!() + ox;
                let y = num!() + oy;
                arc_to(
                    &mut out,
                    &ArcParams {
                        x0: cx,
                        y0: cy,
                        rx,
                        ry,
                        angle,
                        large,
                        sweep,
                        x,
                        y,
                    },
                );
                (cx, cy) = (x, y);
            }
            b'Z' => {
                out.push(Seg::Close);
                (cx, cy) = (sx, sy);
                st.skip_sep();
            }
            _ => break,
        }
        last_cubic = cubic_ctrl;
        last_quad = quad_ctrl;
    }
    out
}

struct ArcParams {
    x0: f32,
    y0: f32,
    rx: f32,
    ry: f32,
    angle: f32,
    large: bool,
    sweep: bool,
    x: f32,
    y: f32,
}

/// An elliptical arc as cubic Béziers (SVG 2 Appendix B.2.4 / B.2.5).
#[allow(clippy::many_single_char_names, clippy::similar_names)] // The appendix's notation.
fn arc_to(out: &mut Vec<Seg>, a: &ArcParams) {
    let (x0, y0, x, y) = (
        f64::from(a.x0),
        f64::from(a.y0),
        f64::from(a.x),
        f64::from(a.y),
    );
    if (x0 - x).abs() < 1e-9 && (y0 - y).abs() < 1e-9 {
        return;
    }
    let mut rx = f64::from(a.rx).abs();
    let mut ry = f64::from(a.ry).abs();
    if rx < 1e-9 || ry < 1e-9 {
        out.push(Seg::Line(a.x, a.y));
        return;
    }
    let phi = f64::from(a.angle).to_radians();
    let (sin_phi, cos_phi) = (libm::sin(phi), libm::cos(phi));
    let dx2 = (x0 - x) / 2.0;
    let dy2 = (y0 - y) / 2.0;
    let x1p = cos_phi.mul_add(dx2, sin_phi * dy2);
    let y1p = (-sin_phi).mul_add(dx2, cos_phi * dy2);
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = f64::mul_add(
        ry * ry,
        -(x1p * x1p),
        (rx * rx).mul_add(ry * ry, -(rx * rx) * (y1p * y1p)),
    );
    let den = (rx * rx).mul_add(y1p * y1p, (ry * ry) * (x1p * x1p));
    let mut coef = if den > 0.0 {
        (num / den).max(0.0).sqrt()
    } else {
        0.0
    };
    if a.large == a.sweep {
        coef = -coef;
    }
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-(ry * x1p) / rx);
    let cx = cos_phi.mul_add(cxp, -(sin_phi * cyp)) + f64::midpoint(x0, x);
    let cy = sin_phi.mul_add(cxp, cos_phi * cyp) + f64::midpoint(y0, y);
    let angle = |ux: f64, uy: f64, vx: f64, vy: f64| -> f64 {
        let dot = ux.mul_add(vx, uy * vy);
        let len = ux.hypot(uy) * vx.hypot(vy);
        let mut a = libm::acos((dot / len).clamp(-1.0, 1.0));
        if ux.mul_add(vy, -(uy * vx)) < 0.0 {
            a = -a;
        }
        a
    };
    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;
    let theta1 = angle(1.0, 0.0, ux, uy);
    let mut dtheta = angle(ux, uy, vx, vy);
    let tau = std::f64::consts::TAU;
    if !a.sweep && dtheta > 0.0 {
        dtheta -= tau;
    } else if a.sweep && dtheta < 0.0 {
        dtheta += tau;
    }
    let segments = (dtheta.abs() / (std::f64::consts::FRAC_PI_2) - 1e-7)
        .ceil()
        .max(1.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // At most 5.
    let n = segments.min(8.0) as usize;
    #[allow(clippy::cast_precision_loss)]
    let delta = dtheta / n as f64;
    let t = 4.0 / 3.0 * libm::tan(delta / 4.0);
    let point = |th: f64| -> (f64, f64, f64, f64) {
        let (s, c) = (libm::sin(th), libm::cos(th));
        let px = cos_phi.mul_add(rx * c, -(sin_phi * ry * s)) + cx;
        let py = sin_phi.mul_add(rx * c, cos_phi * ry * s) + cy;
        // Derivative direction.
        let dx = cos_phi.mul_add(-rx * s, -(sin_phi * ry * c));
        let dy = sin_phi.mul_add(-rx * s, cos_phi * ry * c);
        (px, py, dx, dy)
    };
    let mut th = theta1;
    for i in 0..n {
        let (p0x, p0y, d0x, d0y) = point(th);
        let th2 = th + delta;
        let (p1x, p1y, d1x, d1y) = point(th2);
        let end = if i + 1 == n { (x, y) } else { (p1x, p1y) };
        #[allow(clippy::cast_possible_truncation)]
        out.push(Seg::Cubic(
            t.mul_add(d0x, p0x) as f32,
            t.mul_add(d0y, p0y) as f32,
            (-t).mul_add(d1x, p1x) as f32,
            (-t).mul_add(d1y, p1y) as f32,
            end.0 as f32,
            end.1 as f32,
        ));
        th = th2;
    }
}

/// Build a raster path from segments.
#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
pub fn segs_to_path(segs: &[Seg]) -> Path {
    let mut p = Path::new();
    let mut open = false;
    for s in segs {
        match *s {
            Seg::Move(x, y) => {
                p.move_to(x, y);
                open = true;
            }
            Seg::Line(x, y) => {
                if open {
                    p.line_to(x, y);
                }
            }
            Seg::Cubic(a, b, c, d, x, y) => {
                if open {
                    p.curve_to(a, b, c, d, x, y);
                }
            }
            Seg::Quad(a, b, x, y) => {
                if open {
                    p.quad_to(a, b, x, y);
                }
            }
            Seg::Close => p.close(),
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_lengths() {
        assert_eq!(parse_number(" 1.5e2 "), Some(150.0));
        assert_eq!(parse_number(".5"), Some(0.5));
        assert_eq!(parse_number("1."), Some(1.0));
        assert_eq!(parse_number("abc"), None);
        assert_eq!(
            parse_number_list("1,2 3-4.5.5"),
            vec![1.0, 2.0, 3.0, -4.5, 0.5]
        );
        assert_eq!(parse_length("2em"), Some(Length::new(2.0, Unit::Em)));
        assert_eq!(parse_length("50%"), Some(Length::new(50.0, Unit::Percent)));
        assert_eq!(parse_length("1e1ex"), Some(Length::new(10.0, Unit::Ex)));
    }

    #[test]
    fn colors_and_paints() {
        assert_eq!(
            parse_color("#f00"),
            Some(ColorValue::Color(Color {
                r: 255,
                g: 0,
                b: 0,
                a: 1.0
            }))
        );
        assert_eq!(parse_color("currentColor"), Some(ColorValue::CurrentColor));
        assert!(
            matches!(parse_color("rgba(0, 0, 255, 0.5)"), Some(ColorValue::Color(c)) if (c.a - 0.5).abs() < 1e-6)
        );
        assert_eq!(
            parse_paint("url(#g) red"),
            Some(PaintValue::Url(
                "g".into(),
                Some(Box::new(PaintValue::Color(ColorValue::Color(Color {
                    r: 255,
                    g: 0,
                    b: 0,
                    a: 1.0
                }))))
            ))
        );
        assert_eq!(parse_paint("none"), Some(PaintValue::None));
    }

    #[test]
    fn transforms() {
        let t = parse_transform("translate(10,20) scale(2)").unwrap();
        assert_eq!(t.apply(1.0, 1.0), (12.0, 22.0));
        let r = parse_transform("rotate(90)").unwrap();
        let (x, y) = r.apply(1.0, 0.0);
        assert!(x.abs() < 1e-6 && (y - 1.0).abs() < 1e-6);
        let css = parse_transform("translate(10px, 5px) rotate(0.25turn)").unwrap();
        let (x, y) = css.apply(1.0, 0.0);
        assert!((x - 10.0).abs() < 1e-5 && (y - 6.0).abs() < 1e-5);
        assert!(parse_transform("scale(").is_none());
    }

    #[test]
    fn path_data_with_arcs_and_errors() {
        let segs = parse_path_data("M10 10 h10 v10 z m5,5 l1 1 a5 5 0 0 1 10 0");
        assert!(matches!(segs[0], Seg::Move(10.0, 10.0)));
        assert!(matches!(segs[1], Seg::Line(20.0, 10.0)));
        assert!(matches!(segs[4], Seg::Move(15.0, 15.0)));
        assert!(
            matches!(segs.last(), Some(Seg::Cubic(_, _, _, _, x, y)) if (*x - 26.0).abs() < 1e-4 && (*y - 16.0).abs() < 1e-4)
        );
        // Stops at the error, keeping what came before.
        let segs = parse_path_data("M0 0 L10 10 L20 x");
        assert_eq!(segs.len(), 2);
        // Compact flags.
        let segs = parse_path_data("M0 0a5 5 0 1010 0");
        assert!(segs.len() > 1);
    }
}

#[cfg(test)]
mod debug_tests {
    #[test]
    fn debug_colors() {
        for c in [
            "rgba(0, 127, 0, 50%)",
            "red icc-color(acmecmyk, 0.11, 0.48, 0.83, 0.00)",
            "hsl(120, 200%, 25%)",
            "red",
        ] {
            eprintln!(
                "{c:?} -> {:?} / {:?}",
                super::parse_color(c),
                super::parse_paint(c)
            );
        }
    }
}
