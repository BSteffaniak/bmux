//! `CanvasRenderingContext2D` over a premultiplied RGBA8 bitmap.
//!
//! The context holds the drawing state, the current default path, and runs the drawing
//! model: render the source image, filter, shadow, global alpha, then composite through
//! the clipping region.

use std::sync::Arc;

use bmux_raster::path::composite::{premultiply, unpremultiply};
use bmux_raster::path::{
    FillRule as RasterFillRule, LineCap as RasterCap, LineJoin as RasterJoin, Mask,
    Path as RasterPath, Pixmap, Stroke, Transform, rasterize_in, stroke,
};

use crate::color::Rgba;
use crate::composite::{CompositeOp, Layer, composite_layer};
use crate::error::CanvasError;
use crate::filter::{FilterOp, apply_filters, filter_margin, parse_filter, shadow_layer};
use crate::image::{Filter, Image, ImageData, Region, SmoothingQuality};
use crate::matrix::Matrix;
use crate::paint::{CanvasGradient, CanvasPattern, GradientKind, Repetition, Shader, Style};
use crate::path::{Path2D, Radius};
use crate::text::{
    Direction, Font, FontKerning, FontProvider, ProviderHandle, TextAlign, TextBaseline,
    TextLayout, TextMetrics, TextStyle,
};

/// Largest canvas side, in pixels (the rasterizer's bound).
pub const MAX_CANVAS_SIDE: u32 = 8192;

/// Deepest `save()` nesting kept; deeper saves are counted and restored as no-ops.
const MAX_SAVE_DEPTH: usize = 1 << 16;

/// `CanvasFillRule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FillRule {
    /// `nonzero`.
    #[default]
    NonZero,
    /// `evenodd`.
    EvenOdd,
}

impl FillRule {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "nonzero" => Some(Self::NonZero),
            "evenodd" => Some(Self::EvenOdd),
            _ => None,
        }
    }

    const fn raster(self) -> RasterFillRule {
        match self {
            Self::NonZero => RasterFillRule::NonZero,
            Self::EvenOdd => RasterFillRule::EvenOdd,
        }
    }
}

/// `CanvasLineCap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineCap {
    /// `butt`.
    #[default]
    Butt,
    /// `round`.
    Round,
    /// `square`.
    Square,
}

impl LineCap {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "butt" => Some(Self::Butt),
            "round" => Some(Self::Round),
            "square" => Some(Self::Square),
            _ => None,
        }
    }

    /// The IDL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Butt => "butt",
            Self::Round => "round",
            Self::Square => "square",
        }
    }
}

/// `CanvasLineJoin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineJoin {
    /// `round`.
    Round,
    /// `bevel`.
    Bevel,
    /// `miter`.
    #[default]
    Miter,
}

impl LineJoin {
    /// Parse the IDL value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "round" => Some(Self::Round),
            "bevel" => Some(Self::Bevel),
            "miter" => Some(Self::Miter),
            _ => None,
        }
    }

    /// The IDL value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Round => "round",
            Self::Bevel => "bevel",
            Self::Miter => "miter",
        }
    }
}

/// An encoded image (`toBlob`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// MIME type of the encoding.
    pub mime: String,
    /// Encoded bytes.
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct State {
    transform: Matrix,
    fill: Style,
    stroke: Style,
    line_width: f64,
    line_cap: LineCap,
    line_join: LineJoin,
    miter_limit: f64,
    dash: Vec<f64>,
    dash_offset: f64,
    global_alpha: f64,
    composite: CompositeOp,
    smoothing: bool,
    smoothing_quality: SmoothingQuality,
    filter: String,
    filter_ops: Vec<FilterOp>,
    shadow_blur: f64,
    shadow_color: Rgba,
    shadow_offset: (f64, f64),
    font: Font,
    text_align: TextAlign,
    text_baseline: TextBaseline,
    direction: Direction,
    letter_spacing: (f64, String),
    word_spacing: (f64, String),
    font_kerning: FontKerning,
    font_stretch: String,
    font_variant_caps: String,
    text_rendering: String,
    clip: Option<Arc<Mask>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            transform: Matrix::IDENTITY,
            fill: Style::default(),
            stroke: Style::default(),
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_offset: 0.0,
            global_alpha: 1.0,
            composite: CompositeOp::SourceOver,
            smoothing: true,
            smoothing_quality: SmoothingQuality::Low,
            filter: "none".into(),
            filter_ops: Vec::new(),
            shadow_blur: 0.0,
            shadow_color: Rgba::TRANSPARENT,
            shadow_offset: (0.0, 0.0),
            font: Font::default(),
            text_align: TextAlign::Start,
            text_baseline: TextBaseline::Alphabetic,
            direction: Direction::Inherit,
            letter_spacing: (0.0, "0px".into()),
            word_spacing: (0.0, "0px".into()),
            font_kerning: FontKerning::Auto,
            font_stretch: "normal".into(),
            font_variant_caps: "normal".into(),
            text_rendering: "auto".into(),
            clip: None,
        }
    }
}

/// A canvas bitmap with its 2D rendering context.
#[derive(Debug, Clone)]
pub struct Canvas2d {
    surface: Pixmap,
    state: State,
    stack: Vec<State>,
    overflow_saves: usize,
    path: Path2D,
    fonts: ProviderHandle,
    element_rtl: bool,
    revision: u64,
}

fn finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}

const fn clamp_side(side: u32) -> u32 {
    if side > MAX_CANVAS_SIDE { 0 } else { side }
}

impl Canvas2d {
    /// A transparent canvas. Sides beyond [`MAX_CANVAS_SIDE`] produce an empty canvas.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h) = (clamp_side(width), clamp_side(height));
        let (w, h) = if w == 0 || h == 0 { (0, 0) } else { (w, h) };
        Self {
            surface: Pixmap::new(w as usize, h as usize),
            state: State::default(),
            stack: Vec::new(),
            overflow_saves: 0,
            path: Path2D::new(),
            fonts: ProviderHandle::default(),
            element_rtl: false,
            revision: 0,
        }
    }

    /// Increases whenever the bitmap may have changed (for hosts that cache rasterized
    /// output).
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Set the canvas element's own direction, which `direction = "inherit"` (the initial
    /// value) resolves to; `false` (left to right) for canvases outside a document.
    pub const fn set_element_direction(&mut self, rtl: bool) {
        self.element_rtl = rtl;
    }

    /// Use `provider` to resolve fonts (the default is [`crate::BundledFonts`]).
    pub fn set_font_provider(&mut self, provider: Arc<dyn FontProvider>) {
        self.fonts = ProviderHandle(provider);
    }

    /// Bitmap width.
    #[must_use]
    pub fn width(&self) -> u32 {
        u32::try_from(self.surface.width).unwrap_or(0)
    }

    /// Bitmap height.
    #[must_use]
    pub fn height(&self) -> u32 {
        u32::try_from(self.surface.height).unwrap_or(0)
    }

    /// Set the bitmap size (setting `canvas.width` / `height`): clears the bitmap and
    /// resets the context state and path.
    pub fn resize(&mut self, width: u32, height: u32) {
        let provider = self.fonts.clone();
        let rtl = self.element_rtl;
        let revision = self.revision;
        *self = Self::new(width, height);
        self.fonts = provider;
        self.element_rtl = rtl;
        self.revision = revision + 1;
    }

    /// The premultiplied RGBA8 bitmap.
    #[must_use]
    pub const fn surface(&self) -> &Pixmap {
        &self.surface
    }

    /// The straight-alpha colour of one pixel (transparent outside the bitmap).
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        unpremultiply(self.surface.pixel(x as usize, y as usize))
    }

    /// A snapshot of the bitmap as an image (to draw onto canvases or use as a pattern).
    #[must_use]
    pub fn to_image(&self) -> Image {
        Image::from_premultiplied(self.width(), self.height(), self.surface.data.clone())
            .unwrap_or_else(|_| {
                Image::from_premultiplied(0, 0, Vec::new()).unwrap_or_else(|_| unreachable!())
            })
    }

    // ---- state ----

    /// `save()`.
    pub fn save(&mut self) {
        if self.stack.len() >= MAX_SAVE_DEPTH {
            self.overflow_saves += 1;
        } else {
            self.stack.push(self.state.clone());
        }
    }

    /// `restore()`.
    pub fn restore(&mut self) {
        if self.overflow_saves > 0 {
            self.overflow_saves -= 1;
        } else if let Some(state) = self.stack.pop() {
            self.state = state;
        }
    }

    /// `reset()`: clear the bitmap, the path and the state stack.
    pub fn reset(&mut self) {
        self.revision += 1;
        self.surface.data.fill(0);
        self.state = State::default();
        self.stack.clear();
        self.overflow_saves = 0;
        self.path.clear();
    }

    /// `isContextLost()`; a software canvas is never lost.
    #[must_use]
    pub const fn is_context_lost(&self) -> bool {
        false
    }

    // ---- transforms ----

    /// `scale(x, y)`.
    pub fn scale(&mut self, x: f64, y: f64) {
        if finite(&[x, y]) {
            self.state.transform = self.state.transform.multiply(&Matrix::scaling(x, y));
        }
    }

    /// `rotate(angle)`.
    pub fn rotate(&mut self, angle: f64) {
        if angle.is_finite() {
            self.state.transform = self.state.transform.multiply(&Matrix::rotation(angle));
        }
    }

    /// `translate(x, y)`.
    pub fn translate(&mut self, x: f64, y: f64) {
        if finite(&[x, y]) {
            self.state.transform = self.state.transform.multiply(&Matrix::translation(x, y));
        }
    }

    /// `transform(a, b, c, d, e, f)`.
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub fn transform(&mut self, a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) {
        let m = Matrix::new(a, b, c, d, e, f);
        if m.is_finite() {
            self.state.transform = self.state.transform.multiply(&m);
        }
    }

    /// `setTransform(a, b, c, d, e, f)` / `setTransform(matrix)`.
    pub const fn set_transform(&mut self, m: Matrix) {
        if m.is_finite() {
            self.state.transform = m;
        }
    }

    /// `resetTransform()`.
    pub const fn reset_transform(&mut self) {
        self.state.transform = Matrix::IDENTITY;
    }

    /// `getTransform()`.
    #[must_use]
    pub const fn get_transform(&self) -> Matrix {
        self.state.transform
    }

    // ---- compositing and image smoothing ----

    /// `globalAlpha`.
    #[must_use]
    pub const fn global_alpha(&self) -> f64 {
        self.state.global_alpha
    }

    /// Set `globalAlpha` (values outside 0..=1 are ignored).
    pub fn set_global_alpha(&mut self, alpha: f64) {
        if (0.0..=1.0).contains(&alpha) {
            self.state.global_alpha = alpha;
        }
    }

    /// `globalCompositeOperation`.
    #[must_use]
    pub fn global_composite_operation(&self) -> &'static str {
        self.state.composite.as_str()
    }

    /// Set `globalCompositeOperation` (unknown values are ignored).
    pub fn set_global_composite_operation(&mut self, op: &str) {
        if let Some(op) = CompositeOp::parse(op) {
            self.state.composite = op;
        }
    }

    /// `imageSmoothingEnabled`.
    #[must_use]
    pub const fn image_smoothing_enabled(&self) -> bool {
        self.state.smoothing
    }

    /// Set `imageSmoothingEnabled`.
    pub const fn set_image_smoothing_enabled(&mut self, enabled: bool) {
        self.state.smoothing = enabled;
    }

    /// `imageSmoothingQuality`.
    #[must_use]
    pub const fn image_smoothing_quality(&self) -> SmoothingQuality {
        self.state.smoothing_quality
    }

    /// Set `imageSmoothingQuality`.
    pub const fn set_image_smoothing_quality(&mut self, quality: SmoothingQuality) {
        self.state.smoothing_quality = quality;
    }

    /// `filter`.
    #[must_use]
    pub fn filter(&self) -> &str {
        &self.state.filter
    }

    /// Set `filter` (values that do not parse are ignored).
    pub fn set_filter(&mut self, value: &str) {
        if let Some(ops) = parse_filter(value, self.state.font.size) {
            value.clone_into(&mut self.state.filter);
            self.state.filter_ops = ops;
        }
    }

    // ---- shadows ----

    /// `shadowOffsetX`.
    #[must_use]
    pub const fn shadow_offset_x(&self) -> f64 {
        self.state.shadow_offset.0
    }

    /// Set `shadowOffsetX` (non-finite values are ignored).
    pub const fn set_shadow_offset_x(&mut self, x: f64) {
        if x.is_finite() {
            self.state.shadow_offset.0 = x;
        }
    }

    /// `shadowOffsetY`.
    #[must_use]
    pub const fn shadow_offset_y(&self) -> f64 {
        self.state.shadow_offset.1
    }

    /// Set `shadowOffsetY` (non-finite values are ignored).
    pub const fn set_shadow_offset_y(&mut self, y: f64) {
        if y.is_finite() {
            self.state.shadow_offset.1 = y;
        }
    }

    /// `shadowBlur`.
    #[must_use]
    pub const fn shadow_blur(&self) -> f64 {
        self.state.shadow_blur
    }

    /// Set `shadowBlur` (negative or non-finite values are ignored).
    pub fn set_shadow_blur(&mut self, blur: f64) {
        if blur.is_finite() && blur >= 0.0 {
            self.state.shadow_blur = blur;
        }
    }

    /// `shadowColor`, serialized.
    #[must_use]
    pub fn shadow_color(&self) -> String {
        self.state.shadow_color.serialize()
    }

    /// Set `shadowColor` (values that do not parse are ignored).
    pub fn set_shadow_color(&mut self, color: &str) {
        if let Some(c) = Rgba::parse(color) {
            self.state.shadow_color = c;
        }
    }

    // ---- fill and stroke styles ----

    /// `fillStyle`.
    #[must_use]
    pub const fn fill_style(&self) -> &Style {
        &self.state.fill
    }

    /// Set `fillStyle` to a gradient, pattern or colour.
    pub fn set_fill_style(&mut self, style: Style) {
        self.state.fill = style;
    }

    /// Set `fillStyle` from a CSS colour string (ignored when it does not parse).
    pub fn set_fill_color(&mut self, color: &str) {
        if let Some(c) = Rgba::parse(color) {
            self.state.fill = Style::Color(c);
        }
    }

    /// `strokeStyle`.
    #[must_use]
    pub const fn stroke_style(&self) -> &Style {
        &self.state.stroke
    }

    /// Set `strokeStyle`.
    pub fn set_stroke_style(&mut self, style: Style) {
        self.state.stroke = style;
    }

    /// Set `strokeStyle` from a CSS colour string (ignored when it does not parse).
    pub fn set_stroke_color(&mut self, color: &str) {
        if let Some(c) = Rgba::parse(color) {
            self.state.stroke = Style::Color(c);
        }
    }

    /// `createLinearGradient(x0, y0, x1, y1)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Type`] for non-finite arguments.
    pub fn create_linear_gradient(
        &self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    ) -> Result<CanvasGradient, CanvasError> {
        if !finite(&[x0, y0, x1, y1]) {
            return Err(CanvasError::Type);
        }
        Ok(CanvasGradient::new(GradientKind::Linear {
            from: (x0, y0),
            to: (x1, y1),
        }))
    }

    /// `createRadialGradient(x0, y0, r0, x1, y1, r1)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Type`] for non-finite arguments, [`CanvasError::IndexSize`] for a
    /// negative radius.
    pub fn create_radial_gradient(
        &self,
        from: (f64, f64, f64),
        to: (f64, f64, f64),
    ) -> Result<CanvasGradient, CanvasError> {
        let (x0, y0, r0) = from;
        let (x1, y1, r1) = to;
        if !finite(&[x0, y0, r0, x1, y1, r1]) {
            return Err(CanvasError::Type);
        }
        if r0 < 0.0 || r1 < 0.0 {
            return Err(CanvasError::IndexSize);
        }
        Ok(CanvasGradient::new(GradientKind::Radial {
            from: (x0, y0),
            r0,
            to: (x1, y1),
            r1,
        }))
    }

    /// `createConicGradient(startAngle, x, y)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Type`] for non-finite arguments.
    pub fn create_conic_gradient(
        &self,
        angle: f64,
        x: f64,
        y: f64,
    ) -> Result<CanvasGradient, CanvasError> {
        if !finite(&[angle, x, y]) {
            return Err(CanvasError::Type);
        }
        Ok(CanvasGradient::new(GradientKind::Conic {
            angle,
            center: (x, y),
        }))
    }

    /// `createPattern(image, repetition)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Syntax`] for an unknown repetition, [`CanvasError::InvalidState`] for
    /// an empty image.
    pub fn create_pattern(
        &self,
        image: &Image,
        repetition: &str,
    ) -> Result<CanvasPattern, CanvasError> {
        let repetition = Repetition::parse(repetition)?;
        CanvasPattern::new(image.clone(), repetition)
    }

    // ---- line styles ----

    /// `lineWidth`.
    #[must_use]
    pub const fn line_width(&self) -> f64 {
        self.state.line_width
    }

    /// Set `lineWidth` (zero, negative and non-finite values are ignored).
    pub fn set_line_width(&mut self, width: f64) {
        if width.is_finite() && width > 0.0 {
            self.state.line_width = width;
        }
    }

    /// `lineCap`.
    #[must_use]
    pub const fn line_cap(&self) -> LineCap {
        self.state.line_cap
    }

    /// Set `lineCap`.
    pub const fn set_line_cap(&mut self, cap: LineCap) {
        self.state.line_cap = cap;
    }

    /// `lineJoin`.
    #[must_use]
    pub const fn line_join(&self) -> LineJoin {
        self.state.line_join
    }

    /// Set `lineJoin`.
    pub const fn set_line_join(&mut self, join: LineJoin) {
        self.state.line_join = join;
    }

    /// `miterLimit`.
    #[must_use]
    pub const fn miter_limit(&self) -> f64 {
        self.state.miter_limit
    }

    /// Set `miterLimit` (zero, negative and non-finite values are ignored).
    pub fn set_miter_limit(&mut self, limit: f64) {
        if limit.is_finite() && limit > 0.0 {
            self.state.miter_limit = limit;
        }
    }

    /// `setLineDash(segments)`: ignored when any value is negative or non-finite; odd lists
    /// are repeated.
    pub fn set_line_dash(&mut self, segments: &[f64]) {
        if segments.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return;
        }
        let mut dash = segments.to_vec();
        if dash.len() % 2 == 1 {
            dash.extend_from_slice(segments);
        }
        self.state.dash = dash;
    }

    /// `getLineDash()`.
    #[must_use]
    pub fn line_dash(&self) -> &[f64] {
        &self.state.dash
    }

    /// `lineDashOffset`.
    #[must_use]
    pub const fn line_dash_offset(&self) -> f64 {
        self.state.dash_offset
    }

    /// Set `lineDashOffset` (non-finite values are ignored).
    pub const fn set_line_dash_offset(&mut self, offset: f64) {
        if offset.is_finite() {
            self.state.dash_offset = offset;
        }
    }

    // ---- text styles ----

    /// `font`, serialized.
    #[must_use]
    pub fn font(&self) -> String {
        self.state.font.serialize()
    }

    /// The parsed font.
    #[must_use]
    pub const fn font_value(&self) -> &Font {
        &self.state.font
    }

    /// Set `font` from a CSS font shorthand (ignored when it does not parse).
    pub fn set_font(&mut self, value: &str) {
        if let Some(font) = Font::parse(value) {
            self.state.font = font;
            self.state.font_stretch = "normal".into();
            self.state.font_variant_caps = if self.state.font.small_caps {
                "small-caps".into()
            } else {
                "normal".into()
            };
        }
    }

    /// `textAlign`.
    #[must_use]
    pub const fn text_align(&self) -> TextAlign {
        self.state.text_align
    }

    /// Set `textAlign`.
    pub const fn set_text_align(&mut self, align: TextAlign) {
        self.state.text_align = align;
    }

    /// `textBaseline`.
    #[must_use]
    pub const fn text_baseline(&self) -> TextBaseline {
        self.state.text_baseline
    }

    /// Set `textBaseline`.
    pub const fn set_text_baseline(&mut self, baseline: TextBaseline) {
        self.state.text_baseline = baseline;
    }

    /// `direction`.
    #[must_use]
    pub const fn direction(&self) -> Direction {
        self.state.direction
    }

    /// Set `direction`.
    pub const fn set_direction(&mut self, direction: Direction) {
        self.state.direction = direction;
    }

    /// `letterSpacing`.
    #[must_use]
    pub fn letter_spacing(&self) -> &str {
        &self.state.letter_spacing.1
    }

    /// Set `letterSpacing` from a CSS `<length>` (ignored when it does not parse).
    pub fn set_letter_spacing(&mut self, value: &str) {
        if let Some(px) = self.spacing(value) {
            self.state.letter_spacing = (px, value.trim().to_ascii_lowercase());
        }
    }

    /// `wordSpacing`.
    #[must_use]
    pub fn word_spacing(&self) -> &str {
        &self.state.word_spacing.1
    }

    /// Set `wordSpacing` from a CSS `<length>` (ignored when it does not parse).
    pub fn set_word_spacing(&mut self, value: &str) {
        if let Some(px) = self.spacing(value) {
            self.state.word_spacing = (px, value.trim().to_ascii_lowercase());
        }
    }

    fn spacing(&self, value: &str) -> Option<f64> {
        let ops = parse_filter(&format!("blur({})", value.trim()), self.state.font.size)?;
        if let [FilterOp::Blur(px)] = ops.as_slice() {
            return Some(*px);
        }
        // Negative lengths: parse the absolute value.
        let trimmed = value.trim().strip_prefix('-')?;
        match parse_filter(&format!("blur({trimmed})"), self.state.font.size)?.as_slice() {
            [FilterOp::Blur(px)] => Some(-px),
            _ => None,
        }
    }

    /// `fontKerning`.
    #[must_use]
    pub const fn font_kerning(&self) -> FontKerning {
        self.state.font_kerning
    }

    /// Set `fontKerning`.
    pub const fn set_font_kerning(&mut self, kerning: FontKerning) {
        self.state.font_kerning = kerning;
    }

    /// `fontStretch`.
    #[must_use]
    pub fn font_stretch(&self) -> &str {
        &self.state.font_stretch
    }

    /// Set `fontStretch` (a CSS font-stretch keyword).
    pub fn set_font_stretch(&mut self, value: &str) {
        let percent = match value {
            "ultra-condensed" => 50.0,
            "extra-condensed" => 62.5,
            "condensed" => 75.0,
            "semi-condensed" => 87.5,
            "normal" => 100.0,
            "semi-expanded" => 112.5,
            "expanded" => 125.0,
            "extra-expanded" => 150.0,
            "ultra-expanded" => 200.0,
            _ => return,
        };
        self.state.font.stretch = percent;
        value.clone_into(&mut self.state.font_stretch);
    }

    /// `fontVariantCaps`.
    #[must_use]
    pub fn font_variant_caps(&self) -> &str {
        &self.state.font_variant_caps
    }

    /// Set `fontVariantCaps`.
    pub fn set_font_variant_caps(&mut self, value: &str) {
        if matches!(
            value,
            "normal"
                | "small-caps"
                | "all-small-caps"
                | "petite-caps"
                | "all-petite-caps"
                | "unicase"
                | "titling-caps"
        ) {
            self.state.font.small_caps = value == "small-caps";
            value.clone_into(&mut self.state.font_variant_caps);
        }
    }

    /// `textRendering`.
    #[must_use]
    pub fn text_rendering(&self) -> &str {
        &self.state.text_rendering
    }

    /// Set `textRendering`.
    pub fn set_text_rendering(&mut self, value: &str) {
        if matches!(
            value,
            "auto" | "optimizeSpeed" | "optimizeLegibility" | "geometricPrecision"
        ) {
            value.clone_into(&mut self.state.text_rendering);
        }
    }

    // ---- the current default path ----

    /// `beginPath()`.
    pub fn begin_path(&mut self) {
        self.path.clear();
    }

    /// `closePath()`.
    pub fn close_path(&mut self) {
        self.path.close_path();
    }

    /// `moveTo(x, y)`.
    pub fn move_to(&mut self, x: f64, y: f64) {
        self.path.move_to_with(&self.state.transform, x, y);
    }

    /// `lineTo(x, y)`.
    pub fn line_to(&mut self, x: f64, y: f64) {
        self.path.line_to_with(&self.state.transform, x, y);
    }

    /// `quadraticCurveTo(cpx, cpy, x, y)`.
    pub fn quadratic_curve_to(&mut self, cx: f64, cy: f64, x: f64, y: f64) {
        self.path
            .quadratic_curve_to_with(&self.state.transform, cx, cy, x, y);
    }

    /// `bezierCurveTo(cp1x, cp1y, cp2x, cp2y, x, y)`.
    pub fn bezier_curve_to(&mut self, c1x: f64, c1y: f64, c2x: f64, c2y: f64, x: f64, y: f64) {
        self.path
            .bezier_curve_to_with(&self.state.transform, [c1x, c1y, c2x, c2y, x, y]);
    }

    /// `arcTo(x1, y1, x2, y2, radius)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a negative radius.
    pub fn arc_to(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        radius: f64,
    ) -> Result<(), CanvasError> {
        self.path
            .arc_to_with(&self.state.transform, (x1, y1), (x2, y2), radius)
    }

    /// `rect(x, y, w, h)`.
    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        self.path.rect_with(&self.state.transform, x, y, w, h);
    }

    /// `roundRect(x, y, w, h, radii)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::Range`] for an invalid radii list.
    pub fn round_rect(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        radii: &[Radius],
    ) -> Result<(), CanvasError> {
        self.path
            .round_rect_with(&self.state.transform, [x, y, w, h], radii)
    }

    /// `arc(x, y, radius, startAngle, endAngle, counterclockwise)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a negative radius.
    pub fn arc(
        &mut self,
        x: f64,
        y: f64,
        radius: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), CanvasError> {
        self.path.ellipse_with(
            &self.state.transform,
            (x, y),
            (radius, radius),
            0.0,
            start,
            end,
            ccw,
        )
    }

    /// `ellipse(x, y, radiusX, radiusY, rotation, startAngle, endAngle, counterclockwise)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a negative radius.
    #[allow(clippy::too_many_arguments)] // Mirrors the Web IDL signature.
    pub fn ellipse(
        &mut self,
        x: f64,
        y: f64,
        rx: f64,
        ry: f64,
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), CanvasError> {
        self.path.ellipse_with(
            &self.state.transform,
            (x, y),
            (rx, ry),
            rotation,
            start,
            end,
            ccw,
        )
    }

    /// The current default path (in device space).
    #[must_use]
    pub const fn current_path(&self) -> &Path2D {
        &self.path
    }

    // ---- drawing ----

    const fn filter_quality(&self) -> Filter {
        Filter::for_smoothing(self.state.smoothing, self.state.smoothing_quality)
    }

    fn shadows_drawn(&self) -> bool {
        self.state.shadow_color.a > 0
            && (self.state.shadow_blur > 0.0
                || self.state.shadow_offset.0 != 0.0
                || self.state.shadow_offset.1 != 0.0)
    }

    /// The device rectangle a source image is rasterized within: the bitmap, grown by the
    /// distance shadows and filters can move content into view.
    #[allow(clippy::cast_possible_truncation)] // Bounded by MAX_CANVAS_SIDE.
    fn raster_bounds(&self) -> [i32; 4] {
        let mut margin = filter_margin(&self.state.filter_ops);
        if self.shadows_drawn() {
            let (ox, oy) = self.state.shadow_offset;
            margin += self.state.shadow_blur.mul_add(1.5, ox.abs().max(oy.abs())) + 2.0;
        }
        let (w, h) = (self.surface.width, self.surface.height);
        let limit = f64::from(
            u32::try_from(bmux_raster::path::fill::MAX_SIDE.saturating_sub(w.max(h)) / 2)
                .unwrap_or(0),
        );
        let m = margin.ceil().clamp(0.0, limit) as i32;
        let (w, h) = (i32::try_from(w).unwrap_or(0), i32::try_from(h).unwrap_or(0));
        [-m, -m, w + m, h + m]
    }

    /// Paint `path` (device space) with `shader` and run the drawing model.
    fn paint_device_path(&mut self, path: &RasterPath, rule: RasterFillRule, shader: &Shader<'_>) {
        if self.surface.width == 0 || shader.is_none() && !self.state.composite.is_unbounded() {
            return;
        }
        let mask = rasterize_in(path, &Transform::IDENTITY, rule, Some(self.raster_bounds()));
        let mut layer = Layer::new(mask.left, mask.top, mask.width, mask.height);
        for my in 0..mask.height {
            for mx in 0..mask.width {
                let cov = mask.data[my * mask.width + mx];
                if cov == 0 {
                    continue;
                }
                let x = f64::from(mask.left) + f64::from(u32::try_from(mx).unwrap_or(0)) + 0.5;
                let y = f64::from(mask.top) + f64::from(u32::try_from(my).unwrap_or(0)) + 0.5;
                let c = shader.at(x, y);
                let k = f32::from(cov) / 255.0;
                layer.data[my * mask.width + mx] = c.map(|v| v * k);
            }
        }
        self.render(layer);
    }

    /// The drawing model, steps 2-6: filter, shadow, global alpha, composite.
    #[allow(clippy::cast_possible_truncation)] // Alpha and blur are small.
    fn render(&mut self, layer: Layer) {
        let mut layer = if self.state.filter_ops.is_empty() {
            layer
        } else {
            apply_filters(layer, &self.state.filter_ops)
        };
        self.revision += 1;
        let alpha = self.state.global_alpha as f32;
        let op = self.state.composite;
        let clip = self.state.clip.clone();
        if self.shadows_drawn() {
            let mut shadow = shadow_layer(
                &layer,
                self.state.shadow_color,
                self.state.shadow_offset,
                (self.state.shadow_blur / 2.0) as f32,
            );
            shadow.scale_alpha(alpha);
            composite_layer(&mut self.surface, &shadow, op, clip.as_deref());
        }
        layer.scale_alpha(alpha);
        composite_layer(&mut self.surface, &layer, op, clip.as_deref());
    }

    fn fill_device(&mut self, path: &Path2D, rule: FillRule) {
        let style = self.state.fill.clone();
        let ctm = self.state.transform;
        let shader = Shader::new(&style, &ctm, self.filter_quality());
        self.paint_device_path(&path.to_raster(&Matrix::IDENTITY), rule.raster(), &shader);
    }

    /// The stroke outline of `user` (a user-space path), mapped to device space.
    fn stroke_outline(&self, user: &Path2D) -> Option<RasterPath> {
        let ctm = self.state.transform;
        let scale = ctm.max_scale();
        if !(scale > 0.0 && scale.is_finite()) {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)] // Stroke geometry is rasterized in f32.
        let style = Stroke {
            width: self.state.line_width as f32,
            join: match self.state.line_join {
                LineJoin::Round => RasterJoin::Round,
                LineJoin::Bevel => RasterJoin::Bevel,
                LineJoin::Miter => RasterJoin::Miter,
            },
            cap: match self.state.line_cap {
                LineCap::Butt => RasterCap::Butt,
                LineCap::Round => RasterCap::Round,
                LineCap::Square => RasterCap::Square,
            },
            miter_limit: self.state.miter_limit as f32,
            dashes: self.state.dash.iter().map(|d| *d as f32).collect(),
            dash_offset: self.state.dash_offset as f32,
        };
        let pruned = prune_degenerate(&user.to_raster(&Matrix::IDENTITY));
        #[allow(clippy::cast_possible_truncation)]
        let tolerance = (0.1 / scale) as f32;
        let outline = stroke(&pruned, &style, tolerance);
        Some(outline.transformed(&ctm.to_transform()))
    }

    fn stroke_user(&mut self, user: &Path2D) {
        let Some(outline) = self.stroke_outline(user) else {
            return;
        };
        let style = self.state.stroke.clone();
        let ctm = self.state.transform;
        let shader = Shader::new(&style, &ctm, self.filter_quality());
        self.paint_device_path(&outline, RasterFillRule::NonZero, &shader);
    }

    /// `fill(fillRule)` on the current default path.
    pub fn fill(&mut self, rule: FillRule) {
        let path = self.path.clone();
        self.fill_device(&path, rule);
    }

    /// `fill(path, fillRule)`.
    pub fn fill_path(&mut self, path: &Path2D, rule: FillRule) {
        let device = path.transformed(&self.state.transform);
        self.fill_device(&device, rule);
    }

    /// `stroke()` on the current default path.
    pub fn stroke(&mut self) {
        let Some(inverse) = self.state.transform.invert() else {
            return;
        };
        let user = self.path.transformed(&inverse);
        self.stroke_user(&user);
    }

    /// `stroke(path)`.
    pub fn stroke_path(&mut self, path: &Path2D) {
        self.stroke_user(path);
    }

    fn clip_device(&mut self, path: &Path2D, rule: FillRule) {
        let (w, h) = (self.surface.width, self.surface.height);
        let bounds = [
            0,
            0,
            i32::try_from(w).unwrap_or(0),
            i32::try_from(h).unwrap_or(0),
        ];
        let mask = rasterize_in(
            &path.to_raster(&Matrix::IDENTITY),
            &Transform::IDENTITY,
            rule.raster(),
            Some(bounds),
        );
        let mut full = vec![0u8; w * h];
        for my in 0..mask.height {
            for mx in 0..mask.width {
                let x = i64::from(mask.left) + i64::try_from(mx).unwrap_or(0);
                let y = i64::from(mask.top) + i64::try_from(my).unwrap_or(0);
                if let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y))
                    && x < w
                    && y < h
                {
                    full[y * w + x] = mask.data[my * mask.width + mx];
                }
            }
        }
        if let Some(old) = &self.state.clip {
            for (v, o) in full.iter_mut().zip(old.data.iter()) {
                *v = u8::try_from((u16::from(*v) * u16::from(*o) + 127) / 255).unwrap_or(255);
            }
        }
        self.state.clip = Some(Arc::new(Mask {
            width: w,
            height: h,
            left: 0,
            top: 0,
            data: full,
        }));
    }

    /// `clip(fillRule)` with the current default path.
    pub fn clip(&mut self, rule: FillRule) {
        let path = self.path.clone();
        self.clip_device(&path, rule);
    }

    /// `clip(path, fillRule)`.
    pub fn clip_path(&mut self, path: &Path2D, rule: FillRule) {
        let device = path.transformed(&self.state.transform);
        self.clip_device(&device, rule);
    }

    /// `isPointInPath(x, y, fillRule)` for the current default path (`x`, `y` in canvas
    /// pixels, unaffected by the transform).
    #[must_use]
    pub fn is_point_in_path(&self, x: f64, y: f64, rule: FillRule) -> bool {
        finite(&[x, y]) && point_in_path(&self.path.to_raster(&Matrix::IDENTITY), x, y, rule)
    }

    /// `isPointInPath(path, x, y, fillRule)`.
    #[must_use]
    pub fn is_point_in_path2d(&self, path: &Path2D, x: f64, y: f64, rule: FillRule) -> bool {
        finite(&[x, y]) && point_in_path(&path.to_raster(&self.state.transform), x, y, rule)
    }

    /// `isPointInStroke(x, y)` for the current default path.
    #[must_use]
    pub fn is_point_in_stroke(&self, x: f64, y: f64) -> bool {
        if !finite(&[x, y]) {
            return false;
        }
        let Some(inverse) = self.state.transform.invert() else {
            return false;
        };
        let user = self.path.transformed(&inverse);
        self.stroke_outline(&user)
            .is_some_and(|o| point_in_path(&o, x, y, FillRule::NonZero))
    }

    /// `isPointInStroke(path, x, y)`.
    #[must_use]
    pub fn is_point_in_stroke_path(&self, path: &Path2D, x: f64, y: f64) -> bool {
        finite(&[x, y])
            && self
                .stroke_outline(path)
                .is_some_and(|o| point_in_path(&o, x, y, FillRule::NonZero))
    }

    // ---- rectangles ----

    fn rect_path(&self, x: f64, y: f64, w: f64, h: f64) -> Path2D {
        let mut path = Path2D::new();
        path.rect_with(&self.state.transform, x, y, w, h);
        path
    }

    /// `fillRect(x, y, w, h)`.
    pub fn fill_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) || w == 0.0 || h == 0.0 {
            return;
        }
        let path = self.rect_path(x, y, w, h);
        self.fill_device(&path, FillRule::NonZero);
    }

    /// `strokeRect(x, y, w, h)`.
    pub fn stroke_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) || (w == 0.0 && h == 0.0) {
            return;
        }
        // With one zero side the closed rectangle collapses to a there-and-back line: joins
        // at both ends and no caps, as browsers draw it.
        let mut path = Path2D::new();
        path.rect(x, y, w, h);
        self.stroke_user(&path);
    }

    /// `clearRect(x, y, w, h)`: transparent black within the clipping region, ignoring
    /// shadows, alpha and compositing.
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) || w == 0.0 || h == 0.0 || self.surface.width == 0 {
            return;
        }
        let path = self.rect_path(x, y, w, h).to_raster(&Matrix::IDENTITY);
        let (sw, sh) = (self.surface.width, self.surface.height);
        let bounds = [
            0,
            0,
            i32::try_from(sw).unwrap_or(0),
            i32::try_from(sh).unwrap_or(0),
        ];
        let mask = rasterize_in(
            &path,
            &Transform::IDENTITY,
            RasterFillRule::NonZero,
            Some(bounds),
        );
        let clip = self.state.clip.clone();
        self.revision += 1;
        for my in 0..mask.height {
            for mx in 0..mask.width {
                let (Ok(px), Ok(py)) = (
                    usize::try_from(i64::from(mask.left) + i64::try_from(mx).unwrap_or(0)),
                    usize::try_from(i64::from(mask.top) + i64::try_from(my).unwrap_or(0)),
                ) else {
                    continue;
                };
                if px >= sw || py >= sh {
                    continue;
                }
                let mut cov = u16::from(mask.data[my * mask.width + mx]);
                if let Some(c) = &clip {
                    cov = (cov * u16::from(c.data[py * sw + px]) + 127) / 255;
                }
                if cov == 0 {
                    continue;
                }
                let i = (py * sw + px) * 4;
                for k in 0..4 {
                    let v = u16::from(self.surface.data[i + k]);
                    self.surface.data[i + k] =
                        u8::try_from((v * (255 - cov) + 127) / 255).unwrap_or(0);
                }
            }
        }
    }

    // ---- text ----

    const fn text_style(&self) -> TextStyle {
        TextStyle {
            align: self.state.text_align,
            baseline: self.state.text_baseline,
            direction: match self.state.direction {
                Direction::Inherit if self.element_rtl => Direction::Rtl,
                Direction::Inherit => Direction::Ltr,
                other => other,
            },
            letter_spacing: self.state.letter_spacing.0,
            word_spacing: self.state.word_spacing.0,
            kerning: self.state.font_kerning,
        }
    }

    /// The text-space to user-space matrix and layout for drawing `text` at (`x`, `y`).
    fn text_placement(
        &self,
        text: &str,
        x: f64,
        y: f64,
        max_width: Option<f64>,
    ) -> Option<(TextLayout, Matrix)> {
        if !finite(&[x, y]) {
            return None;
        }
        if let Some(max) = max_width
            && (max.is_nan() || max <= 0.0)
        {
            return None;
        }
        let style = self.text_style();
        let layout = TextLayout::new(text, &self.state.font, &style, self.fonts.0.as_ref());
        let width = layout.width;
        let squeeze = match max_width {
            Some(max) if max.is_finite() && width > max && width > 0.0 => max / width,
            _ => 1.0,
        };
        let dx = TextLayout::align_shift(&style, width * squeeze);
        let dy = layout.baseline_shift(style.baseline);
        let m = Matrix::new(squeeze, 0.0, 0.0, 1.0, x + dx, y + dy);
        Some((layout, m))
    }

    /// `fillText(text, x, y, maxWidth?)`.
    pub fn fill_text(&mut self, text: &str, x: f64, y: f64, max_width: Option<f64>) {
        let Some((layout, m)) = self.text_placement(text, x, y, max_width) else {
            return;
        };
        let device = layout.outline(&self.state.transform.multiply(&m));
        self.fill_device(&device, FillRule::NonZero);
    }

    /// `strokeText(text, x, y, maxWidth?)`.
    pub fn stroke_text(&mut self, text: &str, x: f64, y: f64, max_width: Option<f64>) {
        let Some((layout, m)) = self.text_placement(text, x, y, max_width) else {
            return;
        };
        let user = layout.outline(&m);
        self.stroke_user(&user);
    }

    /// `measureText(text)`.
    #[must_use]
    pub fn measure_text(&self, text: &str) -> TextMetrics {
        let style = self.text_style();
        TextLayout::new(text, &self.state.font, &style, self.fonts.0.as_ref()).metrics(&style)
    }

    // ---- images ----

    /// `drawImage(image, dx, dy)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::InvalidState`] for an empty image.
    pub fn draw_image(&mut self, image: &Image, dx: f64, dy: f64) -> Result<(), CanvasError> {
        let (w, h) = (f64::from(image.width()), f64::from(image.height()));
        self.draw_image_rect(image, [0.0, 0.0, w, h], [dx, dy, w, h])
    }

    /// `drawImage(image, dx, dy, dw, dh)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::InvalidState`] for an empty image.
    pub fn draw_image_scaled(
        &mut self,
        image: &Image,
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
    ) -> Result<(), CanvasError> {
        let (w, h) = (f64::from(image.width()), f64::from(image.height()));
        self.draw_image_rect(image, [0.0, 0.0, w, h], [dx, dy, dw, dh])
    }

    /// `drawImage(image, sx, sy, sw, sh, dx, dy, dw, dh)`.
    ///
    /// # Errors
    ///
    /// [`CanvasError::InvalidState`] for an empty image.
    pub fn draw_image_rect(
        &mut self,
        image: &Image,
        source: [f64; 4],
        dest: [f64; 4],
    ) -> Result<(), CanvasError> {
        if image.is_empty() {
            return Err(CanvasError::InvalidState);
        }
        if !finite(&source) || !finite(&dest) {
            return Ok(());
        }
        let [mut sx, mut sy, mut sw, mut sh] = source;
        let [mut dx, mut dy, mut dw, mut dh] = dest;
        // Normalize negative sizes.
        if sw < 0.0 {
            sx += sw;
            sw = -sw;
        }
        if sh < 0.0 {
            sy += sh;
            sh = -sh;
        }
        if dw < 0.0 {
            dx += dw;
            dw = -dw;
        }
        if dh < 0.0 {
            dy += dh;
            dh = -dh;
        }
        if sw == 0.0 || sh == 0.0 || dw == 0.0 || dh == 0.0 {
            return Ok(());
        }
        // Clip the source rectangle to the image, shrinking the destination alike.
        let (iw, ih) = (f64::from(image.width()), f64::from(image.height()));
        let (kx, ky) = (dw / sw, dh / sh);
        if sx < 0.0 {
            dx = f64::mul_add(sx, -kx, dx);
            dw = f64::mul_add(sx, kx, dw);
            sw += sx;
            sx = 0.0;
        }
        if sy < 0.0 {
            dy = f64::mul_add(sy, -ky, dy);
            dh = f64::mul_add(sy, ky, dh);
            sh += sy;
            sy = 0.0;
        }
        if sx + sw > iw {
            let cut = sx + sw - iw;
            sw -= cut;
            dw = f64::mul_add(cut, -kx, dw);
        }
        if sy + sh > ih {
            let cut = sy + sh - ih;
            sh -= cut;
            dh = f64::mul_add(cut, -ky, dh);
        }
        if sw <= 0.0 || sh <= 0.0 || dw <= 0.0 || dh <= 0.0 {
            return Ok(());
        }
        let ctm = self.state.transform;
        let mut image_to_device = ctm
            .multiply(&Matrix::translation(dx, dy))
            .multiply(&Matrix::scaling(dw / sw, dh / sh))
            .multiply(&Matrix::translation(-sx, -sy));
        let mut source_image = image.clone();
        let (mut rx0, mut ry0, mut rx1, mut ry1) = (sx, sy, sx + sw, sy + sh);
        // Minification: box prefilter at medium / high quality.
        if self.state.smoothing && self.state.smoothing_quality != SmoothingQuality::Low {
            let mut scale = (kx.min(ky)) * ctm.mean_scale();
            while scale < 0.5 && source_image.width() > 1 && source_image.height() > 1 {
                source_image = source_image.halved();
                image_to_device = image_to_device.multiply(&Matrix::scaling(2.0, 2.0));
                rx0 /= 2.0;
                ry0 /= 2.0;
                rx1 /= 2.0;
                ry1 /= 2.0;
                scale *= 2.0;
            }
        }
        let Some(inverse) = image_to_device.invert() else {
            return Ok(());
        };
        #[allow(clippy::cast_possible_truncation)] // Bounded by the image size.
        let region = Region {
            x0: rx0.floor() as i64,
            y0: ry0.floor() as i64,
            x1: (rx1.ceil() as i64).min(i64::from(source_image.width())),
            y1: (ry1.ceil() as i64).min(i64::from(source_image.height())),
        };
        let shader = Shader::Image {
            image: source_image,
            inverse,
            filter: self.filter_quality(),
            region,
        };
        let path = self.rect_path(dx, dy, dw, dh);
        self.paint_device_path(
            &path.to_raster(&Matrix::IDENTITY),
            RasterFillRule::NonZero,
            &shader,
        );
        Ok(())
    }

    // ---- pixel manipulation ----

    /// `createImageData(sw, sh)` (negative sizes use their magnitude).
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a zero dimension.
    pub fn create_image_data(&self, width: i64, height: i64) -> Result<ImageData, CanvasError> {
        let w = u32::try_from(width.unsigned_abs()).map_err(|_| CanvasError::Range)?;
        let h = u32::try_from(height.unsigned_abs()).map_err(|_| CanvasError::Range)?;
        ImageData::new(w, h)
    }

    /// `getImageData(sx, sy, sw, sh)`: unpremultiplied pixels; outside the bitmap is
    /// transparent black.
    ///
    /// # Errors
    ///
    /// [`CanvasError::IndexSize`] for a zero dimension, [`CanvasError::Range`] when too
    /// large.
    pub fn get_image_data(
        &self,
        sx: i64,
        sy: i64,
        sw: i64,
        sh: i64,
    ) -> Result<ImageData, CanvasError> {
        if sw == 0 || sh == 0 {
            return Err(CanvasError::IndexSize);
        }
        let (sx, sw) = if sw < 0 { (sx + sw, -sw) } else { (sx, sw) };
        let (sy, sh) = if sh < 0 { (sy + sh, -sh) } else { (sy, sh) };
        let w = u32::try_from(sw).map_err(|_| CanvasError::Range)?;
        let h = u32::try_from(sh).map_err(|_| CanvasError::Range)?;
        let mut data = ImageData::new(w, h)?;
        let (cw, ch) = (
            i64::try_from(self.surface.width).unwrap_or(0),
            i64::try_from(self.surface.height).unwrap_or(0),
        );
        let out = data.data_mut();
        let row_len = usize::try_from(w).unwrap_or(0) * 4;
        for row in 0..i64::from(h) {
            let y = sy + row;
            if y < 0 || y >= ch {
                continue;
            }
            let x0 = sx.max(0);
            let x1 = (sx + i64::from(w)).min(cw);
            for x in x0..x1 {
                // Both checked within the bitmap and the output.
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                let (src, dst) = (
                    ((y * cw + x) * 4) as usize,
                    (row as usize) * row_len + ((x - sx) as usize) * 4,
                );
                let p = [
                    self.surface.data[src],
                    self.surface.data[src + 1],
                    self.surface.data[src + 2],
                    self.surface.data[src + 3],
                ];
                out[dst..dst + 4].copy_from_slice(&unpremultiply(p));
            }
        }
        Ok(data)
    }

    /// `putImageData(imagedata, dx, dy)`.
    pub fn put_image_data(&mut self, data: &ImageData, dx: i64, dy: i64) {
        self.put_image_data_dirty(
            data,
            dx,
            dy,
            [0, 0, i64::from(data.width()), i64::from(data.height())],
        );
    }

    /// `putImageData(imagedata, dx, dy, dirtyX, dirtyY, dirtyWidth, dirtyHeight)`: writes
    /// premultiplied pixels directly, ignoring the transform, alpha, shadows, compositing and
    /// clipping.
    #[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
    pub fn put_image_data_dirty(&mut self, data: &ImageData, dx: i64, dy: i64, dirty: [i64; 4]) {
        let [mut x, mut y, mut w, mut h] = dirty;
        if w < 0 {
            x += w;
            w = -w;
        }
        if h < 0 {
            y += h;
            h = -h;
        }
        if x < 0 {
            w += x;
            x = 0;
        }
        if y < 0 {
            h += y;
            y = 0;
        }
        let (iw, ih) = (i64::from(data.width()), i64::from(data.height()));
        if x + w > iw {
            w = iw - x;
        }
        if y + h > ih {
            h = ih - y;
        }
        if w <= 0 || h <= 0 {
            return;
        }
        let (cw, ch) = (
            i64::try_from(self.surface.width).unwrap_or(0),
            i64::try_from(self.surface.height).unwrap_or(0),
        );
        let src = data.data();
        self.revision += 1;
        for row in y..y + h {
            let ty = dy + row;
            if ty < 0 || ty >= ch {
                continue;
            }
            for col in x..x + w {
                let tx = dx + col;
                if tx < 0 || tx >= cw {
                    continue;
                }
                // Checked within both bitmaps.
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                let (from, to) = (
                    ((row * iw + col) * 4) as usize,
                    ((ty * cw + tx) * 4) as usize,
                );
                let p = premultiply([src[from], src[from + 1], src[from + 2], src[from + 3]]);
                self.surface.data[to..to + 4].copy_from_slice(&p);
            }
        }
    }

    // ---- encoding ----

    /// `toDataURL(type, quality)`: PNG (other types fall back to PNG, as the HTML Standard
    /// allows); an empty canvas gives `data:,`.
    #[must_use]
    pub fn to_data_url(&self, mime: Option<&str>) -> String {
        self.to_blob(mime).map_or_else(
            || "data:,".to_owned(),
            |blob| {
                format!(
                    "data:{};base64,{}",
                    blob.mime,
                    crate::encode::base64(&blob.bytes)
                )
            },
        )
    }

    /// `toBlob(callback, type, quality)`'s encoded result, `None` for an empty canvas.
    #[must_use]
    pub fn to_blob(&self, _mime: Option<&str>) -> Option<Blob> {
        if self.surface.width == 0 || self.surface.height == 0 {
            return None;
        }
        let bytes =
            bmux_raster::encode_png(self.width(), self.height(), 4, &self.surface.to_straight())
                .ok()?;
        Some(Blob {
            mime: "image/png".into(),
            bytes,
        })
    }
}

/// Drop subpaths whose points all coincide (zero-length subpaths draw nothing).
fn prune_degenerate(path: &RasterPath) -> RasterPath {
    use bmux_raster::path::PathCommand;
    fn degenerate(commands: &[PathCommand]) -> bool {
        let mut first = None;
        for c in commands {
            let points: Vec<bmux_raster::path::Point> = match *c {
                PathCommand::MoveTo(p) | PathCommand::LineTo(p) => vec![p],
                PathCommand::QuadTo(a, b) => vec![a, b],
                PathCommand::CurveTo(a, b, d) => vec![a, b, d],
                PathCommand::Close => Vec::new(),
            };
            for p in points {
                match first {
                    None => first = Some(p),
                    Some(f) if f != p => return false,
                    _ => {}
                }
            }
        }
        true
    }
    let mut out = RasterPath::new();
    let mut start = 0;
    let commands = &path.commands;
    for i in 1..=commands.len() {
        if i == commands.len() || matches!(commands[i], PathCommand::MoveTo(_)) {
            if !degenerate(&commands[start..i]) {
                out.commands.extend_from_slice(&commands[start..i]);
            }
            start = i;
        }
    }
    out
}

/// Winding test with points on the boundary counting as inside.
#[allow(clippy::many_single_char_names)] // Geometry names as in the HTML Standard.
fn point_in_path(path: &RasterPath, x: f64, y: f64, rule: FillRule) -> bool {
    let polys = path.flatten(0.05);
    let mut winding = 0i32;
    for poly in &polys {
        let n = poly.len();
        for i in 0..n {
            let (a, b) = (poly[i], poly[(i + 1) % n]);
            let (ax, ay, bx, by) = (
                f64::from(a.x),
                f64::from(a.y),
                f64::from(b.x),
                f64::from(b.y),
            );
            let cross = (bx - ax).mul_add(y - ay, -((by - ay) * (x - ax)));
            let within = x >= ax.min(bx) - 1e-9
                && x <= ax.max(bx) + 1e-9
                && y >= ay.min(by) - 1e-9
                && y <= ay.max(by) + 1e-9;
            let length = libm::hypot(bx - ax, by - ay);
            if within && cross.abs() <= 1e-6 * length.max(1.0) {
                return true;
            }
            if ay <= y && by > y && cross > 0.0 {
                winding += 1;
            } else if by <= y && ay > y && cross < 0.0 {
                winding -= 1;
            }
        }
    }
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    }
}
