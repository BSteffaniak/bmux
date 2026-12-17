//! The plane studio's scene: a few cards and a live notes panel on a plane, edited in place
//! (move, connect and resize through `PlaneEditor`) and snapped open (lifted out of its slot by
//! `ItemLift` while the camera flies to fill the viewport with it and locks there), with the
//! input policy the example and its frame snapshots share.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::Instant;

use bmux_keyboard::KeyCode;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::{
    Connector, ConnectorInk, EditOutcome, EditResponse, ItemBounds, ItemContent, ItemEmphasis,
    ItemId, ItemLift, ItemRole, LiveInput, Plane, PlaneCamera, PlaneController, PlaneEditor,
    PlaneEditorStyles, PlaneIndex, PlaneInputContext, PlaneItem, PlaneItems, PlaneOptions,
    PlaneOutcome, PlanePaint, PlaneState, PlaneStyles, TransitionConfig, WorldRect,
};
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::text_view::TextViewComponent;
use bmux_tui_components::theme::ComponentTheme;

use crate::support::Handled;

/// The notes panel: the item with live content.
pub const NOTES: ItemId = ItemId(3);

const NOTES_TEXT: &str = "Hover a card to see its resize handles: drag a corner or an edge \
    to resize it, the middle to move it, a port to connect it. Select a panel and press Enter \
    (or click it again) to snap it open: it lifts out of its slot, which keeps its place, and \
    grows to fill the screen while the camera flies to it and locks. Esc lands it back. While \
    it is open, click inside to scroll this text with the wheel.";

/// (id, name, x, y, width, height, tone).
const SPECS: [(u64, &str, f64, f64, f64, f64, Color); 4] = [
    (1, "ingest", 0.0, 0.0, 24.0, 5.0, Color::Rgb(120, 180, 255)),
    (
        2,
        "transform",
        34.0,
        0.0,
        24.0,
        5.0,
        Color::Rgb(230, 180, 90),
    ),
    (3, "notes", 14.0, 9.0, 36.0, 10.0, Color::Rgb(160, 160, 170)),
    (4, "report", 68.0, 0.0, 24.0, 5.0, Color::Rgb(240, 120, 150)),
];

const KEYS: &str = "Enter snap  Esc land  f fit  q quit";

/// A link's ends and its two-point route.
type Route = (ItemId, ItemId, [(f64, f64); 2]);

/// What the plane draws: the items at their rectangles (with an edit in progress previewed),
/// the links and the notes' text.
pub struct Board {
    rects: BTreeMap<ItemId, WorldRect>,
    names: BTreeMap<ItemId, &'static str>,
    tones: BTreeMap<ItemId, Color>,
    /// An item's rectangle while it is moved or resized.
    pub preview: Option<(ItemId, WorldRect)>,
    /// Links, upstream first.
    pub links: Vec<(ItemId, ItemId)>,
    notes: Vec<Line>,
    scroll: Cell<ScrollViewState>,
    /// The selected item.
    pub selected: Option<ItemId>,
    /// The hovered item.
    pub hover: Option<ItemId>,
    /// The plane's styles.
    pub styles: PlaneStyles,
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

impl Board {
    fn new() -> Self {
        let mut rects = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut tones = BTreeMap::new();
        for (id, name, x, y, w, h, tone) in SPECS {
            rects.insert(ItemId(id), WorldRect::new(x, y, w, h));
            names.insert(ItemId(id), name);
            tones.insert(ItemId(id), tone);
        }
        Self {
            rects,
            names,
            tones,
            preview: None,
            links: vec![
                (ItemId(1), ItemId(2)),
                (ItemId(2), ItemId(4)),
                (ItemId(1), NOTES),
            ],
            notes: wrap(NOTES_TEXT, 30),
            scroll: Cell::new(ScrollViewState::new()),
            selected: None,
            hover: None,
            styles: PlaneStyles::from(ComponentTheme::opaque_dark()),
        }
    }

    /// Item `id`'s rectangle as drawn (its preview while it is edited).
    #[must_use]
    pub fn rect(&self, id: ItemId) -> Option<WorldRect> {
        match self.preview {
            Some((edited, rect)) if edited == id => Some(rect),
            _ => self.rects.get(&id).copied(),
        }
    }

    /// Item `id`'s committed rectangle.
    #[must_use]
    pub fn committed(&self, id: ItemId) -> Option<WorldRect> {
        self.rects.get(&id).copied()
    }

    /// The index of the items as drawn.
    fn index(&self) -> PlaneIndex {
        PlaneIndex::from_items(
            self.rects
                .keys()
                .filter_map(|id| self.rect(*id).map(|rect| (*id, rect))),
        )
    }

    /// Each link's route, from its upstream item's right middle to its downstream item's left
    /// middle.
    fn routes(&self) -> Vec<Route> {
        self.links
            .iter()
            .filter_map(|&(from, to)| {
                let (a, b) = (self.rect(from)?, self.rect(to)?);
                Some((
                    from,
                    to,
                    [
                        (a.x + a.width, a.y + a.height / 2.0),
                        (b.x, b.y + b.height / 2.0),
                    ],
                ))
            })
            .collect()
    }

    fn name(&self, id: ItemId) -> &'static str {
        self.names.get(&id).copied().unwrap_or("-")
    }
}

impl PlaneItems for Board {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let mut item = PlaneItem::new(id, self.rect(id)?, self.name(id));
        item.tone = self.tones.get(&id).copied().unwrap_or(Color::Default);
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
        (id == NOTES).then(|| {
            ItemContent::component(TextViewComponent::new(
                "studio.notes",
                &self.notes,
                &self.scroll,
            ))
        })
    }
}

/// The studio: the board, the camera, and the caller-owned input, editing and lift state.
pub struct Studio {
    /// What the plane draws.
    pub board: Board,
    /// The items as drawn in the last paint.
    pub index: PlaneIndex,
    /// The camera.
    pub state: PlaneState,
    /// Pointer and keyboard gestures on the plane.
    pub controller: PlaneController,
    /// Move, connect and resize gestures in front of the controller.
    pub editor: PlaneEditor,
    /// Focus and capture of the live notes.
    pub live: LiveInput,
    /// The snapped panel, lifted out of its slot.
    pub lift: ItemLift,
    /// The last paint's write-back.
    pub painted: PlanePaint,
    /// The caller's clock: the instant of the last event or frame.
    pub clock: Instant,
    first: bool,
}

impl Studio {
    /// The studio at `now`, framed on its first paint.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        let board = Board::new();
        let index = board.index();
        Self {
            board,
            index,
            state: PlaneState::default(),
            controller: PlaneController::default(),
            editor: PlaneEditor::default(),
            live: LiveInput::default(),
            lift: ItemLift::new(TransitionConfig::DEFAULT),
            painted: PlanePaint {
                overview: None,
                zoom_control: None,
                framed: false,
                expanded: Vec::new(),
                live: Vec::new(),
            },
            clock: now,
            first: true,
        }
    }

    /// The plane's viewport in `area`: all of it but the status row.
    #[must_use]
    pub const fn viewport(area: Rect) -> Rect {
        Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1))
    }

    /// Paint the studio into `area`: the plane, the editor's ports and handles, and a status
    /// row.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        let viewport = Self::viewport(area);
        let palette = self.board.styles.palette;
        cx.fill(
            LocalRect::terminal(area),
            " ",
            Style::new().bg(palette.canvas),
        );
        self.board.hover = self.controller.hover();
        self.index = self.board.index();
        let board = &self.board;
        let routes = board.routes();
        let ink = ConnectorInk::new(1, bmux_color::Rgb::new(110, 115, 135));
        let bounds = |id: ItemId| {
            board
                .rect(id)
                .map_or(ItemBounds::new(0.0, 0.0, 0.0, 0.0), |r| {
                    ItemBounds::new(r.x, r.y, r.width, r.height)
                })
        };
        let connectors: Vec<Connector<'_>> = routes
            .iter()
            .map(|(from, to, points)| Connector::new(points, bounds(*from), bounds(*to), ink))
            .collect();
        let mut plane = Plane::new(board, &self.index, board.styles)
            .connectors(&connectors)
            .options(PlaneOptions {
                overview: None,
                zoom_control: None,
                ..PlaneOptions::DEFAULT
            })
            .focused(self.live.focused())
            .lifted(self.lift.lifted(self.clock))
            .grabbing(self.controller.is_pressed())
            .dragging(self.controller.gesture().is_some_and(|g| g.moved));
        if self.first {
            plane = plane.frame_initially(None);
        }
        self.painted = plane.paint(cx, &mut self.state, viewport);
        self.first = false;
        let context = PlaneInputContext::new(&self.index)
            .expanded(&self.painted.expanded)
            .lifted(self.lift.item());
        self.editor.paint(
            cx,
            &self.state,
            &context,
            self.controller.hover(),
            &PlaneEditorStyles::from_palette(&palette),
            "plane",
        );
        let style = Style::new()
            .fg(palette.on_selected)
            .bg(palette.selected)
            .add_modifier(Modifier::BOLD);
        let status = Rect::new(area.x, viewport.bottom(), area.width, 1);
        if area.height > 0 {
            cx.write_line_with_fallback_style(
                LocalRect::terminal(status),
                &Line::from_spans(vec![Span::styled(self.status(), style)]),
                style,
            );
        }
    }

    /// The status: the zoom, the selection, what is snapped and the keys.
    #[must_use]
    pub fn status(&self) -> String {
        let zoom = self.state.camera().zoom * 100.0;
        let selected = self.board.selected.map_or("-", |id| self.board.name(id));
        let snapped = match (self.lift.item(), self.lift.is_landing()) {
            (Some(id), false) if self.state.is_lock_engaged() => {
                format!(" | snapped {}", self.board.name(id))
            }
            (Some(id), false) => format!(" | snapping {}", self.board.name(id)),
            (Some(id), true) => format!(" | landing {}", self.board.name(id)),
            (None, _) => String::new(),
        };
        format!(" zoom {zoom:.0}% | selected {selected}{snapped} | {KEYS}")
    }

    /// The rectangle a panel snaps to: the viewport's size at zoom 1, centred on `slot`.
    fn snap_rect(slot: WorldRect, viewport: Rect) -> WorldRect {
        let (cx, cy) = slot.center();
        let (w, h) = (f64::from(viewport.width), f64::from(viewport.height));
        WorldRect::new(cx - w / 2.0, cy - h / 2.0, w, h)
    }

    /// Snap `item` open at `now`: lift it out of its slot toward the viewport-filling rectangle
    /// while the camera flies there and locks.
    fn snap(&mut self, item: ItemId, now: Instant) -> Option<Instant> {
        let slot = self.board.committed(item)?;
        self.board.selected = Some(item);
        let target = Self::snap_rect(slot, self.state.viewport());
        self.lift.lift(item, slot, target, now);
        self.state.lock(target);
        self.next_frame(now)
    }

    /// Land the snapped panel at `now`, zooming back out to show its neighbours.
    fn land(&mut self, now: Instant) -> Option<Instant> {
        let slot = self.lift.slot()?;
        self.lift.land(now);
        let (x, y) = slot.center();
        self.state.unlock();
        self.state.set_target(PlaneCamera::new(x, y, 0.8));
        self.next_frame(now)
    }

    fn next_frame(&mut self, now: Instant) -> Option<Instant> {
        let interval = self.controller.config.frame_interval;
        let camera = self.controller.kick(&self.state, now);
        let lift = self
            .lift
            .is_animating(now)
            .then(|| now.checked_add(interval).unwrap_or(now));
        match (camera, lift) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Handle one terminal event at `now`: the live notes first, then the editor (which passes
    /// the rest to the controller), then the studio's keys.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        self.clock = now;
        match event {
            Event::Key(key) => self.key(key.key, key.modifiers.ctrl, now),
            Event::Resize(size) => {
                self.resized(*size);
                Handled::REDRAW
            }
            Event::Mouse(mouse) => {
                if !self.editor.is_editing() && !self.controller.is_pressed() {
                    let routed = self.live.route(event, &self.board, &self.painted);
                    if routed.focus_changed
                        && let Some(id) = self.live.focused()
                    {
                        // Clicking into the live notes selects them too.
                        self.board.selected = Some(id);
                    }
                    if routed.consumed() {
                        return Handled::REDRAW;
                    }
                }
                let context = PlaneInputContext::new(&self.index)
                    .expanded(&self.painted.expanded)
                    .selected(self.board.selected)
                    .lifted(self.lift.item());
                let response = self.editor.handle_mouse(
                    mouse,
                    &mut self.state,
                    &mut self.controller,
                    &context,
                    now,
                );
                let redraw = response.needs_redraw();
                let mut next = None;
                match response {
                    EditResponse::Edit(edit) => self.edited(edit),
                    EditResponse::Plane(response) => {
                        next = response.next_frame;
                        match response.outcome {
                            PlaneOutcome::Click { item, .. } => self.board.selected = Some(item),
                            PlaneOutcome::Activate(item) => next = self.snap(item, now),
                            PlaneOutcome::EmptyClick => self.board.selected = None,
                            _ => {}
                        }
                    }
                }
                // A manual pan or zoom releases the lock: the snapped panel lands.
                if self.lift.item().is_some()
                    && !self.lift.is_landing()
                    && self.state.locked().is_none()
                {
                    self.lift.land(now);
                    next = self.next_frame(now).or(next);
                }
                Handled {
                    redraw,
                    next_frame: next,
                    quit: false,
                }
            }
            _ => Handled::NONE,
        }
    }

    fn edited(&mut self, edit: EditOutcome) {
        let board = &mut self.board;
        match edit {
            EditOutcome::Moving { item, x, y } => {
                board.preview = board
                    .committed(item)
                    .map(|r| (item, WorldRect::new(x, y, r.width, r.height)));
            }
            EditOutcome::Resizing { item, rect, .. } => board.preview = Some((item, rect)),
            EditOutcome::Moved { item, x, y } => {
                board.preview = None;
                if let Some(rect) = board.rects.get_mut(&item) {
                    rect.x = x;
                    rect.y = y;
                }
            }
            EditOutcome::Resized { item, rect } => {
                board.preview = None;
                board.rects.insert(item, rect);
            }
            EditOutcome::Connected { from, to } => {
                if !board.links.contains(&(from, to)) {
                    board.links.push((from, to));
                }
            }
            EditOutcome::Connecting { .. } => {}
            EditOutcome::Cancelled => board.preview = None,
        }
    }

    fn key(&mut self, key: KeyCode, ctrl: bool, now: Instant) -> Handled {
        if self.live.focused().is_some() && key != KeyCode::Escape {
            return Handled::NONE;
        }
        match key {
            KeyCode::Escape => {
                if self.editor.cancel().is_some() {
                    self.board.preview = None;
                    return Handled::REDRAW;
                }
                if self.live.focused().is_some() {
                    self.live.blur();
                    return Handled::REDRAW;
                }
                Handled::animate(self.land(now))
            }
            KeyCode::Enter => self
                .board
                .selected
                .map_or(Handled::NONE, |id| Handled::animate(self.snap(id, now))),
            KeyCode::Char('f') => {
                let response = self.controller.fit(&mut self.state, &self.index, now);
                Handled::animate(response.next_frame)
            }
            KeyCode::Char('q') => Handled::QUIT,
            KeyCode::Char('c') if ctrl => Handled::QUIT,
            _ => Handled::NONE,
        }
    }

    /// The terminal is now `size`: a snapped panel is re-derived to fill the new viewport, and
    /// the camera re-placed, exactly and at once.
    fn resized(&mut self, size: Size) {
        let viewport = Self::viewport(Rect::new(0, 0, size.width, size.height));
        self.state.set_viewport(viewport);
        if let (Some(slot), false) = (self.lift.slot(), self.lift.is_landing()) {
            let target = Self::snap_rect(slot, viewport);
            if self.lift.is_animating(self.clock) {
                self.lift.retarget(target, self.clock);
            } else {
                self.lift.place(target);
            }
            self.state.set_lock_rect(target);
        }
    }

    /// An animation frame fired at `now`; returns when the next one is due.
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        self.clock = now;
        let interval = self.controller.config.frame_interval;
        let camera = self.controller.frame(&mut self.state, now);
        let lift = self.lift.advance(now, interval);
        match (camera, lift) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}
