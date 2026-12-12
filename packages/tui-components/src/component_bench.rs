//! Component frame benchmark: what a frame of components costs through the terminal presenter's
//! path ([`bmux_tui::terminal::Terminal::draw`]: paint, then encode), with the picture cache and
//! without it. Ignored by default:
//!
//! ```text
//! cargo test --release -p bmux_tui_components --features all --lib \
//!     component_bench::component_metrics -- --ignored --nocapture
//! ```
//!
//! Each scenario draws 200x60 frames of composition components and reports the `render` phase
//! (the whole draw) per frame. Scenarios, each also run with the cache turned off (`/no-cache`):
//!
//! - `components/static-ticker`: a screen of 58 styled text rows and a panel of cards that do
//!   not change, and one ticker row that changes every frame: the mostly static screen.
//! - `components/all-change`: every row changes every frame: nothing repeats.
//! - `components/period-2` and `components/period-3`: every row changes every second (third)
//!   frame, as when two damage sources take turns: the worst case for the cache's warm-up,
//!   which must back off rather than record content it never gets to draw.
//! - `components/plane-pan`: 120 cards placed on a plane that pans by one column each frame,
//!   cards cut by the frame's edges included: the same content at new places.
//! - `components/overlay`: a bordered dialog in an [`Overlay`] over the static screen, whose
//!   ticker row changes every frame: the dialog does not change while what is under it does.
//! - `components/list-cards` and `components/list-rows`: a [`VirtualListComponent`] of bordered
//!   two-line cards (of one-line labels) scrolling a row each frame: the same items at new rows,
//!   while the list itself changes every frame.
//! - `components/plane-bodies`: 56 items with live, opaque bodies that declare a revision on a
//!   [`Plane`] panning a column each frame, items cut by the frame's edges included.
//! - `components/plane-thumbnails`: 120 items with such bodies drawn as thumbnails (zoom 0.5) on
//!   a plane panning a column each frame: the same scaled pictures at new places.
//! - `components/plane-thumbnail-zoom`: the same items while the zoom steps between 0.4, 0.45
//!   and 0.5 every frame: the thumbnails' sizes change every frame, their content never does.
//! - `components/panel-pulse`: 20 bordered panels whose border colour changes every frame (a
//!   focus pulse), each holding notes that write their text over the panel's fill: the panels
//!   repaint every frame, their notes never change.
//! - `components/selectable-list` and `components/table`: a [`SelectableList`] (a [`Table`]) of
//!   400 items painted by its host every frame under a ticker row, the selection moving every
//!   ten frames, with the caller declaring the items' (rows') revision; the `-undeclared`
//!   variants declare none, so the rows are painted every frame.
//!
//! See docs/development/render-performance.md and docs/development/plane-foundation-plan.md.

use std::cell::RefCell;
use std::collections::BTreeMap;

use bmux_bench::metrics::{PhaseRecorder, Probe, Report, Scenario};
use bmux_tui::chrome::Border;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, Element, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::composition::{Column, Overlay, Surface, TextBlock};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::cache::PictureCacheConfig;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::terminal::Terminal;
use bmux_tui::text::{Line, Span, Text};

use crate::plane::{
    ItemContent, ItemId, Plane, PlaneCamera, PlaneIndex, PlaneItem, PlaneItems, PlaneOptions,
    PlaneState, PlaneStyles, WorldRect,
};
use crate::selectable_list::{SelectableList, SelectableListItem, SelectableListState};
use crate::table::{Table, TableColumn, TableRow, TableState};
use crate::theme::ComponentTheme;
use crate::virtual_list::{VirtualItemSource, VirtualListComponent, VirtualListState};

// Allocations are counted in this test binary: the metrics below report them per frame.
#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

const COLS: u16 = 200;
const ROWS: u16 = 60;
const FRAMES: usize = 300;
/// Frames before a scenario's metrics are taken (scripts/perf-render.py assumes 30).
const WARMUP: usize = 30;
const CARDS: usize = 120;

/// What changes between a scenario's frames.
#[derive(Clone, Copy)]
enum Change {
    /// One ticker row.
    Ticker,
    /// Every row.
    All,
    /// Every row, every this many frames.
    Period(usize),
    /// Where the cards are.
    Pan,
    /// The ticker row under a dialog.
    Overlay,
    /// Where a list of cards is scrolled.
    ListCards,
    /// Where a list of one-line rows is scrolled.
    ListRows,
    /// Where a plane of live item bodies is.
    PlaneBodies,
    /// Where a plane of thumbnails is.
    PlaneThumbnails,
    /// How far a plane of thumbnails is zoomed out.
    ThumbnailZoom,
    /// The border colour of panels whose notes write over their fill.
    PanelPulse,
    /// The ticker row over a selectable list, and its selection every ten frames; whether the
    /// caller declares the items' revision.
    List { declared: bool },
    /// The ticker row over a table, and its selection every ten frames; whether the caller
    /// declares the rows' revision.
    Table { declared: bool },
}

const SCENARIOS: [(&str, Change); 16] = [
    ("components/static-ticker", Change::Ticker),
    ("components/all-change", Change::All),
    ("components/period-2", Change::Period(2)),
    ("components/period-3", Change::Period(3)),
    ("components/plane-pan", Change::Pan),
    ("components/overlay", Change::Overlay),
    ("components/list-cards", Change::ListCards),
    ("components/list-rows", Change::ListRows),
    ("components/plane-bodies", Change::PlaneBodies),
    ("components/plane-thumbnails", Change::PlaneThumbnails),
    ("components/plane-thumbnail-zoom", Change::ThumbnailZoom),
    ("components/panel-pulse", Change::PanelPulse),
    (
        "components/selectable-list",
        Change::List { declared: true },
    ),
    (
        "components/selectable-list-undeclared",
        Change::List { declared: false },
    ),
    ("components/table", Change::Table { declared: true }),
    (
        "components/table-undeclared",
        Change::Table { declared: false },
    ),
];
/// Items of the list scenarios: more than the frames scroll past.
const LIST_ITEMS: usize = 400;
/// The plane-bodies scenario's items: columns and rows, and each item's size and pitch.
const BODIES: Grid = Grid {
    columns: 8,
    rows: 7,
    size: (24.0, 7.0),
    pitch: (26.0, 8.0),
};
/// The thumbnail scenarios' items: at zoom 0.5 each is 15 x 6 cells with 13 x 4 of content,
/// below the 16 x 4 it is reflowed at.
const THUMBNAILS: Grid = Grid {
    columns: 12,
    rows: 10,
    size: (30.0, 12.0),
    pitch: (32.0, 14.0),
};

/// A grid of plane items.
#[derive(Clone, Copy)]
struct Grid {
    columns: u64,
    rows: u64,
    size: (f64, f64),
    pitch: (f64, f64),
}

/// A small boxed item with a title and a hit region, with a stable identity and revision.
struct Card {
    id: LayoutId,
    title: String,
}

impl Component for Card {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(20, 5)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(0);
        let height = u16::try_from(layout.size.height).unwrap_or(0);
        let border = Style::new().fg(Color::Indexed(75));
        cx.fill(
            LocalRect::new(0, 0, width, height),
            " ",
            Style::new().bg(Color::Rgb(20, 24, 36)),
        );
        for x in 0..i32::from(width) {
            cx.set_cell(x, 0, "─", border);
            cx.set_cell(x, i64::from(height) - 1, "─", border);
        }
        cx.write_line(
            LocalRect::new(2, 1, width.saturating_sub(4), 1),
            &Line::from_spans([Span::styled(
                self.title.as_str(),
                Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            )]),
        );
        cx.replace_ascii_run(2, 3, b"materialized", Style::new().fg(Color::Green));
        cx.push_hit(HitRegion::new(
            self.id.as_str().to_owned(),
            Rect::new(0, 0, width, height),
        ));
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(
            u64::try_from(self.title.len()).unwrap_or(0),
            self.title.bytes().fold(0, |hash, byte| {
                hash.wrapping_mul(31).wrapping_add(u64::from(byte))
            }),
        )
    }
}

/// Lines of text written over whatever is under them (a panel's fill), with a stable identity
/// and revision.
struct Notes {
    id: LayoutId,
    lines: [String; 9],
}

impl Component for Notes {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            self.id.clone(),
            LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            ),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(0);
        for (row, line) in (0..).zip(&self.lines) {
            cx.write_line(LocalRect::new(0, row, width, 1), &Line::from(line.as_str()));
        }
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(1, 1)
    }
}

/// The items of the list scenarios, built only when the list shows them.
struct ListItems {
    titles: Vec<String>,
    cards: bool,
}

impl VirtualItemSource<u64> for ListItems {
    fn len(&self) -> usize {
        self.titles.len()
    }

    fn key(&self, index: usize) -> u64 {
        u64::try_from(index).unwrap_or(u64::MAX)
    }

    fn layout_revision(&self, _index: usize) -> u64 {
        1
    }

    fn build(&self, index: usize) -> Element<'_> {
        let title = self.titles[index].as_str();
        if self.cards {
            Element::new(
                Surface::new(
                    TextBlock::new(Text {
                        lines: vec![
                            Line::from_spans([Span::styled(
                                title,
                                Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
                            )]),
                            Line::from_spans([Span::styled(
                                "materialized 3 partitions",
                                Style::new().fg(Color::Green),
                            )]),
                        ],
                    })
                    .id(format!("card/{index}/text")),
                )
                .id(format!("card/{index}"))
                .border(Border::rounded().style(Style::new().fg(Color::Indexed(75)))),
            )
        } else {
            Element::new(TextBlock::new(title).id(format!("row/{index}")))
        }
    }
}

/// A live plane item's body: opaque (it fills every cell it is given) with a declared revision.
struct Body<'a> {
    id: LayoutId,
    title: &'a str,
}

impl Component for Body<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            self.id.clone(),
            LogicalSize::new(
                constraints.max_width(),
                constraints.max_height().unwrap_or(0),
            ),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(0);
        let height = u16::try_from(layout.size.height).unwrap_or(0);
        cx.fill(
            LocalRect::new(0, 0, width, height),
            " ",
            Style::new().bg(Color::Rgb(20, 24, 36)),
        );
        cx.write_line(
            LocalRect::new(1, 0, width.saturating_sub(2), 1),
            &Line::from_spans([Span::styled(
                self.title,
                Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            )]),
        );
        for row in 1..height {
            cx.write_line(
                LocalRect::new(1, i64::from(row), width.saturating_sub(2), 1),
                &text_row(usize::from(row), 0).lines[0],
            );
        }
    }

    fn revision(&self) -> ComponentRevision {
        let hash = self.title.bytes().fold(0, |hash: u64, byte| {
            hash.wrapping_mul(31).wrapping_add(u64::from(byte))
        });
        ComponentRevision::new(hash, hash)
    }
}

/// The items of the plane-bodies scenario.
struct Bodies {
    items: BTreeMap<ItemId, PlaneItem<'static>>,
    titles: Vec<String>,
    index: PlaneIndex,
}

impl Bodies {
    fn new(grid: Grid) -> Self {
        let count = grid.columns * grid.rows;
        let items: BTreeMap<_, _> = (0..count)
            .map(|i| {
                let id = ItemId(i);
                // Whole numbers of cells.
                #[allow(clippy::cast_precision_loss)]
                let rect = WorldRect::new(
                    (i % grid.columns) as f64 * grid.pitch.0,
                    (i / grid.columns) as f64 * grid.pitch.1,
                    grid.size.0,
                    grid.size.1,
                );
                (id, PlaneItem::new(id, rect, format!("silver/sales/{i}")))
            })
            .collect();
        let index = PlaneIndex::from_items(items.values().map(|item| (item.id, item.rect)));
        Self {
            titles: (0..count).map(|i| format!("silver/sales/{i}")).collect(),
            items,
            index,
        }
    }
}

impl PlaneItems for Bodies {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        self.items.get(&id).cloned()
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let title = self.titles.get(usize::try_from(id.0).ok()?)?;
        Some(ItemContent::component(Body {
            id: LayoutId::new(format!("body/{}", id.0)),
            title,
        }))
    }
}

/// Row `row` of the text, styled like highlighted code, varied by `seed`.
fn text_row(row: usize, seed: usize) -> Text {
    let words = [
        "fn", "paint", "layout", "cx", "frame", "style", "let", "match", "picture",
    ];
    let colors = [
        Color::Cyan,
        Color::Yellow,
        Color::Green,
        Color::Magenta,
        Color::White,
    ];
    let spans: Vec<Span> = (0..18)
        .map(|word| {
            let index = (row * 7 + word * 3 + seed) % words.len();
            Span::styled(
                format!("{} ", words[index]),
                Style::new().fg(colors[(row + word + seed) % colors.len()]),
            )
        })
        .collect();
    Text {
        lines: vec![Line::from_spans(spans)],
    }
}

struct Bench {
    terminal: Terminal<Vec<u8>>,
    change: Change,
    list: ListItems,
    list_state: RefCell<VirtualListState<u64>>,
    bodies: Bodies,
    plane: PlaneState,
    listing: Listing,
}

/// The list and table scenarios' data.
struct Listing {
    items: Vec<SelectableListItem>,
    columns: [TableColumn<'static>; 3],
    rows: Vec<TableRow>,
}

impl Bench {
    fn new(change: Change, cached: bool) -> Self {
        let mut terminal = Terminal::new(Vec::new(), Rect::new(0, 0, COLS, ROWS));
        // The default configuration as release builds have it (debug builds verify instead of
        // drawing), or no cache.
        terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        let mut plane = PlaneState::default();
        plane.set_viewport(Rect::new(0, 0, COLS, ROWS));
        Self {
            terminal,
            change,
            list: ListItems {
                titles: (0..LIST_ITEMS)
                    .map(|i| format!("silver/sales/orders/{i}"))
                    .collect(),
                cards: matches!(change, Change::ListCards),
            },
            list_state: RefCell::new(VirtualListState::new(0)),
            bodies: Bodies::new(if matches!(change, Change::PlaneBodies) {
                BODIES
            } else {
                THUMBNAILS
            }),
            plane,
            listing: Listing {
                items: (0..LIST_ITEMS)
                    .map(|i| {
                        SelectableListItem::new(i.to_string(), format!("silver/sales/orders/{i}"))
                    })
                    .collect(),
                columns: [
                    TableColumn::new("Asset").fixed(40),
                    TableColumn::new("Partition").fixed(12),
                    TableColumn::new("Status").fixed(12),
                ],
                rows: (0..LIST_ITEMS)
                    .map(|i| {
                        TableRow::new([
                            format!("silver/sales/orders/{i}").as_str(),
                            &format!("2026-{:02}", i % 12 + 1),
                            ["materialized", "stale", "failed"][i % 3],
                        ])
                    })
                    .collect(),
            },
        }
    }

    /// The static screen's rows, with its ticker at `frame`, and every row varied by `seed`.
    fn rows(frame: usize, seed: usize) -> Column<'static> {
        let mut rows = Column::new().id("rows");
        for row in 0..usize::from(ROWS) - 2 {
            rows = rows.child(TextBlock::new(text_row(row, seed)).id(format!("row/{row}")));
        }
        rows.child(
            TextBlock::new(format!("ticker: frame {frame} of the static screen")).id("ticker"),
        )
    }

    fn render(&mut self, frame: usize) -> usize {
        self.terminal.writer_mut().clear();
        let change = self.change;
        let area = Rect::new(0, 0, COLS, ROWS);
        if matches!(change, Change::ListCards | Change::ListRows) && frame > 0 {
            self.list_state.borrow_mut().scroll_by(1, u64::from(ROWS));
        }
        let pan = f64::from(i32::try_from(frame % 60).unwrap_or(0) - 30);
        match change {
            Change::PlaneBodies => {
                self.plane
                    .set_camera(PlaneCamera::new(100.0 + pan, 28.0, 1.0));
            }
            // Two world units are a column at zoom 0.5.
            Change::PlaneThumbnails => {
                self.plane
                    .set_camera(PlaneCamera::new(pan.mul_add(2.0, 190.0), 70.0, 0.5));
            }
            Change::ThumbnailZoom => {
                let zoom = [0.4, 0.45, 0.5, 0.45][frame % 4];
                self.plane.set_camera(PlaneCamera::new(190.0, 70.0, zoom));
            }
            _ => {}
        }
        let (list, list_state, bodies, plane) =
            (&self.list, &self.list_state, &self.bodies, &mut self.plane);
        let render = |cx: &mut PaintCx<'_, '_>| match change {
            Change::Ticker | Change::All | Change::Period(_) => {
                let seed = match change {
                    Change::All => frame,
                    Change::Period(period) => frame / period,
                    _ => 0,
                };
                cx.paint_component(&Self::rows(frame, seed), area);
            }
            Change::Overlay => {
                let dialog = Surface::new(
                    TextBlock::new(
                        (0..12)
                            .map(|row| format!("{row:>2}  partition {row} materialized"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                    .id("dialog/text"),
                )
                .id("dialog")
                .border(Border::rounded());
                let overlay = Overlay::new(Self::rows(frame, 0), dialog).id("overlay");
                cx.paint_component(&overlay, area);
            }
            Change::ListCards | Change::ListRows => {
                cx.paint_component(&VirtualListComponent::new("list", list, list_state), area);
            }
            Change::List { .. } | Change::Table { .. } => {
                paint_listing(change, frame, &self.listing, cx);
            }
            Change::PanelPulse => paint_panels(frame, cx),
            Change::PlaneBodies | Change::PlaneThumbnails | Change::ThumbnailZoom => {
                let styles = PlaneStyles::from(ComponentTheme::opaque_dark());
                Plane::new(bodies, &bodies.index, styles)
                    .options(PlaneOptions {
                        overview: None,
                        zoom_control: None,
                        ..PlaneOptions::DEFAULT
                    })
                    .paint(cx, plane, area);
            }
            Change::Pan => {
                let pan = i32::try_from(frame % 60).unwrap_or(0) - 30;
                for index in 0..CARDS {
                    let card = Card {
                        id: LayoutId::new(format!("card/{index}")),
                        title: format!("silver/sales/{index}"),
                    };
                    let column = i32::try_from(index % 12).unwrap_or(0) * 21 + pan;
                    let row = u16::try_from(index / 12).unwrap_or(0) * 6;
                    match u16::try_from(column) {
                        Ok(x) if x < COLS => {
                            cx.paint_component(&card, Rect::new(x, row, 20.min(COLS - x), 5));
                        }
                        _ => {}
                    }
                }
            }
        };
        self.terminal.draw(render).expect("draw bench frame");
        self.terminal.writer().len()
    }
}

/// The panel-pulse scenario's frame: 20 bordered panels whose border colour changes every
/// frame, each holding notes written over its fill.
fn paint_panels(frame: usize, cx: &mut PaintCx<'_, '_>) {
    let border = Style::new().fg(Color::Indexed(70 + u8::try_from(frame % 6).unwrap_or(0)));
    for index in 0..20_u16 {
        let notes = Notes {
            id: LayoutId::new(format!("panel/{index}/notes")),
            lines: std::array::from_fn(|row| {
                format!("{row}: partition {index}.{row} materialized")
            }),
        };
        let panel = Surface::new(notes)
            .id(format!("panel/{index}"))
            .background(Style::new().bg(Color::Rgb(20, 24, 36)))
            .border(Border::rounded().style(border));
        let (column, row) = (index % 4, index / 4);
        cx.paint_component(&panel, Rect::new(column * 50, row * 12, 50, 11));
    }
}

/// The list and table scenarios' frame: the ticker row over a list (or table) whose selection
/// moves every ten frames, declaring its data's revision when `change` says so.
fn paint_listing(change: Change, frame: usize, listing: &Listing, cx: &mut PaintCx<'_, '_>) {
    let selected = Some(frame / 10 % 50);
    match change {
        Change::List { declared } => {
            cx.write_line(
                LocalRect::new(0, 0, COLS, 1),
                &Line::from(format!("ticker: frame {frame} over the list")),
            );
            let list = SelectableList::new(&listing.items);
            let list = if declared {
                list.items_revision(1)
            } else {
                list
            };
            let state = SelectableListState::new(selected);
            list.paint(Rect::new(0, 1, COLS, ROWS - 1), &state, Style::new(), cx);
        }
        Change::Table { declared } => {
            cx.write_line(
                LocalRect::new(0, 0, COLS, 1),
                &Line::from(format!("ticker: frame {frame} over the table")),
            );
            let table = Table::new(&listing.columns, &listing.rows);
            let table = if declared {
                table.rows_revision(1)
            } else {
                table
            };
            table.paint(
                Rect::new(0, 1, COLS, ROWS - 1),
                &TableState::new(selected),
                cx,
            );
        }
        _ => {}
    }
}

struct Run {
    render: PhaseRecorder,
    bytes_out: usize,
    measured: u64,
    live_growth: i64,
}

fn run_once(change: Change, cached: bool) -> Run {
    let probe = Probe::new();
    let mut bench = Bench::new(change, cached);
    let mut render = PhaseRecorder::default();
    let (mut bytes_out, mut measured) = (0_usize, 0_u64);
    let mut live_after_warmup = 0;
    for frame in 0..FRAMES {
        if frame == WARMUP {
            live_after_warmup = bmux_bench::allocations::live_bytes();
        }
        let (written, cost) = probe.measure(|| bench.render(frame));
        if frame < WARMUP {
            continue;
        }
        measured += 1;
        bytes_out += written;
        render.record(cost);
    }
    let live_growth = i64::try_from(bmux_bench::allocations::live_bytes()).unwrap_or(i64::MAX)
        - i64::try_from(live_after_warmup).unwrap_or(i64::MAX);
    Run {
        render,
        bytes_out,
        measured,
        live_growth,
    }
}

fn measure(name: &str, change: Change, cached: bool) -> Option<Scenario> {
    if !bmux_bench::metrics::selected(name) {
        return None;
    }
    let mut run = run_once(change, cached);
    for _ in 1..bmux_bench::metrics::repeats() {
        let repeat = run_once(change, cached);
        assert_eq!(
            run.bytes_out, repeat.bytes_out,
            "{name}: bytes written differ between repeats"
        );
        run.render
            .fold_repeat(&repeat.render)
            .unwrap_or_else(|error| panic!("{name} render: {error}"));
    }
    Some(Scenario {
        name: name.to_owned(),
        frames: run.measured,
        phases: BTreeMap::from([("render".to_owned(), run.render.finish())]),
        output_bytes_per_frame: u64::try_from(run.bytes_out).unwrap_or(u64::MAX)
            / run.measured.max(1),
        live_growth_bytes: run.live_growth,
    })
}

fn metrics_report() -> Report {
    Report {
        scenarios: SCENARIOS
            .iter()
            .flat_map(|(name, change)| {
                [
                    measure(name, *change, true),
                    measure(&format!("{name}/no-cache"), *change, false),
                ]
            })
            .flatten()
            .collect(),
    }
}

#[test]
#[ignore = "benchmark; run with --release -- --ignored --nocapture"]
fn component_metrics() {
    let report = metrics_report();
    for scenario in &report.scenarios {
        let render = &scenario.phases["render"];
        println!(
            "{}: {:?} per frame, {} bytes out",
            scenario.name, render, scenario.output_bytes_per_frame
        );
    }
    report.write_and_check();
}

/// Content that changes every two or three frames is recorded a few times while the warm-up
/// backs off, then not at all: it never pays a recording on most of its repeat frames.
#[test]
fn periodic_content_stops_recording() {
    for period in [2, 3] {
        let mut bench = Bench::new(Change::Period(period), true);
        for frame in 0..WARMUP {
            bench.render(frame);
        }
        let warm = bench.terminal.picture_cache_stats().expect("a cache");
        for frame in WARMUP..WARMUP * 4 {
            bench.render(frame);
        }
        let stats = bench.terminal.picture_cache_stats().expect("a cache");
        assert_eq!(
            (stats.recorded, stats.confirmed, stats.declined),
            (warm.recorded, warm.confirmed, warm.declined),
            "period {period}: {warm:?} then {stats:?}"
        );
    }
}

/// The cached and uncached runs of every scenario write the same bytes: the cache changes the
/// cost of a frame, never what it shows.
#[test]
fn cached_and_uncached_frames_write_the_same_bytes() {
    for (name, change) in SCENARIOS {
        let mut cached = Bench::new(change, true);
        let mut plain = Bench::new(change, false);
        for frame in 0..6 {
            cached.render(frame);
            plain.render(frame);
            assert_eq!(
                cached.terminal.writer(),
                plain.terminal.writer(),
                "{name} frame {frame}"
            );
        }
        let stats = cached.terminal.picture_cache_stats().expect("a cache");
        // Content that changes every frame is never drawn from a picture, nor recorded.
        match change {
            Change::All => {
                assert_eq!((stats.hits, stats.recorded), (0, 0), "{name}: {stats:?}");
            }
            // Without a declared revision the rows are painted every frame.
            Change::Period(_)
            | Change::List { declared: false }
            | Change::Table { declared: false } => {}
            Change::Ticker
            | Change::Pan
            | Change::PanelPulse
            | Change::List { declared: true }
            | Change::Table { declared: true }
            | Change::Overlay
            | Change::ListCards
            | Change::ListRows
            | Change::PlaneBodies
            | Change::PlaneThumbnails
            | Change::ThumbnailZoom => assert!(stats.hits > 0, "{name}: {stats:?}"),
        }
        assert_eq!(stats.revision_mismatches, 0, "{name}: {stats:?}");
    }
}
