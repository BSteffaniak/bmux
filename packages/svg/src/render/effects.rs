//! Clip paths, masks, layer compositing and blend modes.

use bmux_raster::path::composite::{BlendMode as PdMode, composite_row};
use bmux_raster::path::{Mask, Pixmap, Transform};

use crate::tree::{BlendMode, ClipPath, Group, Mask as SvgMask, MaskType, Node, Rect, Units};
use crate::values::concat;

use super::paint::bbox_transform;
use super::{Context, coverage, new_layer, render_group};

/// Multiply `a` by `b` (both in device space).
#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
pub fn intersect_masks(a: &mut Mask, b: &Mask) {
    for my in 0..a.height {
        for mx in 0..a.width {
            let x = i64::try_from(mx).unwrap_or(0) + i64::from(a.left) - i64::from(b.left);
            let y = i64::try_from(my).unwrap_or(0) + i64::from(a.top) - i64::from(b.top);
            let v = match (usize::try_from(x), usize::try_from(y)) {
                (Ok(x), Ok(y)) => b.get(x, y),
                _ => 0,
            };
            let i = my * a.width + mx;
            a.data[i] = mul8(a.data[i], v);
        }
    }
}

const fn mul8(a: u8, b: u8) -> u8 {
    // (a * b + 127) / 255 is at most 255.
    #[allow(clippy::cast_possible_truncation)]
    let v = ((a as u16 * b as u16 + 127) / 255) as u8;
    v
}

/// Multiply every pixel of `layer` by the coverage of `mask` (zero outside it).
pub fn multiply_by_mask(layer: &mut Pixmap, mask: &Mask) {
    for y in 0..layer.height {
        for x in 0..layer.width {
            let mx = i64::try_from(x).unwrap_or(0) - i64::from(mask.left);
            let my = i64::try_from(y).unwrap_or(0) - i64::from(mask.top);
            let v = match (usize::try_from(mx), usize::try_from(my)) {
                (Ok(mx), Ok(my)) => mask.get(mx, my),
                _ => 0,
            };
            if v == 255 {
                continue;
            }
            let i = (y * layer.width + x) * 4;
            for k in 0..4 {
                layer.data[i + k] = mul8(layer.data[i + k], v);
            }
        }
    }
}

/// Multiply every pixel of `layer` by a full-size coverage buffer.
fn multiply_by_alpha(layer: &mut Pixmap, alpha: &[u8]) {
    for (px, &a) in layer.data.as_chunks_mut::<4>().0.iter_mut().zip(alpha) {
        if a != 255 {
            *px = px.map(|v| mul8(v, a));
        }
    }
}

/// Draw clip geometry as opaque black onto `layer`.
fn draw_clip_children(ctx: &Context, g: &Group, ts: &Transform, layer: &mut Pixmap) {
    for c in &g.children {
        match c {
            Node::Path(p) => {
                if !p.visible {
                    continue;
                }
                if let Some(f) = &p.fill {
                    let mask = coverage(&p.data, ts, f.rule, p.anti_alias, layer);
                    bmux_raster::path::composite::fill_mask(
                        layer,
                        &mask,
                        bmux_raster::path::composite::Paint::Solid([0, 0, 0, 255]),
                        bmux_raster::path::composite::BlendMode::SourceOver,
                        None,
                    );
                }
            }
            Node::Group(sub) => {
                let sub_ts = concat(ts, &sub.transform);
                if let Some(cp) = &sub.clip_path {
                    let Some(mut tmp) = new_layer(ctx, layer) else {
                        continue;
                    };
                    draw_clip_children(ctx, sub, &sub_ts, &mut tmp);
                    apply_clip(ctx, cp, &sub_ts, sub.bbox(), &mut tmp);
                    composite_layer(layer, &tmp, 1.0, BlendMode::Normal);
                } else {
                    draw_clip_children(ctx, sub, &sub_ts, layer);
                }
            }
            Node::Image(_) => {}
        }
    }
}

/// Clip `layer` (drawn with `ts`) by `cp`; `bbox` is the element's bounding box.
pub fn apply_clip(
    ctx: &Context,
    cp: &ClipPath,
    ts: &Transform,
    bbox: Option<Rect>,
    layer: &mut Pixmap,
) {
    let mut clip_ts = concat(ts, &cp.transform);
    if cp.units == Units::ObjectBoundingBox {
        let Some(b) = bbox.filter(|b| b.w > 0.0 && b.h > 0.0) else {
            layer.data.fill(0);
            return;
        };
        clip_ts = concat(&clip_ts, &bbox_transform(b));
    }
    let Some(mut clip_layer) = new_layer(ctx, layer) else {
        layer.data.fill(0);
        return;
    };
    draw_clip_children(ctx, &cp.root, &clip_ts, &mut clip_layer);
    if let Some(outer) = &cp.clip_path {
        apply_clip(ctx, outer, ts, bbox, &mut clip_layer);
    }
    let alpha: Vec<u8> = clip_layer
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| p[3])
        .collect();
    multiply_by_alpha(layer, &alpha);
}

/// Mask `layer` (drawn with `ts`) by `m`.
pub fn apply_mask(
    ctx: &Context,
    m: &SvgMask,
    ts: &Transform,
    bbox: Option<Rect>,
    layer: &mut Pixmap,
) {
    let needs_bbox =
        m.units == Units::ObjectBoundingBox || m.content_units == Units::ObjectBoundingBox;
    let b = bbox.filter(|b| b.w > 0.0 && b.h > 0.0);
    if needs_bbox && b.is_none() {
        layer.data.fill(0);
        return;
    }
    let region = if m.units == Units::ObjectBoundingBox {
        let b = b.unwrap_or_default();
        Rect::new(
            m.rect.x.mul_add(b.w, b.x),
            m.rect.y.mul_add(b.h, b.y),
            m.rect.w * b.w,
            m.rect.h * b.h,
        )
    } else {
        m.rect
    };
    let Some(mut mask_layer) = new_layer(ctx, layer) else {
        layer.data.fill(0);
        return;
    };
    let content_ts = if m.content_units == Units::ObjectBoundingBox {
        concat(ts, &bbox_transform(b.unwrap_or_default()))
    } else {
        *ts
    };
    render_group(ctx, &m.root, &content_ts, &mut mask_layer);
    let region_mask = coverage(
        &region.to_path(),
        ts,
        bmux_raster::path::FillRule::NonZero,
        true,
        layer,
    );
    multiply_by_mask(&mut mask_layer, &region_mask);
    if let Some(inner) = &m.mask {
        apply_mask(ctx, inner, ts, bbox, &mut mask_layer);
    }
    if m.color_space == crate::tree::ColorSpace::LinearRgb {
        super::filter::to_linear_rgb(&mut mask_layer);
    }
    let alpha: Vec<u8> = mask_layer
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| match m.kind {
            MaskType::Alpha => p[3],
            MaskType::Luminance => {
                let l = 0.0721f32.mul_add(
                    f32::from(p[2]),
                    0.2125f32.mul_add(f32::from(p[0]), 0.7154 * f32::from(p[1])),
                );
                crate::values::to_u8(l)
            }
        })
        .collect();
    multiply_by_alpha(layer, &alpha);
}

/// Composite `layer` onto `canvas` with `opacity` and `mode`.
pub fn composite_layer(canvas: &mut Pixmap, layer: &Pixmap, opacity: f32, mode: BlendMode) {
    let opacity = opacity.clamp(0.0, 1.0);
    if canvas.width == 0 || layer.width == 0 {
        return;
    }
    let mut colors = vec![[0; 4]; layer.width];
    let mut cover = vec![0; layer.width];
    let rows = canvas.data.chunks_exact_mut(canvas.width * 4);
    for (row, src) in rows.zip(layer.data.chunks_exact(layer.width * 4)) {
        fade_row(src.as_chunks::<4>().0, opacity, &mut colors, &mut cover);
        if mode == BlendMode::Normal {
            composite_row(row, &colors, &cover, PdMode::SourceOver);
        } else {
            blend_row(row.as_chunks_mut::<4>().0, &colors, &cover, mode);
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// `src` faded by `opacity`, with no coverage for what was transparent already.
    fn fade_row(src: &[[u8; 4]], opacity: f32, out: &mut [[u8; 4]], cover: &mut [u8]) {
        for (cover, src) in cover.iter_mut().zip(src) {
            *cover = if src[3] == 0 { 0 } else { 255 };
        }
        if opacity < 1.0 {
            for (out, v) in out.as_flattened_mut().iter_mut().zip(src.as_flattened()) {
                *out = crate::values::to_u8(f32::from(*v) * opacity);
            }
        } else {
            out.copy_from_slice(src);
        }
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    /// [`blend_pixel`] over a row, where there is coverage.
    fn blend_row(dst: &mut [[u8; 4]], src: &[[u8; 4]], cover: &[u8], mode: BlendMode) {
        for ((dst, src), &cover) in dst.iter_mut().zip(src).zip(cover) {
            if cover != 0 {
                *dst = blend_pixel(*dst, *src, mode);
            }
        }
    }
}

/// Blend premultiplied `src` over the pixels `dst`, transparent ones included.
pub fn blend_pixels(dst: &mut [[u8; 4]], src: &[[u8; 4]], mode: BlendMode) {
    if mode == BlendMode::Normal {
        composite_row(
            dst.as_flattened_mut(),
            src,
            &vec![255; src.len()],
            PdMode::SourceOver,
        );
    } else {
        blend_row(dst, src, &vec![255; src.len()], mode);
    }
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn lum(c: [f32; 3]) -> f32 {
    0.11f32.mul_add(c[2], 0.3f32.mul_add(c[0], 0.59 * c[1]))
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn clip_color(c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut out = c;
    if n < 0.0 {
        out = out.map(|v| l + (v - l) * l / (l - n));
    }
    if x > 1.0 {
        out = out.map(|v| l + (v - l) * (1.0 - l) / (x - l));
    }
    out
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    if max - min <= 0.0 {
        return [0.0; 3];
    }
    c.map(|v| (v - min) * s / (max - min))
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn screen(cb: f32, cs: f32) -> f32 {
    cb.mul_add(-cs, cb + cs)
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn hard_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb * 2.0 * cs
    } else {
        screen(cb, 2.0f32.mul_add(cs, -1.0))
    }
}

#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn separable(mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match mode {
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => screen(cb, cs),
        BlendMode::Overlay => hard_light(cs, cb),
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb == 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => hard_light(cb, cs),
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                (2.0f32.mul_add(-cs, 1.0) * cb).mul_add(-(1.0 - cb), cb)
            } else {
                let d = if cb <= 0.25 {
                    16.0f32.mul_add(cb, -12.0).mul_add(cb, 4.0) * cb
                } else {
                    cb.sqrt()
                };
                (2.0f32.mul_add(cs, -1.0)).mul_add(d - cb, cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => (2.0 * cb).mul_add(-cs, cb + cs),
        _ => cs,
    }
}

/// Blend premultiplied `src` over `dst` with a separable or non-separable mode.
#[allow(clippy::inline_always)] // Compiled into the row kernels.
#[inline(always)]
fn blend_pixel(dst: [u8; 4], src: [u8; 4], mode: BlendMode) -> [u8; 4] {
    let f = |v: u8| f32::from(v) / 255.0;
    let (sa, da) = (f(src[3]), f(dst[3]));
    let un = |c: [u8; 4], a: f32| -> [f32; 3] {
        if a <= 0.0 {
            [0.0; 3]
        } else {
            [f(c[0]) / a, f(c[1]) / a, f(c[2]) / a].map(|v| v.min(1.0))
        }
    };
    let cs = un(src, sa);
    let cb = un(dst, da);
    let mixed: [f32; 3] = match mode {
        BlendMode::Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        BlendMode::Color => set_lum(cs, lum(cb)),
        BlendMode::Luminosity => set_lum(cb, lum(cs)),
        // Not `from_fn`, which is not always inlined.
        _ => {
            let mix = |i: usize| separable(mode, cb[i], cs[i]);
            [mix(0), mix(1), mix(2)]
        }
    };
    let ao = f32::mul_add(sa, -da, sa + da);
    let mut out = [0u8; 4];
    for i in 0..3 {
        let co = f32::mul_add(
            sa * da,
            mixed[i],
            (1.0 - da).mul_add(f(src[i]), (1.0 - sa) * f(dst[i])),
        );
        out[i] = crate::values::to_u8(co.clamp(0.0, ao) * 255.0);
    }
    out[3] = crate::values::to_u8(ao * 255.0);
    out
}
