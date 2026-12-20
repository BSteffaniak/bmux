//! Colour vector glyphs: `CPAL` palettes and `COLR` versions 0 and 1, parsed into a paint
//! graph and rendered to RGBA with the owned rasterizer.
//!
//! Version 1 support covers every paint format (layers, solid fills, linear / radial /
//! sweep gradients with pad, repeat and reflect, glyph clips, nested colour glyphs, all
//! transforms and their variable forms) and every composite mode. Clip boxes are used to
//! size the canvas when present.

use crate::face::{Face, tags};
use crate::outline::Transform;
use crate::raster::{FillRule, rasterize};
use crate::reader::{Reader, u16_at, u32_at};
use crate::tables::layout::offset32;
use crate::tables::var::{ItemVariationStore, delta_set_index};

const MAX_DEPTH: u8 = 32;
const MAX_NODES: usize = 4096;

/// An RGBA colour with straight alpha.
pub type Rgba = [u8; 4];

/// The colour of `index` in `palette` (`CPAL` stores BGRA).
#[must_use]
pub fn palette_color(cpal: &[u8], palette: u16, index: u16) -> Option<Rgba> {
    let entries = u16_at(cpal, 2)?;
    let palettes = u16_at(cpal, 4)?;
    if index >= entries {
        return None;
    }
    let palette = if palette < palettes { palette } else { 0 };
    let records = u32_at(cpal, 8)? as usize;
    let first = usize::from(u16_at(cpal, 12 + usize::from(palette) * 2)?);
    let at = records + (first + usize::from(index)) * 4;
    let b = crate::reader::slice(cpal, at, 4)?;
    Some([b[2], b[1], b[0], b[3]])
}

/// Number of palettes in `CPAL`.
#[must_use]
pub fn palette_count(cpal: &[u8]) -> u16 {
    u16_at(cpal, 4).unwrap_or(0)
}

/// One `COLR` v0 layer: a glyph filled with a palette entry (`0xFFFF` = foreground).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layer {
    /// Glyph whose outline is the layer shape.
    pub glyph: u16,
    /// Palette index.
    pub palette_index: u16,
}

/// The `COLR` v0 layers of `glyph`.
#[must_use]
pub fn colr_v0_layers(colr: &[u8], glyph: u16) -> Vec<Layer> {
    let (Some(count), Some(base), Some(layers)) =
        (u16_at(colr, 2), u32_at(colr, 4), u32_at(colr, 8))
    else {
        return Vec::new();
    };
    let (mut lo, mut hi) = (0usize, usize::from(count));
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        let at = base as usize + mid * 6;
        let Some(g) = u16_at(colr, at) else {
            return Vec::new();
        };
        match g.cmp(&glyph) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let first = usize::from(u16_at(colr, at + 2).unwrap_or(0));
                let n = usize::from(u16_at(colr, at + 4).unwrap_or(0));
                return (first..first + n)
                    .filter_map(|i| {
                        let at = layers as usize + i * 4;
                        Some(Layer {
                            glyph: u16_at(colr, at)?,
                            palette_index: u16_at(colr, at + 2)?,
                        })
                    })
                    .collect();
            }
        }
    }
    Vec::new()
}

/// How a gradient continues past its color line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extend {
    /// Clamp to the end colours.
    Pad,
    /// Repeat.
    Repeat,
    /// Mirror.
    Reflect,
}

/// A gradient stop: offset and resolved colour (palette index kept for inspection).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorStop {
    /// Stop offset.
    pub offset: f32,
    /// Palette index (`0xFFFF` = foreground).
    pub palette_index: u16,
    /// Alpha multiplier.
    pub alpha: f32,
}

/// A color line.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorLine {
    /// Extend mode.
    pub extend: Extend,
    /// Stops sorted by offset.
    pub stops: Vec<ColorStop>,
}

/// A resolved `COLR` v1 paint (variations applied).
#[derive(Debug, Clone, PartialEq)]
pub enum Paint {
    /// Paint layers in order.
    Layers(Vec<Self>),
    /// Solid colour.
    Solid {
        /// Palette index.
        palette_index: u16,
        /// Alpha multiplier.
        alpha: f32,
    },
    /// Linear gradient through p0 / p1 with rotation point p2.
    Linear {
        /// Color line.
        line: ColorLine,
        /// Points p0, p1, p2.
        points: [(f32, f32); 3],
    },
    /// Two-circle radial gradient.
    Radial {
        /// Color line.
        line: ColorLine,
        /// Start circle centre and radius.
        c0: (f32, f32, f32),
        /// End circle centre and radius.
        c1: (f32, f32, f32),
    },
    /// Sweep gradient (angles in degrees, counter-clockwise).
    Sweep {
        /// Color line.
        line: ColorLine,
        /// Centre.
        center: (f32, f32),
        /// Start angle.
        start: f32,
        /// End angle.
        end: f32,
    },
    /// Clip `paint` to `glyph`'s outline.
    Glyph {
        /// Glyph id.
        glyph: u16,
        /// Fill.
        paint: Box<Self>,
    },
    /// Apply an affine transform (font units).
    Transform {
        /// Transform.
        transform: Transform,
        /// Child.
        paint: Box<Self>,
    },
    /// Composite `source` over `backdrop` with `mode`.
    Composite {
        /// Source.
        source: Box<Self>,
        /// Mode code (0..=27).
        mode: u8,
        /// Backdrop.
        backdrop: Box<Self>,
    },
}

struct Parser<'a, 'c> {
    colr: &'a [u8],
    store: Option<ItemVariationStore<'a>>,
    var_map: Option<&'a [u8]>,
    coords: &'c [f32],
    nodes: usize,
}

fn offset24(data: &[u8], at: usize) -> Option<&[u8]> {
    let b = crate::reader::slice(data, at, 3)?;
    let off = (usize::from(b[0]) << 16) | (usize::from(b[1]) << 8) | usize::from(b[2]);
    if off == 0 {
        return None;
    }
    data.get(off..)
}

impl<'a> Parser<'a, '_> {
    fn delta(&self, base: u32, i: u32) -> f32 {
        if base == u32::MAX || self.coords.iter().all(|&c| c == 0.0) {
            return 0.0;
        }
        let Some(store) = self.store else {
            return 0.0;
        };
        let index = base.saturating_add(i);
        let (outer, inner) = match self.var_map {
            Some(map) => match delta_set_index(map, index) {
                Some(p) => p,
                None => return 0.0,
            },
            None => (
                u16::try_from(index >> 16).unwrap_or(0),
                u16::try_from(index & 0xffff).unwrap_or(0),
            ),
        };
        store.delta(outer, inner, self.coords)
    }

    fn base_paint(&self, glyph: u16) -> Option<&'a [u8]> {
        let list = offset32(self.colr, 14)?;
        let count = u32_at(list, 0)?;
        let (mut lo, mut hi) = (0u32, count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = 4 + mid as usize * 6;
            let g = u16_at(list, at)?;
            match g.cmp(&glyph) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return offset32(list, at + 2),
            }
        }
        None
    }

    fn color_line(&self, data: &[u8], variable: bool) -> Option<ColorLine> {
        let extend = match *data.first()? {
            1 => Extend::Repeat,
            2 => Extend::Reflect,
            _ => Extend::Pad,
        };
        let count = usize::from(u16_at(data, 1)?);
        let size = if variable { 10 } else { 6 };
        let mut stops = Vec::with_capacity(count);
        for i in 0..count.min(256) {
            let mut r = Reader::at(data, 3 + i * size);
            let mut offset = r.f2dot14()?;
            let palette_index = r.u16()?;
            let mut alpha = r.f2dot14()?;
            if variable {
                let base = r.u32()?;
                offset += self.delta(base, 0) / 16384.0;
                alpha += self.delta(base, 1) / 16384.0;
            }
            stops.push(ColorStop {
                offset,
                palette_index,
                alpha: alpha.clamp(0.0, 1.0),
            });
        }
        stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        Some(ColorLine { extend, stops })
    }

    #[allow(clippy::too_many_lines)] // One arm per paint format.
    fn paint(&mut self, data: &'a [u8], depth: u8) -> Option<Paint> {
        self.nodes += 1;
        if depth > MAX_DEPTH || self.nodes > MAX_NODES {
            return None;
        }
        let format = *data.first()?;
        let variable = format % 2 == 1 && (3..=31).contains(&format);
        let child = |p: &mut Self| -> Option<Box<Paint>> {
            offset24(data, 1)
                .and_then(|d| p.paint(d, depth + 1))
                .map(Box::new)
        };
        let mut r = Reader::at(data, 4);
        let deg = |v: f32| v * 180.0;
        Some(match format {
            1 => {
                let n = data.get(1).copied()?;
                let first = u32_at(data, 2)?;
                let list = offset32(self.colr, 18)?;
                let mut layers = Vec::with_capacity(usize::from(n));
                for i in 0..u32::from(n) {
                    let off = u32_at(list, 4 + (first.checked_add(i)? as usize) * 4)?;
                    if let Some(p) = list
                        .get(off as usize..)
                        .and_then(|d| self.paint(d, depth + 1))
                    {
                        layers.push(p);
                    }
                }
                Paint::Layers(layers)
            }
            2 | 3 => {
                let mut r = Reader::at(data, 1);
                let palette_index = r.u16()?;
                let mut alpha = r.f2dot14()?;
                if variable {
                    alpha += self.delta(r.u32()?, 0) / 16384.0;
                }
                Paint::Solid {
                    palette_index,
                    alpha: alpha.clamp(0.0, 1.0),
                }
            }
            4 | 5 => {
                let line = self.color_line(offset24(data, 1)?, variable)?;
                let mut v = [0.0f32; 6];
                for x in &mut v {
                    *x = f32::from(r.i16()?);
                }
                if variable {
                    let base = r.u32()?;
                    for (i, x) in v.iter_mut().enumerate() {
                        *x += self.delta(base, u32::try_from(i).unwrap_or(0));
                    }
                }
                Paint::Linear {
                    line,
                    points: [(v[0], v[1]), (v[2], v[3]), (v[4], v[5])],
                }
            }
            6 | 7 => {
                let line = self.color_line(offset24(data, 1)?, variable)?;
                let mut v = [
                    f32::from(r.i16()?),
                    f32::from(r.i16()?),
                    f32::from(r.u16()?),
                    f32::from(r.i16()?),
                    f32::from(r.i16()?),
                    f32::from(r.u16()?),
                ];
                if variable {
                    let base = r.u32()?;
                    for (i, x) in v.iter_mut().enumerate() {
                        *x += self.delta(base, u32::try_from(i).unwrap_or(0));
                    }
                }
                Paint::Radial {
                    line,
                    c0: (v[0], v[1], v[2].max(0.0)),
                    c1: (v[3], v[4], v[5].max(0.0)),
                }
            }
            8 | 9 => {
                let line = self.color_line(offset24(data, 1)?, variable)?;
                let mut cx = f32::from(r.i16()?);
                let mut cy = f32::from(r.i16()?);
                let mut start = r.f2dot14()?;
                let mut end = r.f2dot14()?;
                if variable {
                    let base = r.u32()?;
                    cx += self.delta(base, 0);
                    cy += self.delta(base, 1);
                    start += self.delta(base, 2) / 16384.0;
                    end += self.delta(base, 3) / 16384.0;
                }
                Paint::Sweep {
                    line,
                    center: (cx, cy),
                    start: deg(start),
                    end: deg(end),
                }
            }
            10 => {
                let glyph = u16_at(data, 4)?;
                Paint::Glyph {
                    glyph,
                    paint: child(self)?,
                }
            }
            11 => {
                let glyph = u16_at(data, 1)?;
                let base = self.base_paint(glyph)?;
                return self.paint(base, depth + 1);
            }
            12 | 13 => {
                let paint = child(self)?;
                let t = offset24(data, 4)?;
                let mut tr = Reader::new(t);
                let mut m = [
                    tr.fixed()?,
                    tr.fixed()?,
                    tr.fixed()?,
                    tr.fixed()?,
                    tr.fixed()?,
                    tr.fixed()?,
                ];
                if variable {
                    let base = tr.u32()?;
                    for (i, x) in m.iter_mut().enumerate() {
                        *x += self.delta(base, u32::try_from(i).unwrap_or(0)) / 65536.0;
                    }
                }
                Paint::Transform {
                    transform: Transform { m },
                    paint,
                }
            }
            14 | 15 => {
                let paint = child(self)?;
                let mut dx = f32::from(r.i16()?);
                let mut dy = f32::from(r.i16()?);
                if variable {
                    let base = r.u32()?;
                    dx += self.delta(base, 0);
                    dy += self.delta(base, 1);
                }
                Paint::Transform {
                    transform: Transform::translate(dx, dy),
                    paint,
                }
            }
            16..=23 => {
                let paint = child(self)?;
                let uniform = format >= 20;
                let around = matches!(format, 18 | 19 | 22 | 23);
                let mut sx = r.f2dot14()?;
                let mut sy = if uniform { sx } else { r.f2dot14()? };
                let (mut cx, mut cy) = if around {
                    (f32::from(r.i16()?), f32::from(r.i16()?))
                } else {
                    (0.0, 0.0)
                };
                if variable {
                    let base = r.u32()?;
                    let mut i = 0;
                    sx += self.delta(base, i) / 16384.0;
                    i += 1;
                    if uniform {
                        sy = sx;
                    } else {
                        sy += self.delta(base, i) / 16384.0;
                        i += 1;
                    }
                    if around {
                        cx += self.delta(base, i);
                        cy += self.delta(base, i + 1);
                    }
                }
                let t = Transform::translate(-cx, -cy)
                    .then(&Transform::scale(sx, sy))
                    .then(&Transform::translate(cx, cy));
                Paint::Transform {
                    transform: t,
                    paint,
                }
            }
            24..=27 => {
                let paint = child(self)?;
                let around = format >= 26;
                let mut angle = r.f2dot14()?;
                let (mut cx, mut cy) = if around {
                    (f32::from(r.i16()?), f32::from(r.i16()?))
                } else {
                    (0.0, 0.0)
                };
                if variable {
                    let base = r.u32()?;
                    angle += self.delta(base, 0) / 16384.0;
                    if around {
                        cx += self.delta(base, 1);
                        cy += self.delta(base, 2);
                    }
                }
                let radians = angle * std::f32::consts::PI;
                let (s, c) = (libm::sinf(radians), libm::cosf(radians));
                let rot = Transform {
                    m: [c, s, -s, c, 0.0, 0.0],
                };
                let t = Transform::translate(-cx, -cy)
                    .then(&rot)
                    .then(&Transform::translate(cx, cy));
                Paint::Transform {
                    transform: t,
                    paint,
                }
            }
            28..=31 => {
                let paint = child(self)?;
                let around = format >= 30;
                let mut ax = r.f2dot14()?;
                let mut ay = r.f2dot14()?;
                let (mut cx, mut cy) = if around {
                    (f32::from(r.i16()?), f32::from(r.i16()?))
                } else {
                    (0.0, 0.0)
                };
                if variable {
                    let base = r.u32()?;
                    ax += self.delta(base, 0) / 16384.0;
                    ay += self.delta(base, 1) / 16384.0;
                    if around {
                        cx += self.delta(base, 2);
                        cy += self.delta(base, 3);
                    }
                }
                let pi = std::f32::consts::PI;
                // Positive x skew leans the top to the left (counter-clockwise from y).
                let skew = Transform {
                    m: [
                        1.0,
                        libm::tanf(ay * pi),
                        -libm::tanf(ax * pi),
                        1.0,
                        0.0,
                        0.0,
                    ],
                };
                let t = Transform::translate(-cx, -cy)
                    .then(&skew)
                    .then(&Transform::translate(cx, cy));
                Paint::Transform {
                    transform: t,
                    paint,
                }
            }
            32 => {
                let source = Box::new(self.paint(offset24(data, 1)?, depth + 1)?);
                let mode = *data.get(4)?;
                let backdrop = Box::new(self.paint(offset24(data, 5)?, depth + 1)?);
                Paint::Composite {
                    source,
                    mode,
                    backdrop,
                }
            }
            _ => return None,
        })
    }
}

/// The resolved `COLR` v1 paint graph of `glyph` at the face's variation coordinates.
#[must_use]
pub fn colr_v1_paint(face: &Face<'_>, glyph: u16) -> Option<Paint> {
    let colr = face.table(tags::COLR)?;
    if u16_at(colr, 0)? < 1 {
        return None;
    }
    let mut parser = Parser {
        colr,
        store: offset32(colr, 30).map(ItemVariationStore::new),
        var_map: offset32(colr, 26),
        coords: face.coords(),
        nodes: 0,
    };
    let base = parser.base_paint(glyph)?;
    parser.paint(base, 0)
}

/// The `COLR` v1 clip box of `glyph`: `[x_min, y_min, x_max, y_max]` in font units.
#[must_use]
pub fn colr_clip_box(face: &Face<'_>, glyph: u16) -> Option<[f32; 4]> {
    let colr = face.table(tags::COLR)?;
    let list = offset32(colr, 22)?;
    let count = u32_at(list, 1)?;
    for i in 0..count.min(65_536) as usize {
        let at = 5 + i * 7;
        let start = u16_at(list, at)?;
        let end = u16_at(list, at + 2)?;
        if glyph < start || glyph > end {
            continue;
        }
        let b = offset24(list, at + 4)?;
        let mut r = Reader::at(b, 1);
        return Some([
            f32::from(r.i16()?),
            f32::from(r.i16()?),
            f32::from(r.i16()?),
            f32::from(r.i16()?),
        ]);
    }
    None
}

/// A rendered colour glyph: straight-alpha RGBA.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColorImage {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Left edge in the target pixel space.
    pub left: i32,
    /// Top edge in the target pixel space.
    pub top: i32,
    /// Row-major RGBA.
    pub rgba: Vec<u8>,
}

/// Premultiplied RGBA layer.
#[derive(Clone)]
struct Layer32 {
    px: Vec<[f32; 4]>,
}

struct Renderer<'f, 'a> {
    face: &'f Face<'a>,
    cpal: Option<&'a [u8]>,
    palette: u16,
    foreground: Rgba,
    width: usize,
    height: usize,
    /// Font units → pixels.
    base: Transform,
}

fn premul(c: Rgba, alpha: f32) -> [f32; 4] {
    let a = f32::from(c[3]) / 255.0 * alpha;
    [
        f32::from(c[0]) / 255.0 * a,
        f32::from(c[1]) / 255.0 * a,
        f32::from(c[2]) / 255.0 * a,
        a,
    ]
}

impl Renderer<'_, '_> {
    fn color(&self, index: u16, alpha: f32) -> [f32; 4] {
        let c = if index == 0xFFFF {
            self.foreground
        } else {
            self.cpal
                .and_then(|c| palette_color(c, self.palette, index))
                .unwrap_or(self.foreground)
        };
        premul(c, alpha)
    }

    fn blank(&self) -> Layer32 {
        Layer32 {
            px: vec![[0.0; 4]; self.width * self.height],
        }
    }

    #[allow(clippy::many_single_char_names)] // Stop and colour arithmetic.
    fn sample_line(&self, line: &ColorLine, t: f32) -> [f32; 4] {
        let stops = &line.stops;
        if stops.is_empty() {
            return [0.0; 4];
        }
        let (first, last) = (stops[0].offset, stops[stops.len() - 1].offset);
        let span = last - first;
        let mut t = t;
        if span > 0.0 {
            match line.extend {
                Extend::Pad => {}
                Extend::Repeat => t = first + (t - first).rem_euclid(span),
                Extend::Reflect => {
                    let u = (t - first).rem_euclid(2.0 * span);
                    t = first
                        + if u > span {
                            2.0f32.mul_add(span, -u)
                        } else {
                            u
                        };
                }
            }
        }
        if t <= first {
            return self.color(stops[0].palette_index, stops[0].alpha);
        }
        if t >= last {
            let s = stops[stops.len() - 1];
            return self.color(s.palette_index, s.alpha);
        }
        for w in stops.windows(2) {
            if t >= w[0].offset && t <= w[1].offset {
                let a = self.color(w[0].palette_index, w[0].alpha);
                let b = self.color(w[1].palette_index, w[1].alpha);
                let d = w[1].offset - w[0].offset;
                let f = if d > 0.0 { (t - w[0].offset) / d } else { 0.0 };
                return std::array::from_fn(|i| (b[i] - a[i]).mul_add(f, a[i]));
            }
        }
        [0.0; 4]
    }

    /// Fill the whole layer by evaluating `f` at each pixel centre in paint space.
    fn fill(&self, ctm: &Transform, f: &dyn Fn(f32, f32) -> Option<[f32; 4]>) -> Layer32 {
        let mut layer = self.blank();
        let Some(inv) = ctm.then(&self.base).invert() else {
            return layer;
        };
        for y in 0..self.height {
            for x in 0..self.width {
                #[allow(clippy::cast_precision_loss)] // Canvas coordinates are small.
                let (px, py) = inv.apply(x as f32 + 0.5, y as f32 + 0.5);
                if let Some(c) = f(px, py) {
                    layer.px[y * self.width + x] = c;
                }
            }
        }
        layer
    }

    #[allow(clippy::too_many_lines)] // One arm per paint kind.
    fn render(&self, paint: &Paint, ctm: &Transform, depth: u8) -> Layer32 {
        if depth > MAX_DEPTH {
            return self.blank();
        }
        match paint {
            Paint::Layers(layers) => {
                let mut out = self.blank();
                for l in layers {
                    let src = self.render(l, ctm, depth + 1);
                    composite(&mut out, &src, 3);
                }
                out
            }
            Paint::Solid {
                palette_index,
                alpha,
            } => {
                let c = self.color(*palette_index, *alpha);
                Layer32 {
                    px: vec![c; self.width * self.height],
                }
            }
            Paint::Linear { line, points } => {
                let [p0, p1, p2] = *points;
                let d2 = (p2.0 - p0.0, p2.1 - p0.1);
                let n = (d2.1, -d2.0);
                let d1 = (p1.0 - p0.0, p1.1 - p0.1);
                let nn = n.0.mul_add(n.0, n.1 * n.1);
                let p3 = if nn > 0.0 {
                    let k = d1.0.mul_add(n.0, d1.1 * n.1) / nn;
                    (n.0 * k, n.1 * k)
                } else {
                    d1
                };
                let len = p3.0.mul_add(p3.0, p3.1 * p3.1);
                self.fill(ctm, &|x, y| {
                    if len <= 0.0 {
                        return None;
                    }
                    let t = (x - p0.0).mul_add(p3.0, (y - p0.1) * p3.1) / len;
                    Some(self.sample_line(line, t))
                })
            }
            Paint::Radial { line, c0, c1 } => {
                let (cdx, cdy, dr) = (c1.0 - c0.0, c1.1 - c0.1, c1.2 - c0.2);
                let a = f32::mul_add(dr, -dr, cdx.mul_add(cdx, cdy * cdy));
                self.fill(ctm, &|x, y| {
                    let (pdx, pdy) = (x - c0.0, y - c0.1);
                    let b = f32::mul_add(c0.2, dr, pdx.mul_add(cdx, pdy * cdy));
                    let c = f32::mul_add(c0.2, -c0.2, pdx.mul_add(pdx, pdy * pdy));
                    let t = if a.abs() < 1e-6 {
                        if b.abs() < 1e-6 {
                            return None;
                        }
                        c / (2.0 * b)
                    } else {
                        let disc = b.mul_add(b, -(a * c));
                        if disc < 0.0 {
                            return None;
                        }
                        let s = disc.sqrt();
                        let (t1, t2) = ((b + s) / a, (b - s) / a);
                        let (hi, lo) = if t1 > t2 { (t1, t2) } else { (t2, t1) };
                        if dr.mul_add(hi, c0.2) >= 0.0 {
                            hi
                        } else if dr.mul_add(lo, c0.2) >= 0.0 {
                            lo
                        } else {
                            return None;
                        }
                    };
                    Some(self.sample_line(line, t))
                })
            }
            Paint::Sweep {
                line,
                center,
                start,
                end,
            } => self.fill(ctm, &|x, y| {
                let angle = libm::atan2f(y - center.1, x - center.0)
                    .to_degrees()
                    .rem_euclid(360.0);
                let span = end - start;
                if span.abs() < 1e-6 {
                    return Some(self.sample_line(line, if angle < *start { 0.0 } else { 1.0 }));
                }
                Some(self.sample_line(line, (angle - start) / span))
            }),
            Paint::Glyph { glyph, paint } => {
                let mut layer = self.render(paint, ctm, depth + 1);
                let Some(path) = self.face.glyph_path(*glyph) else {
                    return self.blank();
                };
                let mask = rasterize(&path, &ctm.then(&self.base), FillRule::NonZero);
                for y in 0..self.height {
                    for x in 0..self.width {
                        let mx = i64::try_from(x).unwrap_or(0) - i64::from(mask.left);
                        let my = i64::try_from(y).unwrap_or(0) - i64::from(mask.top);
                        let cov = match (usize::try_from(mx), usize::try_from(my)) {
                            (Ok(mx), Ok(my)) => f32::from(mask.get(mx, my)) / 255.0,
                            _ => 0.0,
                        };
                        let p = &mut layer.px[y * self.width + x];
                        for v in p.iter_mut() {
                            *v *= cov;
                        }
                    }
                }
                layer
            }
            Paint::Transform { transform, paint } => {
                self.render(paint, &transform.then(ctm), depth + 1)
            }
            Paint::Composite {
                source,
                mode,
                backdrop,
            } => {
                let mut out = self.render(backdrop, ctm, depth + 1);
                let src = self.render(source, ctm, depth + 1);
                composite(&mut out, &src, *mode);
                out
            }
        }
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.11f32.mul_add(c[2], 0.3f32.mul_add(c[0], 0.59 * c[1]))
}

fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut out = c;
    if n < 0.0 {
        out = out.map(|v| l + (v - l) * l / (l - n).max(1e-6));
    }
    if x > 1.0 {
        out = out.map(|v| l + (v - l) * (1.0 - l) / (x - l).max(1e-6));
    }
    out
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mx = c[0].max(c[1]).max(c[2]);
    let mn = c[0].min(c[1]).min(c[2]);
    if mx - mn <= 0.0 {
        return [0.0; 3];
    }
    c.map(|v| (v - mn) * s / (mx - mn))
}

/// Composite premultiplied `src` onto `dst` with a `COLR` composite mode.
fn composite(dst: &mut Layer32, src: &Layer32, mode: u8) {
    for (d, s) in dst.px.iter_mut().zip(&src.px) {
        *d = composite_px(*d, *s, mode);
    }
}

#[allow(clippy::many_single_char_names)] // Compositing formulas use the spec's names.
fn composite_px(d: [f32; 4], s: [f32; 4], mode: u8) -> [f32; 4] {
    let (sa, da) = (s[3], d[3]);
    let pd =
        |fs: f32, fd: f32| -> [f32; 4] { std::array::from_fn(|i| s[i].mul_add(fs, d[i] * fd)) };
    match mode {
        0 => [0.0; 4],
        1 => s,
        2 => d,
        4 => pd(1.0 - da, 1.0),
        5 => pd(da, 0.0),
        6 => pd(0.0, sa),
        7 => pd(1.0 - da, 0.0),
        8 => pd(0.0, 1.0 - sa),
        9 => pd(da, 1.0 - sa),
        10 => pd(1.0 - da, sa),
        11 => pd(1.0 - da, 1.0 - sa),
        12 => std::array::from_fn(|i| (s[i] + d[i]).min(1.0)),
        13..=27 => {
            // Blend modes on un-premultiplied colour, then source-over with the blend.
            let unp = |p: [f32; 4]| -> [f32; 3] {
                if p[3] > 0.0 {
                    [p[0] / p[3], p[1] / p[3], p[2] / p[3]]
                } else {
                    [0.0; 3]
                }
            };
            let (cs, cb) = (unp(s), unp(d));
            let sep = |f: &dyn Fn(f32, f32) -> f32| -> [f32; 3] {
                std::array::from_fn(|i| f(cs[i], cb[i]))
            };
            let hard = |s: f32, b: f32| {
                if s <= 0.5 {
                    b * 2.0 * s
                } else {
                    let s2 = 2.0f32.mul_add(s, -1.0);
                    s2.mul_add(-b, b + s2)
                }
            };
            let blended: [f32; 3] = match mode {
                13 => sep(&|s, b| s.mul_add(-b, s + b)),
                14 => sep(&|s, b| hard(b, s)),
                15 => sep(&|s, b| s.min(b)),
                16 => sep(&|s, b| s.max(b)),
                17 => sep(&|s, b| {
                    if b == 0.0 {
                        0.0
                    } else if s >= 1.0 {
                        1.0
                    } else {
                        (b / (1.0 - s)).min(1.0)
                    }
                }),
                18 => sep(&|s, b| {
                    if b >= 1.0 {
                        1.0
                    } else if s <= 0.0 {
                        0.0
                    } else {
                        1.0 - ((1.0 - b) / s).min(1.0)
                    }
                }),
                19 => sep(&hard),
                20 => sep(&|s, b| {
                    if s <= 0.5 {
                        (2.0f32.mul_add(s, -1.0) * b).mul_add(1.0 - b, b)
                    } else {
                        let dd = if b <= 0.25 {
                            (16.0f32.mul_add(b, -12.0)).mul_add(b, 4.0) * b
                        } else {
                            b.sqrt()
                        };
                        2.0f32.mul_add(s, -1.0).mul_add(dd - b, b)
                    }
                }),
                21 => sep(&|s, b| (s - b).abs()),
                22 => sep(&|s, b| (2.0 * s).mul_add(-b, s + b)),
                23 => sep(&|s, b| s * b),
                24 => set_lum(set_sat(cs, sat(cb)), lum(cb)),
                25 => set_lum(set_sat(cb, sat(cs)), lum(cb)),
                26 => set_lum(cs, lum(cb)),
                _ => set_lum(cb, lum(cs)),
            };
            let ra = f32::mul_add(sa, -da, sa + da);
            let mut out = [0.0f32; 4];
            for i in 0..3 {
                let mixed = (1.0 - da).mul_add(cs[i], da * blended[i]);
                out[i] = (1.0 - sa).mul_add(d[i], sa * mixed);
            }
            out[3] = ra;
            out
        }
        // 3 is source-over, which is also the fallback for unknown modes.
        _ => pd(1.0, 1.0 - sa),
    }
}

/// Render colour glyph `glyph` (COLR v1, else v0) at `px_per_em` with the pen at (`x`, `y`)
/// pixels. `foreground` fills palette index `0xFFFF`. Returns `None` when the glyph has no
/// colour data.
#[allow(clippy::many_single_char_names)] // Pen position and bounds arithmetic.
#[must_use]
pub fn render_color_glyph(
    face: &Face<'_>,
    glyph: u16,
    palette: u16,
    foreground: Rgba,
    px_per_em: f32,
    x: f32,
    y: f32,
) -> Option<ColorImage> {
    let paint = colr_v1_paint(face, glyph).or_else(|| {
        let layers = face
            .table(tags::COLR)
            .map(|c| colr_v0_layers(c, glyph))
            .unwrap_or_default();
        if layers.is_empty() {
            return None;
        }
        Some(Paint::Layers(
            layers
                .into_iter()
                .map(|l| Paint::Glyph {
                    glyph: l.glyph,
                    paint: Box::new(Paint::Solid {
                        palette_index: l.palette_index,
                        alpha: 1.0,
                    }),
                })
                .collect(),
        ))
    })?;
    let s = px_per_em / f32::from(face.units_per_em());
    let base = Transform {
        m: [s, 0.0, 0.0, -s, x, y],
    };
    // Canvas: clip box, else the union of the glyph outlines' control boxes.
    let bounds = colr_clip_box(face, glyph).or_else(|| {
        let mut b: Option<[f32; 4]> = None;
        let mut visit = |p: &Paint| {
            collect_glyphs(p, &mut |g| {
                if let Some(cb) = face.glyph_path(g).and_then(|p| p.control_bounds()) {
                    let r = b.get_or_insert(cb);
                    r[0] = r[0].min(cb[0]);
                    r[1] = r[1].min(cb[1]);
                    r[2] = r[2].max(cb[2]);
                    r[3] = r[3].max(cb[3]);
                }
            });
        };
        visit(&paint);
        b
    })?;
    let (x0, y0) = base.apply(bounds[0], bounds[3]);
    let (x1, y1) = base.apply(bounds[2], bounds[1]);
    let left = x0.min(x1).floor();
    let top = y0.min(y1).floor();
    let w = (x0.max(x1).ceil() - left).clamp(0.0, 4096.0);
    let h = (y0.max(y1).ceil() - top).clamp(0.0, 4096.0);
    // Bounded to 0..=4096 above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (width, height) = (w as usize, h as usize);
    if width == 0 || height == 0 {
        return None;
    }
    let renderer = Renderer {
        face,
        cpal: face.table(tags::CPAL),
        palette,
        foreground,
        width,
        height,
        base: base.then(&Transform::translate(-left, -top)),
    };
    let layer = renderer.render(&paint, &Transform::IDENTITY, 0);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for p in &layer.px {
        let a = p[3].clamp(0.0, 1.0);
        let un = |v: f32| {
            if a > 0.0 {
                (v / a).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        // In 0..=255 after clamping.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        rgba.extend_from_slice(&[
            (un(p[0]) * 255.0).round() as u8,
            (un(p[1]) * 255.0).round() as u8,
            (un(p[2]) * 255.0).round() as u8,
            (a * 255.0).round() as u8,
        ]);
    }
    #[allow(clippy::cast_possible_truncation)] // Bounded canvas origin.
    Some(ColorImage {
        width,
        height,
        left: left as i32,
        top: top as i32,
        rgba,
    })
}

fn collect_glyphs(paint: &Paint, f: &mut dyn FnMut(u16)) {
    match paint {
        Paint::Layers(l) => l.iter().for_each(|p| collect_glyphs(p, f)),
        Paint::Glyph { glyph, paint } => {
            f(*glyph);
            collect_glyphs(paint, f);
        }
        Paint::Transform { paint, .. } => collect_glyphs(paint, f),
        Paint::Composite {
            source, backdrop, ..
        } => {
            collect_glyphs(source, f);
            collect_glyphs(backdrop, f);
        }
        _ => {}
    }
}
