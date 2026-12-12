use std::collections::BTreeMap;
use std::rc::Rc;

use bmux_tui::{
    buffer::Buffer,
    geometry::{Point, Rect},
    image::{ImagePayload, ImagePixelFormat},
    native_picture::{NativeProjections, PictureCapabilities},
    style::{Color, Modifier, UnderlineKind},
};
use js_sys::{Array, Uint8Array};
use wasm_bindgen::{Clamped, JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    Blob, BlobPropertyBag, CanvasRenderingContext2d, HtmlCanvasElement, ImageBitmap, ImageData,
};

use crate::native::{BrowserNativeDraw, BrowserPicture, PictureCellPaint};
use crate::{BackendCapabilities, BrowserBackend, BrowserFrame, Limits, Renderer, decode_json};

/// Picture textures kept for reuse by identity.
const TEXTURE_CACHE: usize = 32;

/// How one cell is painted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CellPaint {
    Skip,
    Full,
    Glyph,
}

/// Native picture draws shown over the Canvas: one element per draw, placed by a CSS
/// `matrix3d` and clipped to the cells it shows, stacked with the images above them.
/// Pointer events pass through to the Canvas, whose cell hit regions stay the authority.
#[derive(Default)]
struct NativeLayers {
    container: Option<web_sys::HtmlElement>,
    textures: BTreeMap<String, (HtmlCanvasElement, u64)>,
    tick: u64,
    /// The draws, image layers and cell metrics the container shows.
    shown: Option<(Vec<BrowserNativeDraw>, Vec<u16>, [u64; 2])>,
}

fn style(element: &web_sys::HtmlElement, properties: &[(&str, &str)]) -> Result<(), JsValue> {
    let declaration = element.style();
    for (property, value) in properties {
        declaration.set_property(property, value)?;
    }
    Ok(())
}

fn element(tag: &str) -> Result<web_sys::HtmlElement, JsValue> {
    web_sys::window()
        .and_then(|window| window.document())
        .ok_or_else(|| JsValue::from_str("browser document unavailable"))?
        .create_element(tag)?
        .dyn_into()
        .map_err(JsValue::from)
}

/// What this browser draws natively: every projection, through CSS `matrix3d` and a
/// `clip-path`, when it supports both; cells only otherwise.
fn browser_picture_capabilities() -> PictureCapabilities {
    let supported =
        web_sys::css::supports_with_value("transform", "matrix3d(1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1)")
            .unwrap_or(false)
            && web_sys::css::supports_with_value("clip-path", "path(\"M0 0H1V1H0Z\")")
                .unwrap_or(false);
    if supported {
        PictureCapabilities::native(NativeProjections::Projective)
    } else {
        PictureCapabilities::CELLS_ONLY
    }
}

struct Bitmap(ImageBitmap);
impl Drop for Bitmap {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct CanvasBackend {
    canvas: HtmlCanvasElement,
    output: CanvasRenderingContext2d,
    cell_width: f64,
    cell_height: f64,
    font: String,
    baseline: f64,
    resources: BTreeMap<String, Rc<Bitmap>>,
    pending: Option<BTreeMap<String, Rc<Bitmap>>>,
    pictures: PictureCapabilities,
    native: NativeLayers,
}

impl Drop for CanvasBackend {
    fn drop(&mut self) {
        if let Some(container) = self.native.container.take() {
            container.remove();
        }
    }
}

fn context(canvas: &HtmlCanvasElement) -> Result<CanvasRenderingContext2d, JsValue> {
    Ok(canvas
        .get_context("2d")?
        .ok_or_else(|| JsValue::from_str("Canvas 2D unavailable"))?
        .dyn_into()?)
}
fn scratch(width: u32, height: u32) -> Result<HtmlCanvasElement, JsValue> {
    let document = web_sys::window()
        .and_then(|window| window.document())
        .ok_or_else(|| JsValue::from_str("browser document unavailable"))?;
    let canvas: HtmlCanvasElement = document.create_element("canvas")?.dyn_into()?;
    canvas.set_width(width);
    canvas.set_height(height);
    Ok(canvas)
}
fn error(message: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&message.to_string())
}

impl CanvasBackend {
    fn bounds(&self, frame: &BrowserFrame) -> Result<(u32, u32), JsValue> {
        let area = frame.buffer().area();
        let width = (f64::from(area.width) * self.cell_width).ceil();
        let height = (f64::from(area.height) * self.cell_height).ceil();
        if width > 16_384.0 || height > 16_384.0 || width * height > 16_777_216.0 {
            return Err(error("Canvas surface allocation limit"));
        }
        // Bounded finite values above make these integer conversions exact.
        Ok((width as u32, height as u32))
    }
    fn rectangle(&self, context: &CanvasRenderingContext2d, rect: Rect, area: Rect) {
        context.rect(
            (f64::from(rect.x) - f64::from(area.x)) * self.cell_width,
            (f64::from(rect.y) - f64::from(area.y)) * self.cell_height,
            f64::from(rect.width) * self.cell_width,
            f64::from(rect.height) * self.cell_height,
        );
    }
    fn paint(
        &self,
        context: &CanvasRenderingContext2d,
        frame: &BrowserFrame,
        resources: &BTreeMap<String, Rc<Bitmap>>,
        dirty: &[bool],
    ) -> Result<(), JsValue> {
        let area = frame.buffer().area();
        self.paint_cells(context, frame.buffer(), |index| {
            if dirty[index] {
                CellPaint::Full
            } else {
                CellPaint::Skip
            }
        })?;
        for (index, placement) in frame.image_scene().placements().enumerate() {
            // Images above a native draw are shown over it, in the native layer.
            if frame
                .image_layers()
                .get(index)
                .is_some_and(|below| *below > 0)
            {
                continue;
            }
            let image = resources
                .get(placement.key.as_str())
                .ok_or_else(|| error("missing prepared image"))?;
            context.save();
            context.begin_path();
            self.rectangle(context, placement.clip.intersection(area), area);
            context.clip();
            let destination = placement.pixel_rect(self.cell_width, self.cell_height);
            let result = context.draw_image_with_image_bitmap_and_dw_and_dh(
                &image.0,
                destination.x - f64::from(area.x) * self.cell_width,
                destination.y - f64::from(area.y) * self.cell_height,
                destination.width,
                destination.height,
            );
            context.restore();
            result?;
        }
        if let Some(cursor) = frame.cursor().filter(|cursor| cursor.visible) {
            context.set_fill_style_str("#e5e5e5");
            context.fill_rect(
                f64::from(cursor.position.x - area.x) * self.cell_width,
                f64::from(cursor.position.y - area.y + 1) * self.cell_height - 2.0,
                self.cell_width,
                2.0,
            );
        }
        Ok(())
    }
}
impl CanvasBackend {
    /// Paint `buffer`'s cells with their area's top left at 0, 0: backgrounds and glyphs of
    /// `Full` cells, glyphs alone of `Glyph` cells.
    fn paint_cells(
        &self,
        context: &CanvasRenderingContext2d,
        buffer: &Buffer,
        mode: impl Fn(usize) -> CellPaint,
    ) -> Result<(), JsValue> {
        let area = buffer.area();
        context.set_text_baseline("alphabetic");
        context.set_image_smoothing_enabled(false);
        for (index, cell) in buffer.cells().iter().enumerate() {
            let paint = mode(index);
            if paint != CellPaint::Full {
                continue;
            }
            let x = f64::from(u16::try_from(index % usize::from(area.width)).map_err(error)?)
                * self.cell_width;
            let y = f64::from(u16::try_from(index / usize::from(area.width)).map_err(error)?)
                * self.cell_height;
            let modifiers = cell.style.modifiers;
            let bg = if modifiers.contains(Modifier::REVERSED) {
                color(cell.style.fg.unwrap_or(Color::Default), true)
            } else {
                color(cell.style.bg.unwrap_or(Color::Default), false)
            };
            context.set_fill_style_str(&bg);
            context.fill_rect(x, y, self.cell_width, self.cell_height);
        }
        // All physical backgrounds are complete before drawing wide glyphs.
        for (index, cell) in buffer.cells().iter().enumerate() {
            if mode(index) == CellPaint::Skip
                || cell.is_wide_continuation()
                || cell.style.modifiers.contains(Modifier::HIDDEN)
            {
                continue;
            }
            let x = f64::from(u16::try_from(index % usize::from(area.width)).map_err(error)?)
                * self.cell_width;
            let y = f64::from(u16::try_from(index / usize::from(area.width)).map_err(error)?)
                * self.cell_height;
            let width = f64::from(cell.width()) * self.cell_width;
            let modifiers = cell.style.modifiers;
            let fg = if modifiers.contains(Modifier::REVERSED) {
                color(cell.style.bg.unwrap_or(Color::Default), false)
            } else {
                color(cell.style.fg.unwrap_or(Color::Default), true)
            };
            context.save();
            context.begin_path();
            context.rect(x, y, width, self.cell_height);
            context.clip();
            let result = (|| {
                let italic = if modifiers.contains(Modifier::ITALIC) {
                    "italic "
                } else {
                    ""
                };
                let bold = if modifiers.contains(Modifier::BOLD) {
                    "bold "
                } else {
                    ""
                };
                context.set_font(&format!("{italic}{bold}{}", self.font));
                context.set_fill_style_str(&fg);
                context.set_global_alpha(if modifiers.contains(Modifier::DIM) {
                    0.5
                } else {
                    1.0
                });
                context.fill_text(&cell.symbol, x, y + self.baseline)?;
                if let Some(kind) = modifiers.underline_kind() {
                    // Styled underlines are drawn as single ones (double as two), in the
                    // underline color when one is set.
                    if let Some(underline) = cell.style.underline_color {
                        context.set_fill_style_str(&color(underline, true));
                    }
                    context.fill_rect(x, y + self.cell_height - 2.0, width, 1.0);
                    if kind == UnderlineKind::Double {
                        context.fill_rect(x, y + self.cell_height - 4.0, width, 1.0);
                    }
                    context.set_fill_style_str(&fg);
                }
                if modifiers.contains(Modifier::CROSSED_OUT) {
                    context.fill_rect(x, y + self.cell_height * 0.5, width, 1.0);
                }
                Ok::<_, JsValue>(())
            })();
            context.restore();
            result?;
        }
        Ok(())
    }

    fn metrics_key(&self) -> [u64; 2] {
        [self.cell_width.to_bits(), self.cell_height.to_bits()]
    }

    /// The texture of `picture` at the current metrics: its drawing cells, transparent
    /// elsewhere. Cached by identity; `None` when it exceeds the Canvas allocation limit.
    fn texture(&mut self, picture: &BrowserPicture) -> Result<Option<HtmlCanvasElement>, JsValue> {
        self.native.tick += 1;
        let tick = self.native.tick;
        if let Some((texture, used)) = self.native.textures.get_mut(picture.id()) {
            *used = tick;
            return Ok(Some(texture.clone()));
        }
        let bounds = picture.bounds();
        let width = (f64::from(bounds.width) * self.cell_width).ceil();
        let height = (f64::from(bounds.height) * self.cell_height).ceil();
        if width < 1.0
            || height < 1.0
            || width > 16_384.0
            || height > 16_384.0
            || width * height > 16_777_216.0
        {
            return Ok(None);
        }
        // Bounded finite values above make these integer conversions exact.
        let texture = scratch(width as u32, height as u32)?;
        let buffer = picture.buffer();
        let columns = usize::from(bounds.width.max(1));
        self.paint_cells(&context(&texture)?, buffer, |index| {
            let x = bounds.x + u16::try_from(index % columns).unwrap_or(u16::MAX);
            let y = bounds.y + u16::try_from(index / columns).unwrap_or(u16::MAX);
            match picture.paint_at(Point::new(x, y)) {
                Some(PictureCellPaint::Opaque) => CellPaint::Full,
                Some(PictureCellPaint::Glyph) => CellPaint::Glyph,
                None => CellPaint::Skip,
            }
        })?;
        if self.native.textures.len() >= TEXTURE_CACHE
            && let Some(oldest) = self
                .native
                .textures
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(id, _)| id.clone())
        {
            self.native.textures.remove(&oldest);
        }
        self.native
            .textures
            .insert(picture.id().to_owned(), (texture.clone(), tick));
        Ok(Some(texture))
    }

    /// The native layer's children for `frame`, or `None` when it already shows them.
    /// Built before the Canvas commit, applied after it.
    fn native_children(
        &mut self,
        frame: &BrowserFrame,
        resources: &BTreeMap<String, Rc<Bitmap>>,
    ) -> Result<Option<Array>, JsValue> {
        let key = (
            frame.native_pictures().to_vec(),
            frame.image_layers().to_vec(),
            self.metrics_key(),
        );
        if self.native.shown.as_ref() == Some(&key)
            || (self.native.shown.is_none() && frame.native_pictures().is_empty())
        {
            return Ok(None);
        }
        let area = frame.buffer().area();
        let origin = Point::new(area.x, area.y);
        let (width, height) = self.bounds(frame)?;
        let children = Array::new();
        for (index, draw) in frame.native_pictures().iter().enumerate() {
            if !draw.drawable(self.pictures) {
                continue;
            }
            let (Some(matrix), Some(clip)) = (
                draw.css_matrix3d(origin, self.cell_width, self.cell_height),
                draw.clip_path_data(origin, self.cell_width, self.cell_height),
            ) else {
                continue;
            };
            let Some(texture) = self.texture(draw.picture())? else {
                continue;
            };
            let copy = scratch(texture.width(), texture.height())?;
            context(&copy)?.draw_image_with_html_canvas_element(&texture, 0.0, 0.0)?;
            let matrix = matrix.map(|value| value.to_string()).join(",");
            style(
                &copy,
                &[
                    ("position", "absolute"),
                    ("left", "0"),
                    ("top", "0"),
                    ("transform-origin", "0 0"),
                    ("transform", &format!("matrix3d({matrix})")),
                ],
            )?;
            let wrapper = element("div")?;
            style(
                &wrapper,
                &[
                    ("position", "absolute"),
                    ("left", "0"),
                    ("top", "0"),
                    ("width", &format!("{width}px")),
                    ("height", &format!("{height}px")),
                    ("overflow", "hidden"),
                    ("clip-path", &format!("path(\"{clip}\")")),
                    ("z-index", &(2 * index + 2).to_string()),
                ],
            )?;
            wrapper.append_child(&copy)?;
            children.push(&wrapper);
        }
        for (index, placement) in frame.image_scene().placements().enumerate() {
            let below = frame.image_layers().get(index).copied().unwrap_or(0);
            if below == 0 {
                continue;
            }
            let clip = placement.clip.intersection(area);
            if clip.is_empty() {
                continue;
            }
            let image = resources
                .get(placement.key.as_str())
                .ok_or_else(|| error("missing prepared image"))?;
            let left = f64::from(clip.x - area.x) * self.cell_width;
            let top = f64::from(clip.y - area.y) * self.cell_height;
            let canvas = scratch(
                (f64::from(clip.width) * self.cell_width).ceil() as u32,
                (f64::from(clip.height) * self.cell_height).ceil() as u32,
            )?;
            let destination = placement.pixel_rect(self.cell_width, self.cell_height);
            context(&canvas)?.draw_image_with_image_bitmap_and_dw_and_dh(
                &image.0,
                destination.x - f64::from(area.x) * self.cell_width - left,
                destination.y - f64::from(area.y) * self.cell_height - top,
                destination.width,
                destination.height,
            )?;
            style(
                &canvas,
                &[
                    ("position", "absolute"),
                    ("left", &format!("{left}px")),
                    ("top", &format!("{top}px")),
                    ("z-index", &(2 * usize::from(below) + 1).to_string()),
                ],
            )?;
            children.push(&canvas);
        }
        self.native.shown = Some(key);
        Ok(Some(children))
    }

    /// Show `children` in the native layer, creating it beside the Canvas on first use.
    fn apply_native(&mut self, children: &Array) -> Result<(), JsValue> {
        if self.native.container.is_none() {
            if children.length() == 0 {
                return Ok(());
            }
            let container = element("div")?;
            container.set_attribute("aria-hidden", "true")?;
            if let Some(parent) = self.canvas.parent_node() {
                parent.insert_before(&container, self.canvas.next_sibling().as_ref())?;
            }
            self.native.container = Some(container);
        }
        if let Some(container) = &self.native.container {
            container.replace_children_with_node(children);
        }
        self.sync_native()
    }

    /// Place the native layer exactly over the Canvas as laid out (its CSS size may differ
    /// from its pixel size), in Canvas pixels.
    fn sync_native(&self) -> Result<(), JsValue> {
        let Some(container) = &self.native.container else {
            return Ok(());
        };
        let (width, height) = (self.canvas.width(), self.canvas.height());
        let scale = |css: i32, pixels: u32| {
            if pixels == 0 || css <= 0 {
                1.0
            } else {
                f64::from(css) / f64::from(pixels)
            }
        };
        style(
            container,
            &[
                ("position", "absolute"),
                ("left", &format!("{}px", self.canvas.offset_left())),
                ("top", &format!("{}px", self.canvas.offset_top())),
                ("width", &format!("{width}px")),
                ("height", &format!("{height}px")),
                ("overflow", "hidden"),
                ("pointer-events", "none"),
                ("z-index", "0"),
                ("transform-origin", "0 0"),
                (
                    "transform",
                    &format!(
                        "scale({}, {})",
                        scale(self.canvas.client_width(), width),
                        scale(self.canvas.client_height(), height)
                    ),
                ),
            ],
        )
    }

    fn clear_native(&mut self) {
        if let Some(container) = &self.native.container {
            container.replace_children_with_node(&Array::new());
        }
        self.native.shown = None;
        self.native.textures.clear();
    }
}

impl BrowserBackend for CanvasBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            blinking_text: false,
            ..BackendCapabilities::COMPLETE
        }
    }
    type Error = JsValue;
    fn render(
        &mut self,
        frame: &BrowserFrame,
        previous: Option<&BrowserFrame>,
    ) -> Result<(), JsValue> {
        // Prepare and draw offscreen first. The visible copy is the commit point.
        let (width, height) = self.bounds(frame)?;
        let staging = scratch(width, height)?;
        let staging_context = context(&staging)?;
        let prepared = self.pending.take();
        let resources = prepared.as_ref().unwrap_or(&self.resources);
        let area = frame.buffer().area();
        let previous = previous.filter(|base| {
            base.buffer().area() == area
                && self.canvas.width() == width
                && self.canvas.height() == height
                && base.image_scene() == frame.image_scene()
                && base.image_layers() == frame.image_layers()
        });
        let mut dirty = vec![previous.is_none(); frame.buffer().cells().len()];
        if let Some(base) = previous {
            if width != 0 && height != 0 {
                staging_context.draw_image_with_html_canvas_element(&self.canvas, 0.0, 0.0)?;
            }
            let columns = usize::from(area.width);
            for (index, cell) in frame.buffer().cells().iter().enumerate() {
                if base.buffer().cells().get(index) != Some(cell) {
                    // Include adjacent physical cells for old/new wide glyphs.
                    let row = index / columns * columns;
                    let start = index.saturating_sub(1).max(row);
                    let end = (index + 2).min(row + columns);
                    dirty[start..end].fill(true);
                }
            }
            if base.cursor() != frame.cursor() {
                for cursor in [base.cursor(), frame.cursor()].into_iter().flatten() {
                    if area.contains(cursor.position) {
                        let index = usize::from(cursor.position.y - area.y) * columns
                            + usize::from(cursor.position.x - area.x);
                        let row = index / columns * columns;
                        dirty[index.saturating_sub(1).max(row)..(index + 2).min(row + columns)]
                            .fill(true);
                    }
                }
            }
        }
        staging_context.save();
        staging_context.begin_path();
        // A full repaint needs one clip, not a path containing every physical
        // cell. Large cell-wise clip paths can render transparent on accelerated
        // Canvas backends (reproduced with headed Linux Edge). For deltas merge
        // adjacent cells into row spans, preserving the exact damage union.
        if previous.is_none() {
            staging_context.rect(0.0, 0.0, f64::from(width), f64::from(height));
        } else if area.width != 0 {
            for (row, cells) in dirty.chunks(usize::from(area.width)).enumerate() {
                let mut column = 0;
                while column < cells.len() {
                    if !cells[column] {
                        column += 1;
                        continue;
                    }
                    let start = column;
                    while column < cells.len() && cells[column] {
                        column += 1;
                    }
                    staging_context.rect(
                        f64::from(u16::try_from(start).map_err(error)?) * self.cell_width,
                        f64::from(u16::try_from(row).map_err(error)?) * self.cell_height,
                        f64::from(u16::try_from(column - start).map_err(error)?) * self.cell_width,
                        self.cell_height,
                    );
                }
            }
        }
        staging_context.clip();
        let painted = self.paint(&staging_context, frame, resources, &dirty);
        staging_context.restore();
        painted?;
        // Images above native draws live in the native layer; without draws there are none.
        let native_resources = if frame.native_pictures().is_empty() {
            BTreeMap::new()
        } else {
            resources.clone()
        };
        let shown = self.native.shown.clone();
        let native = match self.native_children(frame, &native_resources) {
            Ok(native) => native,
            Err(failure) => {
                self.native.shown = shown;
                return Err(failure);
            }
        };
        // Keep a repair copy across resize: setting canvas dimensions clears it.
        let old_width = self.canvas.width();
        let old_height = self.canvas.height();
        if old_width > 16_384
            || old_height > 16_384
            || u64::from(old_width) * u64::from(old_height) > 16_777_216
        {
            return Err(error("existing Canvas surface exceeds allocation limit"));
        }
        let backup = scratch(old_width, old_height)?;
        if old_width != 0 && old_height != 0 {
            context(&backup)?.draw_image_with_html_canvas_element(&self.canvas, 0.0, 0.0)?;
        }
        if old_width != width {
            self.canvas.set_width(width);
        }
        if old_height != height {
            self.canvas.set_height(height);
        }
        // drawImage rejects a zero-sized source in browsers. Empty output is a
        // valid committed scene (for example a hidden embed); resizing above
        // has already cleared the owned backing store and needs no blit.
        let copied = if width == 0 || height == 0 {
            Ok(())
        } else {
            self.output
                .draw_image_with_html_canvas_element(&staging, 0.0, 0.0)
        };
        if let Err(failure) = copied {
            self.native.shown = shown;
            self.canvas.set_width(old_width);
            self.canvas.set_height(old_height);
            if old_width != 0 && old_height != 0 {
                self.output
                    .draw_image_with_html_canvas_element(&backup, 0.0, 0.0)?;
            }
            return Err(failure);
        }
        if let Some(resources) = prepared {
            self.resources = resources; // Dropping superseded bitmaps releases them.
        }
        match native {
            Some(children) => self.apply_native(&children)?,
            None => self.sync_native()?,
        }
        Ok(())
    }
    fn reset(&mut self) -> Result<(), JsValue> {
        self.output.clear_rect(
            0.0,
            0.0,
            f64::from(self.canvas.width()),
            f64::from(self.canvas.height()),
        );
        self.pending = None;
        self.resources.clear();
        self.clear_native();
        Ok(())
    }
}

async fn prepare_images(
    frame: &BrowserFrame,
    previous: Option<&BrowserFrame>,
    cached: &BTreeMap<String, Rc<Bitmap>>,
) -> Result<BTreeMap<String, Rc<Bitmap>>, JsValue> {
    let window = web_sys::window().ok_or_else(|| error("browser window unavailable"))?;
    let mut images = BTreeMap::new();
    for placement in frame.image_scene().placements() {
        if let Some(bitmap) = cached.get(placement.key.as_str())
            && previous
                .and_then(|base| base.image_scene().get(&placement.key))
                .is_some_and(|old| old.payload == placement.payload)
        {
            images.insert(placement.key.as_str().to_owned(), Rc::clone(bitmap));
            continue;
        }
        let promise = match &placement.payload {
            ImagePayload::Png { bytes, .. } => {
                let parts = Array::new();
                parts.push(&Uint8Array::from(&bytes[..]));
                let options = BlobPropertyBag::new();
                options.set_type("image/png");
                let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &options)?;
                window.create_image_bitmap_with_blob(&blob)?
            }
            ImagePayload::Pixels {
                bytes,
                width,
                height,
                format,
            } => {
                let rgba = match format {
                    ImagePixelFormat::Rgba8 => bytes.clone(),
                    ImagePixelFormat::Rgb8 => bytes
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .flat_map(|&[red, green, blue]| [red, green, blue, 255])
                        .collect(),
                };
                let image =
                    ImageData::new_with_u8_clamped_array_and_sh(Clamped(&rgba), *width, *height)?;
                window.create_image_bitmap_with_image_data(&image)?
            }
        };
        let bitmap: ImageBitmap = JsFuture::from(promise).await?.dyn_into()?;
        let (width, height) = match &placement.payload {
            ImagePayload::Png { width, height, .. }
            | ImagePayload::Pixels { width, height, .. } => (*width, *height),
        };
        let bitmap = Bitmap(bitmap);
        if bitmap.0.width() != width || bitmap.0.height() != height {
            return Err(error("decoded image dimensions differ"));
        }
        images.insert(placement.key.as_str().to_owned(), Rc::new(bitmap));
    }
    Ok(images)
}

/// Real browser Canvas 2D consumer. Calls must be serialized by the host.
#[wasm_bindgen]
pub struct CanvasRenderer {
    resource_bytes: BTreeMap<String, Vec<u8>>,
    renderer: Renderer<CanvasBackend>,
}
#[wasm_bindgen]
impl CanvasRenderer {
    #[wasm_bindgen(constructor)]
    pub fn new(
        canvas_id: &str,
        cell_width: f64,
        cell_height: f64,
    ) -> Result<CanvasRenderer, JsValue> {
        let document = web_sys::window()
            .and_then(|window| window.document())
            .ok_or_else(|| error("browser document unavailable"))?;
        let canvas: HtmlCanvasElement = document
            .get_element_by_id(canvas_id)
            .ok_or_else(|| error("canvas not found"))?
            .dyn_into()?;
        Self::from_canvas(canvas, cell_width, cell_height)
    }

    /// Mount a caller-owned Canvas directly, including in a shadow root or an
    /// independent embed without a document-global element identifier.
    #[wasm_bindgen(js_name = fromCanvas)]
    pub fn from_canvas(
        canvas: HtmlCanvasElement,
        cell_width: f64,
        cell_height: f64,
    ) -> Result<CanvasRenderer, JsValue> {
        if !cell_width.is_finite()
            || !cell_height.is_finite()
            || !(1.0..=128.0).contains(&cell_width)
            || !(1.0..=256.0).contains(&cell_height)
        {
            return Err(error("invalid cell metrics"));
        }
        let output = context(&canvas)?;
        Ok(Self {
            resource_bytes: BTreeMap::new(),
            renderer: Renderer::new(
                CanvasBackend {
                    canvas,
                    output,
                    cell_width,
                    cell_height,
                    font: format!("{}px monospace", cell_height * 0.8),
                    baseline: cell_height * 0.8,
                    resources: BTreeMap::new(),
                    pending: None,
                    pictures: browser_picture_capabilities(),
                    native: NativeLayers::default(),
                },
                Limits::default(),
            ),
        })
    }
    /// Update physical-pixel metrics and repaint the committed full snapshot.
    /// Failed repaint restores metrics and does not change metadata authority.
    pub fn set_metrics(
        &mut self,
        width: f64,
        height: f64,
        font: String,
        baseline: f64,
    ) -> Result<(), JsValue> {
        if !width.is_finite()
            || !height.is_finite()
            || !baseline.is_finite()
            || width <= 0.0
            || height <= 0.0
            || width > 256.0
            || height > 256.0
            || baseline < 0.0
            || baseline > height
            || font.is_empty()
            || font.len() > 512
        {
            return Err(error("invalid font metrics"));
        }
        let frame = self.renderer.committed().cloned();
        let backend = self.renderer.backend_mut();
        let previous = (
            backend.cell_width,
            backend.cell_height,
            backend.font.clone(),
            backend.baseline,
        );
        backend.cell_width = width;
        backend.cell_height = height;
        backend.font = font;
        backend.baseline = baseline;
        backend.native.textures.clear();
        if let Some(frame) = frame
            && let Err(failure) = backend.render(&frame, None)
        {
            (
                backend.cell_width,
                backend.cell_height,
                backend.font,
                backend.baseline,
            ) = previous;
            return Err(failure);
        }
        Ok(())
    }
    /// What this renderer draws besides cells, as the token a viewer declares in its
    /// presentation subscription (`pictures=...`): `projective` where the browser supports
    /// CSS `matrix3d` and `clip-path: path()`, `none` otherwise.
    pub fn picture_capabilities(&self) -> String {
        crate::native::capabilities_token(self.renderer.backend().pictures).to_owned()
    }
    /// Re-place native picture draws over the Canvas after its CSS layout changed.
    pub fn sync_layers(&self) -> Result<(), JsValue> {
        self.renderer.backend().sync_native()
    }
    /// Validate before a host resets a changed generation or trusts a header.
    pub fn inspect_json(json: &str) -> Result<String, JsValue> {
        let frame = decode_json(json, Limits::default()).map_err(error)?;
        let supported = BackendCapabilities {
            blinking_text: false,
            ..BackendCapabilities::COMPLETE
        }
        .check(&frame)
        .is_ok();
        serde_json::to_string(&serde_json::json!({ "generation": frame.generation(),
            "revision": frame.revision().to_string(), "supported": supported,
            "unsupported_metadata": frame.unsupported_metadata(), "selection_text_available": frame.selection_text_available(), "partial_metadata": frame.partial_metadata() }))
        .map_err(error)
    }
    /// Resolves only after decoded resources and complete output have committed.
    pub async fn present_json(&mut self, json: String) -> Result<(), JsValue> {
        self.present_snapshot(json, false).await
    }
    /// A validated full repair may replace a generation without clearing authority
    /// before successful backend output.
    pub async fn repair_json(&mut self, json: String) -> Result<(), JsValue> {
        self.present_snapshot(json, true).await
    }
    /// Resource discovery is decoded by Rust; JavaScript only fetches opaque IDs.
    pub fn binary_resources(bytes: &[u8]) -> Result<String, JsValue> {
        serde_json::to_string(&crate::wire::resource_requirements(bytes).map_err(error)?)
            .map_err(error)
    }
    /// Decode/validate a candidate without advancing visible authority.
    pub fn inspect_binary(&self, bytes: &[u8]) -> Result<String, JsValue> {
        let frame = self.decode_binary_frame(bytes)?;
        let supported = self.renderer.backend().capabilities().check(&frame).is_ok();
        serde_json::to_string(&serde_json::json!({ "generation": frame.generation(),
            "revision": frame.revision().to_string(), "supported": supported,
            "unsupported_metadata": frame.unsupported_metadata(), "selection_text_available": frame.selection_text_available(), "partial_metadata": frame.partial_metadata(),
            "native_pictures": frame.native_pictures().len() })).map_err(error)
    }
    pub async fn present_binary(&mut self, bytes: Vec<u8>) -> Result<(), JsValue> {
        let frame = self.decode_binary_frame(&bytes)?;
        let repair = self
            .renderer
            .committed()
            .is_some_and(|base| base.generation() != frame.generation());
        self.present_frame(frame, repair).await?;
        self.discard_binary_pending()
    }

    /// Install immutable bytes into the bounded pending/committed resource cache.
    pub fn install_binary_resource(&mut self, id: String, bytes: Vec<u8>) -> Result<(), JsValue> {
        if id.len() != 64
            || !id.bytes().all(|b| b.is_ascii_hexdigit())
            || bytes.len() > 8 * 1024 * 1024
        {
            return Err(error("invalid resource bounds"));
        }
        if let Some(existing) = self.resource_bytes.get(&id) {
            if existing != &bytes {
                return Err(error("immutable resource changed"));
            }
            return Ok(());
        }
        let total = self.resource_bytes.values().map(Vec::len).sum::<usize>();
        if self.resource_bytes.len() >= 256 || total.saturating_add(bytes.len()) > 16 * 1024 * 1024
        {
            return Err(error("resource cache budget exceeded"));
        }
        self.resource_bytes.insert(id, bytes);
        Ok(())
    }
    pub fn has_binary_resource(&self, id: &str) -> bool {
        self.resource_bytes.contains_key(id)
    }
    /// Discard speculative resource loads while preserving committed references.
    pub fn discard_binary_pending(&mut self) -> Result<(), JsValue> {
        let ids = self
            .renderer
            .committed()
            .map(crate::wire::extract_resources)
            .transpose()
            .map_err(error)?
            .unwrap_or_default()
            .into_iter()
            .map(|resource| resource.id)
            .collect::<std::collections::BTreeSet<_>>();
        self.resource_bytes.retain(|id, _| ids.contains(id));
        Ok(())
    }

    /// Revision as decimal text, avoiding JavaScript's lossy integer range.
    pub fn revision(&self) -> String {
        self.renderer
            .committed()
            .map_or_else(|| "0".to_owned(), |frame| frame.revision().to_string())
    }
    /// Snapshot metadata is read-only and follows the successful output revision.
    pub fn metadata_json(&self) -> Result<String, JsValue> {
        let Some(frame) = self.renderer.committed() else {
            return Ok("null".to_owned());
        };
        serde_json::to_string(&serde_json::json!({ "revision": frame.revision().to_string(),
            "generation": frame.generation(), "unsupported_metadata": frame.unsupported_metadata(), "partial_metadata": frame.partial_metadata(), "surfaces": frame.surfaces(), "metadata_availability": frame.metadata_availability(), "hits": frame.hits(), "focus": frame.focus(), "focus_scope": frame.focus_scope(),
            "selection": frame.selection(), "selection_text": frame.selection_text(), "selection_text_available": frame.selection_text_available(), "semantics": frame.semantics() })).map_err(error)
    }
    pub fn reset(&mut self) -> Result<(), JsValue> {
        self.resource_bytes.clear();
        self.renderer.reset()
    }
}

impl CanvasRenderer {
    /// The picture capabilities this renderer declares, for a local frame authority.
    pub(crate) fn declared_picture_capabilities(&self) -> PictureCapabilities {
        self.renderer.backend().pictures
    }

    fn decode_binary_frame(&self, bytes: &[u8]) -> Result<BrowserFrame, JsValue> {
        // Inline and inherited immutable resources need no speculative cache load.
        if let Ok(frame) = crate::wire::decode_binary(bytes, self.renderer.committed()) {
            return Ok(frame);
        }
        let resources = crate::wire::resource_requirements(bytes)
            .map_err(error)?
            .into_iter()
            .map(|requirement| {
                let bytes = self
                    .resource_bytes
                    .get(&requirement.id)
                    .ok_or_else(|| error("missing image resource"))?;
                requirement.with_bytes(bytes.clone()).map_err(error)
            })
            .collect::<Result<Vec<_>, _>>()?;
        crate::wire::decode_binary_with_resources(bytes, self.renderer.committed(), &resources)
            .map_err(error)
    }

    async fn present_snapshot(&mut self, json: String, repair: bool) -> Result<(), JsValue> {
        let frame = decode_json(&json, Limits::default()).map_err(error)?;
        self.present_frame(frame, repair).await
    }

    /// Paint browser-local retained Rust output without transport encoding.
    /// Serialize calls with the owning LocalSurface; do not mix directional
    /// remote frames and local presentations on the same renderer.
    pub async fn present_prepared(
        &mut self,
        prepared: &bmux_tui::presentation::PreparedPresentation,
    ) -> Result<(), JsValue> {
        let revision = self
            .renderer
            .committed()
            .map_or(Some(1), |frame| frame.revision().checked_add(1))
            .ok_or_else(|| error("local revision exhausted"))?;
        let frame = BrowserFrame::from_prepared_in_generation("browser-local", revision, prepared)
            .map_err(error)?;
        self.present_frame(frame, true).await
    }

    async fn present_frame(&mut self, frame: BrowserFrame, repair: bool) -> Result<(), JsValue> {
        if let Some(previous) = self.renderer.committed() {
            if !repair && frame.generation() != previous.generation() {
                return Err(error("generation changed: explicit repair required"));
            }
            if frame.generation() == previous.generation()
                && frame.revision() <= previous.revision()
            {
                return Err(error("stale revision"));
            }
        }
        self.renderer
            .backend()
            .capabilities()
            .check(&frame)
            .map_err(|feature| error(format!("unsupported feature: {feature:?}")))?;
        self.renderer.backend().bounds(&frame)?;
        let images = prepare_images(
            &frame,
            self.renderer.committed(),
            &self.renderer.backend().resources,
        )
        .await?;
        self.renderer.backend_mut().pending = Some(images);
        let result = if repair {
            self.renderer.repair(frame)
        } else {
            self.renderer.present(frame)
        }
        .map_err(|failure| error(format!("{failure:?}")));
        self.renderer.backend_mut().pending = None;
        result
    }
}

fn color(color: Color, foreground: bool) -> String {
    const ANSI: [&str; 16] = [
        "#000000", "#cd0000", "#00cd00", "#cdcd00", "#0000ee", "#cd00cd", "#00cdcd", "#e5e5e5",
        "#7f7f7f", "#ff0000", "#00ff00", "#ffff00", "#5c5cff", "#ff00ff", "#00ffff", "#ffffff",
    ];
    let index = match color {
        Color::Default => return if foreground { "#e5e5e5" } else { "#101010" }.to_owned(),
        Color::Rgb(r, g, b) => return format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(index) => index,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::White => 7,
        Color::BrightBlack => 8,
        Color::BrightRed => 9,
        Color::BrightGreen => 10,
        Color::BrightYellow => 11,
        Color::BrightBlue => 12,
        Color::BrightMagenta => 13,
        Color::BrightCyan => 14,
        Color::BrightWhite => 15,
    };
    if index < 16 {
        return ANSI[usize::from(index)].to_owned();
    }
    if index >= 232 {
        let gray = 8 + (index - 232) * 10;
        return format!("#{gray:02x}{gray:02x}{gray:02x}");
    }
    let index = index - 16;
    let levels = [0, 95, 135, 175, 215, 255];
    let r = levels[usize::from(index / 36)];
    let g = levels[usize::from(index / 6 % 6)];
    let b = levels[usize::from(index % 6)];
    format!("#{r:02x}{g:02x}{b:02x}")
}
