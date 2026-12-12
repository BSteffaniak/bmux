//! The overview: a small map of the whole plane with the visible region outlined.
//!
//! [`OverviewLayout::compute`] decides whether an overview is shown (only when the plane does
//! not fit the viewport and the viewport is large enough) and where: in the viewport's top-right
//! corner, sized to keep the plane's aspect. [`OverviewLayout::paint`] fills it, frames it,
//! draws every item as a filled sub-cell rectangle (at least one dot) and outlines the visible
//! region, on a Braille [`SubcellRaster`]. [`OverviewLayout::jump`] maps a pointer cell inside
//! it back to the world point to center on.
//!
//! [`OverviewLayout::paint_shaded`] draws the same map shaded instead (see [`OverviewShading`]):
//! each cell is two square half-cell pixels (`▀` over its background), tinted by the zones under
//! them and by the visible region, and blended toward their items' colours by how much of them
//! the items cover, so a dense map reads as density rather than a field of full Braille cells.
//! Emphasised items and the visible region's outline are still drawn as Braille dots on top, the
//! outline at least [`OverviewShading::min_outline`] cells large so a deep zoom still shows where
//! it is. Both paints map, place and jump the same way.

use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitId, HitRegion};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::subcell::{SubcellInk, SubcellMode, SubcellRaster};
use bmux_tui::text::{Line, Span};

use bmux_color::Rgb;
use bmux_tui::style::Color;

use super::geometry::{WorldBounds, WorldRect};
use super::styles::{OverviewStyles, mix};

/// How an item stands out in the overview. Higher emphasis wins the cells items share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum OverviewEmphasis {
    /// An ordinary item.
    #[default]
    Normal,
    /// Related to the selection (for example linked to it).
    Related,
    /// Marked (part of a multi-selection).
    Marked,
    /// The selected item.
    Selected,
}

impl OverviewEmphasis {
    /// Sub-cell ink priority: normal 1, related 5, marked 7, selected 9 (the viewport outline
    /// is 8, above everything but the selection).
    #[must_use]
    pub const fn priority(self) -> u8 {
        match self {
            Self::Normal => 1,
            Self::Related => 5,
            Self::Marked => 7,
            Self::Selected => 9,
        }
    }

    const fn style(self, styles: &OverviewStyles) -> Style {
        match self {
            Self::Normal => styles.item,
            Self::Related => styles.related,
            Self::Marked => styles.marked,
            Self::Selected => styles.selected,
        }
    }
}

/// Ink priority of the visible-region outline.
const OUTLINE_PRIORITY: u8 = 8;

/// One item drawn in the overview.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverviewItem {
    /// Its rectangle in world coordinates.
    pub rect: WorldRect,
    /// How it stands out.
    pub emphasis: OverviewEmphasis,
    /// The colour a shaded overview blends its pixels toward (`None`: the item style's
    /// foreground). The dotted overview ignores it.
    pub tone: Option<Color>,
}

impl OverviewItem {
    /// An item at `rect` with `emphasis`, without a tone.
    #[must_use]
    pub const fn new(rect: WorldRect, emphasis: OverviewEmphasis) -> Self {
        Self {
            rect,
            emphasis,
            tone: None,
        }
    }

    /// Return this item with `tone` (see [`Self::tone`](OverviewItem#structfield.tone)).
    #[must_use]
    pub const fn tone(mut self, tone: Option<Color>) -> Self {
        self.tone = tone;
        self
    }
}

/// A zone a shaded overview tints its background under.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverviewZone {
    /// Its area in world coordinates.
    pub bounds: WorldBounds,
    /// The colour it tints toward.
    pub hue: Color,
}

impl OverviewZone {
    /// A zone over `bounds` tinting toward `hue`.
    #[must_use]
    pub const fn new(bounds: WorldBounds, hue: Color) -> Self {
        Self { bounds, hue }
    }
}

/// How [`OverviewLayout::paint_shaded`] shades the map. See the [module docs](self).
///
/// Blends need colours with RGB values (see [`Color::approximate_rgb`]): an overview whose
/// background has none is drawn dotted, as [`OverviewLayout::paint`] draws it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverviewShading {
    /// How far a pixel blends from its ground toward its items' colour, `(sparse, full)`: the
    /// first for the faintest coverage, the second for a pixel items cover entirely.
    pub density: (f64, f64),
    /// How far a zone tints the ground toward its hue (0 for none).
    pub zone_tint: f64,
    /// How far the visible region's ground blends toward the outline's colour (0 for none).
    pub visible_tint: f64,
    /// The smallest outline of the visible region, `(columns, rows)`, centred on it.
    pub min_outline: (u16, u16),
}

impl OverviewShading {
    /// Pixels blend 40% toward their items' colour at the faintest coverage and 90% when
    /// covered; zones tint the ground 12% and the visible region 14%; the outline is at least
    /// two cells wide and one tall.
    pub const DEFAULT: Self = Self {
        density: (0.4, 0.9),
        zone_tint: 0.12,
        visible_tint: 0.14,
        min_outline: (2, 1),
    };
}

impl Default for OverviewShading {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// When and how large the overview is drawn.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewConfig {
    /// Smallest viewport, `(columns, rows)`, that shows an overview.
    pub min_viewport: (u16, u16),
    /// Largest inner size as a fraction of the viewport, `(across, down)`.
    pub fraction: (f64, f64),
    /// Range of the largest inner width, in cells.
    pub width_range: (f64, f64),
    /// Range of the largest inner height, in cells.
    pub height_range: (f64, f64),
    /// Smallest inner size, `(columns, rows)`.
    pub min_inner: (f64, f64),
    /// Cells between the overview and the viewport's right edge.
    pub right_margin: u16,
    /// Cells between the overview and the viewport's top edge.
    pub top_margin: u16,
    /// World units the visible-region outline may extend past the plane's bounds.
    pub outline_overhang: f64,
}

impl OverviewConfig {
    /// Shown from 50 × 16 cells; up to a fifth of the viewport, 14 to 32 cells wide and 4 to 9
    /// tall inside its frame, at least 6 × 2; one cell from the viewport's right and top edges;
    /// the outline overhangs by up to 2 world units.
    pub const DEFAULT: Self = Self {
        min_viewport: (50, 16),
        fraction: (5.0, 5.0),
        width_range: (14.0, 32.0),
        height_range: (4.0, 9.0),
        min_inner: (6.0, 2.0),
        right_margin: 1,
        top_margin: 1,
        outline_overhang: 2.0,
    };
}

impl Default for OverviewConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Where an overview is drawn and how it maps the plane. See the [module docs](self).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverviewLayout {
    rect: Rect,
    inner: Rect,
    bounds: WorldBounds,
    scale: f64,
    overhang: f64,
}

impl OverviewLayout {
    /// The overview of a plane whose items span `bounds`, drawn over `viewport` (in the paint
    /// context's coordinates) that shows the world region `visible`.
    ///
    /// `None` when the plane fits in view, or the viewport is smaller than
    /// [`OverviewConfig::min_viewport`].
    #[must_use]
    pub fn compute(
        bounds: WorldBounds,
        visible: WorldBounds,
        viewport: Rect,
        config: &OverviewConfig,
    ) -> Option<Self> {
        let b = bounds;
        if visible.contains(&b)
            || viewport.width < config.min_viewport.0
            || viewport.height < config.min_viewport.1
        {
            return None;
        }
        let max_w = (f64::from(viewport.width) / config.fraction.0)
            .clamp(config.width_range.0, config.width_range.1);
        let max_h = (f64::from(viewport.height) / config.fraction.1)
            .clamp(config.height_range.0, config.height_range.1);
        let scale = (max_w / b.width().max(1.0)).min(max_h / b.height().max(1.0));
        // Clamped to the configured ranges above; `as` saturates anything unexpected.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (iw, ih) = (
            (b.width() * scale).ceil().max(config.min_inner.0) as u16,
            (b.height() * scale).ceil().max(config.min_inner.1) as u16,
        );
        let rect = Rect::new(
            viewport
                .right()
                .saturating_sub(iw)
                .saturating_sub(config.right_margin.saturating_add(2)),
            viewport.y.saturating_add(config.top_margin),
            iw.saturating_add(2),
            ih.saturating_add(2),
        );
        Some(Self {
            rect,
            inner: Rect::new(rect.x + 1, rect.y + 1, iw, ih),
            bounds,
            scale,
            overhang: config.outline_overhang,
        })
    }

    /// The overview's area, frame included.
    #[must_use]
    pub const fn rect(&self) -> Rect {
        self.rect
    }

    /// The area inside the frame.
    #[must_use]
    pub const fn inner(&self) -> Rect {
        self.inner
    }

    /// Cells per world unit of the map.
    #[must_use]
    pub const fn scale(&self) -> f64 {
        self.scale
    }

    /// Whether cell `(x, y)` is on the overview (frame included).
    #[must_use]
    pub const fn contains(&self, x: u16, y: u16) -> bool {
        self.rect.contains(Point::new(x, y))
    }

    /// A hit region covering the overview, for routing pointer input to it.
    #[must_use]
    pub fn hit_region(&self, id: impl Into<HitId>) -> HitRegion {
        HitRegion::new(id, self.rect)
    }

    /// The world point to center on for a pointer at cell `(x, y)`: the point under the cell's
    /// center, clamped to the plane's bounds (so dragging past the frame pins to the edge).
    #[must_use]
    pub fn jump(&self, x: u16, y: u16) -> (f64, f64) {
        let r = self.rect;
        let b = self.bounds;
        let (iw, ih) = (
            f64::from(r.width.saturating_sub(2)),
            f64::from(r.height.saturating_sub(2)),
        );
        let fx = ((f64::from(x) + 0.5 - f64::from(r.x + 1)) / iw).clamp(0.0, 1.0);
        let fy = ((f64::from(y) + 0.5 - f64::from(r.y + 1)) / ih).clamp(0.0, 1.0);
        (
            b.width().mul_add(fx, b.min_x),
            b.height().mul_add(fy, b.min_y),
        )
    }

    /// Paint the overview: background, frame, `items` in order (later items win cells of equal
    /// emphasis), then the outline of `visible` (the world region the viewport shows),
    /// overhanging the plane's bounds by at most [`OverviewConfig::outline_overhang`].
    pub fn paint(
        &self,
        cx: &mut PaintCx<'_, '_>,
        items: impl IntoIterator<Item = OverviewItem>,
        visible: WorldBounds,
        styles: &OverviewStyles,
    ) {
        self.paint_frame(cx, styles);
        let mut raster =
            SubcellRaster::new(self.inner.width, self.inner.height, SubcellMode::Braille);
        for item in items {
            self.dots(&mut raster, &item, styles);
        }
        let (a, b) = self.outline(visible);
        let ink = SubcellInk::new(styles.viewport).priority(OUTLINE_PRIORITY);
        for (p, q) in [
            ((a.0, a.1), (b.0, a.1)),
            ((b.0, a.1), (b.0, b.1)),
            ((b.0, b.1), (a.0, b.1)),
            ((a.0, b.1), (a.0, a.1)),
        ] {
            raster.line(p, q, ink);
        }
        raster.paint(cx, i32::from(self.inner.x), i64::from(self.inner.y));
    }

    /// Paint the overview shaded (see the [module docs](self) and [`OverviewShading`]):
    /// background and frame, the ground tinted by `zones` (later zones win) and by the visible
    /// region, `items` blended in by coverage, then emphasised items and the outline of
    /// `visible` as dots. Drawn as [`Self::paint`] draws it when the background has no RGB
    /// value to blend.
    pub fn paint_shaded(
        &self,
        cx: &mut PaintCx<'_, '_>,
        items: impl IntoIterator<Item = OverviewItem>,
        zones: impl IntoIterator<Item = OverviewZone>,
        visible: WorldBounds,
        styles: &OverviewStyles,
        shading: &OverviewShading,
    ) {
        let rgb = |color: Option<Color>| color.and_then(Color::approximate_rgb);
        let Some(background) = rgb(styles.background.bg) else {
            self.paint(cx, items, visible, styles);
            return;
        };
        self.paint_frame(cx, styles);
        let mut pixels = Pixels::new(self.inner.width, self.inner.height, background);
        // Pixels are half cells: `scale` across, twice that down.
        let bounds = self.bounds;
        let to_pixels = |area: WorldBounds| {
            let s = self.scale;
            (
                (area.min_x - bounds.min_x) * s,
                (area.min_y - bounds.min_y) * s * 2.0,
                (area.max_x - bounds.min_x) * s,
                (area.max_y - bounds.min_y) * s * 2.0,
            )
        };
        if shading.zone_tint > 0.0 {
            for zone in zones {
                if let Some(hue) = zone.hue.approximate_rgb() {
                    let tinted = mix(background, hue, shading.zone_tint);
                    pixels.tint(to_pixels(zone.bounds), tinted, 1.0);
                }
            }
        }
        let shown = self.shown(visible);
        if let Some(color) = rgb(styles.viewport.fg).filter(|_| shading.visible_tint > 0.0) {
            pixels.tint(to_pixels(shown), color, shading.visible_tint);
        }
        let mut raster =
            SubcellRaster::new(self.inner.width, self.inner.height, SubcellMode::Braille);
        let item_color = rgb(styles.item.fg).unwrap_or(background);
        for item in items {
            if item.emphasis != OverviewEmphasis::Normal {
                self.dots(&mut raster, &item, styles);
            }
            let n = item.rect;
            pixels.cover(
                to_pixels(WorldBounds {
                    min_x: n.x,
                    min_y: n.y,
                    max_x: n.x + n.width,
                    max_y: n.y + n.height,
                }),
                rgb(item.tone).unwrap_or(item_color),
            );
        }
        self.outline_box(&mut raster, shown, shading.min_outline, styles);
        let color = |rgb: Rgb| Color::Rgb(rgb.r, rgb.g, rgb.b);
        cx.rasterize_chars(LocalRect::terminal(self.inner), |x, y| {
            let (x, y) = (u16::try_from(x).ok()?, u16::try_from(y).ok()?);
            let top = pixels.shade(x, y * 2, shading.density)?;
            let bottom = pixels.shade(x, y * 2 + 1, shading.density)?;
            if let Some((glyph, style)) = raster.glyph(x, y) {
                return Some((glyph, style.bg(color(mix(top, bottom, 0.5)))));
            }
            Some(if top == bottom {
                (' ', Style::new().bg(color(bottom)))
            } else {
                ('▀', Style::new().fg(color(top)).bg(color(bottom)))
            })
        });
    }

    /// The world region the outline shows: `visible`, overhanging the plane's bounds by at
    /// most the configured overhang.
    fn shown(&self, visible: WorldBounds) -> WorldBounds {
        let b = self.bounds;
        let overhang = self.overhang;
        WorldBounds {
            min_x: visible.min_x.max(b.min_x - overhang),
            min_y: visible.min_y.max(b.min_y - overhang),
            max_x: visible.max_x.min(b.max_x + overhang),
            max_y: visible.max_y.min(b.max_y + overhang),
        }
    }

    /// Outline `shown` with whole dots, at least `least` cells large (grown around its centre
    /// and kept on the map).
    fn outline_box(
        &self,
        raster: &mut SubcellRaster,
        shown: WorldBounds,
        least: (u16, u16),
        styles: &OverviewStyles,
    ) {
        let (from, to) = (
            self.dots_at(shown.min_x, shown.min_y),
            self.dots_at(shown.max_x, shown.max_y),
        );
        let (x0, x1) = dot_span(
            from.0,
            to.0,
            i64::from(least.0) * 2,
            i64::from(self.inner.width) * 2,
        );
        let (y0, y1) = dot_span(
            from.1,
            to.1,
            i64::from(least.1) * 4,
            i64::from(self.inner.height) * 4,
        );
        let ink = SubcellInk::new(styles.viewport).priority(OUTLINE_PRIORITY);
        for (p, q) in [
            ((x0, y0), (x1, y0)),
            ((x1, y0), (x1, y1)),
            ((x1, y1), (x0, y1)),
            ((x0, y1), (x0, y0)),
        ] {
            raster.dot_line(p, q, ink);
        }
    }

    /// Fill the overview's area with its background and draw its frame.
    fn paint_frame(&self, cx: &mut PaintCx<'_, '_>, styles: &OverviewStyles) {
        let rect = self.rect;
        if rect.width > 0 && rect.height > 0 {
            cx.fill(LocalRect::terminal(rect), " ", styles.background);
        }
        let set = styles.border_set;
        let glyph = |x: u16, y: u16, symbol: char, cx: &mut PaintCx<'_, '_>| {
            cx.write_line(
                LocalRect::terminal(Rect::new(x, y, 1, 1)),
                &Line::from_spans(vec![Span::styled(symbol.to_string(), styles.border)]),
            );
        };
        for x in rect.x..rect.right() {
            let (top, bottom) = match x {
                _ if x == rect.x => (set.top_left, set.bottom_left),
                _ if x == rect.right() - 1 => (set.top_right, set.bottom_right),
                _ => (set.horizontal, set.horizontal),
            };
            glyph(x, rect.y, top, cx);
            glyph(x, rect.bottom() - 1, bottom, cx);
        }
        for y in (rect.y + 1)..(rect.bottom() - 1) {
            glyph(rect.x, y, set.vertical, cx);
            glyph(rect.right() - 1, y, set.vertical, cx);
        }
    }

    /// World point `(x, y)` in Braille dots of the map.
    fn dots_at(&self, x: f64, y: f64) -> (f64, f64) {
        let b = self.bounds;
        (
            (x - b.min_x) * self.scale * 2.0,
            (y - b.min_y) * self.scale * 4.0,
        )
    }

    /// Draw `item` as a filled dot rectangle of at least one dot.
    fn dots(&self, raster: &mut SubcellRaster, item: &OverviewItem, styles: &OverviewStyles) {
        let n = item.rect;
        let (px, py) = self.dots_at(n.x, n.y);
        let (qx, qy) = self.dots_at(n.x + n.width, n.y + n.height);
        let ink = SubcellInk::new(item.emphasis.style(styles)).priority(item.emphasis.priority());
        // Map-sized coordinates; `as` saturates anything unexpected, which the raster clips.
        #[allow(clippy::cast_possible_truncation)]
        raster.fill_rect(
            px.floor() as i64,
            py.floor() as i64,
            (qx.floor() as i64).max(px.floor() as i64 + 1),
            (qy.floor() as i64).max(py.floor() as i64 + 1),
            ink,
        );
    }

    /// The corners of the visible region's outline, in dots (see [`Self::shown`]).
    fn outline(&self, visible: WorldBounds) -> ((f64, f64), (f64, f64)) {
        let shown = self.shown(visible);
        (
            self.dots_at(shown.min_x, shown.min_y),
            self.dots_at(shown.max_x, shown.max_y),
        )
    }
}

/// The whole dots `from..to` covers (at least one), grown around its centre to at least `least`
/// dots and shifted onto `0..len` where it fits.
fn dot_span(from: f64, to: f64, least: i64, len: i64) -> (i64, i64) {
    // Map-sized dot coordinates; `as` saturates anything unexpected.
    #[allow(clippy::cast_possible_truncation)]
    let (mut lo, mut hi) = (from.floor() as i64, to.ceil() as i64 - 1);
    hi = hi.max(lo);
    let grow = least - (hi - lo + 1);
    if grow > 0 {
        lo -= grow / 2;
        hi += grow - grow / 2;
    }
    let shift = (-lo).max(0) - (hi - (len - 1)).max(0);
    (lo + shift, hi + shift)
}

/// A shaded overview's pixels, two per cell down: each pixel's ground and how much of it items
/// cover, with their colour weighted by coverage.
struct Pixels {
    width: u32,
    height: u32,
    ground: Vec<Rgb>,
    cover: Vec<(f64, [f64; 3])>,
}

impl Pixels {
    /// The pixels of a `width` × `height` cell map, every ground `background`.
    fn new(width: u16, height: u16, background: Rgb) -> Self {
        let (width, height) = (u32::from(width), u32::from(height) * 2);
        let len = usize::try_from(width * height).unwrap_or(0);
        Self {
            width,
            height,
            ground: vec![background; len],
            cover: vec![(0.0, [0.0; 3]); len],
        }
    }

    /// The pixel at `(x, y)`'s index, when it is on the map.
    fn index(&self, x: u32, y: u32) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| usize::try_from(y * self.width + x).ok())
            .flatten()
    }

    /// The pixels `lo..hi` touches along an axis of `len`, clamped to it.
    fn touched(lo: f64, hi: f64, len: u32) -> std::ops::Range<u32> {
        Self::clamped(lo.floor(), len)..Self::clamped(hi.ceil(), len)
    }

    /// The pixels whose centres `lo..hi` holds along an axis of `len`, clamped to it.
    fn centred(lo: f64, hi: f64, len: u32) -> std::ops::Range<u32> {
        Self::clamped((lo - 0.5).ceil(), len)..Self::clamped((hi - 0.5).ceil(), len)
    }

    /// Whole pixel coordinate `at` clamped to `0..=len`.
    fn clamped(at: f64, len: u32) -> u32 {
        // Clamped to the axis before converting.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let at = at.clamp(0.0, f64::from(len)) as u32;
        at
    }

    /// Blend the ground of the pixels whose centres `rect` holds toward `toward` by `amount`.
    fn tint(&mut self, (x0, y0, x1, y1): (f64, f64, f64, f64), toward: Rgb, amount: f64) {
        let (columns, rows) = (
            Self::centred(x0, x1, self.width),
            Self::centred(y0, y1, self.height),
        );
        for y in rows {
            for x in columns.clone() {
                if let Some(index) = self.index(x, y) {
                    self.ground[index] = mix(self.ground[index], toward, amount);
                }
            }
        }
    }

    /// Add `rect`'s coverage in `color` to the pixels it overlaps. A rectangle smaller than a
    /// pixel still adds its area, so tiny items add up.
    fn cover(&mut self, (x0, y0, x1, y1): (f64, f64, f64, f64), color: Rgb) {
        let channels = [f64::from(color.r), f64::from(color.g), f64::from(color.b)];
        let overlap = |lo: f64, hi: f64, at: u32| {
            let at = f64::from(at);
            (hi.min(at + 1.0) - lo.max(at)).max(0.0)
        };
        for y in Self::touched(y0, y1, self.height) {
            let down = overlap(y0, y1, y);
            for x in Self::touched(x0, x1, self.width) {
                let area = overlap(x0, x1, x) * down;
                if let Some(index) = self.index(x, y) {
                    let (covered, sum) = &mut self.cover[index];
                    *covered += area;
                    for (total, channel) in sum.iter_mut().zip(channels) {
                        *total = channel.mul_add(area, *total);
                    }
                }
            }
        }
    }

    /// The colour of pixel `(x, y)`: its ground, blended toward its items' colour by
    /// `density` (see [`OverviewShading::density`]).
    fn shade(&self, x: u16, y: u16, (sparse, full): (f64, f64)) -> Option<Rgb> {
        let index = self.index(u32::from(x), u32::from(y))?;
        let ground = self.ground[index];
        let (covered, sum) = self.cover[index];
        if covered <= 0.0 {
            return Some(ground);
        }
        let tone = Rgb::new(
            channel(sum[0] / covered),
            channel(sum[1] / covered),
            channel(sum[2] / covered),
        );
        Some(mix(
            ground,
            tone,
            (full - sparse).mul_add(covered.min(1.0), sparse),
        ))
    }
}

/// A colour channel from an average.
const fn channel(value: f64) -> u8 {
    // Clamped to 0..=255 before converting.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let out = value.round().clamp(0.0, 255.0) as u8;
    out
}
