//! Paints: solid colours, gradient shaders and pattern tiles.

use bmux_raster::path::composite::{BlendMode as PdMode, Paint as RasterPaint, fill_mask};
use bmux_raster::path::{
    Gradient, GradientShape, GradientStop, Mask, Pixmap, Point, Spread, Transform,
};

use crate::tree::{BaseGradient, Paint, Pattern, Rect, SpreadMethod, Units};
use crate::values::{concat, view_box_transform};

use super::Context;

/// The transform mapping unit-square coordinates onto `bbox`.
pub const fn bbox_transform(bbox: Rect) -> Transform {
    Transform {
        m: [bbox.w, 0.0, 0.0, bbox.h, bbox.x, bbox.y],
    }
}

/// Paint `mask` with `paint` at `opacity`.
pub fn fill_with(
    ctx: &Context,
    mask: &Mask,
    paint: &Paint,
    opacity: f32,
    ts: &Transform,
    bbox: Option<Rect>,
    canvas: &mut Pixmap,
) {
    match paint {
        Paint::Color(c) => {
            let color = c.premultiplied(opacity);
            if color[3] == 0 {
                return;
            }
            fill_mask(
                canvas,
                mask,
                RasterPaint::Solid(color),
                PdMode::SourceOver,
                None,
            );
        }
        Paint::LinearGradient(g) => {
            let shape = GradientShape::Linear {
                start: Point::new(g.x1, g.y1),
                end: Point::new(g.x2, g.y2),
            };
            if let Some(gradient) = gradient(&g.base, shape, opacity, ts, bbox) {
                let shader = |x: f32, y: f32| gradient.color_at(x, y);
                fill_mask(
                    canvas,
                    mask,
                    RasterPaint::Shader(&shader),
                    PdMode::SourceOver,
                    None,
                );
            }
        }
        Paint::RadialGradient(g) => {
            let shape = GradientShape::Radial {
                start: Point::new(g.fx, g.fy),
                start_radius: g.fr,
                end: Point::new(g.cx, g.cy),
                end_radius: g.r,
            };
            if let Some(gradient) = gradient(&g.base, shape, opacity, ts, bbox) {
                let shader = |x: f32, y: f32| gradient.color_at(x, y);
                fill_mask(
                    canvas,
                    mask,
                    RasterPaint::Shader(&shader),
                    PdMode::SourceOver,
                    None,
                );
            }
        }
        Paint::Pattern(p) => fill_pattern(ctx, mask, p, opacity, ts, bbox, canvas),
    }
}

fn gradient(
    base: &BaseGradient,
    shape: GradientShape,
    opacity: f32,
    ts: &Transform,
    bbox: Option<Rect>,
) -> Option<Gradient> {
    let mut full = *ts;
    if base.units == Units::ObjectBoundingBox {
        let b = bbox?;
        if !(b.w > 0.0 && b.h > 0.0) {
            return None;
        }
        full = concat(&full, &bbox_transform(b));
    }
    full = concat(&full, &base.transform);
    let stops: Vec<GradientStop> = base
        .stops
        .iter()
        .map(|s| GradientStop {
            offset: s.offset,
            color: [
                f32::from(s.color.r) / 255.0,
                f32::from(s.color.g) / 255.0,
                f32::from(s.color.b) / 255.0,
                (s.color.a * opacity).clamp(0.0, 1.0),
            ],
        })
        .collect();
    let spread = match base.spread {
        SpreadMethod::Pad => Spread::Pad,
        SpreadMethod::Reflect => Spread::Reflect,
        SpreadMethod::Repeat => Spread::Repeat,
    };
    let interpolation = if base.color_space == crate::tree::ColorSpace::LinearRgb {
        bmux_raster::path::Interpolation::LinearRgb
    } else {
        bmux_raster::path::Interpolation::Srgb
    };
    Gradient::with_interpolation(shape, &stops, spread, &full, interpolation)
}

#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
fn fill_pattern(
    ctx: &Context,
    mask: &Mask,
    p: &Pattern,
    opacity: f32,
    ts: &Transform,
    bbox: Option<Rect>,
    canvas: &mut Pixmap,
) {
    let mut rect = p.rect;
    if p.units == Units::ObjectBoundingBox {
        let Some(b) = bbox.filter(|b| b.w > 0.0 && b.h > 0.0) else {
            return;
        };
        rect = Rect::new(
            rect.x.mul_add(b.w, b.x),
            rect.y.mul_add(b.h, b.y),
            rect.w * b.w,
            rect.h * b.h,
        );
    }
    if !rect.is_valid() {
        return;
    }
    // Pattern tile space (origin at the tile corner, user units) to device.
    let tile_to_device = concat(
        ts,
        &concat(&p.transform, &Transform::translate(rect.x, rect.y)),
    );
    let Some(device_to_tile) = tile_to_device.invert() else {
        return;
    };
    let [a, b, c, d, _, _] = tile_to_device.m;
    let sx = libm::hypotf(a, b);
    let sy = libm::hypotf(c, d);
    let tw = (rect.w * sx).ceil().max(1.0);
    let th = (rect.h * sy).ceil().max(1.0);
    if !(tw.is_finite() && th.is_finite()) || f64::from(tw) * f64::from(th) > 16_777_216.0 {
        return;
    }
    // Bounded above.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (tiw, tih) = (tw as usize, th as usize);
    let mut tile = Pixmap::new(tiw, tih);
    let tile_scale = Transform::scale(tw / rect.w, th / rect.h);
    let content = if let Some((vb, aspect)) = p.view_box {
        view_box_transform(vb, aspect, rect.w, rect.h)
    } else if p.content_units == Units::ObjectBoundingBox {
        match bbox {
            Some(b) => Transform {
                m: [b.w, 0.0, 0.0, b.h, 0.0, 0.0],
            },
            None => return,
        }
    } else {
        Transform::IDENTITY
    };
    super::render_group(ctx, &p.root, &concat(&tile_scale, &content), &mut tile);
    let (fx, fy) = (tw / rect.w, th / rect.h);
    let shader = |x: f32, y: f32| {
        let (u, v) = device_to_tile.apply(x, y);
        let px = u.rem_euclid(rect.w) * fx;
        let py = v.rem_euclid(rect.h) * fy;
        // Nearest sampling keeps tile edges crisp (as resvg and Skia do for patterns).
        let c = sample_image(
            &tile.data,
            tile_u32(tiw),
            tile_u32(tih),
            px,
            py,
            false,
            true,
        );
        scale_color(c, opacity)
    };
    fill_mask(
        canvas,
        mask,
        RasterPaint::Shader(&shader),
        PdMode::SourceOver,
        None,
    );
}

fn tile_u32(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn scale_color(c: [u8; 4], opacity: f32) -> [u8; 4] {
    if opacity >= 1.0 {
        return c;
    }
    c.map(|v| crate::values::to_u8(f32::from(v) * opacity))
}

/// Sample premultiplied pixels at image coordinates (`u`, `v`) (pixel centres at
/// `i + 0.5`). Bilinear when `smooth`, nearest otherwise; `wrap` repeats the edges for
/// tiles, otherwise edges clamp.
#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
pub fn sample_image(
    data: &[u8],
    width: u32,
    height: u32,
    u: f32,
    v: f32,
    smooth: bool,
    wrap: bool,
) -> [u8; 4] {
    let (w, h) = (i64::from(width), i64::from(height));
    if w == 0 || h == 0 || !(u.is_finite() && v.is_finite()) {
        return [0; 4];
    }
    let fetch = |x: i64, y: i64| -> [f32; 4] {
        let (x, y) = if wrap {
            (x.rem_euclid(w), y.rem_euclid(h))
        } else {
            (x.clamp(0, w - 1), y.clamp(0, h - 1))
        };
        // In range after wrapping / clamping.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let i = ((y * w + x) * 4) as usize;
        [
            f32::from(data[i]),
            f32::from(data[i + 1]),
            f32::from(data[i + 2]),
            f32::from(data[i + 3]),
        ]
    };
    // Bounded image coordinates.
    #[allow(clippy::cast_possible_truncation)]
    if !smooth {
        let p = fetch(u.floor() as i64, v.floor() as i64);
        return p.map(crate::values::to_u8);
    }
    let (x, y) = (u - 0.5, v - 0.5);
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    #[allow(clippy::cast_possible_truncation)]
    let (ix, iy) = (x0 as i64, y0 as i64);
    let p00 = fetch(ix, iy);
    let p10 = fetch(ix + 1, iy);
    let p01 = fetch(ix, iy + 1);
    let p11 = fetch(ix + 1, iy + 1);
    std::array::from_fn(|k| {
        let top = (p10[k] - p00[k]).mul_add(fx, p00[k]);
        let bottom = (p11[k] - p01[k]).mul_add(fx, p01[k]);
        crate::values::to_u8((bottom - top).mul_add(fy, top))
    })
}
