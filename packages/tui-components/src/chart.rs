//! Lightweight generic chart component.

use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, display_width};
use bmux_tui::style::{Color, Style};
use bmux_tui::subcell::{SubcellInk, SubcellMode, SubcellRaster};
use bmux_tui::text::truncate_line_to_display_width;
use bmux_tui::text_width::truncate_to_display_width;

/// The marker datasets start with.
///
/// Line datasets that keep it are stroked in Braille dots (two across and four
/// down per cell), so lines read as lines rather than as rows of separate
/// markers; a custom marker draws whole cells.
pub const DEFAULT_MARKER: &str = "•";

/// One chart point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartPoint {
    /// X coordinate.
    pub x: f64,
    /// Y coordinate.
    pub y: f64,
}

impl ChartPoint {
    /// Create a chart point.
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Chart dataset rendering kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartDatasetKind {
    /// Render independent point markers.
    Scatter,
    /// Render point markers connected by simple line segments.
    Line,
}

/// One named chart dataset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartDataset<'a> {
    /// Dataset name.
    pub name: &'a str,
    /// Caller-owned points.
    pub points: &'a [ChartPoint],
    /// Dataset kind.
    pub kind: ChartDatasetKind,
    /// Marker symbol.
    pub marker: &'a str,
    /// Dataset style.
    pub style: Style,
}

impl<'a> ChartDataset<'a> {
    /// Create a scatter dataset.
    #[must_use]
    pub const fn scatter(name: &'a str, points: &'a [ChartPoint]) -> Self {
        Self {
            name,
            points,
            kind: ChartDatasetKind::Scatter,
            marker: DEFAULT_MARKER,
            style: Style::new(),
        }
    }

    /// Create a line dataset.
    #[must_use]
    pub const fn line(name: &'a str, points: &'a [ChartPoint]) -> Self {
        Self {
            name,
            points,
            kind: ChartDatasetKind::Line,
            marker: DEFAULT_MARKER,
            style: Style::new(),
        }
    }

    /// Return this dataset with a custom marker.
    #[must_use]
    pub const fn marker(mut self, marker: &'a str) -> Self {
        self.marker = marker;
        self
    }

    /// Return this dataset with a custom style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
}

/// Chart axis bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartBounds {
    /// Minimum x value.
    pub x_min: f64,
    /// Maximum x value.
    pub x_max: f64,
    /// Minimum y value.
    pub y_min: f64,
    /// Maximum y value.
    pub y_max: f64,
}

impl ChartBounds {
    /// Create chart bounds.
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

/// Chart axis label configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChartAxis<'a> {
    /// Optional axis title.
    pub title: Option<&'a str>,
    /// Caller-owned axis labels, evenly spaced from the axis's minimum to its
    /// maximum: left to right on the x axis, bottom to top on the y axis.
    pub labels: &'a [&'a str],
    /// Axis style.
    pub style: Style,
}

impl<'a> ChartAxis<'a> {
    /// Create an axis with no title or labels.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            title: None,
            labels: &[],
            style: Style::new(),
        }
    }

    /// Return this axis with a title.
    #[must_use]
    pub const fn title(mut self, title: &'a str) -> Self {
        self.title = Some(title);
        self
    }

    /// Return this axis with labels.
    #[must_use]
    pub const fn labels(mut self, labels: &'a [&'a str]) -> Self {
        self.labels = labels;
        self
    }

    /// Return this axis with style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }
}

/// Chart axes model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChartAxes<'a> {
    /// X axis configuration.
    pub x: ChartAxis<'a>,
    /// Y axis configuration.
    pub y: ChartAxis<'a>,
    /// Whether to reserve/render legend metadata.
    pub legend: bool,
}

impl<'a> ChartAxes<'a> {
    /// Create empty axes.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            x: ChartAxis::empty(),
            y: ChartAxis::empty(),
            legend: false,
        }
    }

    /// Return this model with x axis changed.
    #[must_use]
    pub const fn x(mut self, x: ChartAxis<'a>) -> Self {
        self.x = x;
        self
    }

    /// Return this model with y axis changed.
    #[must_use]
    pub const fn y(mut self, y: ChartAxis<'a>) -> Self {
        self.y = y;
        self
    }

    /// Return this model with legend visibility changed.
    #[must_use]
    pub const fn legend(mut self, legend: bool) -> Self {
        self.legend = legend;
        self
    }
}

/// Chart line interpolation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartInterpolation {
    /// Render only dataset markers.
    PointsOnly,
    /// Connect line datasets with straight segments.
    Straight,
    /// Connect line datasets with horizontal-then-vertical step segments.
    Step,
}

/// Chart clipping policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartClipping {
    /// Drop points outside bounds.
    Clip,
    /// Clamp points outside bounds to the nearest chart edge.
    Clamp,
}

/// Chart legend placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartLegendPlacement {
    /// Do not render a legend.
    Hidden,
    /// Render legend metadata at the top-right edge.
    TopRight,
    /// Render legend metadata at the bottom-right edge.
    BottomRight,
}

/// Chart axis visibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartAxisVisibility {
    /// Do not render axis metadata.
    Hidden,
    /// Render axis metadata.
    Visible,
}

/// Chart rendering policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChartPolicy {
    /// Line interpolation mode.
    pub interpolation: ChartInterpolation,
    /// Point clipping behavior.
    pub clipping: ChartClipping,
    /// Legend placement.
    pub legend: ChartLegendPlacement,
    /// Axis visibility.
    pub axes: ChartAxisVisibility,
}

impl ChartPolicy {
    /// Compact default chart policy.
    #[must_use]
    pub const fn compact() -> Self {
        Self {
            interpolation: ChartInterpolation::Straight,
            clipping: ChartClipping::Clip,
            legend: ChartLegendPlacement::Hidden,
            axes: ChartAxisVisibility::Hidden,
        }
    }

    /// Return this policy with interpolation changed.
    #[must_use]
    pub const fn interpolation(mut self, interpolation: ChartInterpolation) -> Self {
        self.interpolation = interpolation;
        self
    }

    /// Return this policy with clipping changed.
    #[must_use]
    pub const fn clipping(mut self, clipping: ChartClipping) -> Self {
        self.clipping = clipping;
        self
    }

    /// Return this policy with legend placement changed.
    #[must_use]
    pub const fn legend(mut self, legend: ChartLegendPlacement) -> Self {
        self.legend = legend;
        self
    }

    /// Return this policy with axis visibility changed.
    #[must_use]
    pub const fn axes(mut self, axes: ChartAxisVisibility) -> Self {
        self.axes = axes;
        self
    }
}

impl Default for ChartPolicy {
    fn default() -> Self {
        Self::compact()
    }
}

/// How many series colors [`ChartStyles::series`] holds.
pub const CHART_SERIES: usize = 6;

/// Chart visual styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChartStyles {
    /// Fallback dataset style.
    pub dataset: Style,
    /// Empty chart style.
    pub empty: Style,
    /// Axis lines, labels and titles (an axis's own style wins).
    pub axis: Style,
    /// Series colors: a dataset without its own style takes the one at its
    /// index (cycling), so series are told apart; empty entries fall back to
    /// [`Self::dataset`].
    pub series: [Style; CHART_SERIES],
}

impl ChartStyles {
    /// Styles that set nothing: datasets, axes and the empty message in the
    /// terminal's own colors.
    pub const NONE: Self = Self {
        dataset: Style::new(),
        empty: Style::new(),
        axis: Style::new(),
        series: [Style::new(); CHART_SERIES],
    };

    /// The style of the dataset at `index` whose own style is `own`.
    #[must_use]
    pub fn dataset_style(&self, index: usize, own: Style) -> Style {
        if own != Style::new() {
            return own;
        }
        let series = self.series[index % CHART_SERIES];
        if series == Style::new() {
            self.dataset
        } else {
            series
        }
    }
}

impl Default for ChartStyles {
    fn default() -> Self {
        Self {
            dataset: Style::new().fg(Color::Cyan),
            empty: Style::new().fg(Color::BrightBlack),
            axis: Style::new().fg(Color::BrightBlack),
            series: [
                Style::new().fg(Color::Cyan),
                Style::new().fg(Color::Yellow),
                Style::new().fg(Color::Magenta),
                Style::new().fg(Color::Green),
                Style::new().fg(Color::Blue),
                Style::new().fg(Color::Red),
            ],
        }
    }
}

/// Lightweight scatter/line chart over caller-owned datasets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chart<'a> {
    datasets: &'a [ChartDataset<'a>],
    bounds: ChartBounds,
    axes: ChartAxes<'a>,
    policy: ChartPolicy,
    styles: ChartStyles,
    empty: &'a str,
}

impl<'a> Chart<'a> {
    /// Create a chart with explicit bounds.
    #[must_use]
    pub const fn new(datasets: &'a [ChartDataset<'a>], bounds: ChartBounds) -> Self {
        Self {
            datasets,
            bounds,
            axes: ChartAxes::empty(),
            policy: ChartPolicy::compact(),
            styles: ChartStyles::NONE,
            empty: "No data",
        }
    }

    /// Set axes model.
    #[must_use]
    pub const fn axes(mut self, axes: ChartAxes<'a>) -> Self {
        self.axes = axes;
        self
    }

    /// Set chart rendering policy.
    #[must_use]
    pub const fn policy(mut self, policy: ChartPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: ChartStyles) -> Self {
        self.styles = styles;
        self
    }

    /// Set empty message.
    #[must_use]
    pub const fn empty(mut self, empty: &'a str) -> Self {
        self.empty = empty;
        self
    }

    /// Return chart policy.
    #[must_use]
    pub const fn policy_model(&self) -> ChartPolicy {
        self.policy
    }

    /// Return chart axes.
    #[must_use]
    pub const fn axes_model(&self) -> ChartAxes<'a> {
        self.axes
    }

    /// Return the plot area after reserving space for visible axes.
    #[must_use]
    pub fn plot_area(&self, area: Rect) -> Rect {
        plot_area(area, self.axes, self.policy.axes)
    }

    /// Map a chart point into an area cell.
    #[must_use]
    pub fn map_point(&self, area: Rect, point: ChartPoint) -> Option<(u16, u16)> {
        map_point(area, self.bounds, point, self.policy.clipping)
    }

    /// Map a chart point into an area cell with an explicit clipping mode.
    #[must_use]
    pub fn map_point_with_clipping(
        &self,
        area: Rect,
        point: ChartPoint,
        clipping: ChartClipping,
    ) -> Option<(u16, u16)> {
        map_point(area, self.bounds, point, clipping)
    }

    fn paint_area(&self, area: Rect, cx: &mut PaintCx<'_, '_>) {
        if area.is_empty() {
            return;
        }
        if self
            .datasets
            .iter()
            .all(|dataset| dataset.points.is_empty())
        {
            cx.write_line_with_fallback_style(
                LocalRect::terminal(area),
                &bmux_tui::prelude::Line::from(self.empty),
                self.styles.empty,
            );
            return;
        }
        let plot_area = self.plot_area(area);
        if matches!(self.policy.axes, ChartAxisVisibility::Visible) {
            render_axes(cx, area, plot_area, self.axes, self.styles.axis);
        }
        // Line datasets keeping the default marker share one Braille raster, so lines that
        // cross share cells (the later dataset takes a shared cell's color).
        let mut raster: Option<SubcellRaster> = None;
        for (index, dataset) in self.datasets.iter().enumerate() {
            let style = self.styles.dataset_style(index, dataset.style);
            let stroked = matches!(dataset.kind, ChartDatasetKind::Line)
                && dataset.marker == DEFAULT_MARKER
                && !matches!(self.policy.interpolation, ChartInterpolation::PointsOnly);
            if stroked {
                let raster = raster.get_or_insert_with(|| {
                    SubcellRaster::new(plot_area.width, plot_area.height, SubcellMode::Braille)
                });
                self.stroke(raster, plot_area, dataset, style);
                continue;
            }
            if matches!(dataset.kind, ChartDatasetKind::Line) {
                match self.policy.interpolation {
                    ChartInterpolation::PointsOnly => {}
                    ChartInterpolation::Straight => {
                        for pair in dataset.points.windows(2) {
                            if let (Some((x0, y0)), Some((x1, y1))) = (
                                self.map_point(plot_area, pair[0]),
                                self.map_point(plot_area, pair[1]),
                            ) {
                                draw_line(cx, plot_area, (x0, y0), (x1, y1), dataset.marker, style);
                            }
                        }
                    }
                    ChartInterpolation::Step => {
                        for pair in dataset.points.windows(2) {
                            if let (Some((x0, y0)), Some((x1, y1))) = (
                                self.map_point(plot_area, pair[0]),
                                self.map_point(plot_area, pair[1]),
                            ) {
                                let corner = (x1, y0);
                                draw_line(cx, plot_area, (x0, y0), corner, dataset.marker, style);
                                draw_line(cx, plot_area, corner, (x1, y1), dataset.marker, style);
                            }
                        }
                    }
                }
            }
            for point in dataset.points {
                if let Some((x, y)) = self.map_point(plot_area, *point) {
                    draw_cell(cx, plot_area, x, y, dataset.marker, style);
                }
            }
        }
        if let Some(raster) = raster {
            raster.paint(cx, i32::from(plot_area.x), i64::from(plot_area.y));
        }
        if !matches!(self.policy.legend, ChartLegendPlacement::Hidden) {
            render_legend(
                cx,
                area,
                self.datasets,
                self.policy.legend,
                self.axes,
                self.policy.axes,
                &self.styles,
            );
        }
    }

    /// Stroke `dataset` into `raster` (covering `plot`) in dot coordinates, as its
    /// interpolation joins the points.
    fn stroke(
        &self,
        raster: &mut SubcellRaster,
        plot: Rect,
        dataset: &ChartDataset<'_>,
        style: Style,
    ) {
        let bounds = self.bounds;
        if plot.is_empty() || bounds.x_min >= bounds.x_max || bounds.y_min >= bounds.y_max {
            return;
        }
        let (across, down) = SubcellMode::Braille.dots_per_cell();
        let width = f64::from(plot.width).mul_add(f64::from(across), -1.0);
        let height = f64::from(plot.height).mul_add(f64::from(down), -1.0);
        let clip = matches!(self.policy.clipping, ChartClipping::Clip);
        let to_dots = |point: ChartPoint| {
            let (mut x, mut y) = (point.x, point.y);
            if !clip {
                x = x.clamp(bounds.x_min, bounds.x_max);
                y = y.clamp(bounds.y_min, bounds.y_max);
            }
            (
                ((x - bounds.x_min) / (bounds.x_max - bounds.x_min)).mul_add(width, 0.5),
                ((bounds.y_max - y) / (bounds.y_max - bounds.y_min)).mul_add(height, 0.5),
            )
        };
        let mut stroke = raster.stroke(SubcellInk::new(style));
        for pair in dataset.points.windows(2) {
            let (a, b) = (to_dots(pair[0]), to_dots(pair[1]));
            if matches!(self.policy.interpolation, ChartInterpolation::Step) {
                stroke.line(a, (b.0, a.1));
                stroke.line((b.0, a.1), b);
            } else {
                stroke.line(a, b);
            }
        }
        if let [point] = dataset.points {
            let dot = to_dots(*point);
            stroke.line(dot, dot);
        }
    }
}

impl Component for Chart<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new("chart"),
            constraints.constrain(LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or_default(),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.paint_area(
            Rect::new(
                0,
                0,
                layout.size.width.try_into().unwrap_or(u16::MAX),
                u16::try_from(layout.size.height).unwrap_or(u16::MAX),
            ),
            cx,
        );
    }
}

/// Whether visible axes draw their lines: when either axis has labels to mark.
const fn axis_lines(axes: ChartAxes<'_>) -> bool {
    !axes.x.labels.is_empty() || !axes.y.labels.is_empty()
}

/// The widest y-axis label.
fn y_label_width(axes: ChartAxes<'_>) -> u16 {
    axes.y
        .labels
        .iter()
        .map(|label| u16::try_from(display_width(label)).unwrap_or(u16::MAX))
        .max()
        .unwrap_or(0)
}

/// The plot inside `area` once visible axes take their room: the y title's row at the top; the
/// y labels' column (right-aligned, a space after them) and the y axis line at the left; the x
/// axis line, the x labels' row and the x title's row at the bottom.
fn plot_area(area: Rect, axes: ChartAxes<'_>, visibility: ChartAxisVisibility) -> Rect {
    if area.is_empty() || matches!(visibility, ChartAxisVisibility::Hidden) {
        return area;
    }
    let lines = axis_lines(axes);
    let labels = y_label_width(axes);
    let top = u16::from(axes.y.title.is_some());
    let bottom =
        u16::from(lines) + u16::from(!axes.x.labels.is_empty()) + u16::from(axes.x.title.is_some());
    let left = if labels > 0 { labels + 1 } else { 0 } + u16::from(lines);
    // A plot too small for its axes keeps the area (axes are drawn only where they fit).
    if left >= area.width || top + bottom >= area.height {
        return area;
    }
    Rect::new(
        area.x + left,
        area.y + top,
        area.width - left,
        area.height - top - bottom,
    )
}

fn render_axes(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    plot: Rect,
    axes: ChartAxes<'_>,
    style: Style,
) {
    if plot == area {
        // No room for axes beside the plot: titles only, over its edges.
        if let Some(title) = axes.x.title {
            write_line(
                cx,
                LocalRect::terminal(Rect::new(
                    area.x,
                    area.bottom().saturating_sub(1),
                    area.width,
                    1,
                )),
                &Line::from_spans([Span::styled(title, axes.x.style_or(style))]),
            );
        }
        if let Some(title) = axes.y.title {
            write_line(
                cx,
                LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
                &Line::from_spans([Span::styled(title, axes.y.style_or(style))]),
            );
        }
        return;
    }
    let lines = axis_lines(axes);
    let mut row = plot.bottom();
    if lines {
        let y_style = axes.y.style_or(style);
        let x_style = axes.x.style_or(style);
        let axis_x = plot.x - 1;
        for y in plot.y..plot.bottom() {
            cx.set_cell(i32::from(axis_x), i64::from(y), "│", y_style);
        }
        for (y, _) in label_rows(plot, axes.y.labels) {
            cx.set_cell(i32::from(axis_x), i64::from(y), "┤", y_style);
        }
        cx.set_cell(i32::from(axis_x), i64::from(row), "└", x_style);
        for x in plot.x..plot.right() {
            cx.set_cell(i32::from(x), i64::from(row), "─", x_style);
        }
        for (x, _) in label_columns(plot, axes.x.labels) {
            cx.set_cell(i32::from(x), i64::from(row), "┬", x_style);
        }
        row += 1;
    }
    if !axes.x.labels.is_empty() {
        render_even_labels(
            cx,
            Rect::new(area.x, row, area.width, 1),
            plot,
            axes.x.labels,
            axes.x.style_or(style),
        );
        row += 1;
    }
    if let Some(title) = axes.x.title {
        // The x title sits under the plot's right end, where the axis's values grow toward.
        let width = u16::try_from(display_width(title)).unwrap_or(u16::MAX);
        let x = plot.right().saturating_sub(width).max(area.x);
        write_line(
            cx,
            LocalRect::terminal(Rect::new(x, row, area.right() - x, 1)),
            &Line::from_spans([Span::styled(title, axes.x.style_or(style))]),
        );
    }
    if !axes.y.labels.is_empty() {
        let width = y_label_width(axes);
        render_vertical_labels(
            cx,
            Rect::new(area.x, plot.y, width, plot.height),
            axes.y.labels,
            axes.y.style_or(style),
        );
    }
    if let Some(title) = axes.y.title {
        write_line(
            cx,
            LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
            &Line::from_spans([Span::styled(title, axes.y.style_or(style))]),
        );
    }
}

/// The plot columns `labels` mark, evenly from its left edge (the first) to its right edge
/// (the last).
fn label_columns<'l>(plot: Rect, labels: &'l [&'l str]) -> impl Iterator<Item = (u16, &'l str)> {
    let last = labels.len().saturating_sub(1);
    labels.iter().enumerate().map(move |(index, label)| {
        let offset = (index * usize::from(plot.width.saturating_sub(1)))
            .checked_div(last)
            .map_or(0, |offset| u16::try_from(offset).unwrap_or(u16::MAX));
        (plot.x.saturating_add(offset), *label)
    })
}

/// The plot rows `labels` mark, evenly from its bottom (the first: the axis's minimum) to its
/// top (the last).
fn label_rows<'l>(plot: Rect, labels: &'l [&'l str]) -> impl Iterator<Item = (u16, &'l str)> {
    let last = labels.len().saturating_sub(1);
    labels.iter().enumerate().map(move |(index, label)| {
        let offset = (index * usize::from(plot.height.saturating_sub(1)))
            .checked_div(last)
            .map_or(0, |offset| u16::try_from(offset).unwrap_or(u16::MAX));
        (
            plot.bottom().saturating_sub(1).saturating_sub(offset),
            *label,
        )
    })
}

/// The x labels in `row`, each centered under the plot column it marks (see [`label_columns`])
/// and kept inside the row; a label that would touch the one before it is skipped.
fn render_even_labels(
    cx: &mut PaintCx<'_, '_>,
    row: Rect,
    plot: Rect,
    labels: &[&str],
    style: Style,
) {
    if row.is_empty() || labels.is_empty() {
        return;
    }
    let mut next_free_x = row.x;
    for (tick, label) in label_columns(plot, labels) {
        let label = truncate_to_display_width(label, usize::from(row.width));
        let width = u16::try_from(display_width(&label)).unwrap_or(u16::MAX);
        if width == 0 {
            continue;
        }
        let x = tick
            .saturating_sub(width.saturating_sub(1) / 2)
            .min(row.right().saturating_sub(width))
            .max(row.x);
        if x < next_free_x {
            continue;
        }
        write_line(
            cx,
            LocalRect::terminal(Rect::new(x, row.y, row.right().saturating_sub(x), 1)),
            &Line::from_spans([Span::styled(label, style)]),
        );
        next_free_x = x.saturating_add(width).saturating_add(1);
    }
}

/// The y labels right-aligned in `column`, from its bottom row (the first label) to its top
/// (the last); a label on a row another already took is skipped.
fn render_vertical_labels(cx: &mut PaintCx<'_, '_>, column: Rect, labels: &[&str], style: Style) {
    if column.is_empty() || labels.is_empty() {
        return;
    }
    let mut taken = Vec::new();
    for (y, label) in label_rows(column, labels) {
        if taken.contains(&y) {
            continue;
        }
        taken.push(y);
        let label = truncate_to_display_width(label, usize::from(column.width));
        let width = u16::try_from(display_width(&label)).unwrap_or(u16::MAX);
        let x = column.right().saturating_sub(width);
        write_line(
            cx,
            LocalRect::terminal(Rect::new(x, y, width, 1)),
            &Line::from_spans([Span::styled(label, style)]),
        );
    }
}

fn render_legend(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    datasets: &[ChartDataset<'_>],
    placement: ChartLegendPlacement,
    axes: ChartAxes<'_>,
    axis_visibility: ChartAxisVisibility,
    styles: &ChartStyles,
) {
    let mut spans = Vec::new();
    for (index, dataset) in datasets.iter().enumerate() {
        if dataset.name.is_empty() {
            continue;
        }
        if !spans.is_empty() {
            spans.push(Span::styled(" ", styles.dataset));
        }
        spans.push(Span::styled(
            dataset.name,
            styles.dataset_style(index, dataset.style),
        ));
    }
    if spans.is_empty() {
        return;
    }
    let line = Line::from_spans(spans);
    let visible = matches!(axis_visibility, ChartAxisVisibility::Visible);
    let y = match placement {
        ChartLegendPlacement::Hidden => return,
        // Beside the y title when there is one, else over the plot's top row.
        ChartLegendPlacement::TopRight => area.y,
        ChartLegendPlacement::BottomRight => {
            let below = if visible && plot_area(area, axes, axis_visibility) != area {
                u16::from(axis_lines(axes))
                    + u16::from(!axes.x.labels.is_empty())
                    + u16::from(axes.x.title.is_some())
            } else {
                u16::from(visible && (axes.x.title.is_some() || !axes.x.labels.is_empty()))
            };
            area.bottom().saturating_sub(1).saturating_sub(below)
        }
    };
    let width = u16::try_from(display_width(&line.plain_text())).unwrap_or(u16::MAX);
    let x = area.right().saturating_sub(width).max(area.x);
    let available = usize::from(area.right().saturating_sub(x));
    let line = truncate_line_to_display_width(&line, available);
    write_line(
        cx,
        LocalRect::terminal(Rect::new(x, y, area.right().saturating_sub(x), 1)),
        &line,
    );
}

fn write_line(cx: &mut PaintCx<'_, '_>, area: LocalRect, line: &Line) {
    let mut x = area.x;
    for span in &line.spans {
        for grapheme in bmux_unicode_segmentation::graphemes(&span.content) {
            let width = u16::try_from(display_width(grapheme)).unwrap_or(u16::MAX);
            if width == 0 {
                continue;
            }
            if i64::from(x) >= i64::from(area.x).saturating_add(i64::from(area.width)) {
                return;
            }
            cx.set_cell(x, area.y, grapheme, span.style);
            x = x.saturating_add(i32::from(width));
        }
    }
}

impl ChartAxis<'_> {
    fn style_or(self, fallback: Style) -> Style {
        if self.style == Style::new() {
            fallback
        } else {
            self.style
        }
    }
}

fn draw_line(
    cx: &mut PaintCx<'_, '_>,
    area: Rect,
    start: (u16, u16),
    end: (u16, u16),
    marker: &str,
    style: Style,
) {
    let x0 = i32::from(start.0);
    let y0 = i32::from(start.1);
    let x1 = i32::from(end.0);
    let y1 = i32::from(end.1);
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    let mut x = x0;
    let mut y = y0;
    loop {
        if let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y)) {
            draw_cell(cx, area, x, y, marker, style);
        }
        if x == x1 && y == y1 {
            break;
        }
        let double_error = error.saturating_mul(2);
        if double_error >= dy {
            error += dy;
            x += sx;
        }
        if double_error <= dx {
            error += dx;
            y += sy;
        }
    }
}

fn draw_cell(cx: &mut PaintCx<'_, '_>, area: Rect, x: u16, y: u16, marker: &str, style: Style) {
    cx.set_cell(
        i32::from(area.x.saturating_add(x)),
        i64::from(area.y.saturating_add(y)),
        marker,
        style,
    );
}

fn rounded_u16(value: f64) -> u16 {
    value
        .round()
        .clamp(0.0, f64::from(u16::MAX))
        .to_string()
        .parse::<u16>()
        .unwrap_or(0)
}

fn map_point(
    area: Rect,
    bounds: ChartBounds,
    mut point: ChartPoint,
    clipping: ChartClipping,
) -> Option<(u16, u16)> {
    if area.is_empty() || bounds.x_min >= bounds.x_max || bounds.y_min >= bounds.y_max {
        return None;
    }
    match clipping {
        ChartClipping::Clip
            if point.x < bounds.x_min
                || point.x > bounds.x_max
                || point.y < bounds.y_min
                || point.y > bounds.y_max =>
        {
            return None;
        }
        ChartClipping::Clip => {}
        ChartClipping::Clamp => {
            point.x = point.x.clamp(bounds.x_min, bounds.x_max);
            point.y = point.y.clamp(bounds.y_min, bounds.y_max);
        }
    }
    let x_span = bounds.x_max - bounds.x_min;
    let y_span = bounds.y_max - bounds.y_min;
    let x = (point.x - bounds.x_min) / x_span * f64::from(area.width.saturating_sub(1));
    let y = (bounds.y_max - point.y) / y_span * f64::from(area.height.saturating_sub(1));
    Some((rounded_u16(x), rounded_u16(y)))
}

impl crate::theme::ComponentTheme {
    /// Convert this semantic component theme into [`ChartStyles`].
    #[must_use]
    pub fn chart_styles(self) -> ChartStyles {
        ChartStyles::from(self)
    }
}

impl From<crate::theme::ComponentTheme> for ChartStyles {
    fn from(theme: crate::theme::ComponentTheme) -> Self {
        let theme = theme.for_surface(crate::theme::ComponentSurfaceDepth::Normal);
        Self {
            dataset: theme.accent,
            empty: theme.muted,
            axis: theme.muted,
            series: theme_series(&theme),
        }
    }
}

/// Whether two foregrounds would read as the same series color: equal, or close in RGB.
fn similar_colors(a: Option<Color>, b: Option<Color>) -> bool {
    match (
        a.and_then(Color::approximate_rgb),
        b.and_then(Color::approximate_rgb),
    ) {
        (Some(a), Some(b)) => {
            let distance = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
            distance(a.r, b.r) + distance(a.g, b.g) + distance(a.b, b.b) < 48 * 48
        }
        _ => a == b,
    }
}

/// The theme's distinct hues as series colors: the accent, then the state colors, then the
/// text colors, skipping a color an earlier series already has (themes often share hues, like
/// an accent that is also the info color).
fn theme_series(theme: &crate::theme::ComponentTheme) -> [Style; CHART_SERIES] {
    let candidates = [
        theme.accent,
        theme.warning,
        theme.success,
        theme.error,
        theme.info,
        theme.link,
        theme.text,
        theme.muted,
    ];
    let mut series = [theme.text; CHART_SERIES];
    let mut count = 0;
    for candidate in candidates {
        if count == CHART_SERIES {
            break;
        }
        let candidate = Style {
            modifiers: bmux_tui::style::Modifier::EMPTY,
            ..candidate
        };
        if series[..count]
            .iter()
            .all(|taken| !similar_colors(taken.fg, candidate.fg))
        {
            series[count] = candidate;
            count += 1;
        }
    }
    series
}

#[cfg(test)]
mod tests {
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, LayoutCx};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point as TuiPoint, Rect, Size};
    use bmux_tui::paint::{LocalRect, PaintCx};
    use bmux_tui::style::{Color, Style};

    use super::{
        Chart, ChartAxes, ChartAxis, ChartAxisVisibility, ChartBounds, ChartClipping, ChartDataset,
        ChartInterpolation, ChartLegendPlacement, ChartPoint, ChartPolicy, render_even_labels,
        render_vertical_labels,
    };

    trait ChartTestRender {
        fn render(&self, area: Rect, frame: &mut Frame<'_>);
    }

    impl ChartTestRender for Chart<'_> {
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
    fn component_paint_clips_chart_output_to_the_scoped_viewport() {
        let points = [ChartPoint::new(1.0, 0.0)];
        let datasets = [ChartDataset::scatter("points", &points).marker("x")];
        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0));
        let layout = chart.layout(Constraints::tight(Size::new(2, 2)), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 2));
        let mut frame = Frame::new(&mut buffer);

        PaintCx::new(&mut frame).with_child(1, 0, LocalRect::new(0, 0, 1, 2), |cx| {
            chart.paint(&layout, cx);
        });

        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(2, 1))
                .map(|cell| cell.symbol.as_str()),
            Some(" ")
        );
    }

    #[test]
    fn maps_points_to_chart_cells() {
        let points = [ChartPoint::new(5.0, 5.0)];
        let datasets = [ChartDataset::scatter("points", &points)];
        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 10.0, 0.0, 10.0));

        assert_eq!(
            chart.map_point(Rect::new(0, 0, 11, 11), points[0]),
            Some((5, 5))
        );
    }

    #[test]
    fn clips_or_clamps_points_to_bounds() {
        let points = [ChartPoint::new(12.0, -1.0)];
        let datasets = [ChartDataset::scatter("points", &points)];
        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 10.0, 0.0, 10.0));

        assert_eq!(
            chart.map_point_with_clipping(Rect::new(0, 0, 11, 11), points[0], ChartClipping::Clip),
            None
        );
        assert_eq!(
            chart.map_point_with_clipping(Rect::new(0, 0, 11, 11), points[0], ChartClipping::Clamp),
            Some((10, 10))
        );
    }

    #[test]
    fn reserves_plot_area_for_visible_axes() {
        let points = [ChartPoint::new(1.0, 1.0)];
        let datasets = [ChartDataset::scatter("points", &points)];
        let y_labels = ["hi", "lo"];
        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 2.0, 0.0, 2.0))
            .axes(
                ChartAxes::empty()
                    .x(ChartAxis::empty().title("x").labels(&["0", "2"]))
                    .y(ChartAxis::empty().title("y").labels(&y_labels)),
            )
            .policy(ChartPolicy::compact().axes(ChartAxisVisibility::Visible));

        // The y title's row; the labels' column, a space and the axis line; the x axis line,
        // labels and title rows.
        assert_eq!(
            chart.plot_area(Rect::new(0, 0, 10, 5)),
            Rect::new(4, 1, 6, 1)
        );
    }

    #[test]
    fn renders_axis_tick_labels() {
        let points = [ChartPoint::new(1.0, 1.0)];
        let datasets = [ChartDataset::scatter("points", &points)];
        let x_labels = ["0", "2"];
        let y_labels = ["lo", "hi"];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 4));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 2.0, 0.0, 2.0))
            .axes(
                ChartAxes::empty()
                    .x(ChartAxis::empty().labels(&x_labels))
                    .y(ChartAxis::empty().labels(&y_labels)),
            )
            .policy(ChartPolicy::compact().axes(ChartAxisVisibility::Visible))
            .render(Rect::new(0, 0, 8, 4), &mut frame);

        assert!(
            frame
                .buffer()
                .row_symbols(0)
                .as_deref()
                .is_some_and(|row| row.contains("hi"))
        );
        assert!(
            frame
                .buffer()
                .row_symbols(3)
                .as_deref()
                .is_some_and(|row| row.contains('2'))
        );
    }

    #[test]
    fn places_the_top_legend_beside_the_y_title() {
        let points = [ChartPoint::new(1.0, 1.0)];
        let datasets = [ChartDataset::scatter("series", &points)];
        let axes = ChartAxes::empty()
            .x(ChartAxis::empty().title("x axis"))
            .y(ChartAxis::empty().title("y axis"));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 4));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 2.0, 0.0, 2.0))
            .axes(axes)
            .policy(
                ChartPolicy::compact()
                    .axes(ChartAxisVisibility::Visible)
                    .legend(ChartLegendPlacement::TopRight),
            )
            .render(Rect::new(0, 0, 14, 4), &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("y axis  series")
        );
    }

    #[test]
    fn hides_legend_in_tiny_empty_areas() {
        let points = [ChartPoint::new(0.0, 0.0)];
        let datasets = [ChartDataset::scatter("series", &points)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 0, 0));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0))
            .policy(ChartPolicy::compact().legend(ChartLegendPlacement::TopRight))
            .render(Rect::new(0, 0, 0, 0), &mut frame);
    }

    #[test]
    fn stores_axes_labels_titles_and_legend_policy() {
        let points = [ChartPoint::new(0.0, 0.0)];
        let datasets = [ChartDataset::scatter("points", &points)];
        let x_labels = ["0", "10"];
        let y_labels = ["low", "high"];
        let axes = ChartAxes::empty()
            .x(ChartAxis::empty().title("time").labels(&x_labels))
            .y(ChartAxis::empty().title("value").labels(&y_labels))
            .legend(true);

        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 10.0, 0.0, 10.0)).axes(axes);

        assert_eq!(chart.axes_model().x.title, Some("time"));
        assert_eq!(chart.axes_model().y.labels, y_labels);
        assert!(chart.axes_model().legend);
    }

    #[test]
    fn stores_chart_rendering_policy() {
        let points = [ChartPoint::new(0.0, 0.0)];
        let datasets = [ChartDataset::line("line", &points)];
        let policy = ChartPolicy::compact()
            .interpolation(ChartInterpolation::PointsOnly)
            .clipping(ChartClipping::Clamp)
            .legend(ChartLegendPlacement::TopRight)
            .axes(ChartAxisVisibility::Visible);

        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0)).policy(policy);

        assert_eq!(chart.policy_model(), policy);
    }

    #[test]
    fn renders_line_dataset_segments() {
        let points = [ChartPoint::new(0.0, 0.0), ChartPoint::new(2.0, 2.0)];
        let datasets = [ChartDataset::line("line", &points).marker("*")];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 3));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 2.0, 0.0, 2.0))
            .render(Rect::new(0, 0, 3, 3), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(0, 2))
                .map(|cell| cell.symbol.as_str()),
            Some("*")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(1, 1))
                .map(|cell| cell.symbol.as_str()),
            Some("*")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(2, 0))
                .map(|cell| cell.symbol.as_str()),
            Some("*")
        );
    }

    #[test]
    fn renders_axes_titles_and_legend() {
        let points = [ChartPoint::new(1.0, 1.0)];
        let datasets = [ChartDataset::scatter("series", &points).marker("x")];
        let axes = ChartAxes::empty()
            .x(ChartAxis::empty().title("x axis"))
            .y(ChartAxis::empty().title("y axis"));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 4));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 2.0, 0.0, 2.0))
            .axes(axes)
            .policy(
                ChartPolicy::compact()
                    .axes(ChartAxisVisibility::Visible)
                    .legend(ChartLegendPlacement::BottomRight),
            )
            .render(Rect::new(0, 0, 12, 4), &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("y axis      ")
        );
        assert!(
            frame
                .buffer()
                .row_symbols(2)
                .as_deref()
                .is_some_and(|row| row.ends_with("series"))
        );
        // The x title sits under the plot's right end.
        assert_eq!(
            frame.buffer().row_symbols(3).as_deref(),
            Some("      x axis")
        );
    }

    #[test]
    fn renders_step_interpolation_segments() {
        let points = [ChartPoint::new(0.0, 0.0), ChartPoint::new(2.0, 2.0)];
        let datasets = [ChartDataset::line("step", &points).marker("s")];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 3));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 2.0, 0.0, 2.0))
            .policy(ChartPolicy::compact().interpolation(ChartInterpolation::Step))
            .render(Rect::new(0, 0, 3, 3), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(0, 2))
                .map(|cell| cell.symbol.as_str()),
            Some("s")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(2, 2))
                .map(|cell| cell.symbol.as_str()),
            Some("s")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(2, 0))
                .map(|cell| cell.symbol.as_str()),
            Some("s")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(1, 1))
                .map(|cell| cell.symbol.as_str()),
            Some(" ")
        );
    }

    #[test]
    fn renders_empty_data_message() {
        let datasets = [ChartDataset::scatter("empty", &[])];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0))
            .render(Rect::new(0, 0, 8, 1), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("No data "));
    }

    #[test]
    fn legend_truncates_to_area_and_preserves_dataset_styles() {
        let points_a = [ChartPoint::new(0.0, 0.0)];
        let points_b = [ChartPoint::new(1.0, 1.0)];
        let datasets = [
            ChartDataset::scatter("alpha", &points_a).style(Style::new().fg(Color::Red)),
            ChartDataset::scatter("beta", &points_b),
        ];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 2));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0))
            .styles(super::ChartStyles {
                dataset: Style::new().fg(Color::Blue),
                ..super::ChartStyles::NONE
            })
            .policy(ChartPolicy::compact().legend(ChartLegendPlacement::TopRight))
            .render(Rect::new(0, 0, 8, 2), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("alpha b…"));
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(0, 0))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Red))
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(6, 0))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Blue))
        );
    }

    #[test]
    fn dataset_style_overrides_chart_fallback_style() {
        let points_a = [ChartPoint::new(0.0, 0.0)];
        let points_b = [ChartPoint::new(1.0, 1.0)];
        let datasets = [
            ChartDataset::scatter("fallback", &points_a),
            ChartDataset::scatter("override", &points_b).style(Style::new().fg(Color::Red)),
        ];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 2));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0))
            .styles(super::ChartStyles {
                dataset: Style::new().fg(Color::Blue),
                ..super::ChartStyles::NONE
            })
            .render(Rect::new(0, 0, 2, 2), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(0, 1))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Blue))
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(1, 0))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Red))
        );
    }

    #[test]
    fn multiple_datasets_and_unicode_markers_render() {
        let points_a = [ChartPoint::new(0.0, 0.0)];
        let points_b = [ChartPoint::new(1.0, 1.0)];
        let datasets = [
            ChartDataset::scatter("a", &points_a).marker("◆"),
            ChartDataset::scatter("b", &points_b).marker("○"),
        ];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 2));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0))
            .render(Rect::new(0, 0, 2, 2), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(0, 1))
                .map(|cell| cell.symbol.as_str()),
            Some("◆")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(1, 0))
                .map(|cell| cell.symbol.as_str()),
            Some("○")
        );
    }

    #[test]
    fn axis_labels_do_not_collide_in_small_widths() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        let mut frame = Frame::new(&mut buffer);

        render_even_labels(
            &mut PaintCx::new(&mut frame),
            Rect::new(0, 0, 8, 1),
            Rect::new(0, 0, 8, 1),
            &["first", "second", "third"],
            Style::new(),
        );

        // Labels that would touch the one before are skipped rather than overlapped.
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("first   "));
    }

    #[test]
    fn vertical_axis_labels_run_upward_and_skip_duplicate_rows() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 2));
        let mut frame = Frame::new(&mut buffer);

        render_vertical_labels(
            &mut PaintCx::new(&mut frame),
            Rect::new(0, 0, 4, 2),
            &["long", "skip", "tail"],
            Style::new(),
        );

        // The first label marks the bottom (the minimum), the last the top.
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("tail"));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("long"));
    }

    #[test]
    fn tiny_area_does_not_panic() {
        let points = [ChartPoint::new(0.0, 0.0)];
        let datasets = [ChartDataset::scatter("points", &points)];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 0, 0));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 1.0, 0.0, 1.0))
            .render(Rect::new(0, 0, 0, 0), &mut frame);
    }

    #[test]
    fn renders_scatter_dataset() {
        let points = [ChartPoint::new(0.0, 0.0), ChartPoint::new(10.0, 10.0)];
        let datasets = [ChartDataset::scatter("points", &points).marker("x")];
        let mut buffer = Buffer::empty(Rect::new(0, 0, 11, 11));
        let mut frame = Frame::new(&mut buffer);

        Chart::new(&datasets, ChartBounds::new(0.0, 10.0, 0.0, 10.0))
            .render(Rect::new(0, 0, 11, 11), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(0, 10))
                .map(|cell| cell.symbol.as_str()),
            Some("x")
        );
        assert_eq!(
            frame
                .buffer()
                .get(TuiPoint::new(10, 0))
                .map(|cell| cell.symbol.as_str()),
            Some("x")
        );
    }
}
