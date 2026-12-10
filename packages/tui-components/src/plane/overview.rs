//! The overview: a small map of the whole plane with the visible region outlined.
//!
//! [`OverviewLayout::compute`] decides whether an overview is shown (only when the plane does
//! not fit the viewport and the viewport is large enough) and where: in the viewport's top-right
//! corner, sized to keep the plane's aspect. [`OverviewLayout::paint`] fills it, frames it,
//! draws every item as a filled sub-cell rectangle (at least one dot) and outlines the visible
//! region, on a Braille [`SubcellRaster`]. [`OverviewLayout::jump`] maps a pointer cell inside
//! it back to the world point to center on.

use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitId, HitRegion};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::subcell::{SubcellInk, SubcellMode, SubcellRaster};
use bmux_tui::text::{Line, Span};

use super::geometry::{WorldBounds, WorldRect};
use super::styles::OverviewStyles;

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
}

impl OverviewItem {
    /// An item at `rect` with `emphasis`.
    #[must_use]
    pub const fn new(rect: WorldRect, emphasis: OverviewEmphasis) -> Self {
        Self { rect, emphasis }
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
        let mut raster =
            SubcellRaster::new(self.inner.width, self.inner.height, SubcellMode::Braille);
        let b = self.bounds;
        let scale = self.scale;
        let to = |x: f64, y: f64| ((x - b.min_x) * scale * 2.0, (y - b.min_y) * scale * 4.0);
        for item in items {
            let n = item.rect;
            let (px, py) = to(n.x, n.y);
            let (qx, qy) = to(n.x + n.width, n.y + n.height);
            let ink =
                SubcellInk::new(item.emphasis.style(styles)).priority(item.emphasis.priority());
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
        let overhang = self.overhang;
        let (ax, ay) = to(
            visible.min_x.max(b.min_x - overhang),
            visible.min_y.max(b.min_y - overhang),
        );
        let (bx, by) = to(
            visible.max_x.min(b.max_x + overhang),
            visible.max_y.min(b.max_y + overhang),
        );
        let ink = SubcellInk::new(styles.viewport).priority(OUTLINE_PRIORITY);
        for (p, q) in [
            ((ax, ay), (bx, ay)),
            ((bx, ay), (bx, by)),
            ((bx, by), (ax, by)),
            ((ax, by), (ax, ay)),
        ] {
            raster.line(p, q, ink);
        }
        raster.paint(cx, i32::from(self.inner.x), i64::from(self.inner.y));
    }
}
