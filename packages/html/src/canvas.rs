//! Canvas 2D drawing on `bmux_canvas`.
//!
//! A thin string-dispatched facade over `bmux_canvas::Canvas2d` for the script bindings:
//! property names and method names arrive as the bindings send them and map one to one
//! onto the owned context (see `bmux_canvas`'s README). Drawing is immediate, so nothing
//! is ever pending. Text is set in the bundled diagram face (`bmux_canvas`'s default font
//! provider), the face [`crate::text_metrics`] measures with, so `measureText` agrees with
//! what is painted.

use std::sync::Arc;

use bmux_canvas::{
    CanvasGradient, Direction, FillRule, Image, ImageData, LineCap, LineJoin, MAX_CANVAS_SIDE,
    Matrix, Radius, SmoothingQuality, Style, TextAlign, TextBaseline,
};

use crate::models::{ErrorKind, HtmlError, PixelSize, RasterImage};

/// The value of a property set from a script.
#[derive(Debug, Clone, Copy)]
pub enum StyleValue<'a> {
    /// A CSS value.
    Text(&'a str),
    /// A gradient created by [`Canvas2d::create_gradient`].
    Gradient(usize),
}

/// A context keeps at most this many live gradients; older ones are dropped.
const MAX_GRADIENTS: usize = 4096;

/// One `<canvas>` bitmap and its 2D context state.
pub struct Canvas2d {
    size: PixelSize,
    context: bmux_canvas::Canvas2d,
    gradients: Vec<Arc<CanvasGradient>>,
    /// The last image drawn, by pixel buffer, so repeated draws do not re-premultiply it.
    image_cache: Option<(Arc<[u8]>, Image)>,
}

impl std::fmt::Debug for Canvas2d {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Canvas2d")
            .field("size", &self.size)
            .field("revision", &self.context.revision())
            .finish_non_exhaustive()
    }
}

fn number(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn finite(values: &[f64]) -> bool {
    values.iter().all(|value| value.is_finite())
}

impl Canvas2d {
    /// A transparent canvas of `size` pixels. Sizes beyond `max_pixels` (or
    /// [`MAX_CANVAS_SIDE`] on a side) produce an empty canvas.
    #[must_use]
    pub fn new(size: PixelSize, max_pixels: u64) -> Self {
        let size = if size.area() > max_pixels
            || size.width > MAX_CANVAS_SIDE
            || size.height > MAX_CANVAS_SIDE
        {
            PixelSize::new(0, 0)
        } else {
            size
        };
        Self {
            size,
            context: bmux_canvas::Canvas2d::new(size.width, size.height),
            gradients: Vec::new(),
            image_cache: None,
        }
    }

    /// The bitmap size.
    #[must_use]
    pub const fn size(&self) -> PixelSize {
        self.size
    }

    /// Whether drawing is recorded but not yet composited (never: drawing is immediate).
    #[must_use]
    #[allow(clippy::unused_self)]
    pub const fn has_pending(&self) -> bool {
        false
    }

    /// Increases whenever the pixels change.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.context.revision()
    }

    const fn empty(&self) -> bool {
        self.size.width == 0 || self.size.height == 0
    }

    /// Set a context property.
    pub fn set(&mut self, property: &str, value: StyleValue<'_>) {
        let context = &mut self.context;
        let text = match value {
            StyleValue::Gradient(index) => {
                let Some(gradient) = self.gradients.get(index) else {
                    return;
                };
                let style = Style::Gradient(Arc::clone(gradient));
                match property {
                    "fillStyle" => context.set_fill_style(style),
                    "strokeStyle" => context.set_stroke_style(style),
                    _ => {}
                }
                return;
            }
            StyleValue::Text(text) => text.trim(),
        };
        match property {
            "fillStyle" => context.set_fill_color(text),
            "strokeStyle" => context.set_stroke_color(text),
            "lineWidth" => number(text)
                .into_iter()
                .for_each(|v| context.set_line_width(v)),
            "miterLimit" => number(text)
                .into_iter()
                .for_each(|v| context.set_miter_limit(v)),
            "lineDashOffset" => number(text)
                .into_iter()
                .for_each(|v| context.set_line_dash_offset(v)),
            "globalAlpha" => number(text)
                .into_iter()
                .for_each(|v| context.set_global_alpha(v)),
            "shadowBlur" => number(text)
                .into_iter()
                .for_each(|v| context.set_shadow_blur(v)),
            "shadowOffsetX" => number(text)
                .into_iter()
                .for_each(|v| context.set_shadow_offset_x(v)),
            "shadowOffsetY" => number(text)
                .into_iter()
                .for_each(|v| context.set_shadow_offset_y(v)),
            "shadowColor" => context.set_shadow_color(text),
            "lineCap" => LineCap::parse(text)
                .into_iter()
                .for_each(|v| context.set_line_cap(v)),
            "lineJoin" => LineJoin::parse(text)
                .into_iter()
                .for_each(|v| context.set_line_join(v)),
            "font" => context.set_font(text),
            "textAlign" => TextAlign::parse(text)
                .into_iter()
                .for_each(|v| context.set_text_align(v)),
            "textBaseline" => TextBaseline::parse(text)
                .into_iter()
                .for_each(|v| context.set_text_baseline(v)),
            "direction" => Direction::parse(text)
                .into_iter()
                .for_each(|v| context.set_direction(v)),
            "globalCompositeOperation" => context.set_global_composite_operation(text),
            "filter" => context.set_filter(text),
            "imageSmoothingEnabled" => context.set_image_smoothing_enabled(text == "true"),
            "imageSmoothingQuality" => SmoothingQuality::parse(text)
                .into_iter()
                .for_each(|v| context.set_image_smoothing_quality(v)),
            "letterSpacing" => context.set_letter_spacing(text),
            "wordSpacing" => context.set_word_spacing(text),
            "fontStretch" => context.set_font_stretch(text),
            "fontVariantCaps" => context.set_font_variant_caps(text),
            "textRendering" => context.set_text_rendering(text),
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
        let context = &self.context;
        let built = match kind {
            "radial" => {
                context.create_radial_gradient((arg(0), arg(1), arg(2)), (arg(3), arg(4), arg(5)))
            }
            "conic" => context.create_conic_gradient(arg(0), arg(1), arg(2)),
            _ => context.create_linear_gradient(arg(0), arg(1), arg(2), arg(3)),
        };
        // An invalid gradient (a negative radius) paints nothing.
        let mut gradient = built.unwrap_or_else(|_| {
            context
                .create_linear_gradient(0.0, 0.0, 0.0, 0.0)
                .unwrap_or_else(|_| unreachable!("a zero linear gradient is valid"))
        });
        for (offset, color) in stops {
            let _ = gradient.add_color_stop(offset.clamp(0.0, 1.0), color);
        }
        if self.gradients.len() >= MAX_GRADIENTS {
            self.gradients.clear();
        }
        self.gradients.push(Arc::new(gradient));
        self.gradients.len() - 1
    }

    /// Draw `image` (straight-alpha pixels) from source rectangle `[sx, sy,
    /// sw, sh]` to destination `[dx, dy, dw, dh]` in user space.
    pub fn draw_image(&mut self, image: &RasterImage, rect: [f64; 8]) {
        if !finite(&rect) {
            return;
        }
        let cached = self
            .image_cache
            .as_ref()
            .filter(|(pixels, _)| Arc::ptr_eq(pixels, &image.rgba))
            .map(|(_, cached)| cached.clone());
        let source = if let Some(source) = cached {
            source
        } else {
            let Ok(source) = Image::from_straight(image.size.width, image.size.height, &image.rgba)
            else {
                return;
            };
            self.image_cache = Some((Arc::clone(&image.rgba), source.clone()));
            source
        };
        let [sx, sy, sw, sh, dx, dy, dw, dh] = rect;
        let _ = self
            .context
            .draw_image_rect(&source, [sx, sy, sw, sh], [dx, dy, dw, dh]);
    }

    /// Run a context method with numeric arguments (and text for
    /// `fillText`/`strokeText`). Returns values for methods that answer
    /// (`getTransform`).
    #[allow(clippy::too_many_lines)]
    // One dispatch table over the Canvas 2D methods keeps them reviewable together.
    pub fn call(&mut self, method: &str, args: &[f64], text: Option<&str>) -> Option<Vec<f64>> {
        let arg = |index: usize| args.get(index).copied().unwrap_or(0.0);
        let rule = |index: usize| {
            if (arg(index) - 1.0).abs() < f64::EPSILON {
                FillRule::EvenOdd
            } else {
                FillRule::NonZero
            }
        };
        let context = &mut self.context;
        match method {
            "save" => context.save(),
            "restore" => context.restore(),
            "reset" => context.reset(),
            "translate" => context.translate(arg(0), arg(1)),
            "scale" => context.scale(arg(0), arg(1)),
            "rotate" => context.rotate(arg(0)),
            "transform" if args.len() >= 6 => {
                context.transform(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5));
            }
            "setTransform" if args.len() >= 6 => {
                if finite(&args[..6]) {
                    context.set_transform(Matrix::new(
                        arg(0),
                        arg(1),
                        arg(2),
                        arg(3),
                        arg(4),
                        arg(5),
                    ));
                }
            }
            "resetTransform" => context.reset_transform(),
            "getTransform" => return Some(context.get_transform().to_array().to_vec()),
            "setLineDash" => context.set_line_dash(args),
            "beginPath" => context.begin_path(),
            "closePath" => context.close_path(),
            "moveTo" => context.move_to(arg(0), arg(1)),
            "lineTo" => context.line_to(arg(0), arg(1)),
            "quadraticCurveTo" => context.quadratic_curve_to(arg(0), arg(1), arg(2), arg(3)),
            "bezierCurveTo" => {
                context.bezier_curve_to(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5));
            }
            "rect" => context.rect(arg(0), arg(1), arg(2), arg(3)),
            "roundRect" => {
                let _ = context.round_rect(
                    arg(0),
                    arg(1),
                    arg(2),
                    arg(3),
                    &[Radius::Circular(arg(4).max(0.0))],
                );
            }
            "arc" => {
                let _ = context.arc(arg(0), arg(1), arg(2), arg(3), arg(4), arg(5) != 0.0);
            }
            "ellipse" => {
                let _ = context.ellipse(
                    arg(0),
                    arg(1),
                    arg(2),
                    arg(3),
                    arg(4),
                    arg(5),
                    arg(6),
                    arg(7) != 0.0,
                );
            }
            "arcTo" => {
                let _ = context.arc_to(arg(0), arg(1), arg(2), arg(3), arg(4));
            }
            "fill" => context.fill(rule(0)),
            "stroke" => context.stroke(),
            "clip" => context.clip(rule(0)),
            "fillRect" => context.fill_rect(arg(0), arg(1), arg(2), arg(3)),
            "strokeRect" => context.stroke_rect(arg(0), arg(1), arg(2), arg(3)),
            "clearRect" => context.clear_rect(arg(0), arg(1), arg(2), arg(3)),
            "fillText" | "strokeText" => {
                if let Some(text) = text {
                    let max = args.get(2).copied();
                    if method == "fillText" {
                        context.fill_text(text, arg(0), arg(1), max);
                    } else {
                        context.stroke_text(text, arg(0), arg(1), max);
                    }
                }
            }
            _ => {}
        }
        None
    }

    /// Straight-alpha pixels of a rectangle (outside pixels are transparent).
    pub fn read(&self, x: i64, y: i64, width: u32, height: u32) -> Vec<u8> {
        self.context
            .get_image_data(x, y, i64::from(width), i64::from(height))
            .map_or_else(
                |_| vec![0; width as usize * height as usize * 4],
                ImageData::into_data,
            )
    }

    /// Write straight-alpha pixels at a position.
    pub fn write(&mut self, data: &[u8], width: u32, height: u32, x: i64, y: i64) {
        let expected = width as usize * height as usize * 4;
        let mut data = data.to_vec();
        data.resize(expected, 0);
        if let Ok(image) = ImageData::from_data(data, width, Some(height)) {
            self.context.put_image_data(&image, x, y);
        }
    }

    /// The whole bitmap as straight-alpha pixels.
    ///
    /// # Errors
    ///
    /// * The canvas is empty.
    pub fn image(&self) -> Result<RasterImage, HtmlError> {
        if self.empty() {
            return Err(HtmlError::new(ErrorKind::Raster, "the canvas is empty"));
        }
        Ok(RasterImage {
            size: self.size,
            rgba: self.context.surface().to_straight().into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_strokes_and_reads_back_straight_alpha() {
        let mut canvas = Canvas2d::new(PixelSize::new(10, 10), 1_000);
        canvas.set("fillStyle", StyleValue::Text("rgba(255, 0, 0, 0.5)"));
        let _ = canvas.call("fillRect", &[0.0, 0.0, 5.0, 5.0], None);
        let pixel = canvas.read(1, 1, 1, 1);
        assert_eq!(pixel[0], 255);
        assert!((126..=129).contains(&pixel[3]), "{pixel:?}");
        assert_eq!(canvas.read(8, 8, 1, 1), [0, 0, 0, 0]);
        assert!(canvas.revision() > 0);
        let image = canvas.image().unwrap();
        assert_eq!(image.size, PixelSize::new(10, 10));
    }

    #[test]
    fn gradients_transforms_and_pixel_writes() {
        let mut canvas = Canvas2d::new(PixelSize::new(4, 1), 100);
        let id = canvas.create_gradient(
            "linear",
            &[0.0, 0.0, 4.0, 0.0],
            &[(0.0, "black"), (1.0, "white")],
        );
        canvas.set("fillStyle", StyleValue::Gradient(id));
        let _ = canvas.call("fillRect", &[0.0, 0.0, 4.0, 1.0], None);
        let row = canvas.read(0, 0, 4, 1);
        assert!(row[0] < row[12], "{row:?}");
        let _ = canvas.call("translate", &[2.0, 3.0], None);
        assert_eq!(
            canvas.call("getTransform", &[], None),
            Some(vec![1.0, 0.0, 0.0, 1.0, 2.0, 3.0])
        );
        canvas.write(&[0, 255, 0, 255], 1, 1, 3, 0);
        assert_eq!(canvas.read(3, 0, 1, 1), [0, 255, 0, 255]);
    }

    #[test]
    fn oversized_canvases_stay_empty() {
        let canvas = Canvas2d::new(PixelSize::new(100, 100), 10);
        assert_eq!(canvas.size(), PixelSize::new(0, 0));
        assert!(canvas.image().is_err());
    }
}
