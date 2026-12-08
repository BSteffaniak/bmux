//! Canvas 2D drawing on `vello_cpu`.
//!
//! A canvas keeps a persistent premultiplied bitmap. Drawing calls are
//! recorded into a `vello_cpu` scene in device space and composited onto the
//! bitmap when pixels are needed (or before operations that touch pixels
//! directly, such as `clearRect` and `getImageData`). Text is shaped and drawn
//! with the bundled font that [`crate::text_metrics`] measures with, so
//! `measureText` agrees with what is painted.

use std::sync::{Arc, OnceLock};

use vello_cpu::color::palette::css::BLACK;
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::kurbo::{
    Affine, Arc as KurboArc, BezPath, Cap, Join, PathEl, Point, Rect, Shape, Stroke,
};
use vello_cpu::peniko::{self, Fill, ImageAlphaType, ImageQuality, ImageSampler};
use vello_cpu::{
    Glyph, ImageSource, PixelMetadata, Pixmap, RasterizerSettings, RenderContext, Resources,
};

use crate::models::{ErrorKind, HtmlError, PixelSize, RasterImage};
use crate::text_metrics;

type Color = AlphaColor<Srgb>;

fn font() -> &'static peniko::FontData {
    static FONT: OnceLock<peniko::FontData> = OnceLock::new();
    FONT.get_or_init(|| {
        peniko::FontData::new(peniko::Blob::new(Arc::new(text_metrics::font_data())), 0)
    })
}

/// A fill or stroke style.
#[derive(Debug, Clone)]
enum Paint {
    Color(Color),
    Gradient(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Baseline {
    Alphabetic,
    Top,
    Middle,
    Bottom,
    Hanging,
    Ideographic,
}

#[derive(Debug, Clone)]
struct State {
    transform: Affine,
    fill: Paint,
    stroke: Paint,
    line_width: f64,
    cap: Cap,
    join: Join,
    miter_limit: f64,
    dash: Vec<f64>,
    dash_offset: f64,
    alpha: f32,
    font_size: f32,
    align: Align,
    rtl: bool,
    baseline: Baseline,
    clips: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            transform: Affine::IDENTITY,
            fill: Paint::Color(BLACK),
            stroke: Paint::Color(BLACK),
            line_width: 1.0,
            cap: Cap::Butt,
            join: Join::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_offset: 0.0,
            alpha: 1.0,
            font_size: 10.0,
            align: Align::Left,
            rtl: false,
            baseline: Baseline::Alphabetic,
            clips: 0,
        }
    }
}

/// A gradient in the user space of the transform current when it is used.
#[derive(Debug, Clone)]
struct Gradient {
    kind: GradientKind,
    stops: Vec<(f32, Color)>,
}

#[derive(Debug, Clone, Copy)]
enum GradientKind {
    Linear([f64; 4]),
    Radial([f64; 6]),
    Conic([f64; 3]),
}

/// The value of a property set from a script.
#[derive(Debug, Clone, Copy)]
pub enum StyleValue<'a> {
    /// A CSS value.
    Text(&'a str),
    /// A gradient created by [`Canvas2d::create_gradient`].
    Gradient(usize),
}

/// One `<canvas>` bitmap and its 2D context state.
pub struct Canvas2d {
    size: PixelSize,
    pixmap: Pixmap,
    scene: Option<RenderContext>,
    resources: Resources,
    pending: bool,
    state: State,
    stack: Vec<State>,
    clip_paths: Vec<BezPath>,
    path: BezPath,
    gradients: Vec<Gradient>,
    revision: u64,
}

impl std::fmt::Debug for Canvas2d {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Canvas2d")
            .field("size", &self.size)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

fn dimension(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn finite(values: &[f64]) -> bool {
    values.iter().all(|value| value.is_finite())
}

/// A CSS color, or `None` when it does not parse.
#[must_use]
pub fn parse_color(text: &str) -> Option<AlphaColor<Srgb>> {
    vello_cpu::color::parse_color(text.trim())
        .ok()
        .map(vello_cpu::color::DynamicColor::to_alpha_color::<Srgb>)
}

impl Canvas2d {
    /// A transparent canvas of `size` pixels. Sizes beyond `max_pixels` (or
    /// 65535 on a side) produce an empty canvas.
    #[must_use]
    pub fn new(size: PixelSize, max_pixels: u64) -> Self {
        let size = if size.area() > max_pixels || size.width > 65_535 || size.height > 65_535 {
            PixelSize::new(0, 0)
        } else {
            size
        };
        Self {
            size,
            pixmap: Pixmap::new(dimension(size.width), dimension(size.height)),
            scene: None,
            resources: Resources::new(),
            pending: false,
            state: State::default(),
            stack: Vec::new(),
            clip_paths: Vec::new(),
            path: BezPath::new(),
            gradients: Vec::new(),
            revision: 0,
        }
    }

    /// The bitmap size.
    #[must_use]
    pub const fn size(&self) -> PixelSize {
        self.size
    }

    /// Whether drawing is recorded but not yet composited.
    #[must_use]
    pub const fn has_pending(&self) -> bool {
        self.pending
    }

    /// Increases whenever the pixels change.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    const fn empty(&self) -> bool {
        self.size.width == 0 || self.size.height == 0
    }

    fn scene(&mut self) -> Option<&mut RenderContext> {
        if self.empty() {
            return None;
        }
        if self.scene.is_none() {
            let mut scene =
                RenderContext::new(dimension(self.size.width), dimension(self.size.height));
            for path in &self.clip_paths {
                scene.push_clip_layer(path);
            }
            self.scene = Some(scene);
        }
        self.pending = true;
        self.scene.as_mut()
    }

    /// Composite recorded drawing onto the bitmap.
    fn flush(&mut self) {
        if !self.pending {
            return;
        }
        self.pending = false;
        if let Some(mut scene) = self.scene.take() {
            for _ in 0..self.clip_paths.len() {
                scene.pop_layer();
            }
            scene.flush();
            let settings = RasterizerSettings {
                target_init: vello_cpu::TargetInit::SrcOver,
                ..RasterizerSettings::default()
            };
            scene.render_with(&mut self.pixmap, &mut self.resources, settings);
            self.revision += 1;
        }
    }

    fn color_paint(&self, paint: &Paint) -> vello_cpu::PaintType {
        match paint {
            Paint::Color(color) => {
                let alpha = color.components[3] * self.state.alpha;
                color.with_alpha(alpha).into()
            }
            Paint::Gradient(index) => {
                let Some(gradient) = self.gradients.get(*index) else {
                    return Color::TRANSPARENT.into();
                };
                let mut built = match gradient.kind {
                    GradientKind::Linear([x0, y0, x1, y1]) => {
                        peniko::Gradient::new_linear((x0, y0), (x1, y1))
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    // Radii are canvas pixel lengths, far within f32 range.
                    GradientKind::Radial([x0, y0, r0, x1, y1, r1]) => {
                        peniko::Gradient::new_two_point_radial(
                            (x0, y0),
                            r0 as f32,
                            (x1, y1),
                            r1 as f32,
                        )
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    // Angles in radians, far within f32 range.
                    GradientKind::Conic([angle, x, y]) => peniko::Gradient::new_sweep(
                        (x, y),
                        angle as f32,
                        angle as f32 + std::f32::consts::TAU,
                    ),
                };
                let stops: Vec<peniko::ColorStop> = gradient
                    .stops
                    .iter()
                    .map(|(offset, color)| {
                        let alpha = color.components[3] * self.state.alpha;
                        peniko::ColorStop::from((*offset, color.with_alpha(alpha)))
                    })
                    .collect();
                built = built.with_stops(stops.as_slice());
                built.into()
            }
        }
    }

    /// Set a context property.
    pub fn set(&mut self, property: &str, value: StyleValue<'_>) {
        let text = match value {
            StyleValue::Gradient(index) => {
                let paint = Paint::Gradient(index);
                match property {
                    "fillStyle" => self.state.fill = paint,
                    "strokeStyle" => self.state.stroke = paint,
                    _ => {}
                }
                return;
            }
            StyleValue::Text(text) => text.trim(),
        };
        let number = text.parse::<f64>().ok().filter(|value| value.is_finite());
        match property {
            "fillStyle" | "strokeStyle" => {
                if let Some(color) = parse_color(text) {
                    if property == "fillStyle" {
                        self.state.fill = Paint::Color(color);
                    } else {
                        self.state.stroke = Paint::Color(color);
                    }
                }
            }
            "lineWidth" => {
                if let Some(width) = number.filter(|width| *width > 0.0) {
                    self.state.line_width = width;
                }
            }
            "miterLimit" => {
                if let Some(limit) = number.filter(|limit| *limit > 0.0) {
                    self.state.miter_limit = limit;
                }
            }
            "lineDashOffset" => {
                if let Some(offset) = number {
                    self.state.dash_offset = offset;
                }
            }
            "globalAlpha" => {
                #[allow(clippy::cast_possible_truncation)]
                // A ratio in 0..=1.
                if let Some(alpha) = number.filter(|alpha| (0.0..=1.0).contains(alpha)) {
                    self.state.alpha = alpha as f32;
                }
            }
            "lineCap" => {
                self.state.cap = match text {
                    "round" => Cap::Round,
                    "square" => Cap::Square,
                    _ => Cap::Butt,
                };
            }
            "lineJoin" => {
                self.state.join = match text {
                    "round" => Join::Round,
                    "bevel" => Join::Bevel,
                    _ => Join::Miter,
                };
            }
            "font" => self.state.font_size = text_metrics::font_size(text),
            "textAlign" => {
                self.state.align = match text {
                    "center" => Align::Center,
                    "right" => Align::Right,
                    "end" if !self.state.rtl => Align::Right,
                    "start" if self.state.rtl => Align::Right,
                    _ => Align::Left,
                };
            }
            "direction" => self.state.rtl = text == "rtl",
            "textBaseline" => {
                self.state.baseline = match text {
                    "top" => Baseline::Top,
                    "middle" => Baseline::Middle,
                    "bottom" => Baseline::Bottom,
                    "hanging" => Baseline::Hanging,
                    "ideographic" => Baseline::Ideographic,
                    _ => Baseline::Alphabetic,
                };
            }
            _ => {}
        }
    }

    /// Register a gradient (`linear`: x0 y0 x1 y1; `radial`: x0 y0 r0 x1 y1
    /// r1; `conic`: angle x y) and return its id.
    pub fn create_gradient(&mut self, kind: &str, args: &[f64], stops: &[(f64, &str)]) -> usize {
        let arg = |index: usize| {
            args.get(index)
                .copied()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
        };
        let kind = match kind {
            "radial" => GradientKind::Radial([arg(0), arg(1), arg(2), arg(3), arg(4), arg(5)]),
            "conic" => GradientKind::Conic([arg(0), arg(1), arg(2)]),
            _ => GradientKind::Linear([arg(0), arg(1), arg(2), arg(3)]),
        };
        #[allow(clippy::cast_possible_truncation)]
        // Offsets are validated to 0..=1 by the caller.
        let mut stops: Vec<(f32, Color)> = stops
            .iter()
            .filter_map(|(offset, color)| {
                Some((offset.clamp(0.0, 1.0) as f32, parse_color(color)?))
            })
            .collect();
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Bounded: a context keeps at most this many live gradients; older ones
        // are replaced.
        if self.gradients.len() >= 4096 {
            self.gradients.clear();
        }
        self.gradients.push(Gradient { kind, stops });
        self.gradients.len() - 1
    }

    fn device(&self, x: f64, y: f64) -> Point {
        self.state.transform * Point::new(x, y)
    }

    fn line_or_move(&mut self, point: Point) {
        if self.path.elements().is_empty() {
            self.path.move_to(point);
        } else {
            self.path.line_to(point);
        }
    }

    fn user_rect(&self, x: f64, y: f64, w: f64, h: f64) -> BezPath {
        let mut path = BezPath::new();
        path.move_to(self.device(x, y));
        path.line_to(self.device(x + w, y));
        path.line_to(self.device(x + w, y + h));
        path.line_to(self.device(x, y + h));
        path.close_path();
        path
    }

    fn append_arc(
        &mut self,
        center: (f64, f64),
        radii: (f64, f64),
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) {
        let tau = std::f64::consts::TAU;
        let mut sweep = end - start;
        if !ccw && sweep < 0.0 {
            sweep = sweep.rem_euclid(tau);
            if sweep.abs() < f64::EPSILON && (end - start).abs() > f64::EPSILON {
                sweep = tau;
            }
        } else if ccw && sweep > 0.0 {
            sweep = -(-sweep).rem_euclid(tau);
            if sweep.abs() < f64::EPSILON && (end - start).abs() > f64::EPSILON {
                sweep = -tau;
            }
        }
        if (!ccw && end - start >= tau) || (ccw && start - end >= tau) {
            sweep = if ccw { -tau } else { tau };
        }
        let arc = KurboArc::new(center, radii, start, sweep, rotation);
        let (sin, cos) = start.sin_cos();
        let start_point = {
            let local = Point::new(radii.0 * cos, radii.1 * sin);
            let rotated = Affine::rotate(rotation) * local;
            Point::new(center.0 + rotated.x, center.1 + rotated.y)
        };
        self.line_or_move(self.state.transform * start_point);
        for element in arc.append_iter(0.1) {
            self.push_user_element(element);
        }
    }

    fn push_user_element(&mut self, element: PathEl) {
        let t = self.state.transform;
        match element {
            PathEl::MoveTo(p) => self.path.move_to(t * p),
            PathEl::LineTo(p) => self.path.line_to(t * p),
            PathEl::QuadTo(a, b) => self.path.quad_to(t * a, t * b),
            PathEl::CurveTo(a, b, c) => self.path.curve_to(t * a, t * b, t * c),
            PathEl::ClosePath => self.path.close_path(),
        }
    }

    fn current_user_point(&self) -> Option<Point> {
        let last = match self.path.elements().last()? {
            PathEl::MoveTo(p)
            | PathEl::LineTo(p)
            | PathEl::QuadTo(_, p)
            | PathEl::CurveTo(_, _, p) => *p,
            PathEl::ClosePath => return None,
        };
        Some(self.state.transform.inverse() * last)
    }

    fn arc_to(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, radius: f64) {
        let Some(p0) = self.current_user_point() else {
            let point = self.device(x1, y1);
            self.path.move_to(point);
            return;
        };
        let p1 = Point::new(x1, y1);
        let p2 = Point::new(x2, y2);
        let v1 = p0 - p1;
        let v2 = p2 - p1;
        let (l1, l2) = (v1.hypot(), v2.hypot());
        let cross = v1.x.mul_add(v2.y, -(v1.y * v2.x));
        if radius <= 0.0 || l1 == 0.0 || l2 == 0.0 || cross.abs() < 1e-9 {
            self.line_or_move(self.device(x1, y1));
            return;
        }
        let angle = (v1.dot(v2) / (l1 * l2)).clamp(-1.0, 1.0).acos();
        let tangent = radius / (angle / 2.0).tan();
        let t1 = p1 + v1 * (tangent / l1);
        let t2 = p1 + v2 * (tangent / l2);
        let bisector = (v1 / l1 + v2 / l2).normalize();
        let center = p1 + bisector * (radius / (angle / 2.0).sin());
        let a0 = (t1.y - center.y).atan2(t1.x - center.x);
        let a1 = (t2.y - center.y).atan2(t2.x - center.x);
        self.append_arc(
            (center.x, center.y),
            (radius, radius),
            0.0,
            a0,
            a1,
            cross > 0.0,
        );
    }

    fn stroke_style(&self) -> Stroke {
        let scale = self.state.transform.determinant().abs().sqrt().max(1e-6);
        let mut stroke = Stroke::new(self.state.line_width * scale)
            .with_caps(self.state.cap)
            .with_join(self.state.join)
            .with_miter_limit(self.state.miter_limit);
        if !self.state.dash.is_empty() && self.state.dash.iter().any(|d| *d > 0.0) {
            stroke = stroke.with_dashes(
                self.state.dash_offset * scale,
                self.state.dash.iter().map(|d| d * scale),
            );
        }
        stroke
    }

    fn fill_path(&mut self, path: &BezPath, rule: Fill) {
        let paint = self.color_paint(&self.state.fill.clone());
        let transform = self.state.transform;
        let gradient = matches!(self.state.fill, Paint::Gradient(_));
        let Some(scene) = self.scene() else {
            return;
        };
        scene.set_transform(Affine::IDENTITY);
        scene.set_paint(paint);
        scene.set_paint_transform(if gradient {
            transform
        } else {
            Affine::IDENTITY
        });
        scene.set_fill_rule(rule);
        scene.fill_path(path);
    }

    fn stroke_path(&mut self, path: &BezPath) {
        let paint = self.color_paint(&self.state.stroke.clone());
        let transform = self.state.transform;
        let gradient = matches!(self.state.stroke, Paint::Gradient(_));
        let stroke = self.stroke_style();
        let Some(scene) = self.scene() else {
            return;
        };
        scene.set_transform(Affine::IDENTITY);
        scene.set_paint(paint);
        scene.set_paint_transform(if gradient {
            transform
        } else {
            Affine::IDENTITY
        });
        scene.set_stroke(stroke);
        scene.stroke_path(path);
    }

    fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.flush();
        let bounds = self.user_rect(x, y, w, h).bounding_box();
        let width = f64::from(self.size.width);
        let height = f64::from(self.size.height);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to the bitmap before conversion.
        let (x0, y0, x1, y1) = (
            bounds.x0.round().clamp(0.0, width) as usize,
            bounds.y0.round().clamp(0.0, height) as usize,
            bounds.x1.round().clamp(0.0, width) as usize,
            bounds.y1.round().clamp(0.0, height) as usize,
        );
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.size.width as usize * 4;
        let data = self.pixmap.data_as_u8_slice_mut();
        for row in y0..y1 {
            if let Some(span) = data.get_mut(row * stride + x0 * 4..row * stride + x1 * 4) {
                span.fill(0);
            }
        }
        self.revision += 1;
    }

    fn text(&mut self, text: &str, args: &[f64], stroke: bool) {
        let (Some(&x), Some(&y)) = (args.first(), args.get(1)) else {
            return;
        };
        if !finite(&[x, y]) {
            return;
        }
        let size = self.state.font_size;
        let (glyphs, width) = text_metrics::layout(text, size);
        let metrics = text_metrics::measure("", size);
        let squeeze = args
            .get(2)
            .copied()
            .filter(|max| max.is_finite() && *max >= 0.0 && *max < f64::from(width) && width > 0.0)
            .map_or(1.0, |max| max / f64::from(width));
        let drawn = f64::from(width) * squeeze;
        let dx = match self.state.align {
            Align::Left => 0.0,
            Align::Center => -drawn / 2.0,
            Align::Right => -drawn,
        };
        let (ascent, descent) = (f64::from(metrics.ascent), f64::from(metrics.descent));
        let dy = match self.state.baseline {
            Baseline::Alphabetic => 0.0,
            Baseline::Top | Baseline::Hanging => ascent,
            Baseline::Middle => (ascent - descent) / 2.0,
            Baseline::Bottom | Baseline::Ideographic => -descent,
        };
        let transform = self.state.transform
            * Affine::translate((x + dx, y + dy))
            * Affine::scale_non_uniform(squeeze, 1.0);
        let paint = if stroke {
            self.color_paint(&self.state.stroke.clone())
        } else {
            self.color_paint(&self.state.fill.clone())
        };
        let stroke_style = Stroke::new(self.state.line_width).with_join(self.state.join);
        let font = font().clone();
        if self.scene().is_none() {
            return;
        }
        let Self {
            scene, resources, ..
        } = self;
        let Some(scene) = scene.as_mut() else {
            return;
        };
        scene.set_transform(transform);
        scene.set_paint(paint);
        scene.set_paint_transform(Affine::IDENTITY);
        let glyphs = glyphs.into_iter().map(|glyph| Glyph {
            id: glyph.id,
            x: glyph.x,
            y: 0.0,
        });
        if stroke {
            scene.set_stroke(stroke_style);
        }
        let run = scene
            .glyph_run(resources, &font)
            .font_size(size)
            .hint(false);
        // Glyphs the font cannot draw are skipped.
        let _ = if stroke {
            run.stroke_glyphs(glyphs)
        } else {
            run.fill_glyphs(glyphs)
        };
        scene.set_transform(Affine::IDENTITY);
    }

    /// Draw `image` (straight-alpha pixels) from source rectangle `[sx, sy,
    /// sw, sh]` to destination `[dx, dy, dw, dh]` in user space.
    pub fn draw_image(&mut self, image: &RasterImage, rect: [f64; 8]) {
        let [sx, sy, sw, sh, dx, dy, dw, dh] = rect;
        if !finite(&rect) || sw == 0.0 || sh == 0.0 || dw == 0.0 || dh == 0.0 {
            return;
        }
        let (Ok(width), Ok(height)) = (
            u16::try_from(image.size.width),
            u16::try_from(image.size.height),
        ) else {
            return;
        };
        if width == 0
            || height == 0
            || image.rgba.len() != usize::from(width) * usize::from(height) * 4
        {
            return;
        }
        let pixmap = Pixmap::from_parts(
            image.rgba.to_vec(),
            width,
            height,
            PixelMetadata::new(ImageAlphaType::Alpha, true),
        );
        let brush = vello_cpu::Image {
            image: ImageSource::Pixmap(Arc::new(pixmap)),
            sampler: ImageSampler {
                quality: ImageQuality::Medium,
                alpha: self.state.alpha,
                ..ImageSampler::default()
            },
        };
        let paint_transform = self.state.transform
            * Affine::translate((dx, dy))
            * Affine::scale_non_uniform(dw / sw, dh / sh)
            * Affine::translate((-sx, -sy));
        let path = self.user_rect(dx, dy, dw, dh);
        let Some(scene) = self.scene() else {
            return;
        };
        scene.set_transform(Affine::IDENTITY);
        scene.set_paint(brush);
        scene.set_paint_transform(paint_transform);
        scene.set_fill_rule(Fill::NonZero);
        scene.fill_path(&path);
        scene.set_paint_transform(Affine::IDENTITY);
    }

    /// Run a context method with numeric arguments (and text for
    /// `fillText`/`strokeText`). Returns values for methods that answer
    /// (`getTransform`).
    #[allow(clippy::too_many_lines)]
    // One dispatch table over the Canvas 2D methods keeps them reviewable together.
    pub fn call(&mut self, method: &str, args: &[f64], text: Option<&str>) -> Option<Vec<f64>> {
        let arg = |index: usize| args.get(index).copied().unwrap_or(0.0);
        let valid = finite(args);
        match method {
            "save" => {
                self.stack.push(self.state.clone());
                // Bounded nesting.
                if self.stack.len() > 4096 {
                    self.stack.remove(0);
                }
            }
            "restore" => {
                if let Some(state) = self.stack.pop() {
                    self.pop_clips_to(state.clips);
                    self.state = state;
                }
            }
            "reset" => {
                self.pop_clips_to(0);
                self.state = State::default();
                self.stack.clear();
                self.path = BezPath::new();
                self.clear_rect(
                    0.0,
                    0.0,
                    f64::from(self.size.width),
                    f64::from(self.size.height),
                );
            }
            "translate" if valid => self.state.transform *= Affine::translate((arg(0), arg(1))),
            "scale" if valid => self.state.transform *= Affine::scale_non_uniform(arg(0), arg(1)),
            "rotate" if valid => self.state.transform *= Affine::rotate(arg(0)),
            "transform" if valid && args.len() >= 6 => {
                self.state.transform *=
                    Affine::new([arg(0), arg(1), arg(2), arg(3), arg(4), arg(5)]);
            }
            "setTransform" if valid && args.len() >= 6 => {
                self.state.transform =
                    Affine::new([arg(0), arg(1), arg(2), arg(3), arg(4), arg(5)]);
            }
            "resetTransform" => self.state.transform = Affine::IDENTITY,
            "getTransform" => return Some(self.state.transform.as_coeffs().to_vec()),
            "setLineDash" => {
                self.state.dash = args
                    .iter()
                    .copied()
                    .filter(|d| d.is_finite() && *d >= 0.0)
                    .collect();
            }
            "beginPath" => self.path = BezPath::new(),
            "closePath" => {
                if !self.path.elements().is_empty() {
                    self.path.close_path();
                }
            }
            "moveTo" if valid => {
                let point = self.device(arg(0), arg(1));
                self.path.move_to(point);
            }
            "lineTo" if valid => {
                let point = self.device(arg(0), arg(1));
                self.line_or_move(point);
            }
            "quadraticCurveTo" if valid => {
                let (a, b) = (self.device(arg(0), arg(1)), self.device(arg(2), arg(3)));
                if self.path.elements().is_empty() {
                    self.path.move_to(a);
                }
                self.path.quad_to(a, b);
            }
            "bezierCurveTo" if valid => {
                let (a, b, c) = (
                    self.device(arg(0), arg(1)),
                    self.device(arg(2), arg(3)),
                    self.device(arg(4), arg(5)),
                );
                if self.path.elements().is_empty() {
                    self.path.move_to(a);
                }
                self.path.curve_to(a, b, c);
            }
            "rect" if valid => {
                let rect = self.user_rect(arg(0), arg(1), arg(2), arg(3));
                self.path.extend(rect);
            }
            "roundRect" if valid => {
                let (x, y, w, h) = (arg(0), arg(1), arg(2), arg(3));
                let radius = arg(4).max(0.0).min(w.abs() / 2.0).min(h.abs() / 2.0);
                let rect = Rect::new(x, y, x + w, y + h).abs().to_rounded_rect(radius);
                for element in rect.path_elements(0.1) {
                    self.push_user_element(element);
                }
            }
            "arc" if valid && arg(2) >= 0.0 => {
                self.append_arc(
                    (arg(0), arg(1)),
                    (arg(2), arg(2)),
                    0.0,
                    arg(3),
                    arg(4),
                    arg(5) != 0.0,
                );
            }
            "ellipse" if valid && arg(2) >= 0.0 && arg(3) >= 0.0 => {
                self.append_arc(
                    (arg(0), arg(1)),
                    (arg(2), arg(3)),
                    arg(4),
                    arg(5),
                    arg(6),
                    arg(7) != 0.0,
                );
            }
            "arcTo" if valid => self.arc_to(arg(0), arg(1), arg(2), arg(3), arg(4)),
            "fill" => {
                let rule = if (arg(0) - 1.0).abs() < f64::EPSILON {
                    Fill::EvenOdd
                } else {
                    Fill::NonZero
                };
                let path = self.path.clone();
                self.fill_path(&path, rule);
            }
            "stroke" => {
                let path = self.path.clone();
                self.stroke_path(&path);
            }
            "clip" => {
                // Even-odd clips are drawn as non-zero clips.
                let path = self.path.clone();
                if let Some(scene) = self.scene() {
                    scene.set_transform(Affine::IDENTITY);
                    scene.push_clip_layer(&path);
                }
                self.clip_paths.push(path);
                self.state.clips += 1;
            }
            "fillRect" if valid => {
                let path = self.user_rect(arg(0), arg(1), arg(2), arg(3));
                self.fill_path(&path, Fill::NonZero);
            }
            "strokeRect" if valid => {
                let path = self.user_rect(arg(0), arg(1), arg(2), arg(3));
                self.stroke_path(&path);
            }
            "clearRect" if valid => self.clear_rect(arg(0), arg(1), arg(2), arg(3)),
            "fillText" | "strokeText" => {
                if let Some(text) = text {
                    self.text(text, args, method == "strokeText");
                }
            }
            _ => {}
        }
        None
    }

    fn pop_clips_to(&mut self, depth: usize) {
        while self.clip_paths.len() > depth {
            self.clip_paths.pop();
            if let Some(scene) = self.scene.as_mut() {
                scene.pop_layer();
            }
        }
    }

    /// Straight-alpha pixels of a rectangle (outside pixels are transparent).
    pub fn read(&mut self, x: i64, y: i64, width: u32, height: u32) -> Vec<u8> {
        self.flush();
        let mut out = vec![0u8; width as usize * height as usize * 4];
        let source = self.pixmap.data_as_u8_slice();
        let (canvas_w, canvas_h) = (i64::from(self.size.width), i64::from(self.size.height));
        for row in 0..i64::from(height) {
            let sy = y + row;
            if sy < 0 || sy >= canvas_h {
                continue;
            }
            for col in 0..i64::from(width) {
                let sx = x + col;
                if sx < 0 || sx >= canvas_w {
                    continue;
                }
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                // Both indexes are checked non-negative and within the bitmap.
                let (from, to) = (
                    ((sy * canvas_w + sx) * 4) as usize,
                    ((row * i64::from(width) + col) * 4) as usize,
                );
                if let (Some(pixel), Some(target)) =
                    (source.get(from..from + 4), out.get_mut(to..to + 4))
                {
                    target.copy_from_slice(&unpremultiply(pixel));
                }
            }
        }
        out
    }

    /// Write straight-alpha pixels at a position.
    pub fn write(&mut self, data: &[u8], width: u32, height: u32, x: i64, y: i64) {
        self.flush();
        let (canvas_w, canvas_h) = (i64::from(self.size.width), i64::from(self.size.height));
        let target = self.pixmap.data_as_u8_slice_mut();
        for row in 0..i64::from(height) {
            let ty = y + row;
            if ty < 0 || ty >= canvas_h {
                continue;
            }
            for col in 0..i64::from(width) {
                let tx = x + col;
                if tx < 0 || tx >= canvas_w {
                    continue;
                }
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                // Both indexes are checked non-negative and within bounds.
                let (from, to) = (
                    ((row * i64::from(width) + col) * 4) as usize,
                    ((ty * canvas_w + tx) * 4) as usize,
                );
                if let (Some(pixel), Some(out)) =
                    (data.get(from..from + 4), target.get_mut(to..to + 4))
                {
                    let alpha = u16::from(pixel[3]);
                    for channel in 0..3 {
                        out[channel] = u8::try_from(u16::from(pixel[channel]) * alpha / 255)
                            .unwrap_or(u8::MAX);
                    }
                    out[3] = pixel[3];
                }
            }
        }
        self.revision += 1;
    }

    /// The whole bitmap as straight-alpha pixels.
    ///
    /// # Errors
    ///
    /// * The canvas is empty.
    pub fn image(&mut self) -> Result<RasterImage, HtmlError> {
        if self.empty() {
            return Err(HtmlError::new(ErrorKind::Raster, "the canvas is empty"));
        }
        self.flush();
        let mut rgba = self.pixmap.data_as_u8_slice().to_vec();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            *pixel = unpremultiply(pixel);
        }
        Ok(RasterImage {
            size: self.size,
            rgba: rgba.into(),
        })
    }
}

fn unpremultiply(pixel: &[u8]) -> [u8; 4] {
    let alpha = u16::from(pixel[3]);
    if alpha == 0 {
        return [0, 0, 0, 0];
    }
    let channel =
        |value: u8| u8::try_from((u16::from(value) * 255 + alpha / 2) / alpha).unwrap_or(u8::MAX);
    [
        channel(pixel[0]),
        channel(pixel[1]),
        channel(pixel[2]),
        pixel[3],
    ]
}
