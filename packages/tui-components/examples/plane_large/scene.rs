//! The large plane's scene: a seeded synthetic DAG of thousands of items arranged by
//! `bmux_arrange` into nested zones, with cards, pills, points and a few live components, and the
//! input policy (selection, box selection, live focus) the example and its frame snapshots share.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use bmux_keyboard::KeyCode;
use bmux_tui::component::ComponentRevision;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::chart::{Chart, ChartBounds, ChartDataset, ChartPoint, ChartPolicy};
use bmux_tui_components::plane::{
    ArrangedPlane, CardInterior, ConnectorInk, Heading, ItemContent, ItemEmphasis, ItemId,
    ItemRole, LiveInput, OverviewShading, Plane, PlaneController, PlaneInputContext, PlaneItem,
    PlaneItems, PlaneOutcome, PlanePaint, PlaneQueryStats, PlaneState, PlaneStyles, ScreenSize,
};
use bmux_tui_components::table::{TableComponent, TableRow, TableState};
use bmux_tui_components::theme::ComponentTheme;

use crate::support::samples::{self, ORDER_COLUMNS};
use crate::support::{self, Handled, Lcg};

/// How many items the generated plane has.
pub const ITEMS: u32 = 2400;

/// The generator's seed.
pub const SEED: u64 = 0x00b5_eed5;

const ZONES: [&str; 6] = ["ingest", "clean", "enrich", "model", "serve", "report"];
const SUBZONES: [&str; 3] = ["a", "b", "c"];
const TONES: [Color; 6] = [
    Color::Rgb(120, 180, 255),
    Color::Rgb(110, 210, 140),
    Color::Rgb(230, 180, 90),
    Color::Rgb(240, 120, 150),
    Color::Rgb(180, 140, 250),
    Color::Rgb(100, 210, 210),
];

/// The HUD's entries at their widest.
pub const HUD: &support::Hud<'static> = &[
    ("items", "2400"),
    ("visible", "2400"),
    ("query buckets/examined/matched", "9999/2400/2400"),
    ("zoom", "100%"),
    ("paint", "99.99 ms"),
    ("draw", "99.99 ms"),
    ("selected", "2400 (report.c.2399)"),
];

/// Items embedding a live component: every this-many-th item.
const LIVE_EVERY: u32 = 300;

/// What an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A large card with lines inside.
    Card,
    /// A one-row item: a pill at zoom 1.
    Pill,
    /// A tiny item: a point (or a short bar) at most zooms.
    Dot,
    /// A live table.
    Table,
    /// A live chart.
    Chart,
}

impl Kind {
    const fn size(self) -> (f64, f64) {
        match self {
            Self::Card => (26.0, 5.0),
            Self::Pill => (20.0, 1.0),
            Self::Dot => (6.0, 1.0),
            Self::Table => (40.0, 12.0),
            Self::Chart => (40.0, 10.0),
        }
    }
}

/// What the generated plane holds, before arrangement.
struct Generated {
    input: bmux_arrange::Input<u32, &'static str>,
    kinds: BTreeMap<ItemId, Kind>,
    zones: BTreeMap<ItemId, (usize, usize)>,
}

/// A seeded synthetic DAG: items flow through the zones, each linked to one to three earlier
/// items, so links never form a cycle.
fn generate() -> Generated {
    let mut lcg = Lcg::new(SEED);
    let mut input: bmux_arrange::Input<u32, &'static str> = bmux_arrange::Input::default();
    let mut kinds = BTreeMap::new();
    let mut zones = BTreeMap::new();
    let per_zone = ITEMS.div_ceil(u32::try_from(ZONES.len()).unwrap_or(1));

    for id in 0..ITEMS {
        let zone = usize::try_from(id / per_zone).unwrap_or(0);
        let sub = usize::try_from(lcg.below(3)).unwrap_or(0);
        let kind = if id % LIVE_EVERY == LIVE_EVERY / 2 {
            if (id / LIVE_EVERY).is_multiple_of(2) {
                Kind::Table
            } else {
                Kind::Chart
            }
        } else {
            match lcg.below(100) {
                0..12 => Kind::Card,
                12..70 => Kind::Pill,
                _ => Kind::Dot,
            }
        };
        let (w, h) = kind.size();
        input
            .items
            .push(bmux_arrange::Item::new(id, w, h).in_zones(vec![ZONES[zone], SUBZONES[sub]]));
        kinds.insert(ItemId(u64::from(id)), kind);
        zones.insert(ItemId(u64::from(id)), (zone, sub));
        // Most items link to one or two earlier ones nearby, so the DAG is many layers deep
        // and its connectors stay short; a few start new chains.
        if id >= 8 {
            let links = match lcg.below(10) {
                0 => 0,
                1..=2 => 2,
                _ => 1,
            };
            for _ in 0..links {
                let from = id - 1 - lcg.below(id.min(48));
                input.links.push((from, id));
            }
        }
    }
    Generated {
        input,
        kinds,
        zones,
    }
}

/// The board: the arranged plane and the caller state its items and live components borrow.
pub struct Board {
    /// The arrangement, converted for the plane.
    pub plane: ArrangedPlane<u32, &'static str>,
    items: BTreeMap<ItemId, PlaneItem<'static>>,
    kinds: BTreeMap<ItemId, Kind>,
    zones: BTreeMap<ItemId, (usize, usize)>,
    rows: Vec<TableRow>,
    tables: BTreeMap<ItemId, RefCell<TableState>>,
    series: BTreeMap<ItemId, Vec<ChartPoint>>,
    /// The selected items.
    pub selected: BTreeSet<ItemId>,
    /// The item the selection started from (and keyboard actions act on).
    pub primary: Option<ItemId>,
    /// The hovered item.
    pub hover: Option<ItemId>,
    /// The plane's styles.
    pub styles: PlaneStyles,
}

impl Board {
    /// The generated, arranged board.
    #[must_use]
    pub fn new() -> Self {
        let generated = generate();
        let plane = ArrangedPlane::arrange(&generated.input, |id| ItemId(u64::from(*id)));
        let mut items = plane.items(|placed| {
            let (zone, sub) = generated
                .zones
                .get(&placed.item)
                .copied()
                .unwrap_or_default();
            Cow::Owned(format!(
                "{}.{}.{:04}",
                ZONES[zone], SUBZONES[sub], placed.id
            ))
        });
        let mut tables = BTreeMap::new();
        let mut series = BTreeMap::new();
        for (id, item) in &mut items {
            let (zone, _) = generated.zones.get(id).copied().unwrap_or_default();
            item.tone = TONES[zone % TONES.len()];
            match generated.kinds.get(id) {
                Some(Kind::Table) => {
                    tables.insert(*id, RefCell::new(TableState::new(Some(0))));
                }
                Some(Kind::Chart) => {
                    series.insert(*id, samples::series(id.0, 0, 40));
                }
                _ => {}
            }
        }
        Self {
            plane,
            items,
            kinds: generated.kinds,
            zones: generated.zones,
            rows: samples::order_rows(),
            tables,
            series,
            selected: BTreeSet::new(),
            primary: None,
            hover: None,
            styles: {
                // Zone bands, labels and the overview's tints in the zones' item tones.
                let mut styles = PlaneStyles::from(ComponentTheme::opaque_dark());
                styles.palette.zone_hues = TONES;
                styles
            },
        }
    }

    /// The item's name.
    #[must_use]
    pub fn name(&self, id: ItemId) -> &str {
        self.items.get(&id).map_or("-", |item| &item.label)
    }

    /// The item's kind.
    #[must_use]
    // Shared with the frame snapshots only; the example itself does not call it.
    #[allow(dead_code)]
    pub fn kind(&self, id: ItemId) -> Option<Kind> {
        self.kinds.get(&id).copied()
    }

    /// Tell the live tables whether they have the keyboard.
    pub fn focus_components(&self, focused: Option<ItemId>) {
        for (id, table) in &self.tables {
            table.borrow_mut().set_focused(focused == Some(*id));
        }
    }

    /// Select `items` alone, the first as the primary.
    pub fn select(&mut self, items: impl IntoIterator<Item = ItemId>) {
        self.selected = items.into_iter().collect();
        self.primary = self.selected.iter().next().copied();
    }

    /// Add or remove `item` from the selection.
    pub fn toggle(&mut self, item: ItemId) {
        if !self.selected.remove(&item) {
            self.selected.insert(item);
            self.primary = Some(item);
        } else if self.primary == Some(item) {
            self.primary = self.selected.iter().next().copied();
        }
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
        let role = if self.primary == Some(id) {
            ItemRole::Selected
        } else if self.selected.contains(&id) {
            ItemRole::Marked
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

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let Some(placed) = self.plane.placement(id) else {
            return Vec::new();
        };
        let (zone, sub) = self.zones.get(&id).copied().unwrap_or_default();
        let style = self.styles.palette.fade_style(
            Style::new()
                .fg(self.styles.palette.text)
                .bg(interior.background),
            interior.emphasis.faded,
        );
        let muted = style.add_modifier(Modifier::DIM);
        vec![
            Line::from_spans(vec![Span::styled(
                format!("{} / {}", ZONES[zone], SUBZONES[sub]),
                muted,
            )]),
            Line::from_spans(vec![Span::styled(
                format!("layer {}  links {}", placed.layer, placed.degree),
                style,
            )]),
        ]
    }

    fn overview_tone(&self, id: ItemId) -> Option<Color> {
        self.items.get(&id).map(|item| item.tone)
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        match self.kinds.get(&id)? {
            Kind::Table => {
                let state = self.tables.get(&id)?;
                Some(
                    ItemContent::component(TableComponent::new(
                        format!("table.{}", id.0),
                        &ORDER_COLUMNS,
                        &self.rows,
                        state,
                    ))
                    .readable(ScreenSize::new(20.0, 4.0)),
                )
            }
            Kind::Chart => {
                let points = self.series.get(&id)?.as_slice();
                let tone = self.items.get(&id)?.tone;
                let name = self.name(id);
                let max = points.iter().fold(1.0_f64, |m, p| m.max(p.y));
                Some(
                    ItemContent::paint(move |cx: &mut PaintCx<'_, '_>, size| {
                        let datasets =
                            [ChartDataset::line(name, points).style(Style::new().fg(tone))];
                        let chart = Chart::new(&datasets, ChartBounds::new(0.0, 39.0, 0.0, max))
                            .policy(ChartPolicy::compact());
                        cx.paint_component(&chart, Rect::new(0, 0, size.width, size.height));
                    })
                    // A chart of fixed data paints the same at a size: its thumbnail is
                    // recorded once and drawn from the picture cache.
                    .revision(ComponentRevision::new(0, 0))
                    .readable(ScreenSize::new(16.0, 4.0)),
                )
            }
            Kind::Card | Kind::Pill | Kind::Dot => None,
        }
    }
}

/// What the HUD reports about the last paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Visible {
    /// Items inside the viewport.
    pub items: usize,
    /// The index query that found them.
    pub query: PlaneQueryStats,
}

/// The showcase: the board, the camera, and the caller-owned input state.
pub struct LargePlane {
    /// What the plane draws.
    pub board: Board,
    /// The camera.
    pub state: PlaneState,
    /// Pointer and keyboard gestures on the plane.
    pub controller: PlaneController,
    /// Focus and capture of live items.
    pub live: LiveInput,
    /// The last paint's write-back.
    pub painted: PlanePaint,
    /// Plain drags draw a selection box (as ctrl + drag always does).
    pub box_mode: bool,
    /// The overview is shown.
    pub overview: bool,
    /// The last paint's visibility counts.
    pub visible: Visible,
    /// The last frame's paint and draw times (`None` in the frame snapshots).
    pub timing: Option<(Duration, Duration)>,
    first: bool,
}

impl LargePlane {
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
            box_mode: false,
            overview: true,
            visible: Visible::default(),
            timing: None,
            first: true,
        }
    }

    /// The help, most important first: the live table's keys while it has them, the plane's
    /// otherwise.
    #[must_use]
    pub const fn help(focused: bool, box_mode: bool) -> &'static support::Keys<'static> {
        if focused {
            return &[
                ("Esc", "hand the keys back"),
                ("arrows", "move in the table"),
            ];
        }
        if box_mode {
            &[
                ("q/Esc", "quit"),
                ("wheel +/-", "zoom"),
                ("drag arrows", "pan"),
                ("f", "fit"),
                ("click", "select"),
                ("ctrl-drag", "box"),
                ("b", "box mode: on"),
                ("Tab", "next"),
                ("Enter", "open"),
                ("o", "overview"),
            ]
        } else {
            &[
                ("q/Esc", "quit"),
                ("wheel +/-", "zoom"),
                ("drag arrows", "pan"),
                ("f", "fit"),
                ("click", "select"),
                ("ctrl-drag", "box"),
                ("b", "box mode"),
                ("Tab", "next"),
                ("Enter", "open"),
                ("o", "overview"),
            ]
        }
    }

    /// Paint the plane into `area`, above the HUD and the help. The HUD takes the rows its
    /// entries need at their widest ([`HUD`]) and the help as many as its longest variant
    /// needs, so neither changing values nor focusing a live item resizes the viewport.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        let hud = support::hud_rows(area.width, HUD);
        let keys = support::key_rows(area.width, Self::help(false, true));
        let (viewport, footer) = support::split_footer(area, hud + keys);
        let palette = self.board.styles.palette;
        cx.fill(
            LocalRect::terminal(area),
            " ",
            Style::new().bg(palette.canvas),
        );
        self.board.hover = self.controller.hover();
        let board = &self.board;
        let ink = ConnectorInk::new(1, bmux_color::Rgb::new(86, 90, 110));
        let connectors = board.plane.connectors(|_| ink);
        let zones = board.plane.zones(|zone| zone.path.join(" / ").into());
        let mut options = board.plane.options();
        if !self.overview {
            options.overview = None;
        }
        let mut plane = Plane::new(board, &board.plane.index, board.styles)
            .connectors(&connectors)
            .zones(&zones)
            .options(options)
            .focused(self.live.focused())
            .grabbing(self.controller.is_pressed())
            .dragging(self.controller.gesture().is_some_and(|g| g.moved))
            // Thousands of items: shade the overview by density rather than dotting each.
            .overview_shading(OverviewShading::DEFAULT);
        if self.first {
            plane = plane.frame_initially(None);
        }
        self.painted = plane.paint(cx, &mut self.state, viewport);
        self.first = false;
        self.controller.paint_box(
            cx,
            viewport,
            Style::new().fg(palette.selected).bg(palette.canvas),
        );
        let items = self.state.visible(&self.board.plane.index).len();
        self.visible = Visible {
            items,
            query: self.board.plane.index.last_query(),
        };
        self.paint_hud(cx, footer);
    }

    fn paint_hud(&self, cx: &mut PaintCx<'_, '_>, footer: Rect) {
        let zoom = self.state.camera().zoom * 100.0;
        let query = self.visible.query;
        let selected = match (self.board.selected.len(), self.board.primary) {
            (0, _) => "-".to_owned(),
            (1, Some(id)) => self.board.name(id).to_owned(),
            (n, Some(id)) => format!("{n} ({})", self.board.name(id)),
            (n, None) => n.to_string(),
        };
        let (paint, draw) = self.timing.unzip();
        let hud = support::hud_rows(footer.width, HUD);
        support::hud(
            cx,
            support::rows(footer, 0, hud),
            HUD,
            &[
                self.board.plane.index.len().to_string(),
                self.visible.items.to_string(),
                format!("{}/{}/{}", query.buckets, query.examined, query.matched),
                format!("{zoom:.0}%"),
                support::millis(paint),
                support::millis(draw),
                selected,
            ],
        );
        let keys = Rect::new(
            footer.x,
            footer.y + hud,
            footer.width,
            footer.height.saturating_sub(hud),
        );
        support::keys(
            cx,
            keys,
            Self::help(self.live.focused().is_some(), self.box_mode),
        );
    }

    /// Finish the camera's motion at once (snapshots and tests).
    // Shared with the frame snapshots only; the example itself does not call it.
    #[allow(dead_code)]
    pub const fn settle(&mut self) {
        self.state.settle();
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
            return Handled::REDRAW;
        }
        if !self.controller.is_pressed() {
            let routed = self.live.route(event, &self.board, &self.painted);
            if routed.focus_changed {
                self.board.focus_components(self.live.focused());
                if let Some(id) = self.live.focused() {
                    self.board.select([id]);
                }
            }
            if routed.consumed() || (routed.focus_changed && !matches!(event, Event::Mouse(_))) {
                return Handled::REDRAW;
            }
        }
        match event {
            Event::Mouse(mouse) => self.mouse(*mouse, now),
            Event::Key(key) => self.key(key.key, now),
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    fn mouse(&mut self, mut mouse: MouseEvent, now: Instant) -> Handled {
        // In box mode a plain left drag draws a box, as ctrl + drag does.
        if self.box_mode
            && matches!(
                mouse.kind,
                MouseEventKind::Down(MouseButton::Left)
                    | MouseEventKind::Drag(MouseButton::Left)
                    | MouseEventKind::Up(MouseButton::Left)
            )
        {
            mouse.modifiers.ctrl = true;
        }
        let context = PlaneInputContext::new(&self.board.plane.index)
            .overview(self.painted.overview.as_ref())
            .selected(self.board.primary)
            .expanded(&self.painted.expanded);
        let response = self
            .controller
            .handle_mouse(&mouse, &mut self.state, &context, now);
        match response.outcome {
            PlaneOutcome::Click { item, modifiers } => {
                if modifiers.ctrl && !self.box_mode {
                    self.board.toggle(item);
                } else {
                    self.board.select([item]);
                }
            }
            PlaneOutcome::Activate(item) => {
                return Handled::animate(self.zoom_to(item, now).or(response.next_frame));
            }
            PlaneOutcome::EmptyClick => self.board.select([]),
            PlaneOutcome::BoxSelect { ref items, .. } => self.board.select(items.iter().copied()),
            _ => {}
        }
        Handled {
            redraw: response.outcome.needs_redraw(),
            next_frame: response.next_frame,
            quit: false,
        }
    }

    fn zoom_to(&mut self, item: ItemId, now: Instant) -> Option<Instant> {
        self.board.select([item]);
        let rect = self.board.plane.index.rect(item)?;
        self.state.focus(&rect, Some(1.0));
        self.controller.kick(&self.state, now)
    }

    fn key(&mut self, key: KeyCode, now: Instant) -> Handled {
        let index = &self.board.plane.index;
        let selected = self.board.primary;
        let response = match key {
            KeyCode::Char('q') | KeyCode::Escape => return Handled::QUIT,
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
            KeyCode::Char('b') => {
                self.box_mode = !self.box_mode;
                return Handled::REDRAW;
            }
            KeyCode::Char('o') => {
                self.overview = !self.overview;
                return Handled::REDRAW;
            }
            KeyCode::Tab => {
                // The next item in reading order among those visible, else the first.
                let visible = self.state.visible(index);
                let next = selected
                    .and_then(|s| visible.iter().position(|id| *id == s))
                    .map_or(0, |p| p + 1);
                let Some(id) = visible.get(next).or_else(|| visible.first()).copied() else {
                    return Handled::NONE;
                };
                self.board.select([id]);
                let frame =
                    self.controller
                        .reveal(&mut self.state, &self.board.plane.index, id, now);
                return Handled::animate(frame);
            }
            KeyCode::Enter => {
                let Some(id) = selected else {
                    return Handled::NONE;
                };
                if self
                    .painted
                    .live
                    .iter()
                    .any(|l| l.id == id && l.interactive)
                {
                    self.live.focus(Some(id));
                    self.board.focus_components(self.live.focused());
                    return Handled::REDRAW;
                }
                return Handled::animate(self.zoom_to(id, now));
            }
            _ => return Handled::NONE,
        };
        Handled {
            redraw: response.outcome.needs_redraw(),
            next_frame: response.next_frame,
            quit: false,
        }
    }

    /// An animation frame fired at `now`.
    // Shared with the example's runtime loop only; the frame snapshots settle the camera.
    #[allow(dead_code)]
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        self.controller.frame(&mut self.state, now)
    }
}

impl Default for LargePlane {
    fn default() -> Self {
        Self::new()
    }
}
