//! Sample content for the showcases, and [`Panel`]: a framed component (a table, source code, a
//! chart, styled text or a ticking clock) that reports honest revisions, so the picture cache
//! may keep it.

use std::cell::{Cell, RefCell};
use std::hash::{DefaultHasher, Hash, Hasher};

use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId,
    LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::chart::{Chart, ChartBounds, ChartDataset, ChartPoint, ChartPolicy};
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::source_viewer::{SourceViewerInput, source_viewer_rows};
use bmux_tui_components::table::{TableColumn, TableComponent, TableRow, TableState};
use bmux_tui_components::text_view::TextViewComponent;

/// Orders: key, customer, city, total.
pub const ORDERS: [[&str; 4]; 12] = [
    ["1001", "ada", "London", "42.00"],
    ["1002", "grace", "Arlington", "17.50"],
    ["1003", "linus", "Portland", "8.25"],
    ["1004", "barbara", "Boston", "120.00"],
    ["1005", "ken", "Murray Hill", "3.10"],
    ["1006", "dennis", "Bronxville", "64.40"],
    ["1007", "margaret", "Boston", "12.00"],
    ["1008", "edsger", "Austin", "99.99"],
    ["1009", "alan", "Wilmslow", "5.00"],
    ["1010", "frances", "Brooklyn", "31.75"],
    ["1011", "john", "Princeton", "77.20"],
    ["1012", "donald", "Stanford", "250.00"],
];

/// The orders table's columns.
pub static ORDER_COLUMNS: [TableColumn<'static>; 4] = [
    TableColumn::new("Key").fixed(6),
    TableColumn::new("Name").fixed(9),
    TableColumn::new("City").fixed(12),
    TableColumn::new("Total").fixed(8),
];

/// Source code for the code viewer.
pub const CODE: &str = "pub fn revenue(orders: &[Order]) -> Money {\n    orders\n        \
    .iter()\n        .filter(|order| order.paid)\n        .map(|order| order.total)\n        \
    .sum()\n}\n\npub fn latency(events: &[Event]) -> Duration {\n    let spans = \
    events.windows(2).map(|w| w[1].at - w[0].at);\n    spans.max().unwrap_or_default()\n}\n";

/// The orders as table rows.
#[must_use]
pub fn order_rows() -> Vec<TableRow> {
    ORDERS
        .iter()
        .map(|row| TableRow::new(row.to_vec()))
        .collect()
}

/// `len` deterministic sample values of a series, starting `start` steps in.
#[must_use]
pub fn series(seed: u64, start: u64, len: u32) -> Vec<ChartPoint> {
    (0..len)
        .map(|step| {
            let at = start + u64::from(step);
            // A sum of two folded ramps: smooth enough to read as a line.
            let a = (at * 2 + seed * 13) % 40;
            let b = (at + seed * 5) % 26;
            let fold = |v: u64, n: u64| if v > n / 2 { n - v } else { v };
            // Sample values are small integers.
            #[allow(clippy::cast_precision_loss)]
            let y = (fold(a, 40) + fold(b, 26) + 5) as f64;
            ChartPoint::new(f64::from(step), y)
        })
        .collect()
}

/// Styled text: colours, weights, underline and italics.
#[must_use]
pub fn styled_text() -> Vec<Line> {
    let plain = Style::new().fg(Color::Rgb(210, 212, 220));
    let key = plain
        .fg(Color::Rgb(250, 200, 90))
        .add_modifier(Modifier::BOLD);
    let good = plain.fg(Color::Rgb(110, 210, 140));
    let bad = plain.fg(Color::Rgb(240, 110, 120));
    let link = plain
        .fg(Color::Rgb(110, 200, 250))
        .add_modifier(Modifier::UNDERLINE);
    let note = plain
        .fg(Color::Rgb(150, 150, 170))
        .add_modifier(Modifier::ITALIC);
    vec![
        Line::from_spans(vec![Span::styled(
            "Release notes",
            key.add_modifier(Modifier::UNDERLINE),
        )]),
        Line::raw(""),
        Line::from_spans(vec![
            Span::styled("+ ", good),
            Span::styled("pictures", key),
            Span::styled(" replay recorded paints", plain),
        ]),
        Line::from_spans(vec![
            Span::styled("+ ", good),
            Span::styled("resampler", key),
            Span::styled(" draws them at any scale", plain),
        ]),
        Line::from_spans(vec![
            Span::styled("- ", bad),
            Span::styled("row caches", key.add_modifier(Modifier::CROSSED_OUT)),
            Span::styled(" are gone", plain),
        ]),
        Line::from_spans(vec![
            Span::styled("see ", plain),
            Span::styled("docs/tui-framework.md", link),
        ]),
        Line::raw(""),
        Line::from_spans(vec![Span::styled("Every cell keeps its style", note)]),
        Line::from_spans(vec![
            Span::styled("█▇▆▅▄▃▂▁", good),
            Span::styled(" ░▒▓█ ", key),
            Span::styled("╭─┬─╮", link),
        ]),
    ]
}

/// What a [`Panel`] shows.
#[derive(Clone, Copy)]
pub enum Body<'a> {
    /// A table of rows, with caller-owned state.
    Table {
        /// The rows.
        rows: &'a [TableRow],
        /// Selection and scroll.
        state: &'a RefCell<TableState>,
    },
    /// A line chart of a series.
    Chart {
        /// The points.
        series: &'a [ChartPoint],
    },
    /// Source code with line numbers.
    Code {
        /// The source.
        source: &'a str,
    },
    /// Scrolling styled text.
    Text {
        /// The lines.
        lines: &'a [Line],
        /// Scroll state.
        scroll: &'a Cell<ScrollViewState>,
    },
    /// A clock and spinner that change on every tick.
    Clock {
        /// The tick.
        tick: u64,
    },
}

/// A framed panel: a rounded border with a title in `tone`, around a [`Body`].
///
/// Its revision covers everything its paint reads (title, tone, the body's content), so the
/// picture cache keeps it while nothing changed; tables and text views paint as children with
/// their own revisions.
#[derive(Clone, Copy)]
pub struct Panel<'a> {
    id: &'a str,
    title: &'a str,
    tone: Color,
    body: Body<'a>,
}

const SPINNER: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

impl<'a> Panel<'a> {
    /// A panel identified by `id` (stable across frames) titled `title`.
    #[must_use]
    pub const fn new(id: &'a str, title: &'a str, tone: Color, body: Body<'a>) -> Self {
        Self {
            id,
            title,
            tone,
            body,
        }
    }

    /// The body's component, for bodies that are components of their own.
    fn child(&self) -> Option<Box<dyn Component + 'a>> {
        match self.body {
            Body::Table { rows, state } => Some(Box::new(TableComponent::new(
                format!("{}.table", self.id),
                &ORDER_COLUMNS,
                rows,
                state,
            ))),
            Body::Text { lines, scroll } => Some(Box::new(TextViewComponent::new(
                format!("{}.text", self.id),
                lines,
                scroll,
            ))),
            Body::Chart { .. } | Body::Code { .. } | Body::Clock { .. } => None,
        }
    }

    fn paint_body(&self, cx: &mut PaintCx<'_, '_>, inner: Rect) {
        match self.body {
            Body::Chart { series } => {
                let max = series.iter().fold(1.0_f64, |m, p| m.max(p.y));
                let last = series.last().map_or(1.0, |p| p.x.max(1.0));
                let datasets =
                    [ChartDataset::line(self.title, series).style(Style::new().fg(self.tone))];
                let chart = Chart::new(&datasets, ChartBounds::new(0.0, last, 0.0, max))
                    .policy(ChartPolicy::compact());
                // Painted inside this panel's paint, so it is part of the panel's picture.
                let layout = chart.layout(Constraints::tight(inner.size()), &mut LayoutCx::new());
                cx.with_child(
                    i32::from(inner.x),
                    i64::from(inner.y),
                    LocalRect::new(0, 0, inner.width, inner.height),
                    |cx| chart.paint(&layout, cx),
                );
            }
            Body::Code { source } => {
                let input = SourceViewerInput {
                    label: self.title,
                    styled_lines: None,
                    contents: source,
                    start_line: 1,
                    max_lines: 200,
                    truncated_message: "more lines",
                    line_numbers: true,
                };
                let rows = source_viewer_rows(input, inner.width);
                for (y, row) in (0..inner.height).zip(&rows) {
                    cx.write_line(
                        LocalRect::new(i32::from(inner.x), i64::from(inner.y + y), inner.width, 1),
                        row,
                    );
                }
            }
            Body::Clock { tick } => {
                let seconds = tick / 10;
                let text = format!(
                    "{} {:02}:{:02}:{:02}.{}",
                    SPINNER[usize::try_from(tick % 8).unwrap_or(0)],
                    seconds / 3600 % 24,
                    seconds / 60 % 60,
                    seconds % 60,
                    tick % 10
                );
                let style = Style::new().fg(self.tone).add_modifier(Modifier::BOLD);
                cx.write_line(
                    LocalRect::new(i32::from(inner.x), i64::from(inner.y), inner.width, 1),
                    &Line::from_spans(vec![Span::styled(text, style)]),
                );
            }
            Body::Table { .. } | Body::Text { .. } => {}
        }
    }
}

impl Component for Panel<'_> {
    fn revision(&self) -> ComponentRevision {
        let mut layout = DefaultHasher::new();
        self.id.hash(&mut layout);
        let mut paint = DefaultHasher::new();
        self.title.hash(&mut paint);
        format!("{:?}", self.tone).hash(&mut paint);
        let mut revision = match self.body {
            Body::Chart { series } => {
                for point in series {
                    point.x.to_bits().hash(&mut paint);
                    point.y.to_bits().hash(&mut paint);
                }
                ComponentRevision::new(0, 0)
            }
            Body::Code { source } => {
                source.hash(&mut paint);
                ComponentRevision::new(0, 0)
            }
            Body::Clock { tick } => {
                tick.hash(&mut paint);
                ComponentRevision::new(0, 0)
            }
            Body::Table { .. } | Body::Text { .. } => self
                .child()
                .map_or_else(|| ComponentRevision::new(0, 0), |child| child.revision()),
        };
        revision = ComponentRevision::new(layout.finish(), paint.finish()).combine(revision);
        revision
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let size = constraints.constrain(LogicalSize::new(
            constraints.max_width(),
            constraints.max_height().unwrap_or(0),
        ));
        let id = LayoutId::new(format!("panel.{}", self.id));
        let inner = LogicalSize::new(size.width.saturating_sub(2), size.height.saturating_sub(2));
        match self.child() {
            Some(child) if inner.width > 0 && inner.height > 0 => {
                let node = child.layout(
                    Constraints::tight(bmux_tui::geometry::Size::new(
                        u16::try_from(inner.width).unwrap_or(u16::MAX),
                        u16::try_from(inner.height).unwrap_or(u16::MAX),
                    )),
                    cx,
                );
                LayoutNode::with_children(id, size, vec![ChildLayout::new(1, 1, node)])
            }
            _ => LayoutNode::leaf(id, size),
        }
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let area = layout.terminal_rect(0, 0);
        if area.width < 2 || area.height < 2 {
            return;
        }
        let background = Style::new().bg(Color::Rgb(24, 26, 34));
        cx.fill(LocalRect::terminal(area), " ", background);
        frame(cx, area, self.title, self.tone, background);
        let inner = Rect::new(1, 1, area.width - 2, area.height - 2);
        if let (Some(child), Some(placement)) = (self.child(), layout.children.first()) {
            cx.paint_retained(child.as_ref(), placement);
        } else {
            self.paint_body(cx, inner);
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        match (self.child(), layout.children.first()) {
            (Some(child), Some(placement)) => {
                cx.with_child(placement, |cx| child.event(event, &placement.node, cx))
            }
            _ => EventOutcome::Ignored,
        }
    }
}

/// A rounded border around `area` with `title` in `tone`.
pub fn frame(cx: &mut PaintCx<'_, '_>, area: Rect, title: &str, tone: Color, background: Style) {
    let border = background.fg(Color::Rgb(80, 86, 104));
    let (x0, y0) = (i32::from(area.x), i64::from(area.y));
    let (x1, y1) = (
        x0 + i32::from(area.width) - 1,
        y0 + i64::from(area.height) - 1,
    );
    let horizontal = "─".repeat(usize::from(area.width.saturating_sub(2)));
    for (y, left, right) in [(y0, "╭", "╮"), (y1, "╰", "╯")] {
        cx.write_line(
            LocalRect::new(x0, y, area.width, 1),
            &Line::from_spans(vec![
                Span::styled(left, border),
                Span::styled(horizontal.clone(), border),
                Span::styled(right, border),
            ]),
        );
    }
    for y in y0 + 1..y1 {
        cx.write_line(
            LocalRect::new(x0, y, 1, 1),
            &Line::from_spans(vec![Span::styled("│", border)]),
        );
        cx.write_line(
            LocalRect::new(x1, y, 1, 1),
            &Line::from_spans(vec![Span::styled("│", border)]),
        );
    }
    let title = format!(" {title} ");
    let width = area.width.saturating_sub(4);
    cx.write_line(
        LocalRect::new(x0 + 2, y0, width, 1),
        &Line::from_spans(vec![Span::styled(
            title,
            background.fg(tone).add_modifier(Modifier::BOLD),
        )])
        .truncate(usize::from(width)),
    );
}
