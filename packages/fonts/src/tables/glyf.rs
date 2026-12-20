//! TrueType outlines (`loca` / `glyf`): simple and composite glyphs, with `gvar` deltas
//! applied per glyph before composition.

use crate::outline::OutlineSink;
use crate::reader::{Reader, i16_at, u16_at, u32_at};
use crate::tables::var::Gvar;

const MAX_DEPTH: u8 = 8;
const MAX_POINTS: usize = 1 << 16;

struct Component {
    glyph: u16,
    flags: u16,
    args: (i32, i32),
    matrix: [f32; 4],
}

/// The `loca` / `glyf` pair.
#[derive(Debug, Clone, Copy)]
pub struct Glyf<'a> {
    loca: &'a [u8],
    data: &'a [u8],
    long: bool,
}

/// Inputs for resolving a glyph: metrics for phantom points and optional variations.
#[derive(Clone, Copy)]
pub struct GlyphContext<'a, 'c> {
    /// `gvar` table, if the font varies.
    pub gvar: Option<Gvar<'a>>,
    /// Normalized coordinates.
    pub coords: &'c [f32],
    /// Horizontal metrics (advance, left side bearing) lookup.
    pub hmetrics: &'c dyn Fn(u16) -> (u16, i16),
}

/// A resolved glyph: points with on-curve flags, contour end indices and phantom points.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GlyphPoints {
    /// Point coordinates in font units.
    pub points: Vec<(f32, f32)>,
    /// Whether each point is on the curve.
    pub on_curve: Vec<bool>,
    /// Index of the last point of each contour.
    pub contour_ends: Vec<usize>,
    /// Phantom points: left, right (advance), top, bottom.
    pub phantom: [(f32, f32); 4],
}

impl GlyphPoints {
    /// The horizontal advance after variations.
    #[must_use]
    pub fn advance(&self) -> f32 {
        self.phantom[1].0 - self.phantom[0].0
    }

    /// Emit the outline into `sink`.
    pub fn outline(&self, sink: &mut impl OutlineSink) {
        let mut start = 0usize;
        for &end in &self.contour_ends {
            if end < start || end >= self.points.len() {
                break;
            }
            emit_contour(&self.points[start..=end], &self.on_curve[start..=end], sink);
            start = end + 1;
        }
    }
}

fn emit_contour(points: &[(f32, f32)], on: &[bool], sink: &mut impl OutlineSink) {
    let n = points.len();
    if n == 0 {
        return;
    }
    let mid = |a: (f32, f32), b: (f32, f32)| (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1));
    // Find the starting on-curve point (or synthesize one between two off-curve points).
    let first_on = on.iter().position(|&o| o);
    let (start_point, start_index) =
        first_on.map_or_else(|| (mid(points[n - 1], points[0]), 0), |i| (points[i], i));
    sink.move_to(start_point.0, start_point.1);
    let mut control: Option<(f32, f32)> = None;
    let count = if first_on.is_some() { n - 1 } else { n };
    let offset = if first_on.is_some() {
        start_index + 1
    } else {
        0
    };
    for k in 0..count {
        let i = (offset + k) % n;
        let p = points[i];
        if on[i] {
            match control.take() {
                Some(c) => sink.quad_to(c.0, c.1, p.0, p.1),
                None => sink.line_to(p.0, p.1),
            }
        } else if let Some(c) = control {
            let m = mid(c, p);
            sink.quad_to(c.0, c.1, m.0, m.1);
            control = Some(p);
        } else {
            control = Some(p);
        }
    }
    match control {
        Some(c) => sink.quad_to(c.0, c.1, start_point.0, start_point.1),
        None => sink.line_to(start_point.0, start_point.1),
    }
    sink.close();
}

impl<'a> Glyf<'a> {
    /// The pair, with `long` from `head.indexToLocFormat`.
    #[must_use]
    pub const fn new(loca: &'a [u8], glyf: &'a [u8], long: bool) -> Self {
        Self {
            loca,
            data: glyf,
            long,
        }
    }

    /// The raw data of `glyph` (empty for glyphs without outlines).
    #[must_use]
    pub fn glyph_data(&self, glyph: u16) -> Option<&'a [u8]> {
        let g = usize::from(glyph);
        let (start, end) = if self.long {
            (
                u32_at(self.loca, g * 4)? as usize,
                u32_at(self.loca, g * 4 + 4)? as usize,
            )
        } else {
            (
                usize::from(u16_at(self.loca, g * 2)?) * 2,
                usize::from(u16_at(self.loca, g * 2 + 2)?) * 2,
            )
        };
        if end < start {
            return None;
        }
        if end == start {
            return Some(&[]);
        }
        self.data.get(start..end)
    }

    /// The bounding box `[x_min, y_min, x_max, y_max]` stored for `glyph`.
    #[must_use]
    pub fn bbox(&self, glyph: u16) -> Option<[i16; 4]> {
        let d = self.glyph_data(glyph)?;
        Some([i16_at(d, 2)?, i16_at(d, 4)?, i16_at(d, 6)?, i16_at(d, 8)?])
    }

    /// Resolve `glyph` to points (composites flattened, variations applied).
    #[must_use]
    pub fn points(&self, glyph: u16, ctx: &GlyphContext<'_, '_>) -> Option<GlyphPoints> {
        self.resolve(glyph, ctx, 0)
    }

    fn phantom(glyph: u16, x_min: f32, ctx: &GlyphContext<'_, '_>) -> [(f32, f32); 4] {
        let (advance, lsb) = (ctx.hmetrics)(glyph);
        let left = x_min - f32::from(lsb);
        [
            (left, 0.0),
            (left + f32::from(advance), 0.0),
            (0.0, 0.0),
            (0.0, 0.0),
        ]
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // Simple and composite glyph decoding per the glyf spec.
    fn resolve(&self, glyph: u16, ctx: &GlyphContext<'_, '_>, depth: u8) -> Option<GlyphPoints> {
        if depth > MAX_DEPTH {
            return None;
        }
        let data = self.glyph_data(glyph)?;
        if data.is_empty() {
            let mut phantom = Self::phantom(glyph, 0.0, ctx);
            if let Some(gvar) = ctx.gvar {
                gvar.apply(glyph, ctx.coords, &mut phantom, None);
            }
            return Some(GlyphPoints {
                phantom,
                ..GlyphPoints::default()
            });
        }
        let contours = i16_at(data, 0)?;
        let x_min = f32::from(i16_at(data, 2)?);
        if contours >= 0 {
            let contours = usize::from(contours.cast_unsigned());
            let mut r = Reader::at(data, 10);
            let mut ends = Vec::with_capacity(contours);
            let mut last = 0usize;
            for i in 0..contours {
                let e = usize::from(r.u16()?);
                if i > 0 && e < last {
                    return None;
                }
                last = e;
                ends.push(e);
            }
            let count = ends.last().map_or(0, |e| e + 1);
            if count > MAX_POINTS {
                return None;
            }
            let instructions = usize::from(r.u16()?);
            r.skip(instructions);
            let mut flags = Vec::with_capacity(count);
            while flags.len() < count {
                let f = r.u8()?;
                flags.push(f);
                if f & 0x08 != 0 {
                    let repeat = r.u8()?;
                    for _ in 0..repeat {
                        if flags.len() >= count {
                            break;
                        }
                        flags.push(f);
                    }
                }
            }
            let mut points = Vec::with_capacity(count + 4);
            let mut x = 0i32;
            for &f in &flags {
                if f & 0x02 != 0 {
                    let d = i32::from(r.u8()?);
                    x += if f & 0x10 != 0 { d } else { -d };
                } else if f & 0x10 == 0 {
                    x += i32::from(r.i16()?);
                }
                #[allow(clippy::cast_precision_loss)] // Font coordinates are small.
                points.push((x as f32, 0.0f32));
            }
            let mut y = 0i32;
            for (p, &f) in points.iter_mut().zip(&flags) {
                if f & 0x04 != 0 {
                    let d = i32::from(r.u8()?);
                    y += if f & 0x20 != 0 { d } else { -d };
                } else if f & 0x20 == 0 {
                    y += i32::from(r.i16()?);
                }
                #[allow(clippy::cast_precision_loss)] // Font coordinates are small.
                {
                    p.1 = y as f32;
                }
            }
            let phantom = Self::phantom(glyph, x_min, ctx);
            points.extend_from_slice(&phantom);
            if let Some(gvar) = ctx.gvar {
                gvar.apply(glyph, ctx.coords, &mut points, Some(&ends));
            }
            let mut phantom = [(0.0, 0.0); 4];
            phantom.copy_from_slice(&points[count..count + 4]);
            points.truncate(count);
            return Some(GlyphPoints {
                points,
                on_curve: flags.iter().map(|f| f & 1 != 0).collect(),
                contour_ends: ends,
                phantom,
            });
        }

        // Composite glyph.
        let mut r = Reader::at(data, 10);
        let mut components = Vec::new();
        loop {
            let flags = r.u16()?;
            let child = r.u16()?;
            let args = if flags & 0x0001 != 0 {
                if flags & 0x0002 != 0 {
                    (i32::from(r.i16()?), i32::from(r.i16()?))
                } else {
                    (i32::from(r.u16()?), i32::from(r.u16()?))
                }
            } else if flags & 0x0002 != 0 {
                (i32::from(r.i8()?), i32::from(r.i8()?))
            } else {
                (i32::from(r.u8()?), i32::from(r.u8()?))
            };
            let matrix = if flags & 0x0008 != 0 {
                let s = r.f2dot14()?;
                [s, 0.0, 0.0, s]
            } else if flags & 0x0040 != 0 {
                [r.f2dot14()?, 0.0, 0.0, r.f2dot14()?]
            } else if flags & 0x0080 != 0 {
                [r.f2dot14()?, r.f2dot14()?, r.f2dot14()?, r.f2dot14()?]
            } else {
                [1.0, 0.0, 0.0, 1.0]
            };
            components.push(Component {
                glyph: child,
                flags,
                args,
                matrix,
            });
            if flags & 0x0020 == 0 || components.len() > 1024 {
                break;
            }
        }
        // Variation deltas move component offsets (as points) and phantom points.
        #[allow(clippy::cast_precision_loss)] // Offsets are small integers.
        let mut offsets: Vec<(f32, f32)> = components
            .iter()
            .map(|c| (c.args.0 as f32, c.args.1 as f32))
            .collect();
        offsets.extend_from_slice(&Self::phantom(glyph, x_min, ctx));
        if let Some(gvar) = ctx.gvar {
            gvar.apply(glyph, ctx.coords, &mut offsets, None);
        }
        let mut out = GlyphPoints::default();
        out.phantom
            .copy_from_slice(&offsets[components.len()..components.len() + 4]);
        for (k, c) in components.iter().enumerate() {
            let Some(child) = self.resolve(c.glyph, ctx, depth + 1) else {
                continue;
            };
            let [a, b, cc, d] = c.matrix;
            let transformed: Vec<(f32, f32)> = child
                .points
                .iter()
                .map(|&(x, y)| (a.mul_add(x, cc * y), b.mul_add(x, d * y)))
                .collect();
            let (dx, dy) = if c.flags & 0x0002 != 0 {
                let (mut dx, mut dy) = offsets[k];
                if c.flags & 0x0800 != 0 && c.flags & 0x1000 == 0 {
                    let (sx, sy) = (a.mul_add(dx, cc * dy), b.mul_add(dx, d * dy));
                    dx = sx;
                    dy = sy;
                }
                if c.flags & 0x0004 != 0 {
                    (dx.round(), dy.round())
                } else {
                    (dx, dy)
                }
            } else {
                // Point matching: parent point args.0 aligns with child point args.1.
                let parent = usize::try_from(c.args.0)
                    .ok()
                    .and_then(|i| out.points.get(i));
                let childp = usize::try_from(c.args.1)
                    .ok()
                    .and_then(|i| transformed.get(i));
                match (parent, childp) {
                    (Some(p), Some(q)) => (p.0 - q.0, p.1 - q.1),
                    _ => (0.0, 0.0),
                }
            };
            let base = out.points.len();
            if base + transformed.len() > MAX_POINTS {
                return None;
            }
            out.points
                .extend(transformed.iter().map(|&(x, y)| (x + dx, y + dy)));
            out.on_curve.extend_from_slice(&child.on_curve);
            out.contour_ends
                .extend(child.contour_ends.iter().map(|e| e + base));
            if c.flags & 0x0200 != 0 {
                out.phantom = child.phantom;
            }
        }
        Some(out)
    }
}
