//! Filter effects on device pixels.
//!
//! The filter region is mapped to a device-space pixel rectangle; primitives run on
//! premultiplied RGBA8 images of that size in their `color-interpolation-filters` space.
//! Lengths (standard deviations, offsets, radii) are scaled by the transform's scale
//! factors, so rotated or skewed content is filtered with axis-aligned kernels.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use bmux_raster::path::{Pixmap, Transform};

use crate::tree::{
    BlendMode, ColorMatrixKind, ColorSpace, CompositeOperator, Filter, Input, MorphologyOperator,
    Primitive, PrimitiveKind, Rect, TransferFunction, Units,
};
use crate::values::{Color, concat, to_u8};

use super::effects::{blend_pixel, source_over};
use super::{Context, render_group};

/// Device pixel rectangle `[x0, y0, x1, y1)` relative to the filter region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

#[derive(Clone)]
struct Img {
    w: usize,
    h: usize,
    data: Vec<u8>,
    space: ColorSpace,
}

impl Img {
    fn new(w: usize, h: usize, space: ColorSpace) -> Self {
        Self {
            w,
            h,
            data: vec![0; w * h * 4],
            space,
        }
    }

    fn px(&self, x: usize, y: usize) -> [u8; 4] {
        let i = (y * self.w + x) * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    fn set(&mut self, x: usize, y: usize, p: [u8; 4]) {
        let i = (y * self.w + x) * 4;
        self.data[i..i + 4].copy_from_slice(&p);
    }

    fn pixels_mut(&mut self) -> &mut [[u8; 4]] {
        self.data.as_chunks_mut::<4>().0
    }
}

fn luts() -> &'static ([u8; 256], [u8; 256]) {
    static LUTS: OnceLock<([u8; 256], [u8; 256])> = OnceLock::new();
    LUTS.get_or_init(|| {
        let mut to_lin = [0u8; 256];
        let mut to_srgb = [0u8; 256];
        for i in 0..256u16 {
            let c = f64::from(i) / 255.0;
            let l = if c <= 0.04045 {
                c / 12.92
            } else {
                libm::pow((c + 0.055) / 1.055, 2.4)
            };
            let s = if c <= 0.003_130_8 {
                c * 12.92
            } else {
                1.055f64.mul_add(libm::pow(c, 1.0 / 2.4), -0.055)
            };
            #[allow(clippy::cast_possible_truncation)]
            {
                to_lin[usize::from(i)] = to_u8((l * 255.0) as f32);
                to_srgb[usize::from(i)] = to_u8((s * 255.0) as f32);
            }
        }
        (to_lin, to_srgb)
    })
}

fn unpremultiply(p: [u8; 4]) -> [u8; 4] {
    bmux_raster::path::composite::unpremultiply(p)
}

fn premultiply(p: [u8; 4]) -> [u8; 4] {
    bmux_raster::path::composite::premultiply(p)
}

fn convert(img: &mut Img, space: ColorSpace) {
    if img.space == space {
        return;
    }
    let (to_lin, to_srgb) = luts();
    let lut = if space == ColorSpace::LinearRgb {
        to_lin
    } else {
        to_srgb
    };
    for p in img.pixels_mut() {
        if p[3] == 0 {
            continue;
        }
        let u = unpremultiply(*p);
        *p = premultiply([
            lut[usize::from(u[0])],
            lut[usize::from(u[1])],
            lut[usize::from(u[2])],
            u[3],
        ]);
    }
    img.space = space;
}

/// Convert premultiplied sRGB pixels to linear RGB in place.
pub fn to_linear_rgb(p: &mut Pixmap) {
    let mut img = Img {
        w: p.width,
        h: p.height,
        data: std::mem::take(&mut p.data),
        space: ColorSpace::Srgb,
    };
    convert(&mut img, ColorSpace::LinearRgb);
    p.data = img.data;
}

fn color_in(c: Color, space: ColorSpace) -> [u8; 4] {
    let (to_lin, _) = luts();
    let (r, g, b) = if space == ColorSpace::LinearRgb {
        (
            to_lin[usize::from(c.r)],
            to_lin[usize::from(c.g)],
            to_lin[usize::from(c.b)],
        )
    } else {
        (c.r, c.g, c.b)
    };
    Color { r, g, b, a: c.a }.premultiplied(1.0)
}

fn device_rect(
    r: &Rect,
    ts: &Transform,
    canvas_w: usize,
    canvas_h: usize,
) -> Option<(i64, i64, i64, i64)> {
    let d = r.transform(ts);
    if !(d.x.is_finite() && d.y.is_finite() && d.w.is_finite() && d.h.is_finite()) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    let clamp = |v: f32, max: usize| -> i64 { (v as i64).clamp(0, max as i64) };
    let x0 = clamp(d.x.floor(), canvas_w);
    let y0 = clamp(d.y.floor(), canvas_h);
    let x1 = clamp(d.right().ceil(), canvas_w);
    let y1 = clamp(d.bottom().ceil(), canvas_h);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
}

/// Apply `f` to `layer` (drawn with `ts`); `bbox` is the element's bounding box.
#[allow(clippy::too_many_lines)] // The primitive dispatch.
#[allow(clippy::similar_names)] // Paired coordinates (x / y, dx / dy) read best side by side.
#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
pub fn apply(ctx: &Context, f: &Filter, ts: &Transform, bbox: Option<Rect>, layer: &mut Pixmap) {
    let b = bbox.filter(|b| b.w > 0.0 && b.h > 0.0);
    let needs_bbox =
        f.units == Units::ObjectBoundingBox || f.primitive_units == Units::ObjectBoundingBox;
    if needs_bbox && b.is_none() {
        layer.data.fill(0);
        return;
    }
    let bb = b.unwrap_or_default();
    let region = if f.units == Units::ObjectBoundingBox {
        Rect::new(
            f.rect.x.mul_add(bb.w, bb.x),
            f.rect.y.mul_add(bb.h, bb.y),
            f.rect.w * bb.w,
            f.rect.h * bb.h,
        )
    } else {
        f.rect
    };
    let Some((rx0, ry0, rx1, ry1)) = device_rect(&region, ts, layer.width, layer.height) else {
        layer.data.fill(0);
        return;
    };
    // Non-negative after clamping.
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    let (ox, oy, w, h) = (
        rx0 as usize,
        ry0 as usize,
        (rx1 - rx0) as usize,
        (ry1 - ry0) as usize,
    );
    if (w as u64) * (h as u64) > ctx.max_filter_pixels {
        layer.data.fill(0);
        return;
    }
    let [a, bm, c, d, _, _] = ts.m;
    let (sx, sy) = (libm::hypotf(a, bm), libm::hypotf(c, d));
    let unit_scale = |vx: f32, vy: f32| -> (f32, f32) {
        if f.primitive_units == Units::ObjectBoundingBox {
            (vx * bb.w, vy * bb.h)
        } else {
            (vx, vy)
        }
    };
    let mut source = Img::new(w, h, ColorSpace::Srgb);
    for y in 0..h {
        let src = ((oy + y) * layer.width + ox) * 4;
        source.data[y * w * 4..(y + 1) * w * 4].copy_from_slice(&layer.data[src..src + w * 4]);
    }
    let full = IRect {
        x0: 0,
        y0: 0,
        x1: w,
        y1: h,
    };
    let mut results: BTreeMap<String, (Img, IRect, Rect)> = BTreeMap::new();
    let mut prev: Option<(Img, IRect, Rect)> = None;
    let geometry = Geometry {
        f,
        region,
        bb,
        ts: *ts,
        origin: (ox, oy),
        size: (w, h),
        canvas: (layer.width, layer.height),
    };
    for p in &f.primitives {
        let input_rect = |input: &Input| -> Rect {
            match input {
                Input::Reference(name) if !name.starts_with('\0') => results
                    .get(name)
                    .map(|r| r.2)
                    .or_else(|| prev.as_ref().map(|r| r.2))
                    .unwrap_or(region),
                _ => region,
            }
        };
        let inputs = p.kind.inputs();
        let default = if inputs.is_empty() || matches!(p.kind, PrimitiveKind::Tile { .. }) {
            region
        } else {
            inputs
                .iter()
                .map(|i| input_rect(i))
                .reduce(|a, b| a.union(&b))
                .unwrap_or(region)
        };
        let (sub, user_sub) = geometry.subregion(p, default);
        let space = p.color_space;
        let get = |input: &Input, prev: &Option<(Img, IRect, Rect)>| -> (Img, IRect) {
            let (mut img, r) = match input {
                Input::SourceGraphic => (source.clone(), full),
                Input::SourceAlpha => {
                    let mut a = source.clone();
                    for px in a.pixels_mut() {
                        *px = [0, 0, 0, px[3]];
                    }
                    (a, full)
                }
                Input::Reference(name) if name.starts_with('\0') => (Img::new(w, h, space), full),
                Input::Reference(name) => results
                    .get(name)
                    .or(prev.as_ref())
                    .map_or_else(|| (source.clone(), full), |r| (r.0.clone(), r.1)),
            };
            convert(&mut img, space);
            (img, r)
        };
        let mut out = match &p.kind {
            PrimitiveKind::GaussianBlur {
                input,
                std_dev_x,
                std_dev_y,
            } => {
                let (mut img, _) = get(input, &prev);
                let (ux, uy) = unit_scale(*std_dev_x, *std_dev_y);
                blur(&mut img, ux * sx, uy * sy);
                img
            }
            PrimitiveKind::Offset { input, dx, dy } => {
                let (img, _) = get(input, &prev);
                let (ux, uy) = unit_scale(*dx, *dy);
                let (ddx, ddy) = (a.mul_add(ux, c * uy), bm.mul_add(ux, d * uy));
                offset(&img, ddx, ddy)
            }
            PrimitiveKind::Flood { color } => {
                let mut img = Img::new(w, h, space);
                let px = color_in(*color, space);
                for p in img.pixels_mut() {
                    *p = px;
                }
                img
            }
            PrimitiveKind::Composite {
                input1,
                input2,
                operator,
            } => {
                let (i1, _) = get(input1, &prev);
                let (i2, _) = get(input2, &prev);
                composite(&i1, &i2, *operator)
            }
            PrimitiveKind::Merge { inputs } => {
                let mut img = Img::new(w, h, space);
                for input in inputs {
                    let (i, _) = get(input, &prev);
                    for (dst, src) in img.pixels_mut().iter_mut().zip(i.data.as_chunks::<4>().0) {
                        *dst = source_over(*dst, *src);
                    }
                }
                img
            }
            PrimitiveKind::ColorMatrix { input, kind } => {
                let (mut img, _) = get(input, &prev);
                color_matrix(&mut img, kind);
                img
            }
            PrimitiveKind::Blend {
                input1,
                input2,
                mode,
            } => {
                let (top, _) = get(input1, &prev);
                let (mut bottom, _) = get(input2, &prev);
                for (dst, src) in bottom
                    .pixels_mut()
                    .iter_mut()
                    .zip(top.data.as_chunks::<4>().0)
                {
                    *dst = if *mode == BlendMode::Normal {
                        source_over(*dst, *src)
                    } else {
                        blend_pixel(*dst, *src, *mode)
                    };
                }
                bottom
            }
            PrimitiveKind::DropShadow {
                input,
                dx,
                dy,
                std_dev_x,
                std_dev_y,
                color,
            } => {
                let (img, _) = get(input, &prev);
                let mut shadow = img.clone();
                let fill = color_in(*color, space);
                for px in shadow.pixels_mut() {
                    let a = f32::from(px[3]) / 255.0;
                    *px = fill.map(|v| to_u8(f32::from(v) * a));
                }
                let (ux, uy) = unit_scale(*std_dev_x, *std_dev_y);
                blur(&mut shadow, ux * sx, uy * sy);
                let (ox2, oy2) = unit_scale(*dx, *dy);
                let mut shadow = offset(&shadow, a.mul_add(ox2, c * oy2), bm.mul_add(ox2, d * oy2));
                for (dst, src) in shadow
                    .pixels_mut()
                    .iter_mut()
                    .zip(img.data.as_chunks::<4>().0)
                {
                    *dst = source_over(*dst, *src);
                }
                shadow
            }
            PrimitiveKind::ComponentTransfer { input, functions } => {
                let (mut img, _) = get(input, &prev);
                component_transfer(&mut img, functions);
                img
            }
            PrimitiveKind::Morphology {
                input,
                operator,
                radius_x,
                radius_y,
            } => {
                let (img, _) = get(input, &prev);
                let (ux, uy) = unit_scale(*radius_x, *radius_y);
                let (rx, ry) = (ux * sx, uy * sy);
                if rx <= 0.0 || ry <= 0.0 {
                    img
                } else {
                    morphology(&img, *operator, rx, ry)
                }
            }
            PrimitiveKind::Tile { input } => {
                let (img, r) = get(input, &prev);
                tile(&img, r, sub)
            }
            PrimitiveKind::ImageElement { root } => {
                let mut pm = Pixmap::new(w, h);
                #[allow(clippy::cast_precision_loss)]
                let shifted = concat(&Transform::translate(-(ox as f32), -(oy as f32)), ts);
                let at = concat(&shifted, &Transform::translate(user_sub.x, user_sub.y));
                render_group(ctx, root, &at, &mut pm);
                let mut img = Img {
                    w,
                    h,
                    data: pm.data,
                    space: ColorSpace::Srgb,
                };
                convert(&mut img, space);
                img
            }
            PrimitiveKind::Image { image } => {
                let mut pm = Pixmap::new(w, h);
                #[allow(clippy::cast_precision_loss)]
                let shifted = concat(&Transform::translate(-(ox as f32), -(oy as f32)), ts);
                let mut placed = (**image).clone();
                placed.view_rect = user_sub;
                super::render_node(
                    ctx,
                    &crate::tree::Node::Image(Box::new(placed)),
                    &shifted,
                    &mut pm,
                );
                let mut img = Img {
                    w,
                    h,
                    data: pm.data,
                    space: ColorSpace::Srgb,
                };
                convert(&mut img, space);
                img
            }
            PrimitiveKind::Unsupported => Img::new(w, h, space),
        };
        // Clip to the subregion.
        for y in 0..h {
            for x in 0..w {
                if x < sub.x0 || x >= sub.x1 || y < sub.y0 || y >= sub.y1 {
                    out.set(x, y, [0; 4]);
                }
            }
        }
        if !p.result.is_empty() {
            results.insert(p.result.clone(), (out.clone(), sub, user_sub));
        }
        prev = Some((out, sub, user_sub));
    }
    layer.data.fill(0);
    let Some((mut result, _, _)) = prev else {
        return;
    };
    convert(&mut result, ColorSpace::Srgb);
    for y in 0..h {
        let dst = ((oy + y) * layer.width + ox) * 4;
        layer.data[dst..dst + w * 4].copy_from_slice(&result.data[y * w * 4..(y + 1) * w * 4]);
    }
    // Rotated or skewed regions are not axis-aligned in device space.
    if ts.m[1] != 0.0 || ts.m[2] != 0.0 {
        let mask = super::coverage(
            &region.to_path(),
            ts,
            bmux_raster::path::FillRule::NonZero,
            true,
            layer,
        );
        super::effects::multiply_by_mask(layer, &mask);
    }
}

struct Geometry<'a> {
    f: &'a Filter,
    region: Rect,
    bb: Rect,
    ts: Transform,
    origin: (usize, usize),
    size: (usize, usize),
    canvas: (usize, usize),
}

impl Geometry<'_> {
    /// The primitive subregion in device pixels (relative to the region) and in user
    /// space; unspecified parts come from `default`.
    fn subregion(&self, p: &Primitive, default: Rect) -> (IRect, Rect) {
        let (ox, oy) = self.origin;
        let (w, h) = self.size;
        let bb = self.bb;
        let obb = self.f.primitive_units == Units::ObjectBoundingBox;
        let map_x = |v: f32| if obb { v.mul_add(bb.w, bb.x) } else { v };
        let map_y = |v: f32| if obb { v.mul_add(bb.h, bb.y) } else { v };
        let map_w = |v: f32| if obb { v * bb.w } else { v };
        let map_h = |v: f32| if obb { v * bb.h } else { v };
        let user = Rect::new(
            p.x.map_or(default.x, map_x),
            p.y.map_or(default.y, map_y),
            p.width.map_or(default.w, map_w),
            p.height.map_or(default.h, map_h),
        );
        let clipped = user.intersect(&self.region);
        let Some((x0, y0, x1, y1)) =
            clipped.and_then(|c| device_rect(&c, &self.ts, self.canvas.0, self.canvas.1))
        else {
            return (
                IRect {
                    x0: 0,
                    y0: 0,
                    x1: 0,
                    y1: 0,
                },
                user,
            );
        };
        #[allow(
            clippy::cast_possible_wrap,
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation
        )]
        let rel = |v: i64, o: usize, max: usize| -> usize {
            (v - o as i64).clamp(0, max as i64) as usize
        };
        (
            IRect {
                x0: rel(x0, ox, w),
                y0: rel(y0, oy, h),
                x1: rel(x1, ox, w),
                y1: rel(y1, oy, h),
            },
            user,
        )
    }
}

/// Box blur of one line: window `[i - left, i + right]`, transparent outside.
fn box_line(src: &[[u32; 4]], dst: &mut [[u32; 4]], left: usize, right: usize) {
    let n = src.len();
    let size = u32::try_from(left + right + 1).unwrap_or(u32::MAX);
    let mut sum = [0u32; 4];
    // Window for i = 0: [0, right].
    for p in src.iter().take(right.min(n.saturating_sub(1)) + 1) {
        for k in 0..4 {
            sum[k] += p[k];
        }
    }
    for (i, out) in dst.iter_mut().enumerate().take(n) {
        for k in 0..4 {
            out[k] = (sum[k] + size / 2) / size;
        }
        let add = i + right + 1;
        if add < n {
            for k in 0..4 {
                sum[k] += src[add][k];
            }
        }
        if i >= left {
            let sub = i - left;
            for k in 0..4 {
                sum[k] -= src[sub][k];
            }
        }
    }
}

fn gaussian_line(src: &[[u32; 4]], dst: &mut [[u32; 4]], kernel: &[f32]) {
    let r = kernel.len() / 2;
    let n = src.len();
    for (i, out) in dst.iter_mut().enumerate().take(n) {
        let mut acc = [0f32; 4];
        for (j, &kw) in kernel.iter().enumerate() {
            let Some(idx) = (i + j).checked_sub(r) else {
                continue;
            };
            if idx >= n {
                continue;
            }
            for k in 0..4 {
                #[allow(clippy::cast_precision_loss)]
                {
                    acc[k] = kw.mul_add(src[idx][k] as f32, acc[k]);
                }
            }
        }
        for k in 0..4 {
            // Non-negative weighted sums of bytes.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                out[k] = acc[k].round().clamp(0.0, 255.0) as u32;
            }
        }
    }
}

enum Pass {
    Boxes(Vec<(usize, usize)>),
    Kernel(Vec<f32>),
}

fn blur_pass(sigma: f32) -> Option<Pass> {
    if sigma.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) || !sigma.is_finite() {
        return None;
    }
    if sigma >= 2.0 {
        let d = (sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5).floor();
        // Bounded by the region size in practice.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let d = (d as usize).clamp(1, 4096);
        let boxes = if d % 2 == 1 {
            let r = (d - 1) / 2;
            vec![(r, r); 3]
        } else {
            let half = d / 2;
            vec![(half, half - 1), (half - 1, half), (half, half)]
        };
        Some(Pass::Boxes(boxes))
    } else {
        // Bounded: sigma < 2.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let r = (sigma * 3.0).ceil() as usize;
        #[allow(clippy::cast_precision_loss)]
        let mut k: Vec<f32> = (0..=2 * r)
            .map(|i| {
                let x = i as f32 - r as f32;
                libm::expf(-(x * x) / (2.0 * sigma * sigma))
            })
            .collect();
        let sum: f32 = k.iter().sum();
        for v in &mut k {
            *v /= sum;
        }
        Some(Pass::Kernel(k))
    }
}

fn run_pass(line: &mut Vec<[u32; 4]>, tmp: &mut Vec<[u32; 4]>, pass: &Pass) {
    tmp.resize(line.len(), [0; 4]);
    match pass {
        Pass::Boxes(boxes) => {
            for &(l, r) in boxes {
                box_line(line, tmp, l, r);
                std::mem::swap(line, tmp);
            }
        }
        Pass::Kernel(k) => {
            gaussian_line(line, tmp, k);
            std::mem::swap(line, tmp);
        }
    }
}

fn blur(img: &mut Img, sx: f32, sy: f32) {
    let (w, h) = (img.w, img.h);
    let mut line = Vec::new();
    let mut tmp = Vec::new();
    if let Some(pass) = blur_pass(sx) {
        for y in 0..h {
            line.clear();
            line.extend((0..w).map(|x| img.px(x, y).map(u32::from)));
            run_pass(&mut line, &mut tmp, &pass);
            for (x, p) in line.iter().enumerate() {
                img.set(x, y, p.map(|v| u8::try_from(v.min(255)).unwrap_or(255)));
            }
        }
    }
    if let Some(pass) = blur_pass(sy) {
        for x in 0..w {
            line.clear();
            line.extend((0..h).map(|y| img.px(x, y).map(u32::from)));
            run_pass(&mut line, &mut tmp, &pass);
            for (y, p) in line.iter().enumerate() {
                img.set(x, y, p.map(|v| u8::try_from(v.min(255)).unwrap_or(255)));
            }
        }
    }
}

fn offset(img: &Img, dx: f32, dy: f32) -> Img {
    let mut out = Img::new(img.w, img.h, img.space);
    if !(dx.is_finite() && dy.is_finite()) {
        return out;
    }
    #[allow(clippy::cast_possible_truncation)]
    let (dx, dy) = (dx.round() as i64, dy.round() as i64);
    let (w, h) = (
        i64::try_from(img.w).unwrap_or(0),
        i64::try_from(img.h).unwrap_or(0),
    );
    for y in 0..h {
        let sy = y - dy;
        if sy < 0 || sy >= h {
            continue;
        }
        for x in 0..w {
            let sx = x - dx;
            if sx < 0 || sx >= w {
                continue;
            }
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            out.set(x as usize, y as usize, img.px(sx as usize, sy as usize));
        }
    }
    out
}

fn composite(i1: &Img, i2: &Img, op: CompositeOperator) -> Img {
    let mut out = Img::new(i1.w, i1.h, i1.space);
    let f = |v: u8| f32::from(v) / 255.0;
    for ((dst, s), d) in out
        .pixels_mut()
        .iter_mut()
        .zip(i1.data.as_chunks::<4>().0)
        .zip(i2.data.as_chunks::<4>().0)
    {
        let (sa, da) = (f(s[3]), f(d[3]));
        let pd = |fa: f32, fb: f32| -> [u8; 4] {
            std::array::from_fn(|k| to_u8(f(s[k]).mul_add(fa, f(d[k]) * fb) * 255.0))
        };
        *dst = match op {
            CompositeOperator::Over => pd(1.0, 1.0 - sa),
            CompositeOperator::In => pd(da, 0.0),
            CompositeOperator::Out => pd(1.0 - da, 0.0),
            CompositeOperator::Atop => pd(da, 1.0 - sa),
            CompositeOperator::Xor => pd(1.0 - da, 1.0 - sa),
            CompositeOperator::Arithmetic(k1, k2, k3, k4) => {
                let calc = |k: usize| -> f32 {
                    let (a, b) = (f(s[k]), f(d[k]));
                    (k1 * a)
                        .mul_add(b, k2.mul_add(a, k3.mul_add(b, k4)))
                        .clamp(0.0, 1.0)
                };
                let alpha = calc(3);
                [
                    to_u8(calc(0).min(alpha) * 255.0),
                    to_u8(calc(1).min(alpha) * 255.0),
                    to_u8(calc(2).min(alpha) * 255.0),
                    to_u8(alpha * 255.0),
                ]
            }
        };
    }
    out
}

fn matrix_for(kind: &ColorMatrixKind) -> Option<[f32; 20]> {
    Some(match kind {
        ColorMatrixKind::Matrix(m) => {
            let mut a = [0.0; 20];
            for (i, v) in m.iter().take(20).enumerate() {
                a[i] = *v;
            }
            a
        }
        ColorMatrixKind::Saturate(s) => {
            let s = *s;
            [
                0.787f32.mul_add(s, 0.213),
                0.715f32.mul_add(-s, 0.715),
                0.072f32.mul_add(-s, 0.072),
                0.0,
                0.0,
                0.213f32.mul_add(-s, 0.213),
                0.285f32.mul_add(s, 0.715),
                0.072f32.mul_add(-s, 0.072),
                0.0,
                0.0,
                0.213f32.mul_add(-s, 0.213),
                0.715f32.mul_add(-s, 0.715),
                0.928f32.mul_add(s, 0.072),
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ]
        }
        ColorMatrixKind::HueRotate(deg) => {
            let r = f64::from(*deg).to_radians();
            #[allow(clippy::cast_possible_truncation)]
            let (sn, cs) = (libm::sin(r) as f32, libm::cos(r) as f32);
            [
                f32::mul_add(sn, -0.213, f32::mul_add(cs, 0.787, 0.213)),
                f32::mul_add(sn, -0.715, f32::mul_add(cs, -0.715, 0.715)),
                f32::mul_add(sn, 0.928, f32::mul_add(cs, -0.072, 0.072)),
                0.0,
                0.0,
                f32::mul_add(sn, 0.143, f32::mul_add(cs, -0.213, 0.213)),
                f32::mul_add(sn, 0.140, f32::mul_add(cs, 0.285, 0.715)),
                f32::mul_add(sn, -0.283, f32::mul_add(cs, -0.072, 0.072)),
                0.0,
                0.0,
                f32::mul_add(sn, -0.787, f32::mul_add(cs, -0.213, 0.213)),
                f32::mul_add(sn, 0.715, f32::mul_add(cs, -0.715, 0.715)),
                f32::mul_add(sn, 0.072, f32::mul_add(cs, 0.928, 0.072)),
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ]
        }
        ColorMatrixKind::LuminanceToAlpha => return None,
    })
}

fn color_matrix(img: &mut Img, kind: &ColorMatrixKind) {
    let m = matrix_for(kind);
    for p in img.pixels_mut() {
        let u = unpremultiply(*p);
        let c = u.map(|v| f32::from(v) / 255.0);
        let out = m.map_or_else(
            || {
                [
                    0.0,
                    0.0,
                    0.0,
                    0.0721f32.mul_add(c[2], 0.2125f32.mul_add(c[0], 0.7154 * c[1])),
                ]
            },
            |m| {
                let row = |r: usize| -> f32 {
                    let o = r * 5;
                    m[o + 3].mul_add(
                        c[3],
                        m[o + 2].mul_add(c[2], m[o + 1].mul_add(c[1], m[o] * c[0])),
                    ) + m[o + 4]
                };
                [row(0), row(1), row(2), row(3)]
            },
        );
        let out = out.map(|v| to_u8(v.clamp(0.0, 1.0) * 255.0));
        *p = premultiply(out);
    }
}

#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
fn transfer(f: &TransferFunction, c: f32) -> f32 {
    match f {
        TransferFunction::Identity => c,
        TransferFunction::Table(t) => {
            let n = t.len() - 1;
            if n == 0 {
                return t[0];
            }
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            let k = ((c * n as f32).floor() as usize).min(n - 1);
            #[allow(clippy::cast_precision_loss)]
            let base = k as f32 / n as f32;
            #[allow(clippy::cast_precision_loss)]
            ((c - base) * n as f32).mul_add(t[k + 1] - t[k], t[k])
        }
        TransferFunction::Discrete(t) => {
            let n = t.len();
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            let k = ((c * n as f32).floor() as usize).min(n - 1);
            t[k]
        }
        TransferFunction::Linear(slope, intercept) => slope.mul_add(c, *intercept),
        TransferFunction::Gamma(amp, exp, off) => amp.mul_add(libm::powf(c, *exp), *off),
    }
}

fn component_transfer(img: &mut Img, functions: &[TransferFunction; 4]) {
    for p in img.pixels_mut() {
        let u = unpremultiply(*p);
        let out: [u8; 4] = std::array::from_fn(|k| {
            let c = f32::from(u[k]) / 255.0;
            to_u8(transfer(&functions[k], c).clamp(0.0, 1.0) * 255.0)
        });
        *p = premultiply(out);
    }
}

fn morphology(img: &Img, op: MorphologyOperator, rx: f32, ry: f32) -> Img {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (rx, ry) = (rx.round().max(1.0) as usize, ry.round().max(1.0) as usize);
    let pick = |a: u8, b: u8| match op {
        MorphologyOperator::Erode => a.min(b),
        MorphologyOperator::Dilate => a.max(b),
    };
    let init = match op {
        MorphologyOperator::Erode => 255u8,
        MorphologyOperator::Dilate => 0u8,
    };
    let (w, h) = (img.w, img.h);
    let mut tmp = Img::new(w, h, img.space);
    for y in 0..h {
        for x in 0..w {
            let mut acc = [init; 4];
            for xx in x.saturating_sub(rx)..=(x + rx) {
                let p = if xx < w { img.px(xx, y) } else { [0; 4] };
                acc = std::array::from_fn(|k| pick(acc[k], p[k]));
            }
            if x < rx && op == MorphologyOperator::Erode {
                acc = [0; 4];
            }
            tmp.set(x, y, acc);
        }
    }
    let mut out = Img::new(w, h, img.space);
    for y in 0..h {
        for x in 0..w {
            let mut acc = [init; 4];
            for yy in y.saturating_sub(ry)..=(y + ry) {
                let p = if yy < h { tmp.px(x, yy) } else { [0; 4] };
                acc = std::array::from_fn(|k| pick(acc[k], p[k]));
            }
            if y < ry && op == MorphologyOperator::Erode {
                acc = [0; 4];
            }
            out.set(x, y, acc);
        }
    }
    out
}

fn tile(img: &Img, src: IRect, dst: IRect) -> Img {
    let mut out = Img::new(img.w, img.h, img.space);
    let (tw, th) = (src.x1.saturating_sub(src.x0), src.y1.saturating_sub(src.y0));
    if tw == 0 || th == 0 {
        return out;
    }
    let wrap = |v: usize, start: usize, len: usize| -> usize {
        let d = i64::try_from(v).unwrap_or(0) - i64::try_from(start).unwrap_or(0);
        let len = i64::try_from(len).unwrap_or(1);
        start + usize::try_from(d.rem_euclid(len)).unwrap_or(0)
    };
    for y in dst.y0..dst.y1 {
        let ty = wrap(y, src.y0, th);
        for x in dst.x0..dst.x1 {
            let tx = wrap(x, src.x0, tw);
            if tx < img.w && ty < img.h {
                out.set(x, y, img.px(tx, ty));
            }
        }
    }
    out
}
