//! The plane showcase's scene: live tables, charts, code viewers and text on a plane arranged
//! by `bmux_arrange`, with the input policy the example and its frame snapshots share.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::Instant;

use bmux_keyboard::KeyCode;
use bmux_tui::component::ComponentRevision;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::chart::{
    Chart, ChartAxes, ChartAxis, ChartAxisVisibility, ChartBounds, ChartDataset, ChartPoint,
    ChartPolicy,
};
use bmux_tui_components::plane::{
    ArrangedPlane, ConnectorInk, ContentFrame, Heading, ItemContent, ItemEmphasis, ItemId,
    ItemRole, LiveInput, Plane, PlaneController, PlaneInputContext, PlaneItem, PlaneItems,
    PlaneOutcome, PlanePaint, PlaneState, PlaneStyles, ProjectedPictures, ScreenSize,
    ThumbnailRenderer,
};
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::source_viewer::{SourceViewerInput, source_viewer_rows};
use bmux_tui_components::table::{TableColumn, TableComponent, TableRow, TableState};
use bmux_tui_components::text_view::TextViewComponent;
use bmux_tui_components::theme::ComponentTheme;

/// What an item shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A plain card (no live content).
    Card,
    /// A live table of rows.
    Table(&'static [[&'static str; 3]]),
    /// A line chart of a series, with a sparkline as its label.
    Chart,
    /// A code viewer that reflows to its width.
    Code(&'static str),
    /// A scrolling text view.
    Text,
}

/// (id, name, kind, width, height, zone, tone).
type Spec = (u64, &'static str, Kind, f64, f64, &'static str, Color);

const ORDERS: &[[&str; 3]] = &[
    ["1001", "ada", "42.00"],
    ["1002", "grace", "17.50"],
    ["1003", "linus", "8.25"],
    ["1004", "barbara", "120.00"],
    ["1005", "ken", "3.10"],
    ["1006", "dennis", "64.40"],
    ["1007", "margaret", "12.00"],
    ["1008", "edsger", "99.99"],
    ["1009", "alan", "5.00"],
];

const CUSTOMERS: &[[&str; 3]] = &[
    ["ada", "London", "gold"],
    ["grace", "Arlington", "gold"],
    ["linus", "Portland", "silver"],
    ["barbara", "Boston", "silver"],
    ["ken", "Murray Hill", "bronze"],
    ["dennis", "Bronxville", "bronze"],
];

const PIPELINE: &str = "pub fn revenue(orders: &[Order]) -> Money {\n    orders\n        \
    .iter()\n        .filter(|order| order.paid)\n        .map(|order| order.total)\n        \
    .sum()\n}\n\npub fn latency(events: &[Event]) -> Duration {\n    let spans = \
    events.windows(2).map(|w| w[1].at - w[0].at);\n    spans.max().unwrap_or_default()\n}\n";

const TRANSFORM: &str = "fn normalize(row: &mut Row) {\n    row.name = \
    row.name.trim().to_lowercase();\n    row.city = row.city.trim().to_owned();\n}\n\nfn \
    dedupe(rows: &mut Vec<Row>) {\n    rows.sort_by(|a, b| a.id.cmp(&b.id));\n    \
    rows.dedup_by_key(|row| row.id);\n}\n";

const NOTES: &str = "Revenue is reported daily from paid orders. Latency is the longest gap \
    between consecutive events. Click into a live item to drive it with the mouse and \
    keyboard; press Esc to hand the keys back to the plane. Zoom out to watch items step \
    down from live widgets to reflowed ones, then labels and points.";

const REPORT: &str = "Daily report: revenue is up 12% on last week, led by gold customers. \
    Latency stayed under 40 ms. Two customer records were deduplicated by the transform \
    step. The archive keeps every report.";

const SPECS: [Spec; 10] = [
    (
        1,
        "raw_events",
        Kind::Card,
        30.0,
        4.0,
        "ingest",
        Color::Rgb(120, 180, 255),
    ),
    (
        2,
        "orders",
        Kind::Table(ORDERS),
        40.0,
        12.0,
        "ingest",
        Color::Rgb(110, 210, 140),
    ),
    (
        3,
        "customers",
        Kind::Table(CUSTOMERS),
        40.0,
        10.0,
        "ingest",
        Color::Rgb(110, 210, 140),
    ),
    (
        4,
        "pipeline.rs",
        Kind::Code(PIPELINE),
        52.0,
        16.0,
        "compute",
        Color::Rgb(230, 180, 90),
    ),
    (
        5,
        "transform.rs",
        Kind::Code(TRANSFORM),
        52.0,
        13.0,
        "compute",
        Color::Rgb(230, 180, 90),
    ),
    (
        6,
        "revenue",
        Kind::Chart,
        44.0,
        12.0,
        "serve",
        Color::Rgb(240, 120, 150),
    ),
    (
        7,
        "latency",
        Kind::Chart,
        44.0,
        12.0,
        "serve",
        Color::Rgb(180, 140, 250),
    ),
    (
        8,
        "notes",
        Kind::Text,
        40.0,
        10.0,
        "serve",
        Color::Rgb(160, 160, 170),
    ),
    (
        9,
        "report",
        Kind::Text,
        40.0,
        10.0,
        "serve",
        Color::Rgb(160, 160, 170),
    ),
    (
        10,
        "archive",
        Kind::Card,
        30.0,
        4.0,
        "serve",
        Color::Rgb(120, 180, 255),
    ),
];

const LINKS: [(u64, u64); 11] = [
    (1, 2),
    (1, 3),
    (2, 4),
    (3, 5),
    (5, 4),
    (4, 6),
    (4, 7),
    (6, 9),
    (7, 9),
    (8, 9),
    (9, 10),
];

static TABLE_COLUMNS: [TableColumn<'static>; 3] = [
    TableColumn::new("Key").fixed(8),
    TableColumn::new("Name").fixed(10),
    TableColumn::new("Value").fixed(9),
];

/// The keys the status shows while no live item has them.
const KEYS: &str = "Tab select  Enter open  +/- zoom  f fit  arrows pan  q quit";

/// The board: what the plane draws. It owns the caller state the live components borrow.
pub struct Board {
    /// The arrangement, converted for the plane.
    pub plane: ArrangedPlane<u64, &'static str>,
    items: BTreeMap<ItemId, PlaneItem<'static>>,
    kinds: BTreeMap<ItemId, Kind>,
    rows: BTreeMap<ItemId, Vec<TableRow>>,
    tables: BTreeMap<ItemId, RefCell<TableState>>,
    texts: BTreeMap<ItemId, (Vec<Line>, Cell<ScrollViewState>)>,
    series: BTreeMap<ItemId, Vec<ChartPoint>>,
    /// The selected item.
    pub selected: Option<ItemId>,
    /// The hovered item.
    pub hover: Option<ItemId>,
    /// The plane's styles.
    pub styles: PlaneStyles,
}

/// Deterministic sample values for a series.
fn series(seed: u64) -> Vec<ChartPoint> {
    let mut value = seed.wrapping_mul(0x9e37_79b9) % 40 + 20;
    (0..24_u32)
        .map(|hour| {
            value = (value * 7 + u64::from(hour) * 13 + seed) % 61 + 10;
            // Sample values are small integers.
            #[allow(clippy::cast_precision_loss)]
            let y = value as f64;
            ChartPoint::new(f64::from(hour), y)
        })
        .collect()
}

/// Word-wrapped lines of `text`, `width` columns wide.
fn wrap(text: &str, width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > width {
            lines.push(Line::raw(std::mem::take(&mut line)));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(Line::raw(line));
    }
    lines
}

/// A sparkline of `points` in `width` columns.
fn sparkline(points: &[ChartPoint], width: usize) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let (lo, hi) = points.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
        (lo.min(p.y), hi.max(p.y))
    });
    let start = points.len().saturating_sub(width);
    points[start..]
        .iter()
        .map(|p| {
            let t = if hi > lo { (p.y - lo) / (hi - lo) } else { 0.5 };
            // `t` is in 0..=1.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let bar = (t * 7.0).round() as usize;
            BARS[bar.min(7)]
        })
        .collect()
}

impl Board {
    /// The showcase board.
    #[must_use]
    pub fn new() -> Self {
        let mut input: bmux_arrange::Input<u64, &'static str> = bmux_arrange::Input::default();
        for (id, _, _, w, h, zone, _) in SPECS {
            input
                .items
                .push(bmux_arrange::Item::new(id, w, h).in_zones(vec![zone]));
        }
        input.links.extend(LINKS);
        let plane = ArrangedPlane::arrange(&input, |id| ItemId(*id));
        let mut items = plane.items(|p| SPECS[usize::try_from(p.id - 1).unwrap_or(0)].1.into());
        let mut kinds = BTreeMap::new();
        let mut rows = BTreeMap::new();
        let mut tables = BTreeMap::new();
        let mut texts = BTreeMap::new();
        let mut charts = BTreeMap::new();
        for (id, _, kind, w, _, _, tone) in SPECS {
            let id = ItemId(id);
            if let Some(item) = items.get_mut(&id) {
                item.tone = tone;
            }
            kinds.insert(id, kind);
            match kind {
                Kind::Table(data) => {
                    rows.insert(id, data.iter().map(|r| TableRow::new(r.to_vec())).collect());
                    tables.insert(id, RefCell::new(TableState::new(Some(0))));
                }
                Kind::Text => {
                    let text = if id == ItemId(8) { NOTES } else { REPORT };
                    // Text wraps to the item's width at zoom 1 (inside its frame).
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let width = (w as usize).saturating_sub(4);
                    texts.insert(id, (wrap(text, width), Cell::new(ScrollViewState::new())));
                }
                Kind::Chart => {
                    charts.insert(id, series(id.0));
                }
                Kind::Card | Kind::Code(_) => {}
            }
        }
        Self {
            plane,
            items,
            kinds,
            rows,
            tables,
            texts,
            series: charts,
            selected: None,
            hover: None,
            styles: PlaneStyles::from(ComponentTheme::opaque_dark()),
        }
    }

    /// The item's name.
    #[must_use]
    pub fn name(&self, id: ItemId) -> &str {
        self.items.get(&id).map_or("-", |item| &item.label)
    }

    /// Tell the live components whether they have the keyboard (their own focus styling).
    pub fn focus_components(&self, focused: Option<ItemId>) {
        for (id, table) in &self.tables {
            table.borrow_mut().set_focused(focused == Some(*id));
        }
        for (id, (_, scroll)) in &self.texts {
            let mut state = scroll.get();
            state.interaction.focused = focused == Some(*id);
            scroll.set(state);
        }
    }

    /// The selected row of a table item.
    #[must_use]
    // Shared with the frame snapshots only; the other user of this file does not call it.
    #[allow(dead_code)]
    pub fn table_selection(&self, id: ItemId) -> Option<usize> {
        self.tables.get(&id).and_then(|t| t.borrow().selected())
    }

    fn chart(&self, id: ItemId, tone: Color) -> Option<ItemContent<'_>> {
        let points = self.series.get(&id)?.as_slice();
        let name = self.name(id);
        let max = points.iter().fold(0.0_f64, |m, p| m.max(p.y));
        let content = ItemContent::paint(move |cx: &mut PaintCx<'_, '_>, size| {
            let datasets = [ChartDataset::line(name, points).style(Style::new().fg(tone))];
            let axes = ChartAxes::empty()
                .x(ChartAxis::empty().labels(&["0h", "12h", "23h"]))
                .y(ChartAxis::empty().labels(&["low", "high"]));
            let chart = Chart::new(&datasets, ChartBounds::new(0.0, 23.0, 0.0, max))
                .axes(axes)
                .policy(ChartPolicy::compact().axes(ChartAxisVisibility::Visible));
            cx.paint_component(&chart, Rect::new(0, 0, size.width, size.height));
        })
        // Fixed data: its thumbnail is recorded once and drawn from the picture cache.
        .revision(ComponentRevision::new(0, 0))
        .readable(ScreenSize::new(20.0, 5.0))
        // Far out, a chart is its name and a sparkline in its tone.
        .summary(move |cx: &mut PaintCx<'_, '_>, frame: &ContentFrame<'_>| {
            let width = usize::from(frame.size.width);
            let name_width = name.len().min(width);
            let spark = sparkline(points, width.saturating_sub(name_width + 1));
            let style = frame.palette.fade_style(
                Style::new().fg(frame.palette.text).bg(frame.background),
                frame.emphasis.faded,
            );
            let line = Line::from_spans(vec![
                Span::styled(&name[..name_width], style),
                Span::styled(" ", style),
                Span::styled(spark, style.fg(tone)),
            ]);
            cx.write_line(LocalRect::new(0, 0, frame.size.width, 1), &line);
        });
        Some(content)
    }
}

impl Default for Board {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaneItems for Board {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let mut item = self.items.get(&id)?.clone();
        let role = if self.selected == Some(id) {
            ItemRole::Selected
        } else if self.hover == Some(id) {
            ItemRole::Hovered
        } else {
            ItemRole::Other
        };
        item.emphasis = ItemEmphasis {
            hovered: self.hover == Some(id),
            ..ItemEmphasis::new(role)
        };
        Some(item)
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let tone = self.items.get(&id)?.tone;
        match *self.kinds.get(&id)? {
            Kind::Card => None,
            Kind::Table(_) => {
                let rows = self.rows.get(&id)?;
                let state = self.tables.get(&id)?;
                Some(
                    ItemContent::component(TableComponent::new(
                        format!("table.{}", id.0),
                        &TABLE_COLUMNS,
                        rows,
                        state,
                    ))
                    .readable(ScreenSize::new(20.0, 4.0)),
                )
            }
            Kind::Chart => self.chart(id, tone),
            Kind::Code(source) => {
                let label = self.name(id);
                Some(
                    ItemContent::paint(move |cx: &mut PaintCx<'_, '_>, size| {
                        let input = SourceViewerInput {
                            label,
                            styled_lines: None,
                            contents: source,
                            start_line: 1,
                            max_lines: 200,
                            truncated_message: "more lines",
                            line_numbers: true,
                        };
                        let rows = source_viewer_rows(input, size.width);
                        for (y, row) in (0..size.height).zip(&rows) {
                            cx.write_line(LocalRect::new(0, i64::from(y), size.width, 1), row);
                        }
                    })
                    // Fixed source: its thumbnail is recorded once and drawn from the cache.
                    .revision(ComponentRevision::new(0, 0))
                    .readable(ScreenSize::new(24.0, 6.0)),
                )
            }
            Kind::Text => {
                let (lines, scroll) = self.texts.get(&id)?;
                Some(ItemContent::component(TextViewComponent::new(
                    format!("text.{}", id.0),
                    lines,
                    scroll,
                )))
            }
        }
    }
}

/// What handling an event asks of the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Handled {
    /// Draw again.
    pub redraw: bool,
    /// Schedule an animation frame then.
    pub next_frame: Option<Instant>,
}

/// The showcase: the board, the camera, and the caller-owned input state.
pub struct Showcase {
    /// What the plane draws.
    pub board: Board,
    /// The camera.
    pub state: PlaneState,
    /// Pointer and keyboard gestures on the plane.
    pub controller: PlaneController,
    /// Focus and capture of live items.
    pub live: LiveInput,
    /// The last paint's write-back (overview, expanded item, live layouts).
    pub painted: PlanePaint,
    /// How thumbnails are drawn.
    pub thumbnails: &'static dyn ThumbnailRenderer,
    first: bool,
}

impl Showcase {
    /// The showcase, framed on its first paint.
    #[must_use]
    pub fn new() -> Self {
        Self {
            board: Board::new(),
            state: PlaneState::default(),
            controller: PlaneController::default(),
            live: LiveInput::default(),
            painted: PlanePaint {
                overview: None,
                zoom_control: None,
                framed: false,
                expanded: Vec::new(),
                live: Vec::new(),
            },
            thumbnails: &ProjectedPictures,
            first: true,
        }
    }

    /// The status: the zoom and the selection, then the keys (or which live item has them).
    #[must_use]
    pub fn status(&self) -> (String, String) {
        let zoom = self.state.camera().zoom * 100.0;
        let selected = self.board.selected.map_or("-", |id| self.board.name(id));
        let keys = if let Some(id) = self.live.focused() {
            format!("keys: {} (Esc to leave)", self.board.name(id))
        } else {
            KEYS.to_owned()
        };
        (format!(" zoom {zoom:.0}% | selected {selected}"), keys)
    }

    /// How many rows the status takes at `width`: one when it fits at its widest (the
    /// longest name selected at zoom 100%), else two, the keys on the second.
    #[must_use]
    pub fn status_rows(&self, width: u16) -> u16 {
        let name = self
            .board
            .items
            .values()
            .map(|item| Span::raw(item.label.as_ref()).width())
            .max()
            .unwrap_or(1);
        let widest = " zoom 100% | selected ".len() + name + " | ".len() + KEYS.len();
        if usize::from(width) >= widest { 1 } else { 2 }
    }

    /// Paint the showcase into `area`: the plane above a status line.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        let rows = self.status_rows(area.width);
        let viewport = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(rows));
        let palette = self.board.styles.palette;
        cx.fill(
            LocalRect::terminal(area),
            " ",
            Style::new().bg(palette.canvas),
        );
        self.board.hover = self.controller.hover();
        let board = &self.board;
        let ink = ConnectorInk::new(1, bmux_color::Rgb::new(96, 100, 120));
        let connectors = board.plane.connectors(|_| ink);
        let zones = board.plane.zones(|zone| zone.path.join(" / ").into());
        let mut plane = Plane::new(board, &board.plane.index, board.styles)
            .connectors(&connectors)
            .zones(&zones)
            .options(board.plane.options())
            .focused(self.live.focused())
            .thumbnails(self.thumbnails)
            .grabbing(self.controller.is_pressed())
            .dragging(self.controller.gesture().is_some_and(|g| g.moved));
        if self.first {
            plane = plane.frame_initially(board.selected);
        }
        self.painted = plane.paint(cx, &mut self.state, viewport);
        self.first = false;
        let style = Style::new()
            .fg(palette.on_selected)
            .bg(palette.selected)
            .add_modifier(Modifier::BOLD);
        let (info, keys) = self.status();
        let lines = if rows == 1 {
            vec![format!("{info} | {keys}")]
        } else {
            vec![info, format!(" {keys}")]
        };
        for (row, line) in (viewport.bottom()..area.bottom()).zip(lines) {
            // The bar spans the row, not just its text.
            let status = Rect::new(area.x, row, area.width, 1);
            cx.write_line_with_fallback_style(
                LocalRect::terminal(status),
                &Line::from_spans(vec![Span::styled(line, style)]),
                style,
            );
        }
    }

    /// Finish the camera's motion at once (snapshots and tests).
    // Shared with the frame snapshots only; the other user of this file does not call it.
    #[allow(dead_code)]
    pub fn settle(&mut self) {
        self.state.settle();
    }

    fn set_focus(&mut self, item: Option<ItemId>) -> bool {
        let changed = self.live.focus(item);
        self.board.focus_components(self.live.focused());
        changed
    }

    /// Handle one terminal event at `now`: live items first, then the plane's gestures, then
    /// the showcase's keys.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        if let Event::Key(key) = event
            && key.key == KeyCode::Escape
            && self.live.focused().is_some()
        {
            self.live.blur();
            self.board.focus_components(None);
            return Handled {
                redraw: true,
                next_frame: None,
            };
        }
        if !self.controller.is_pressed() {
            let routed = self.live.route(event, &self.board, &self.painted);
            if routed.focus_changed {
                self.board.focus_components(self.live.focused());
                // Clicking into a live item selects it too.
                if let Some(id) = self.live.focused() {
                    self.board.selected = Some(id);
                }
            }
            if routed.consumed() {
                return Handled {
                    redraw: true,
                    next_frame: None,
                };
            }
            if routed.focus_changed && !matches!(event, Event::Mouse(_)) {
                return Handled {
                    redraw: true,
                    next_frame: None,
                };
            }
        }
        match event {
            Event::Mouse(mouse) => {
                let context = PlaneInputContext::new(&self.board.plane.index)
                    .overview(self.painted.overview.as_ref())
                    .selected(self.board.selected)
                    .expanded(&self.painted.expanded);
                let response = self
                    .controller
                    .handle_mouse(mouse, &mut self.state, &context, now);
                match response.outcome {
                    PlaneOutcome::Click { item, .. } => self.board.selected = Some(item),
                    PlaneOutcome::Activate(item) => {
                        // Opening an item zooms to it at zoom 1: live.
                        let next = self.zoom_to(item, now);
                        return Handled {
                            redraw: true,
                            next_frame: next.or(response.next_frame),
                        };
                    }
                    PlaneOutcome::EmptyClick => self.board.selected = None,
                    _ => {}
                }
                Handled {
                    redraw: response.outcome.needs_redraw(),
                    next_frame: response.next_frame,
                }
            }
            Event::Key(key) => self.key(key.key, now),
            Event::Resize(_) => Handled {
                redraw: true,
                next_frame: None,
            },
            _ => Handled::default(),
        }
    }

    fn zoom_to(&mut self, item: ItemId, now: Instant) -> Option<Instant> {
        self.board.selected = Some(item);
        let index = &self.board.plane.index;
        let rect = index.rect(item)?;
        self.state.focus(&rect, Some(1.0));
        self.controller.kick(&self.state, now)
    }

    fn key(&mut self, key: KeyCode, now: Instant) -> Handled {
        let index = &self.board.plane.index;
        let selected = self.board.selected;
        let response = match key {
            KeyCode::Left => self.controller.pan(&mut self.state, Heading::Left, now),
            KeyCode::Right => self.controller.pan(&mut self.state, Heading::Right, now),
            KeyCode::Up => self.controller.pan(&mut self.state, Heading::Up, now),
            KeyCode::Down => self.controller.pan(&mut self.state, Heading::Down, now),
            KeyCode::Char('+' | '=') => {
                self.controller
                    .zoom_in(&mut self.state, index, selected, now)
            }
            KeyCode::Char('-') => self
                .controller
                .zoom_out(&mut self.state, index, selected, now),
            KeyCode::Char('f' | '0') => self.controller.fit(&mut self.state, index, now),
            KeyCode::Tab => {
                let ids: Vec<ItemId> = index.iter().map(|(id, _)| id).collect();
                let next = selected
                    .and_then(|s| ids.iter().position(|id| *id == s))
                    .map_or(0, |p| (p + 1) % ids.len());
                self.board.selected = ids.get(next).copied();
                let frame = self.board.selected.and_then(|id| {
                    self.controller
                        .reveal(&mut self.state, &self.board.plane.index, id, now)
                });
                return Handled {
                    redraw: true,
                    next_frame: frame,
                };
            }
            KeyCode::Enter => {
                let Some(id) = selected else {
                    return Handled::default();
                };
                // A selected item already live takes the keys; otherwise zoom to it.
                if self
                    .painted
                    .live
                    .iter()
                    .any(|l| l.id == id && l.interactive)
                {
                    self.set_focus(Some(id));
                    return Handled {
                        redraw: true,
                        next_frame: None,
                    };
                }
                return Handled {
                    redraw: true,
                    next_frame: self.zoom_to(id, now),
                };
            }
            KeyCode::Escape => {
                self.board.selected = None;
                return Handled {
                    redraw: true,
                    next_frame: None,
                };
            }
            _ => return Handled::default(),
        };
        Handled {
            redraw: response.outcome.needs_redraw(),
            next_frame: response.next_frame,
        }
    }

    /// An animation frame fired at `now`.
    // Shared with the example's animation timer only; the other user of this file does not call it.
    #[allow(dead_code)]
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        self.controller.frame(&mut self.state, now)
    }

    /// The centre cell of `item`'s visible live content, if it is live.
    #[must_use]
    // Shared with the frame snapshots only; the other user of this file does not call it.
    #[allow(dead_code)]
    pub fn live_point(&self, item: ItemId, dx: u16, dy: u16) -> Option<Point> {
        let live = self.painted.live.iter().find(|l| l.id == item)?;
        Some(Point::new(live.clip.x + dx, live.clip.y + dy))
    }
}

impl Default for Showcase {
    fn default() -> Self {
        Self::new()
    }
}
