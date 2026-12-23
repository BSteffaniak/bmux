//! The pixel path: a display list drawn into a `bmux_raster` [`Pixmap`] with the shared
//! anti-aliased path rasterizer and `bmux_fonts` glyphs, for screenshots and raster islands.

use std::collections::BTreeMap;

use bmux_fonts::Face;
use bmux_html_models::{IslandId, LineStyle, RasterImage, Rgba, TextStyle};
use bmux_layout::geom::Rect;
use bmux_layout::tree::FragmentTree;
use bmux_raster::path::composite::{composite, fill_mask, fill_path, premultiply};
use bmux_raster::path::{
    BlendMode, FillRule, Mask, Paint, Path, PathSink, Pixmap, Transform, rasterize_in,
};

use crate::list::{
    BoxItem, ControlItem, ControlText, DisplayItem, DisplayList, IslandItem, OutlineItem, TextItem,
    VerticalText,
};

/// Pixels for raster islands, at the size they are drawn.
pub trait IslandPixels {
    /// The island's pixels, ideally `width` x `height` (they are scaled to fit).
    fn pixels(&self, island: IslandId, width: u32, height: u32) -> Option<RasterImage>;
}

/// No island pixels: islands draw their placeholder.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoIslands;

impl IslandPixels for NoIslands {
    fn pixels(&self, _: IslandId, _: u32, _: u32) -> Option<RasterImage> {
        None
    }
}

/// How to rasterize.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RasterOptions {
    /// The document area to draw, in CSS px (the whole document when `None`).
    pub area: Option<Rect>,
    /// Device pixels per CSS px.
    pub scale: f32,
    /// The canvas colour under everything.
    pub background: Rgba,
    /// The colour of text and lines with no colour of their own.
    pub foreground: Rgba,
    /// The focus ring colour.
    pub focus: Rgba,
    /// The largest pixmap side, in device pixels (larger areas are cut).
    pub max_side: u32,
}

impl Default for RasterOptions {
    fn default() -> Self {
        Self {
            area: None,
            scale: 1.0,
            background: Rgba::new(255, 255, 255, 255),
            foreground: Rgba::new(0, 0, 0, 255),
            focus: Rgba::new(26, 115, 232, 255),
            max_side: 8192,
        }
    }
}

/// A box drawn over a rasterized list, outside the document's fragments (a printed page's
/// page-margin boxes): its background, border and lines of text, in the list's px.
#[derive(Debug, Clone, PartialEq)]
pub struct Decoration {
    /// The border box.
    pub rect: Rect,
    /// The background.
    pub background: Option<Rgba>,
    /// Border widths (top, right, bottom, left).
    pub border_widths: [f32; 4],
    /// The border color (the foreground without one).
    pub border_color: Option<Rgba>,
    /// Lines of text with their origin (left, baseline), in order.
    pub text: Vec<(String, (f32, f32))>,
    /// The font size in px.
    pub font_size: f32,
    /// Text attributes.
    pub style: TextStyle,
}

/// Draw `list` (built from `tree`) into a new pixmap, with `tree`'s layers where its
/// scroll offsets put them.
#[must_use]
pub fn rasterize(
    list: &DisplayList,
    tree: &FragmentTree,
    options: &RasterOptions,
    islands: &dyn IslandPixels,
) -> Pixmap {
    rasterize_decorated(list, tree, options, islands, &[])
}

/// [`rasterize`], then `decorations` over it.
#[must_use]
pub fn rasterize_decorated(
    list: &DisplayList,
    tree: &FragmentTree,
    options: &RasterOptions,
    islands: &dyn IslandPixels,
    decorations: &[Decoration],
) -> Pixmap {
    let area = options
        .area
        .unwrap_or_else(|| Rect::new(0.0, 0.0, list.width, list.height));
    let scale = if options.scale.is_finite() && options.scale > 0.0 {
        options.scale
    } else {
        1.0
    };
    let side = |px: f32| -> usize {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Clamped to the maximum side first.
        let pixels = (px * scale).ceil().clamp(
            0.0,
            f32::from(u16::try_from(options.max_side).unwrap_or(u16::MAX)),
        ) as usize;
        pixels
    };
    let mut painter = Painter {
        pixmap: Pixmap::new(side(area.width), side(area.height)),
        transform: Transform {
            m: [scale, 0.0, 0.0, scale, -area.x * scale, -area.y * scale],
        },
        scale,
        options,
        clips: BTreeMap::new(),
        face: Face::parse(bmux_fonts::DIAGRAM_FONT, 0).ok(),
    };
    painter.fill_rect(
        Rect::new(area.x, area.y, area.width, area.height),
        options.background,
        1.0,
        None,
    );
    for (index, item) in list.items(tree) {
        let offset = tree.origin(index) + tree.layer_offset(item.layer()).total();
        let clip = item.clip().and_then(|clip| tree.clip_node_rect(clip));
        match item {
            DisplayItem::Box(item) => painter.boxed(
                &BoxItem {
                    rect: item.rect.translate(offset),
                    content: item.content.translate(offset),
                    ..item.clone()
                },
                clip,
            ),
            DisplayItem::Text(item) => painter.text(
                &TextItem {
                    rect: item.rect.translate(offset),
                    ..item.clone()
                },
                clip,
            ),
            DisplayItem::Control(item) => painter.control(
                &ControlItem {
                    rect: item.rect.translate(offset),
                    ..item.clone()
                },
                clip,
            ),
            DisplayItem::Island(item) => painter.island(
                &IslandItem {
                    rect: item.rect.translate(offset),
                    ..item.clone()
                },
                clip,
                islands,
            ),
            DisplayItem::Outline(item) => painter.outline(
                &OutlineItem {
                    rect: item.rect.translate(offset),
                    ..item.clone()
                },
                clip,
            ),
        }
    }
    for decoration in decorations {
        painter.decoration(decoration);
    }
    painter.pixmap
}

struct Painter<'a> {
    pixmap: Pixmap,
    transform: Transform,
    scale: f32,
    options: &'a RasterOptions,
    /// Clip masks by their rectangle's bits.
    clips: BTreeMap<[u32; 4], Mask>,
    face: Option<Face<'static>>,
}

fn rect_path(rect: Rect) -> Path {
    let mut path = Path::new();
    path.move_to(rect.x, rect.y);
    path.line_to(rect.right(), rect.y);
    path.line_to(rect.right(), rect.bottom());
    path.line_to(rect.x, rect.bottom());
    path.close();
    path
}

/// A rectangle with rounded corners (radii top-left, top-right, bottom-right, bottom-left).
fn rounded_path(rect: Rect, radii: [f32; 4]) -> Path {
    // Cubic control distance of a quarter circle, as a fraction of its radius: the control
    // points sit (1 - K) of the radius in from the corner.
    const INSET: f32 = 1.0 - 0.552_284_8;
    let limit = rect.width.min(rect.height) / 2.0;
    let [tl, tr, br, bl] = radii.map(|radius| radius.clamp(0.0, limit));
    let (l, t, r, b) = (rect.x, rect.y, rect.right(), rect.bottom());
    let mut path = Path::new();
    path.move_to(l + tl, t);
    path.line_to(r - tr, t);
    path.curve_to(tr.mul_add(-INSET, r), t, r, tr.mul_add(INSET, t), r, t + tr);
    path.line_to(r, b - br);
    path.curve_to(
        r,
        br.mul_add(-INSET, b),
        br.mul_add(-INSET, r),
        b,
        r - br,
        b,
    );
    path.line_to(l + bl, b);
    path.curve_to(bl.mul_add(INSET, l), b, l, bl.mul_add(-INSET, b), l, b - bl);
    path.line_to(l, t + tl);
    path.curve_to(l, tl.mul_add(INSET, t), tl.mul_add(INSET, l), t, l + tl, t);
    path.close();
    path
}

impl Painter<'_> {
    fn paint(rgba: Rgba, opacity: f32) -> Paint<'static> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Opacity is clamped to 0..=1, so alpha stays within a byte.
        let alpha = (f32::from(rgba.a) * opacity.clamp(0.0, 1.0)).round() as u8;
        Paint::Solid(premultiply([rgba.r, rgba.g, rgba.b, alpha]))
    }

    fn clip_mask(&mut self, clip: Option<Rect>) -> Option<Mask> {
        let clip = clip?;
        let key = [
            clip.x.to_bits(),
            clip.y.to_bits(),
            clip.width.to_bits(),
            clip.height.to_bits(),
        ];
        if let Some(mask) = self.clips.get(&key) {
            return Some(mask.clone());
        }
        let mask = rasterize_in(
            &rect_path(clip),
            &self.transform,
            FillRule::NonZero,
            Some(self.bounds()),
        );
        self.clips.insert(key, mask.clone());
        Some(mask)
    }

    fn bounds(&self) -> [i32; 4] {
        [
            0,
            0,
            i32::try_from(self.pixmap.width).unwrap_or(i32::MAX),
            i32::try_from(self.pixmap.height).unwrap_or(i32::MAX),
        ]
    }

    fn fill(&mut self, path: &Path, rgba: Rgba, opacity: f32, clip: Option<Rect>) {
        let mask = self.clip_mask(clip);
        let paint = Self::paint(rgba, opacity);
        fill_path(
            &mut self.pixmap,
            path,
            &self.transform,
            FillRule::NonZero,
            paint,
            BlendMode::SourceOver,
            mask.as_ref(),
        );
    }

    fn decoration(&mut self, item: &Decoration) {
        let r = item.rect;
        if let Some(background) = item.background {
            self.fill_rect(r, background, 1.0, None);
        }
        let [top, right, bottom, left] = item.border_widths;
        let color = item.border_color.unwrap_or(self.options.foreground);
        for edge in [
            Rect::new(r.x, r.y, r.width, top),
            Rect::new(r.x + r.width - right, r.y, right, r.height),
            Rect::new(r.x, r.y + r.height - bottom, r.width, bottom),
            Rect::new(r.x, r.y, left, r.height),
        ] {
            self.fill_rect(edge, color, 1.0, None);
        }
        let mut style = item.style;
        if style.color.is_none() {
            style.color = Some(self.options.foreground);
        }
        for (line, origin) in &item.text {
            self.glyphs(line, *origin, item.font_size, None, style, 1.0, Some(r));
        }
    }

    fn fill_rect(&mut self, rect: Rect, rgba: Rgba, opacity: f32, clip: Option<Rect>) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.fill(&rect_path(rect), rgba, opacity, clip);
    }

    fn boxed(&mut self, item: &BoxItem, clip: Option<Rect>) {
        if !item.visible {
            return;
        }
        let rounded = item.radii.iter().any(|r| *r > 0.0);
        if let Some(background) = item.style.background {
            if rounded {
                self.fill(
                    &rounded_path(item.rect, item.radii),
                    background,
                    item.opacity,
                    clip,
                );
            } else {
                self.fill_rect(item.rect, background, item.opacity, clip);
            }
        }
        let borders = item.style.borders;
        let [top, right, bottom, left] = item.border_widths;
        let r = item.rect;
        let edges = [
            (borders.top, Rect::new(r.x, r.y, r.width, top), true),
            (
                borders.right,
                Rect::new(r.right() - right, r.y, right, r.height),
                false,
            ),
            (
                borders.bottom,
                Rect::new(r.x, r.bottom() - bottom, r.width, bottom),
                true,
            ),
            (borders.left, Rect::new(r.x, r.y, left, r.height), false),
        ];
        for (edge, strip, horizontal) in edges {
            if !edge.is_visible() {
                continue;
            }
            let rgba = edge.color.unwrap_or(self.options.foreground);
            self.line(strip, edge.line, horizontal, rgba, item.opacity, clip);
        }
    }

    /// A border strip in a line style.
    fn line(
        &mut self,
        strip: Rect,
        line: LineStyle,
        horizontal: bool,
        rgba: Rgba,
        opacity: f32,
        clip: Option<Rect>,
    ) {
        if strip.width <= 0.0 || strip.height <= 0.0 {
            return;
        }
        let thickness = if horizontal {
            strip.height
        } else {
            strip.width
        };
        match line {
            LineStyle::None => {}
            LineStyle::Solid | LineStyle::Heavy => self.fill_rect(strip, rgba, opacity, clip),
            LineStyle::Double => {
                let third = thickness / 3.0;
                let (a, b) = if horizontal {
                    (
                        Rect::new(strip.x, strip.y, strip.width, third),
                        Rect::new(strip.x, strip.bottom() - third, strip.width, third),
                    )
                } else {
                    (
                        Rect::new(strip.x, strip.y, third, strip.height),
                        Rect::new(strip.right() - third, strip.y, third, strip.height),
                    )
                };
                self.fill_rect(a, rgba, opacity, clip);
                self.fill_rect(b, rgba, opacity, clip);
            }
            LineStyle::Dashed | LineStyle::Dotted => {
                let dash = if line == LineStyle::Dashed {
                    (thickness * 3.0).max(2.0)
                } else {
                    thickness.max(1.0)
                };
                let length = if horizontal {
                    strip.width
                } else {
                    strip.height
                };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // A small non-negative count of dashes.
                let count = (length / (dash * 2.0)).ceil().clamp(0.0, 100_000.0) as u32;
                for step in 0..count {
                    let at = f32::from(u16::try_from(step).unwrap_or(u16::MAX)) * dash * 2.0;
                    let run = dash.min(length - at);
                    let piece = if horizontal {
                        Rect::new(strip.x + at, strip.y, run, strip.height)
                    } else {
                        Rect::new(strip.x, strip.y + at, strip.width, run)
                    };
                    self.fill_rect(piece, rgba, opacity, clip);
                }
            }
        }
    }

    /// Glyphs of `text` from `origin` (the baseline's left end) at `size` px, squeezed into
    /// `width` px when the face is wider than the box laid out for it.
    #[allow(clippy::too_many_arguments)]
    // One drawing primitive: position, size, fit, colour, clip.
    fn glyphs(
        &mut self,
        text: &str,
        origin: (f32, f32),
        size: f32,
        width: Option<f32>,
        style: TextStyle,
        opacity: f32,
        clip: Option<Rect>,
    ) {
        let Some(face) = self.face.take() else {
            return;
        };
        let rgba = style.color.unwrap_or(self.options.foreground);
        let paint = Self::paint(rgba, opacity);
        let mask_clip = self.clip_mask(clip);
        let em = size * self.scale;
        let units = f32::from(face.units_per_em().max(1));
        let glyphs: Vec<(u16, f32)> = text
            .chars()
            .filter(|c| !c.is_control())
            .map(|c| {
                let glyph = face.glyph_index(c);
                (glyph, face.advance(glyph) / units * size)
            })
            .collect();
        let natural: f32 = glyphs.iter().map(|(_, advance)| advance).sum();
        let squeeze = width
            .filter(|w| natural > *w && natural > 0.0)
            .map_or(1.0, |w| w / natural);
        let (x0, y0) = self.transform.apply(origin.0, origin.1);
        let mut pen = x0;
        for (glyph, advance) in glyphs {
            let mask = face.rasterize(glyph, em, pen, y0);
            fill_mask(
                &mut self.pixmap,
                &mask,
                paint,
                BlendMode::SourceOver,
                mask_clip.as_ref(),
            );
            pen = (advance * squeeze).mul_add(self.scale, pen);
        }
        self.face = Some(face);
        let drawn = (pen - x0) / self.scale;
        let thickness = (size / 14.0).max(1.0);
        let decorations = [
            (style.underline, thickness.mul_add(1.5, origin.1)),
            (style.strikethrough, size.mul_add(-0.3, origin.1)),
            (style.overline, size.mul_add(-0.8, origin.1)),
        ];
        for (on, y) in decorations {
            if on {
                self.fill_rect(
                    Rect::new(origin.0, y, drawn, thickness),
                    rgba,
                    opacity,
                    clip,
                );
            }
        }
    }

    fn text(&mut self, item: &TextItem, clip: Option<Rect>) {
        if let Some(background) = item.background {
            self.fill_rect(item.rect, background, item.opacity, clip);
        }
        if let Some(vertical) = item.vertical {
            self.vertical_glyphs(item, vertical, clip);
            return;
        }
        let mut text = item.as_str().replace(['\n', '\t', '\u{AD}'], " ");
        if item.rtl {
            text = text.chars().rev().collect();
        }
        self.glyphs(
            &text,
            (item.rect.x, item.rect.y + item.baseline),
            item.font_size,
            Some(item.rect.width),
            item.style,
            item.opacity,
            clip,
        );
    }

    /// A vertical line's text, down `item.rect` and centred across it: glyphs set upright
    /// (CSS `text-orientation`, UAX #50) advance by their vertical advance with the em box
    /// on the line's centre, the others are turned a quarter clockwise about it and advance
    /// by their horizontal advance. Decorations are not drawn.
    fn vertical_glyphs(&mut self, item: &TextItem, vertical: VerticalText, clip: Option<Rect>) {
        use bmux_text::vertical::{GlyphOrientation, TextOrientation, glyph_orientation};
        let Some(face) = self.face.take() else {
            return;
        };
        let orientation = match vertical {
            VerticalText::Mixed => TextOrientation::Mixed,
            VerticalText::Upright => TextOrientation::Upright,
            VerticalText::Sideways => TextOrientation::Sideways,
        };
        let size = item.font_size;
        let rgba = item.style.color.unwrap_or(self.options.foreground);
        let paint = Self::paint(rgba, item.opacity);
        let mask_clip = self.clip_mask(clip);
        let em = size * self.scale;
        let units = f32::from(face.units_per_em().max(1));
        let metrics = face.metrics();
        let (ascent, descent) = (
            metrics.ascent / units * size,
            -metrics.descent / units * size,
        );
        let mut text: Vec<char> = item
            .as_str()
            .chars()
            .filter(|c| !c.is_control() && *c != '\u{AD}')
            .collect();
        if item.rtl {
            text.reverse();
        }
        #[allow(clippy::cast_precision_loss)] // Font-unit advances are small integers.
        let glyphs: Vec<(u16, bool, f32, f32)> = text
            .into_iter()
            .map(|c| {
                let glyph = face.glyph_index(c);
                let width = face.advance(glyph) / units * size;
                let upright = glyph_orientation(c, orientation) == GlyphOrientation::Upright;
                let advance = if upright {
                    face.vertical_layout_advance(glyph) as f32 / units * size
                } else {
                    width
                };
                (glyph, upright, width, advance)
            })
            .collect();
        let natural: f32 = glyphs.iter().map(|g| g.3).sum();
        let squeeze = if natural > item.rect.height && natural > 0.0 {
            item.rect.height / natural
        } else {
            1.0
        };
        let centre = item.rect.x + item.rect.width / 2.0;
        let mut pen = item.rect.y;
        for (glyph, upright, width, advance) in glyphs {
            let mask = if upright {
                // The em box's top at the pen, centred across the line.
                let (x, y) = self.transform.apply(centre - width / 2.0, pen + ascent);
                face.rasterize(glyph, em, x, y)
            } else {
                // Turned a quarter clockwise: the advance runs down, the glyph's top to the
                // right, its em box centred across the line.
                let (x, y) = self.transform.apply(centre - (ascent - descent) / 2.0, pen);
                let s = em / units;
                face.glyph_path(glyph).map_or_else(Mask::default, |path| {
                    bmux_raster::path::rasterize(
                        &path,
                        &Transform {
                            m: [0.0, s, s, 0.0, x, y],
                        },
                        FillRule::NonZero,
                    )
                })
            };
            fill_mask(
                &mut self.pixmap,
                &mask,
                paint,
                BlendMode::SourceOver,
                mask_clip.as_ref(),
            );
            pen = advance.mul_add(squeeze, pen);
        }
        self.face = Some(face);
    }

    fn control(&mut self, item: &ControlItem, clip: Option<Rect>) {
        match &item.text {
            ControlText::Blank => {}
            ControlText::Range(fraction) => {
                let r = item.rect;
                let track = Rect::new(r.x, r.y + r.height / 2.0 - 1.0, r.width, 2.0);
                let rgba = item.style.color.unwrap_or(self.options.foreground);
                self.fill_rect(track, rgba, item.opacity * 0.5, clip);
                #[allow(clippy::cast_possible_truncation)]
                // The fraction is within 0..=1.
                let x = r.width.mul_add(fraction.clamp(0.0, 1.0) as f32, r.x);
                let thumb = (r.height / 2.0).max(2.0);
                let top = r.y + (r.height - thumb) / 2.0;
                self.fill(
                    &rounded_path(
                        Rect::new(x - thumb / 2.0, top, thumb, thumb),
                        [thumb / 2.0; 4],
                    ),
                    rgba,
                    item.opacity,
                    clip,
                );
            }
            ControlText::Text(text) => {
                let size = item.font_size.min(item.rect.height.max(1.0));
                self.glyphs(
                    text,
                    (item.rect.x, size.mul_add(0.8, item.rect.y)),
                    size,
                    Some(item.rect.width),
                    item.style,
                    item.opacity,
                    Some(clip.map_or(item.rect, |clip| clip.intersect(&item.rect))),
                );
            }
        }
    }

    fn island(&mut self, item: &IslandItem, clip: Option<Rect>, islands: &dyn IslandPixels) {
        let r = item.rect;
        if r.width <= 0.0 || r.height <= 0.0 {
            return;
        }
        let side = |px: f32| -> u32 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Bounded by the pixmap size.
            let pixels = (px * self.scale).round().clamp(1.0, 16_384.0) as u32;
            pixels
        };
        let (width, height) = (side(r.width), side(r.height));
        let Some(image) = islands.pixels(item.island, width, height) else {
            // A placeholder frame.
            let rgba = Rgba::new(128, 128, 128, 255);
            self.fill_rect(r, Rgba::new(235, 235, 235, 255), item.opacity, clip);
            self.line(
                Rect::new(r.x, r.y, r.width, 1.0),
                LineStyle::Solid,
                true,
                rgba,
                item.opacity,
                clip,
            );
            self.line(
                Rect::new(r.x, r.bottom() - 1.0, r.width, 1.0),
                LineStyle::Solid,
                true,
                rgba,
                item.opacity,
                clip,
            );
            self.line(
                Rect::new(r.x, r.y, 1.0, r.height),
                LineStyle::Solid,
                false,
                rgba,
                item.opacity,
                clip,
            );
            self.line(
                Rect::new(r.right() - 1.0, r.y, 1.0, r.height),
                LineStyle::Solid,
                false,
                rgba,
                item.opacity,
                clip,
            );
            return;
        };
        self.image(&image, r, item.opacity, clip);
    }

    /// Draw straight-alpha pixels into `rect` (nearest-neighbour scaled).
    fn image(&mut self, image: &RasterImage, rect: Rect, opacity: f32, clip: Option<Rect>) {
        let (iw, ih) = (image.size.width as usize, image.size.height as usize);
        if iw == 0 || ih == 0 || image.rgba.len() < iw * ih * 4 {
            return;
        }
        let clip = clip.map_or(rect, |clip| clip.intersect(&rect));
        let (x0, y0) = self.transform.apply(clip.x, clip.y);
        let (x1, y1) = self.transform.apply(clip.right(), clip.bottom());
        let (rx, ry) = self.transform.apply(rect.x, rect.y);
        let (rw, rh) = (rect.width * self.scale, rect.height * self.scale);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        // Pixel coordinates clamped to the pixmap.
        {
            let clamp_x = |v: f32| v.round().clamp(0.0, self.pixmap.width as f32) as usize;
            let clamp_y = |v: f32| v.round().clamp(0.0, self.pixmap.height as f32) as usize;
            let alpha = opacity.clamp(0.0, 1.0);
            let (width, height) = (iw as f32, ih as f32);
            for row in clamp_y(y0)..clamp_y(y1) {
                let source_row =
                    ((row as f32 + 0.5 - ry) / rh * height).clamp(0.0, height - 1.0) as usize;
                for col in clamp_x(x0)..clamp_x(x1) {
                    let source_col =
                        ((col as f32 + 0.5 - rx) / rw * width).clamp(0.0, width - 1.0) as usize;
                    let at = (source_row * iw + source_col) * 4;
                    let pixel = &image.rgba[at..at + 4];
                    let a = (f32::from(pixel[3]) * alpha).round() as u8;
                    let src = premultiply([pixel[0], pixel[1], pixel[2], a]);
                    let out = (row * self.pixmap.width + col) * 4;
                    let dst = [
                        self.pixmap.data[out],
                        self.pixmap.data[out + 1],
                        self.pixmap.data[out + 2],
                        self.pixmap.data[out + 3],
                    ];
                    let blended = composite(dst, src, BlendMode::SourceOver);
                    self.pixmap.data[out..out + 4].copy_from_slice(&blended);
                }
            }
        }
    }

    fn outline(&mut self, item: &OutlineItem, clip: Option<Rect>) {
        let rgba = if item.focus_ring {
            self.options.focus
        } else {
            item.color.unwrap_or(self.options.foreground)
        };
        let grow = item.offset + item.width;
        let outer = Rect::new(
            item.rect.x - grow,
            item.rect.y - grow,
            grow.mul_add(2.0, item.rect.width),
            grow.mul_add(2.0, item.rect.height),
        );
        let w = item.width;
        let strips = [
            (Rect::new(outer.x, outer.y, outer.width, w), true),
            (Rect::new(outer.x, outer.bottom() - w, outer.width, w), true),
            (Rect::new(outer.x, outer.y, w, outer.height), false),
            (
                Rect::new(outer.right() - w, outer.y, w, outer.height),
                false,
            ),
        ];
        for (strip, horizontal) in strips {
            self.line(strip, item.line, horizontal, rgba, item.opacity, clip);
        }
    }
}
