//! Lightweight deterministic canvas component.
//!
//! Composition is intentionally simple and deterministic. Rasterized geometry is
//! applied in component order: lines, rectangles, circles, then points when
//! [`CanvasExplicitMarkers::Rasterize`] is selected. Overlapping rasterized
//! sub-cells keep the combined coverage mask, while the most recently written
//! shape style becomes the cell style. With the default
//! [`CanvasExplicitMarkers::Preserve`] policy, point markers are terminal-cell
//! overlays written after rasterized geometry, so the point marker and style win
//! for that cell.
//!
//! Shapes are drawn into a [`SubcellRaster`] at Braille resolution (2 × 4 dots per
//! cell) and composed per cell by [`CanvasGlyphPreference`]. Lines and rectangle
//! outlines join their mapped corner dots with Bresenham's algorithm
//! ([`SubcellRaster::dot_line`]). By default ([`CanvasClipping::Drop`]) a line or
//! rectangle with a corner outside [`CanvasBounds`] is not drawn at all;
//! [`CanvasClipping::Clip`] draws its visible part instead, leaving shapes inside the
//! bounds exactly as they are.

use std::collections::BTreeMap;

use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::subcell::{BlockSubstitution, SubcellInk, SubcellMode, SubcellRaster};

/// Canvas coordinate bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasBounds {
    /// Minimum x value.
    pub x_min: f64,
    /// Maximum x value.
    pub x_max: f64,
    /// Minimum y value.
    pub y_min: f64,
    /// Maximum y value.
    pub y_max: f64,
}

impl CanvasBounds {
    /// Create canvas bounds.
    #[must_use]
    pub const fn new(x_min: f64, x_max: f64, y_min: f64, y_max: f64) -> Self {
        Self {
            x_min,
            x_max,
            y_min,
            y_max,
        }
    }
}

/// How explicit point markers are composed with rasterized geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasExplicitMarkers {
    /// Preserve point marker strings as terminal-cell overlays.
    Preserve,
    /// Rasterize points into the same sub-cell coverage buffer as geometry.
    Rasterize,
}

/// Glyph family preference used by the final per-cell compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasGlyphPreference {
    /// Pick the most compact exact glyph per cell, falling back to Braille.
    Auto,
    /// Prefer half-block glyphs when the cell can be represented exactly.
    PreferHalfBlock,
    /// Prefer quadrant glyphs when the cell can be represented exactly.
    PreferQuadrant,
    /// Prefer Braille for all non-explicit sub-cell coverage.
    PreferBraille,
}

/// How lines and rectangles reaching outside the canvas bounds are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CanvasClipping {
    /// Skip a line or rectangle with a corner outside the bounds (the original behavior).
    #[default]
    Drop,
    /// Draw the part inside the bounds: the shape is mapped onto the canvas's dot grid as if
    /// the grid went on forever and clipped there. Shapes wholly inside the bounds draw
    /// exactly as with [`Self::Drop`].
    Clip,
}

/// Canvas rendering policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanvasPolicy {
    /// Explicit point marker handling.
    pub explicit_markers: CanvasExplicitMarkers,
    /// Final glyph selection preference.
    pub glyph_preference: CanvasGlyphPreference,
    /// Handling of lines and rectangles reaching outside the bounds.
    pub clipping: CanvasClipping,
}

impl CanvasPolicy {
    /// Automatic mixed-glyph canvas policy.
    #[must_use]
    pub const fn auto() -> Self {
        Self {
            explicit_markers: CanvasExplicitMarkers::Preserve,
            glyph_preference: CanvasGlyphPreference::Auto,
            clipping: CanvasClipping::Drop,
        }
    }

    /// Draw the visible part of lines and rectangles reaching outside the bounds instead of
    /// skipping them ([`CanvasClipping::Clip`]).
    #[must_use]
    pub const fn clip_to_bounds(mut self) -> Self {
        self.clipping = CanvasClipping::Clip;
        self
    }

    /// Rasterize point markers into coverage instead of preserving marker strings.
    #[must_use]
    pub const fn rasterized_points(mut self) -> Self {
        self.explicit_markers = CanvasExplicitMarkers::Rasterize;
        self
    }

    /// Prefer half-block glyphs when representable exactly.
    #[must_use]
    pub const fn prefer_half_block(mut self) -> Self {
        self.glyph_preference = CanvasGlyphPreference::PreferHalfBlock;
        self
    }

    /// Prefer quadrant glyphs when representable exactly.
    #[must_use]
    pub const fn prefer_quadrant(mut self) -> Self {
        self.glyph_preference = CanvasGlyphPreference::PreferQuadrant;
        self
    }

    /// Prefer Braille glyphs for sub-cell coverage.
    #[must_use]
    pub const fn prefer_braille(mut self) -> Self {
        self.glyph_preference = CanvasGlyphPreference::PreferBraille;
        self
    }
}

impl Default for CanvasPolicy {
    fn default() -> Self {
        Self::auto()
    }
}

/// One canvas point shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasPoint<'a> {
    /// X coordinate.
    pub x: f64,
    /// Y coordinate.
    pub y: f64,
    /// Marker symbol.
    pub marker: &'a str,
    /// Point style.
    pub style: Style,
}

impl<'a> CanvasPoint<'a> {
    /// Create a point with a marker.
    #[must_use]
    pub const fn new(x: f64, y: f64, marker: &'a str) -> Self {
        Self {
            x,
            y,
            marker,
            style: Style::new(),
        }
    }

    /// Return this point with style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
}

/// One canvas line shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasLine {
    /// Start x coordinate.
    pub x0: f64,
    /// Start y coordinate.
    pub y0: f64,
    /// End x coordinate.
    pub x1: f64,
    /// End y coordinate.
    pub y1: f64,
    /// Line style.
    pub style: Style,
}

impl CanvasLine {
    /// Create a canvas line.
    #[must_use]
    pub const fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x0,
            y0,
            x1,
            y1,
            style: Style::new(),
        }
    }

    /// Return this line with style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
}

/// Canvas rectangle rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasRectMode {
    /// Draw only rectangle edges.
    Outline,
    /// Fill the rectangle area.
    Fill,
}

/// One canvas rectangle shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasRect {
    /// Minimum x coordinate.
    pub x0: f64,
    /// Minimum y coordinate.
    pub y0: f64,
    /// Maximum x coordinate.
    pub x1: f64,
    /// Maximum y coordinate.
    pub y1: f64,
    /// Rectangle style.
    pub style: Style,
    /// Rectangle rendering mode.
    pub mode: CanvasRectMode,
}

impl CanvasRect {
    /// Create a canvas rectangle outline.
    #[must_use]
    pub const fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x0,
            y0,
            x1,
            y1,
            style: Style::new(),
            mode: CanvasRectMode::Outline,
        }
    }

    /// Return this rectangle with style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// Return this rectangle filled.
    #[must_use]
    pub const fn fill(mut self) -> Self {
        self.mode = CanvasRectMode::Fill;
        self
    }
}

/// One canvas circle shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasCircle {
    /// Center x coordinate.
    pub x: f64,
    /// Center y coordinate.
    pub y: f64,
    /// Radius in canvas coordinates.
    pub radius: f64,
    /// Circle style.
    pub style: Style,
    /// Whether to fill the circle.
    pub filled: bool,
}

impl CanvasCircle {
    /// Create a canvas circle outline.
    #[must_use]
    pub const fn new(x: f64, y: f64, radius: f64) -> Self {
        Self {
            x,
            y,
            radius,
            style: Style::new(),
            filled: false,
        }
    }

    /// Return this circle with style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// Return this circle filled.
    #[must_use]
    pub const fn fill(mut self) -> Self {
        self.filled = true;
        self
    }
}

/// Deterministic canvas over caller-owned shapes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Canvas<'a> {
    points: &'a [CanvasPoint<'a>],
    lines: &'a [CanvasLine],
    rects: &'a [CanvasRect],
    circles: &'a [CanvasCircle],
    bounds: CanvasBounds,
    style: Style,
    policy: CanvasPolicy,
}

impl<'a> Canvas<'a> {
    /// Create a canvas.
    #[must_use]
    pub const fn new(points: &'a [CanvasPoint<'a>], bounds: CanvasBounds) -> Self {
        Self {
            points,
            lines: &[],
            rects: &[],
            circles: &[],
            bounds,
            style: Style::new(),
            policy: CanvasPolicy::auto(),
        }
    }

    /// Return this canvas with rendering policy.
    #[must_use]
    pub const fn policy(mut self, policy: CanvasPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Return this canvas with fallback style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// Return this canvas with line shapes.
    #[must_use]
    pub const fn lines(mut self, lines: &'a [CanvasLine]) -> Self {
        self.lines = lines;
        self
    }

    /// Return this canvas with rectangle shapes.
    #[must_use]
    pub const fn rects(mut self, rects: &'a [CanvasRect]) -> Self {
        self.rects = rects;
        self
    }

    /// Return this canvas with circle shapes.
    #[must_use]
    pub const fn circles(mut self, circles: &'a [CanvasCircle]) -> Self {
        self.circles = circles;
        self
    }

    /// Map a canvas point into an area cell.
    #[must_use]
    pub fn map_point(&self, area: Rect, x: f64, y: f64) -> Option<(u16, u16)> {
        map_point(area, self.bounds, x, y)
    }

    fn raster(&self, area: Rect) -> Option<CanvasRaster<'a>> {
        let mut raster = CanvasRaster::new(area, self.bounds, self.policy)?;
        for line in self.lines {
            raster.draw_line(*line, style_or(line.style, self.style));
        }
        for rect in self.rects {
            raster.draw_rect(*rect, style_or(rect.style, self.style));
        }
        for circle in self.circles {
            raster.draw_circle(*circle, style_or(circle.style, self.style));
        }
        for point in self.points {
            let style = style_or(point.style, self.style);
            match self.policy.explicit_markers {
                CanvasExplicitMarkers::Preserve => {
                    if let Some((dot_x, dot_y)) = raster.map_point(point.x, point.y) {
                        raster.set_symbol(dot_x / 2, dot_y / 4, point.marker, style);
                    }
                }
                CanvasExplicitMarkers::Rasterize => {
                    if let Some((dot_x, dot_y)) = raster.map_point(point.x, point.y) {
                        raster.set_dot(dot_x, dot_y, style);
                    }
                }
            }
        }
        Some(raster)
    }
}

impl Component for Canvas<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("canvas"),
            constraints.constrain(LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or_default(),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = layout.size.width;
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        let Some(raster) = self.raster(Rect::new(
            0,
            0,
            width.try_into().unwrap_or(u16::MAX),
            height,
        )) else {
            return;
        };
        cx.rasterize(
            LocalRect::new(0, 0, width.try_into().unwrap_or(u16::MAX), height),
            |x, y| {
                let x = u16::try_from(x).ok()?;
                let y = u16::try_from(y).ok()?;
                raster.output_cell(x, y)
            },
        );
    }
}

#[derive(Debug, Clone, PartialEq)]
struct CanvasRaster<'a> {
    area: Rect,
    bounds: CanvasBounds,
    clipping: CanvasClipping,
    /// Dot counts as the canvas maps them (saturating, like the cell area).
    dot_width: u16,
    dot_height: u16,
    raster: SubcellRaster,
    /// Point markers written over rasterized geometry, by cell.
    markers: BTreeMap<(u16, u16), (&'a str, Style)>,
}

impl<'a> CanvasRaster<'a> {
    fn new(area: Rect, bounds: CanvasBounds, policy: CanvasPolicy) -> Option<Self> {
        if area.is_empty() || bounds.x_min >= bounds.x_max || bounds.y_min >= bounds.y_max {
            return None;
        }
        let substitution = match policy.glyph_preference {
            CanvasGlyphPreference::Auto | CanvasGlyphPreference::PreferHalfBlock => {
                BlockSubstitution::HalfBlockFirst
            }
            CanvasGlyphPreference::PreferQuadrant => BlockSubstitution::QuadrantFirst,
            CanvasGlyphPreference::PreferBraille => BlockSubstitution::None,
        };
        Some(Self {
            area,
            bounds,
            clipping: policy.clipping,
            dot_width: area.width.saturating_mul(2),
            dot_height: area.height.saturating_mul(4),
            raster: SubcellRaster::new(area.width, area.height, SubcellMode::Braille)
                .substitution(substitution),
            markers: BTreeMap::new(),
        })
    }

    fn map_point(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        if x < self.bounds.x_min
            || x > self.bounds.x_max
            || y < self.bounds.y_min
            || y > self.bounds.y_max
        {
            return None;
        }
        let (x_scaled, y_scaled) = self.scaled(x, y);
        Some((
            rounded_u16(x_scaled).min(self.dot_width.saturating_sub(1)),
            rounded_u16(y_scaled).min(self.dot_height.saturating_sub(1)),
        ))
    }

    /// The dot nearest `(x, y)` on the canvas's dot scale, even outside its bounds.
    fn map_point_unbounded(&self, x: f64, y: f64) -> Option<(i64, i64)> {
        if let Some((dot_x, dot_y)) = self.map_point(x, y) {
            return Some((i64::from(dot_x), i64::from(dot_y)));
        }
        let (x_scaled, y_scaled) = self.scaled(x, y);
        Some((rounded_i64(x_scaled)?, rounded_i64(y_scaled)?))
    }

    fn scaled(&self, x: f64, y: f64) -> (f64, f64) {
        let x_span = self.bounds.x_max - self.bounds.x_min;
        let y_span = self.bounds.y_max - self.bounds.y_min;
        (
            (x - self.bounds.x_min) / x_span * f64::from(self.dot_width.saturating_sub(1)),
            (self.bounds.y_max - y) / y_span * f64::from(self.dot_height.saturating_sub(1)),
        )
    }

    fn set_symbol(&mut self, cell_x: u16, cell_y: u16, symbol: &'a str, style: Style) {
        if cell_x < self.area.width && cell_y < self.area.height {
            self.markers.insert((cell_x, cell_y), (symbol, style));
        }
    }

    fn set_dot(&mut self, x: u16, y: u16, style: Style) {
        self.raster
            .dot(i64::from(x), i64::from(y), SubcellInk::new(style));
    }

    fn draw_line(&mut self, line: CanvasLine, style: Style) {
        let ink = SubcellInk::new(style);
        if let (Some(start), Some(end)) = (
            self.map_point(line.x0, line.y0),
            self.map_point(line.x1, line.y1),
        ) {
            self.raster.dot_line(
                (i64::from(start.0), i64::from(start.1)),
                (i64::from(end.0), i64::from(end.1)),
                ink,
            );
        } else if self.clipping == CanvasClipping::Clip
            && let (Some(start), Some(end)) = (
                self.map_point_unbounded(line.x0, line.y0),
                self.map_point_unbounded(line.x1, line.y1),
            )
        {
            self.raster.dot_line(start, end, ink);
        }
    }

    fn draw_rect(&mut self, rect: CanvasRect, style: Style) {
        let corners = if let (Some(a), Some(b)) = (
            self.map_point(rect.x0, rect.y0),
            self.map_point(rect.x1, rect.y1),
        ) {
            (
                (i64::from(a.0), i64::from(a.1)),
                (i64::from(b.0), i64::from(b.1)),
            )
        } else if self.clipping == CanvasClipping::Clip
            && let (Some(a), Some(b)) = (
                self.map_point_unbounded(rect.x0, rect.y0),
                self.map_point_unbounded(rect.x1, rect.y1),
            )
        {
            (a, b)
        } else {
            return;
        };
        let ((ax, ay), (bx, by)) = corners;
        let (x_min, x_max, y_min, y_max) = (ax.min(bx), ax.max(bx), ay.min(by), ay.max(by));
        let ink = SubcellInk::new(style);
        if matches!(rect.mode, CanvasRectMode::Fill) {
            self.raster.fill_rect(
                x_min,
                y_min,
                x_max.saturating_add(1),
                y_max.saturating_add(1),
                ink,
            );
        } else {
            self.raster.dot_line((x_min, y_min), (x_max, y_min), ink);
            self.raster.dot_line((x_max, y_min), (x_max, y_max), ink);
            self.raster.dot_line((x_max, y_max), (x_min, y_max), ink);
            self.raster.dot_line((x_min, y_max), (x_min, y_min), ink);
        }
    }

    /// Circles are tested in canvas coordinates (which may scale x and y differently), so
    /// they keep their own coverage test rather than the raster's dot-space circle.
    fn draw_circle(&mut self, circle: CanvasCircle, style: Style) {
        if circle.radius <= 0.0 {
            return;
        }
        let x_step = (self.bounds.x_max - self.bounds.x_min) / f64::from(self.dot_width.max(1));
        let y_step = (self.bounds.y_max - self.bounds.y_min) / f64::from(self.dot_height.max(1));
        let tolerance = x_step.max(y_step).max(f64::EPSILON);
        let (bounds, dot_width, dot_height) = (self.bounds, self.dot_width, self.dot_height);
        self.raster.fill_where(SubcellInk::new(style), |x, y| {
            let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) else {
                return false;
            };
            if x >= dot_width || y >= dot_height {
                return false;
            }
            let (canvas_x, canvas_y) = dot_center(bounds, dot_width, dot_height, x, y);
            let distance = (canvas_x - circle.x).hypot(canvas_y - circle.y);
            if circle.filled {
                distance <= circle.radius
            } else {
                (distance - circle.radius).abs() <= tolerance
            }
        });
    }

    fn output_cell(&self, cell_x: u16, cell_y: u16) -> Option<(String, Style)> {
        if let Some((symbol, style)) = self.markers.get(&(cell_x, cell_y)) {
            return Some(((*symbol).to_owned(), *style));
        }
        self.raster
            .glyph(cell_x, cell_y)
            .map(|(glyph, style)| (glyph.to_string(), style))
    }
}

/// The canvas coordinates of dot `(x, y)` on a `dot_width × dot_height` grid spanning `bounds`.
fn dot_center(bounds: CanvasBounds, dot_width: u16, dot_height: u16, x: u16, y: u16) -> (f64, f64) {
    let x_ratio = if dot_width <= 1 {
        0.5
    } else {
        f64::from(x) / f64::from(dot_width.saturating_sub(1))
    };
    let y_ratio = if dot_height <= 1 {
        0.5
    } else {
        f64::from(y) / f64::from(dot_height.saturating_sub(1))
    };
    (
        x_ratio.mul_add(bounds.x_max - bounds.x_min, bounds.x_min),
        y_ratio.mul_add(-(bounds.y_max - bounds.y_min), bounds.y_max),
    )
}

fn style_or(style: Style, fallback: Style) -> Style {
    if style == Style::new() {
        fallback
    } else {
        style
    }
}

fn map_point(area: Rect, bounds: CanvasBounds, x: f64, y: f64) -> Option<(u16, u16)> {
    if area.is_empty() || bounds.x_min >= bounds.x_max || bounds.y_min >= bounds.y_max {
        return None;
    }
    if x < bounds.x_min || x > bounds.x_max || y < bounds.y_min || y > bounds.y_max {
        return None;
    }
    let x_span = bounds.x_max - bounds.x_min;
    let y_span = bounds.y_max - bounds.y_min;
    let x_scaled = (x - bounds.x_min) / x_span * f64::from(area.width.saturating_sub(1));
    let y_scaled = (bounds.y_max - y) / y_span * f64::from(area.height.saturating_sub(1));
    Some((
        rounded_u16(x_scaled).min(area.width.saturating_sub(1)),
        rounded_u16(y_scaled).min(area.height.saturating_sub(1)),
    ))
}

// Clamped to 0..=u16::MAX before the cast.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn rounded_u16(value: f64) -> u16 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= f64::from(u16::MAX) {
        u16::MAX
    } else {
        value.round() as u16
    }
}

/// The nearest integer to a finite `value`; `as` saturates far-off values, which the raster
/// clips.
fn rounded_i64(value: f64) -> Option<i64> {
    // Saturating on purpose: the raster clips the stroke to its own extent.
    #[allow(clippy::cast_possible_truncation)]
    value.is_finite().then(|| value.round() as i64)
}

#[cfg(test)]
mod parity_tests;

#[cfg(test)]
mod tests {
    use super::{
        Canvas, CanvasBounds, CanvasCircle, CanvasExplicitMarkers, CanvasLine, CanvasPoint,
        CanvasPolicy, CanvasRect,
    };
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, LayoutCx};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect};
    use bmux_tui::paint::{LocalRect, PaintCx};
    use bmux_tui::style::{Color, Style};
    use bmux_tui::subcell::SubcellRaster;

    trait CanvasTestRender {
        fn render(&self, area: Rect, frame: &mut Frame<'_>);
    }

    impl CanvasTestRender for Canvas<'_> {
        fn render(&self, area: Rect, frame: &mut Frame<'_>) {
            let layout = self.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
            PaintCx::new(frame).with_child(
                i32::from(area.x),
                i64::from(area.y),
                LocalRect::new(0, 0, area.width, area.height),
                |cx| self.paint(&layout, cx),
            );
        }
    }

    #[test]
    fn component_paint_clips_raster_output_to_the_scoped_viewport() {
        let points = [CanvasPoint::new(1.0, 0.0, "x")];
        let canvas = Canvas::new(&points, CanvasBounds::new(0.0, 1.0, 0.0, 1.0));
        let layout = canvas.layout(
            Constraints::tight(bmux_tui::geometry::Size::new(2, 2)),
            &mut LayoutCx::new(),
        );
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 2));
        let mut frame = Frame::new(&mut buffer);

        PaintCx::new(&mut frame).with_child(1, 0, LocalRect::new(0, 0, 1, 2), |cx| {
            canvas.paint(&layout, cx);
        });

        assert_eq!(
            frame
                .buffer()
                .get(Point::new(1, 1))
                .map(|cell| cell.symbol.as_str()),
            Some(" ")
        );
        assert_eq!(
            frame
                .buffer()
                .get(Point::new(2, 1))
                .map(|cell| cell.symbol.as_str()),
            Some(" ")
        );
    }

    #[test]
    fn maps_canvas_coordinates_to_cells() {
        let canvas = Canvas::new(&[], CanvasBounds::new(0.0, 10.0, 0.0, 10.0));

        assert_eq!(
            canvas.map_point(Rect::new(0, 0, 11, 11), 0.0, 10.0),
            Some((0, 0))
        );
        assert_eq!(
            canvas.map_point(Rect::new(0, 0, 11, 11), 10.0, 0.0),
            Some((10, 10))
        );
        assert_eq!(canvas.map_point(Rect::new(0, 0, 11, 11), -1.0, 0.0), None);
    }

    #[test]
    fn rasterized_overlaps_use_last_shape_style_and_combined_mask() {
        let red = Style::new().fg(Color::Red);
        let blue = Style::new().fg(Color::Blue);
        let lines = [
            CanvasLine::new(0.0, 1.0, 0.0, 1.0).style(red),
            CanvasLine::new(1.0, 1.0, 1.0, 1.0).style(blue),
        ];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);

        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .lines(&lines)
            .policy(CanvasPolicy::auto().rasterized_points())
            .render(Rect::new(0, 0, 1, 1), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("⠉"));
        assert_eq!(
            frame.buffer().get(Point::new(0, 0)).map(|cell| cell.style),
            Some(blue)
        );
    }

    #[test]
    fn explicit_point_marker_overlays_rasterized_geometry() {
        let red = Style::new().fg(Color::Red);
        let blue = Style::new().fg(Color::Blue);
        let points = [CanvasPoint::new(0.0, 1.0, "p").style(blue)];
        let rects = [CanvasRect::new(0.0, 1.0, 0.0, 1.0).style(red)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);

        Canvas::new(&points, CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .rects(&rects)
            .render(Rect::new(0, 0, 1, 1), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("p"));
        assert_eq!(
            frame.buffer().get(Point::new(0, 0)).map(|cell| cell.style),
            Some(blue)
        );
    }

    #[test]
    fn preserves_point_markers_by_default() {
        let points = [
            CanvasPoint::new(0.0, 1.0, "●"),
            CanvasPoint::new(1.0, 0.0, "◆"),
        ];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        let mut frame = Frame::new(&mut buffer);

        Canvas::new(&points, CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .render(Rect::new(0, 0, 2, 1), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("●◆"));
    }

    #[test]
    fn auto_composes_full_half_quadrant_and_braille_cells() {
        let full = [CanvasRect::new(0.0, 0.0, 1.0, 1.0).fill()];
        let mut full_buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut full_frame = Frame::new(&mut full_buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .rects(&full)
            .policy(CanvasPolicy::auto().rasterized_points())
            .render(Rect::new(0, 0, 1, 1), &mut full_frame);
        assert_eq!(full_frame.buffer().row_symbols(0).as_deref(), Some("█"));

        let top = [CanvasRect::new(0.0, 0.5, 1.0, 1.0).fill()];
        let mut top_buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut top_frame = Frame::new(&mut top_buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .rects(&top)
            .render(Rect::new(0, 0, 1, 1), &mut top_frame);
        assert_eq!(top_frame.buffer().row_symbols(0).as_deref(), Some("▀"));

        let left = [CanvasRect::new(0.0, 0.0, 0.0, 1.0)];
        let mut left_buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut left_frame = Frame::new(&mut left_buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .rects(&left)
            .render(Rect::new(0, 0, 1, 1), &mut left_frame);
        assert_eq!(left_frame.buffer().row_symbols(0).as_deref(), Some("▌"));

        let diagonal = [CanvasLine::new(0.0, 0.0, 1.0, 1.0)];
        let mut diagonal_buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut diagonal_frame = Frame::new(&mut diagonal_buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .lines(&diagonal)
            .render(Rect::new(0, 0, 1, 1), &mut diagonal_frame);
        assert_eq!(diagonal_frame.buffer().row_symbols(0).as_deref(), Some("⡜"));
    }

    #[test]
    fn preferences_use_same_raster_pipeline() {
        let diagonal = [CanvasLine::new(0.0, 0.0, 1.0, 1.0)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);

        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .lines(&diagonal)
            .policy(CanvasPolicy::auto().prefer_braille())
            .render(Rect::new(0, 0, 1, 1), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("⡜"));
    }

    #[test]
    fn rasterized_points_share_coverage_and_style() {
        let point_style = Style::new().fg(Color::Red);
        let points = [CanvasPoint::new(0.0, 1.0, "●").style(point_style)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);

        Canvas::new(&points, CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .policy(CanvasPolicy {
                explicit_markers: CanvasExplicitMarkers::Rasterize,
                ..CanvasPolicy::auto().prefer_braille()
            })
            .render(Rect::new(0, 0, 1, 1), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("⠁"));
        assert_eq!(
            frame.buffer().get(Point::new(0, 0)).map(|cell| cell.style),
            Some(point_style)
        );
    }

    #[test]
    fn renders_filled_rectangles_and_circles_before_points() {
        let points = [CanvasPoint::new(2.0, 2.0, "p")];
        let rects = [CanvasRect::new(0.0, 0.0, 1.0, 1.0).fill()];
        let circles = [CanvasCircle::new(2.0, 2.0, 1.0).fill()];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 5));
        let mut frame = Frame::new(&mut buffer);

        Canvas::new(&points, CanvasBounds::new(0.0, 4.0, 0.0, 4.0))
            .rects(&rects)
            .circles(&circles)
            .render(Rect::new(0, 0, 5, 5), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(Point::new(0, 4))
                .map(|cell| cell.symbol.as_str()),
            Some("█")
        );
        assert!(frame.buffer().get(Point::new(2, 1)).is_some());
        assert_eq!(
            frame
                .buffer()
                .get(Point::new(2, 2))
                .map(|cell| cell.symbol.as_str()),
            Some("p")
        );
    }

    #[test]
    fn clips_out_of_bounds_and_handles_tiny_areas() {
        let points = [CanvasPoint::new(2.0, 2.0, "x")];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 0, 0));
        let mut frame = Frame::new(&mut buffer);
        let canvas = Canvas::new(&points, CanvasBounds::new(0.0, 1.0, 0.0, 1.0));

        assert_eq!(canvas.map_point(Rect::new(0, 0, 2, 2), 2.0, 2.0), None);
        canvas.render(Rect::new(0, 0, 0, 0), &mut frame);
    }

    #[test]
    fn clipping_draws_the_visible_part_of_shapes_reaching_outside() {
        let lines = [CanvasLine::new(-1.0, 0.5, 2.0, 0.5)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        let mut frame = Frame::new(&mut buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .lines(&lines)
            .policy(CanvasPolicy::auto().clip_to_bounds())
            .render(Rect::new(0, 0, 4, 2), &mut frame);
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("    "));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("⠉⠉⠉⠉"));

        let rects = [CanvasRect::new(-5.0, -5.0, 0.5, 0.5).fill()];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        let mut frame = Frame::new(&mut buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .rects(&rects)
            .policy(CanvasPolicy::auto().clip_to_bounds())
            .render(Rect::new(0, 0, 2, 1), &mut frame);
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("⣤⡄"));

        // Far-off corners cost only the visible part.
        let lines = [CanvasLine::new(-1e300, 0.5, 1e300, 0.5)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        let mut frame = Frame::new(&mut buffer);
        Canvas::new(&[], CanvasBounds::new(0.0, 1.0, 0.0, 1.0))
            .lines(&lines)
            .policy(CanvasPolicy::auto().clip_to_bounds())
            .render(Rect::new(0, 0, 4, 2), &mut frame);
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("⠉⠉⠉⠉"));
    }

    #[test]
    fn raster_is_sized_to_the_painted_area() {
        let canvas = Canvas::new(&[], CanvasBounds::new(0.0, 1e9, 0.0, 1e9));
        let raster = canvas.raster(Rect::new(0, 0, 7, 3)).expect("a raster");
        assert_eq!(raster.raster.cell_count(), 21);
        let _: &SubcellRaster = &raster.raster;
    }
}
