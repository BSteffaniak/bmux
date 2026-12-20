//! Drawing a [`Tree`] onto a premultiplied RGBA8 [`Pixmap`].

mod effects;
mod filter;
mod paint;

use bmux_raster::path::composite::{BlendMode as PdMode, Paint as RasterPaint, fill_mask};
use bmux_raster::path::{FillRule, Mask, Path, Pixmap, Transform, rasterize_in, stroke};

use crate::Tree;
use crate::tree::{Group, Image, ImageKind, ImageRendering, Node, PaintOrder, PathNode, Rect};
use crate::values::{concat, view_box_transform};

/// Render `tree` onto `pixmap`, mapping the tree's pixel size through `transform`.
pub fn render(tree: &Tree, transform: Transform, pixmap: &mut Pixmap) {
    let (max_layer_pixels, max_filter_pixels) = tree.layer_limits();
    let ctx = Context {
        max_layer_pixels,
        max_filter_pixels,
    };
    let root = tree.root();
    render_group(&ctx, root, &transform, pixmap);
}

pub struct Context {
    pub max_layer_pixels: u64,
    pub max_filter_pixels: u64,
}

pub fn canvas_bounds(p: &Pixmap) -> [i32; 4] {
    [
        0,
        0,
        i32::try_from(p.width).unwrap_or(i32::MAX),
        i32::try_from(p.height).unwrap_or(i32::MAX),
    ]
}

/// A transparent pixmap the size of `like`, if within limits.
pub fn new_layer(ctx: &Context, like: &Pixmap) -> Option<Pixmap> {
    let px = (like.width as u64).saturating_mul(like.height as u64);
    (px <= ctx.max_layer_pixels && px > 0).then(|| Pixmap::new(like.width, like.height))
}

pub fn render_node(ctx: &Context, node: &Node, ts: &Transform, canvas: &mut Pixmap) {
    match node {
        Node::Group(g) => render_group(ctx, g, ts, canvas),
        Node::Path(p) => render_path(ctx, p, ts, canvas),
        Node::Image(i) => render_image(ctx, i, ts, canvas),
    }
}

pub fn render_group(ctx: &Context, g: &Group, parent: &Transform, canvas: &mut Pixmap) {
    let ts = concat(parent, &g.transform);
    if !g.needs_layer() {
        for c in &g.children {
            render_node(ctx, c, &ts, canvas);
        }
        return;
    }
    if g.opacity <= 0.0 {
        return;
    }
    let Some(mut layer) = new_layer(ctx, canvas) else {
        return;
    };
    for c in &g.children {
        render_node(ctx, c, &ts, &mut layer);
    }
    let bbox = g.bbox();
    for f in &g.filters {
        filter::apply(ctx, f, &ts, bbox, &mut layer);
    }
    if let Some(cp) = &g.clip_path {
        effects::apply_clip(ctx, cp, &ts, bbox, &mut layer);
    }
    if let Some(m) = &g.mask {
        effects::apply_mask(ctx, m, &ts, bbox, &mut layer);
    }
    effects::composite_layer(canvas, &layer, g.opacity, g.blend_mode);
}

/// Device-space tolerance for flattening, converted to user units.
#[allow(clippy::many_single_char_names)] // Geometry and colour formulas use conventional single-letter names.
fn tolerance(ts: &Transform) -> f32 {
    let [a, b, c, d, _, _] = ts.m;
    let s = libm::hypotf(a, b).max(libm::hypotf(c, d));
    if s > 0.0 && s.is_finite() {
        0.1 / s
    } else {
        0.1
    }
}

/// Coverage of `path` in device space, clipped to the canvas.
pub fn coverage(
    path: &Path,
    ts: &Transform,
    rule: FillRule,
    anti_alias: bool,
    canvas: &Pixmap,
) -> Mask {
    let mut mask = rasterize_in(path, ts, rule, Some(canvas_bounds(canvas)));
    if !anti_alias {
        for v in &mut mask.data {
            *v = if *v >= 128 { 255 } else { 0 };
        }
    }
    mask
}

pub fn render_path(ctx: &Context, p: &PathNode, ts: &Transform, canvas: &mut Pixmap) {
    if !p.visible {
        return;
    }
    let paint_bbox = p.paint_bbox.or(p.bbox);
    let draw_fill = |canvas: &mut Pixmap| {
        if let Some(f) = &p.fill {
            let mask = coverage(&p.data, ts, f.rule, p.anti_alias, canvas);
            if mask.data.is_empty() {
                return;
            }
            paint::fill_with(ctx, &mask, &f.paint, f.opacity, ts, paint_bbox, canvas);
        }
    };
    let draw_stroke = |canvas: &mut Pixmap| {
        if let Some(s) = &p.stroke {
            let style = bmux_raster::path::Stroke {
                width: s.width,
                join: s.join,
                cap: s.cap,
                miter_limit: s.miter_limit,
                dashes: s.dasharray.clone(),
                dash_offset: s.dashoffset,
            };
            let outline = stroke(&p.data, &style, tolerance(ts));
            if outline.is_empty() {
                return;
            }
            let mask = coverage(&outline, ts, FillRule::NonZero, p.anti_alias, canvas);
            if mask.data.is_empty() {
                return;
            }
            paint::fill_with(ctx, &mask, &s.paint, s.opacity, ts, paint_bbox, canvas);
        }
    };
    match p.paint_order {
        PaintOrder::FillAndStroke => {
            draw_fill(canvas);
            draw_stroke(canvas);
        }
        PaintOrder::StrokeAndFill => {
            draw_stroke(canvas);
            draw_fill(canvas);
        }
    }
}

fn render_image(ctx: &Context, image: &Image, ts: &Transform, canvas: &mut Pixmap) {
    if !image.visible {
        return;
    }
    let vr = image.view_rect;
    match &image.kind {
        ImageKind::Raster(raster) => {
            #[allow(clippy::cast_precision_loss)]
            let (iw, ih) = (raster.width as f32, raster.height as f32);
            let fit = view_box_transform(Rect::new(0.0, 0.0, iw, ih), image.aspect, vr.w, vr.h);
            let img_ts = concat(ts, &concat(&Transform::translate(vr.x, vr.y), &fit));
            let Some(inverse) = img_ts.invert() else {
                return;
            };
            let mut mask = coverage(
                &Rect::new(0.0, 0.0, iw, ih).to_path(),
                &img_ts,
                FillRule::NonZero,
                true,
                canvas,
            );
            if image.aspect.slice {
                let clip = coverage(&vr.to_path(), ts, FillRule::NonZero, true, canvas);
                effects::intersect_masks(&mut mask, &clip);
            }
            let smooth = image.rendering == ImageRendering::Smooth;
            let shader = |x: f32, y: f32| {
                let (u, v) = inverse.apply(x, y);
                paint::sample_image(
                    &raster.data,
                    raster.width,
                    raster.height,
                    u,
                    v,
                    smooth,
                    false,
                )
            };
            fill_mask(
                canvas,
                &mask,
                RasterPaint::Shader(&shader),
                PdMode::SourceOver,
                None,
            );
        }
        ImageKind::Svg(tree) => {
            let size = tree.size();
            let fit = view_box_transform(
                Rect::new(0.0, 0.0, size.width(), size.height()),
                image.aspect,
                vr.w,
                vr.h,
            );
            let inner = concat(ts, &concat(&Transform::translate(vr.x, vr.y), &fit));
            let Some(mut layer) = new_layer(ctx, canvas) else {
                return;
            };
            render_group(ctx, tree.root(), &inner, &mut layer);
            let clip = coverage(&vr.to_path(), ts, FillRule::NonZero, true, canvas);
            effects::multiply_by_mask(&mut layer, &clip);
            effects::composite_layer(canvas, &layer, 1.0, crate::tree::BlendMode::Normal);
        }
    }
}
