//! The nested plane's scene: panels nested fourteen levels deep, each a fifth of its parent,
//! with live content at every level, drawn through a `FrameStack`, and the input policy (fly,
//! morph and lock onto a panel; Esc to its parent) the example and its frame snapshots share.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bmux_keyboard::KeyCode;
use bmux_tui::component::ComponentRevision;
use bmux_tui::event::Event;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Easing, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::{
    Frame, FrameId, FrameStack, FrameStackConfig, FrameView, Heading, ItemContent, ItemEmphasis,
    ItemId, ItemRole, Plane, PlaneConfig, PlaneController, PlaneIndex, PlaneInputContext,
    PlaneItem, PlaneItems, PlaneOptions, PlaneOutcome, PlanePaint, PlaneState, PlaneStyles,
    ScreenSize, WorldRect, WorldTransform, ZoomLimits,
};
use bmux_tui_components::theme::ComponentTheme;

use crate::support::{self, Handled};

/// Levels below the root panel.
pub const LEVELS: u64 = 14;
/// Every panel's extent in its own coordinates (cells at zoom 1).
pub const BOUNDS: WorldRect = WorldRect::new(0.0, 0.0, 120.0, 48.0);
/// Each child panel is this many times smaller than its parent.
pub const SHRINK: f64 = 5.0;
/// How long a panel takes to morph to (or from) the viewport's shape.
const MORPH: Duration = Duration::from_millis(320);
/// How often the live content ticks.
const TICK: Duration = Duration::from_millis(250);
/// The animation frame interval.
const FRAME: Duration = Duration::from_millis(16);

/// The HUD's entries at their widest.
pub const HUD: &support::Hud<'static> = &[
    ("anchor", "level 14 · b"),
    ("locked", "level 14 · b"),
    ("zoom", "9999%"),
    ("frames", "999"),
    ("re-roots", "9999"),
];

/// The help.
pub const KEYS: &support::Keys<'static> = &[
    ("click", "fly in"),
    ("Esc", "parent"),
    ("d", "dive"),
    ("r", "root"),
    ("wheel/+/-", "zoom"),
    ("drag/arrows", "pan"),
    ("q", "quit"),
];

const TONES: [Color; 6] = [
    Color::Rgb(120, 180, 255),
    Color::Rgb(110, 210, 140),
    Color::Rgb(230, 180, 90),
    Color::Rgb(240, 120, 150),
    Color::Rgb(180, 140, 250),
    Color::Rgb(100, 210, 210),
];

const WORDS: [&str; 8] = [
    "planned", "fetched", "measured", "drew", "cached", "replayed", "settled", "resumed",
];

/// The chain panel at `level` (the root is level 0); its siblings are `slot` 1 and 2.
#[must_use]
pub const fn panel(level: u64, slot: u64) -> FrameId {
    FrameId(level * 4 + slot)
}

/// The deepest panel.
pub const DEEPEST: FrameId = panel(LEVELS, 0);

const fn level_of(frame: FrameId) -> u64 {
    frame.0 / 4
}

/// A panel's name.
#[must_use]
pub fn name(frame: FrameId) -> String {
    match frame.0 % 4 {
        0 => format!("level {}", level_of(frame)),
        slot => format!(
            "level {} · {}",
            level_of(frame),
            if slot == 1 { "a" } else { "b" }
        ),
    }
}

/// Where the child in `slot` of a panel sits: three slots along its lower part.
fn slot_placement(slot: u64) -> WorldTransform {
    #[allow(clippy::cast_precision_loss)]
    let x = (slot as f64).mul_add(38.0, 8.0);
    WorldTransform::new(1.0 / SHRINK, x, 26.0)
}

/// What an item of a panel is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The panel itself.
    Panel,
    /// Its live activity readout.
    Activity,
    /// Its live log.
    Log,
}

impl Part {
    const ALL: [Self; 3] = [Self::Panel, Self::Activity, Self::Log];

    const fn rect(self) -> WorldRect {
        match self {
            Self::Panel => BOUNDS,
            Self::Activity => WorldRect::new(3.0, 3.0, 54.0, 20.0),
            Self::Log => WorldRect::new(63.0, 3.0, 54.0, 20.0),
        }
    }

    const fn index(self) -> u64 {
        match self {
            Self::Panel => 0,
            Self::Activity => 1,
            Self::Log => 2,
        }
    }

    const fn item(self, frame: FrameId) -> ItemId {
        ItemId(frame.0 * 4 + self.index())
    }
}

/// An item drawn this frame.
#[derive(Debug, Clone)]
struct Entry {
    frame: FrameId,
    part: Part,
    rect: WorldRect,
    label: String,
}

/// A panel's drawn rectangle easing between two rectangles in its own coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Morph {
    from: WorldRect,
    to: WorldRect,
    /// When it started; `None` once it has arrived.
    start: Option<Instant>,
}

impl Morph {
    fn at(&self, now: Instant) -> WorldRect {
        let Some(start) = self.start else {
            return self.to;
        };
        let t = Easing::EaseOut.progress(now.saturating_duration_since(start), MORPH);
        let lerp = |a: f64, b: f64| (b - a).mul_add(t, a);
        WorldRect::new(
            lerp(self.from.x, self.to.x),
            lerp(self.from.y, self.to.y),
            lerp(self.from.width, self.to.width),
            lerp(self.from.height, self.to.height),
        )
    }

    fn arrived(&self, now: Instant) -> bool {
        self.start
            .is_none_or(|start| now.saturating_duration_since(start) >= MORPH)
    }
}

/// The rectangle of the viewport's shape around a panel's bounds, centred on them: what a
/// locked panel morphs to, so it fills the viewport edge to edge.
#[must_use]
pub fn viewport_shaped(viewport: Rect) -> WorldRect {
    let (columns, rows) = (f64::from(viewport.width), f64::from(viewport.height));
    if columns <= 0.0 || rows <= 0.0 {
        return BOUNDS;
    }
    let aspect = columns / rows;
    let (cx, cy) = BOUNDS.center();
    let (width, height) = if aspect >= BOUNDS.width / BOUNDS.height {
        (BOUNDS.height * aspect, BOUNDS.height)
    } else {
        (BOUNDS.width, BOUNDS.width / aspect)
    };
    WorldRect::new(cx - width / 2.0, cy - height / 2.0, width, height)
}

/// What the plane draws this frame: the items in anchor coordinates and what colours them.
#[derive(Debug, Default)]
pub struct Board {
    entries: BTreeMap<ItemId, Entry>,
    locked: Option<FrameId>,
    hover: Option<ItemId>,
    tick: u64,
}

/// The nested plane: its frames, camera, input and the items drawn this frame.
pub struct Nested {
    /// The frames and the anchor the camera is expressed in.
    pub stack: FrameStack,
    /// The camera.
    pub state: PlaneState,
    /// Pointer and keyboard gestures.
    pub controller: PlaneController,
    /// The last paint's write-back.
    pub painted: PlanePaint,
    /// The items drawn this frame, in anchor coordinates.
    pub index: PlaneIndex,
    /// The frames drawn this frame.
    pub window: Vec<FrameView>,
    /// The panel the camera is locked onto (flying there or arrived).
    pub locked: Option<FrameId>,
    /// Re-roots so far.
    pub re_roots: usize,
    /// The instant the scene was made: the live content ticks from it.
    pub epoch: Instant,
    /// The latest instant an event or frame arrived at.
    pub now: Instant,
    board: Board,
    morphs: BTreeMap<FrameId, Morph>,
    styles: PlaneStyles,
    viewport: Rect,
}

impl Nested {
    /// The scene at `now`, locked onto the root panel.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        let root = panel(0, 0);
        let mut stack = FrameStack::new(FrameStackConfig::DEFAULT, root, BOUNDS);
        for level in 1..=LEVELS {
            let parent = panel(level - 1, 0);
            let chain_slot = level % 3;
            let mut slot = 1;
            for position in 0..3 {
                let id = if position == chain_slot {
                    panel(level, 0)
                } else {
                    let id = panel(level, slot);
                    slot += 1;
                    id
                };
                stack.set_frame(id, Frame::nested(parent, slot_placement(position), BOUNDS));
            }
        }
        let mut state = PlaneState::new(PlaneConfig {
            zoom: ZoomLimits {
                min: 0.02,
                max: 50.0,
            },
            ..PlaneConfig::DEFAULT
        });
        stack.lock(&mut state, root, BOUNDS);
        state.settle();
        let mut morphs = BTreeMap::new();
        morphs.insert(
            root,
            Morph {
                from: BOUNDS,
                to: BOUNDS,
                start: None,
            },
        );
        Self {
            stack,
            state,
            controller: PlaneController::default(),
            painted: PlanePaint {
                overview: None,
                zoom_control: None,
                framed: false,
                expanded: Vec::new(),
                live: Vec::new(),
            },
            index: PlaneIndex::default(),
            window: Vec::new(),
            locked: Some(root),
            re_roots: 0,
            epoch: now,
            now,
            board: Board::default(),
            morphs,
            styles: PlaneStyles::from(ComponentTheme::opaque_dark()),
            viewport: Rect::default(),
        }
    }

    /// The live content's tick at the latest instant.
    #[must_use]
    pub fn tick(&self) -> u64 {
        let elapsed = self.now.saturating_duration_since(self.epoch);
        u64::try_from(elapsed.as_millis() / TICK.as_millis()).unwrap_or(u64::MAX)
    }

    /// The panel `frame`'s drawn rectangle in its own coordinates.
    fn panel_rect(&self, frame: FrameId) -> WorldRect {
        self.morphs
            .get(&frame)
            .map_or(BOUNDS, |morph| morph.at(self.now))
    }

    /// Fly to `frame`, morphing it to the viewport's shape, and lock there.
    pub fn fly_to(&mut self, frame: FrameId) -> Option<Instant> {
        self.stack.frame(frame)?;
        if let Some(old) = self.locked.take()
            && old != frame
        {
            self.release(old);
        }
        let from = self.panel_rect(frame);
        self.morphs.insert(
            frame,
            Morph {
                from,
                to: viewport_shaped(self.viewport),
                start: Some(self.now),
            },
        );
        self.stack.lock(&mut self.state, frame, from);
        self.locked = Some(frame);
        Some(self.now + FRAME)
    }

    /// Ease `frame` back to its own bounds.
    fn release(&mut self, frame: FrameId) {
        let from = self.panel_rect(frame);
        self.morphs.insert(
            frame,
            Morph {
                from,
                to: BOUNDS,
                start: Some(self.now),
            },
        );
    }

    /// The parent of the locked panel (or of the anchor), or the root.
    fn parent_target(&self) -> FrameId {
        let from = self.locked.unwrap_or_else(|| self.stack.anchor());
        self.stack
            .frame(from)
            .and_then(|frame| frame.parent)
            .unwrap_or(from)
    }

    /// Bring the camera, the lock and the anchor up to date for `viewport`, and rebuild the
    /// items drawn in it from the frame window.
    pub fn sync(&mut self, viewport: Rect) {
        self.viewport = viewport;
        // A resize re-places a locked camera exactly (layout write-back).
        self.state.set_viewport(viewport);
        if let Some(frame) = self.locked {
            let shaped = viewport_shaped(viewport);
            if let Some(morph) = self.morphs.get_mut(&frame) {
                morph.to = shaped;
            }
            let rect = self.panel_rect(frame);
            if !self.stack.set_lock_rect(&mut self.state, frame, rect) {
                // A manual pan or zoom released it.
                self.locked = None;
                self.release(frame);
            }
        }
        if let Some(map) = self.stack.update(&mut self.state) {
            self.controller.rebase(&map);
            self.re_roots += 1;
        }
        self.stack
            .window(self.state.camera(), viewport, &mut self.window);
        self.board.entries.clear();
        self.board.locked = self.locked;
        self.board.hover = self.controller.hover();
        self.board.tick = self.tick();
        for view in &self.window {
            for part in Part::ALL {
                let local = if part == Part::Panel {
                    self.morphs
                        .get(&view.id)
                        .map_or(BOUNDS, |morph| morph.at(self.now))
                } else {
                    part.rect()
                };
                self.board.entries.insert(
                    part.item(view.id),
                    Entry {
                        frame: view.id,
                        part,
                        rect: view.to_anchor.apply_rect(&local),
                        label: name(view.id),
                    },
                );
            }
        }
        // In paint order: the frame window's order, each panel before its content.
        self.index = PlaneIndex::from_items(self.window.iter().flat_map(|view| {
            Part::ALL.into_iter().filter_map(|part| {
                let id = part.item(view.id);
                self.board.entries.get(&id).map(|entry| (id, entry.rect))
            })
        }));
    }

    /// Paint the scene into `area`: the plane above the HUD and the help.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        let footer = support::hud_rows(area.width, HUD) + support::key_rows(area.width, KEYS);
        let (viewport, rows) = support::split_footer(area, footer);
        support::clear(cx, area);
        self.sync(viewport);
        let options = PlaneOptions {
            overview: None,
            zoom_control: None,
            ..PlaneOptions::DEFAULT
        };
        let plane = Plane::new(&self.board, &self.index, self.styles)
            .options(options)
            .grabbing(self.controller.is_pressed())
            .dragging(self.controller.gesture().is_some_and(|g| g.moved));
        let painted = plane.paint(cx, &mut self.state, viewport);
        self.painted = painted;
        let hud_rows = support::hud_rows(area.width, HUD);
        let values = [
            name(self.stack.anchor()),
            self.locked.map_or_else(|| "-".to_owned(), name),
            format!("{:.0}%", self.state.camera().zoom * 100.0),
            self.window.len().to_string(),
            self.re_roots.to_string(),
        ];
        support::hud(cx, support::rows(rows, 0, hud_rows), HUD, &values);
        support::keys(
            cx,
            support::rows(rows, hud_rows, rows.height.saturating_sub(hud_rows)),
            KEYS,
        );
    }

    /// Handle one terminal event at `now`.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        self.now = now;
        match event {
            Event::Mouse(mouse) => {
                let context = PlaneInputContext::new(&self.index);
                let response = self
                    .controller
                    .handle_mouse(mouse, &mut self.state, &context, now);
                match response.outcome {
                    PlaneOutcome::Click { item, .. } | PlaneOutcome::Activate(item) => {
                        let frame = self.frame_of(item);
                        if let Some(frame) = frame
                            && self.locked != Some(frame)
                        {
                            return Handled::animate(self.fly_to(frame));
                        }
                        Handled::REDRAW
                    }
                    outcome => Handled {
                        redraw: outcome.needs_redraw(),
                        next_frame: response.next_frame,
                        quit: false,
                    },
                }
            }
            Event::Key(key) => self.key(key.key, now),
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    fn key(&mut self, key: KeyCode, now: Instant) -> Handled {
        let response = match key {
            KeyCode::Char('q') => return Handled::QUIT,
            KeyCode::Escape => return Handled::animate(self.fly_to(self.parent_target())),
            KeyCode::Char('d') => return Handled::animate(self.fly_to(DEEPEST)),
            KeyCode::Char('r') => return Handled::animate(self.fly_to(panel(0, 0))),
            KeyCode::Left => self.controller.pan(&mut self.state, Heading::Left, now),
            KeyCode::Right => self.controller.pan(&mut self.state, Heading::Right, now),
            KeyCode::Up => self.controller.pan(&mut self.state, Heading::Up, now),
            KeyCode::Down => self.controller.pan(&mut self.state, Heading::Down, now),
            KeyCode::Char('+' | '=') => {
                self.controller
                    .zoom_in(&mut self.state, &self.index, None, now)
            }
            KeyCode::Char('-') => self
                .controller
                .zoom_out(&mut self.state, &self.index, None, now),
            _ => return Handled::NONE,
        };
        Handled {
            redraw: response.outcome.needs_redraw(),
            next_frame: response.next_frame,
            quit: false,
        }
    }

    /// An animation frame fired at `now`: step the camera and the morphs, and tick the live
    /// content. Returns when the next frame is due.
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        self.now = now;
        let camera = self.controller.frame(&mut self.state, now);
        let locked = self.locked;
        self.morphs.retain(|frame, morph| {
            Some(*frame) == locked || !morph.arrived(now) || morph.to != BOUNDS
        });
        let morphing = self.morphs.values().any(|morph| !morph.arrived(now));
        let moving = (morphing || self.state.is_animating()).then(|| now + FRAME);
        let tick = self.epoch + TICK * u32::try_from(self.tick() + 1).unwrap_or(u32::MAX);
        [camera, moving, Some(tick)].into_iter().flatten().min()
    }

    /// The first frame: the live content ticks from the start.
    // Shared with the example's runtime only; the frame snapshots drive frames themselves.
    #[allow(dead_code)]
    #[must_use]
    pub fn start(&self) -> Instant {
        self.epoch + TICK
    }

    /// The frame `item` belongs to.
    #[must_use]
    pub fn frame_of(&self, item: ItemId) -> Option<FrameId> {
        self.board.entries.get(&item).map(|entry| entry.frame)
    }
}

impl Board {
    fn activity(&self, frame: FrameId, tone: Color) -> ItemContent<'_> {
        let level = level_of(frame);
        let tick = self.tick;
        let title = name(frame);
        ItemContent::paint(move |cx: &mut PaintCx<'_, '_>, size: Size| {
            let base = Style::new().fg(Color::Rgb(220, 222, 230));
            let spinner = ["|", "/", "-", "\\"][usize::try_from(tick % 4).unwrap_or(0)];
            let filled = usize::try_from((tick + level * 3) % 21).unwrap_or(0);
            let bar_width = usize::from(size.width.saturating_sub(4));
            let bar: String = (0..bar_width)
                .map(|i| {
                    if i * 20 < filled * bar_width {
                        '#'
                    } else {
                        '.'
                    }
                })
                .collect();
            let lines = [
                Line::from_spans(vec![Span::styled(
                    format!(" {title} {spinner}"),
                    base.fg(tone).add_modifier(Modifier::BOLD),
                )]),
                Line::from_spans(vec![Span::styled(
                    format!(
                        " depth {level} of {LEVELS}, 1/{} of the root",
                        5_u64.pow(u32::try_from(level).unwrap_or(0))
                    ),
                    base,
                )]),
                Line::from_spans(vec![Span::styled(format!(" tick {tick}"), base)]),
                Line::from_spans(vec![Span::styled(format!(" [{bar}]"), base.fg(tone))]),
            ];
            for (y, line) in (0..size.height).zip(lines.iter()) {
                cx.write_line(LocalRect::new(0, i64::from(y), size.width, 1), line);
            }
        })
        .revision(ComponentRevision::new(0, tick))
        .readable(ScreenSize::new(16.0, 3.0))
    }

    fn log(&self, frame: FrameId) -> ItemContent<'_> {
        let level = level_of(frame);
        let tick = self.tick;
        ItemContent::paint(move |cx: &mut PaintCx<'_, '_>, size: Size| {
            let base = Style::new().fg(Color::Rgb(170, 174, 190));
            let rows = u64::from(size.height);
            let first = (tick + level).saturating_sub(rows.saturating_sub(1));
            for (y, n) in (0..size.height).zip(first..) {
                let word = WORDS[usize::try_from((n * 7 + level) % 8).unwrap_or(0)];
                let line = Line::from_spans(vec![Span::styled(format!(" {n:>5}  {word}"), base)]);
                cx.write_line(LocalRect::new(0, i64::from(y), size.width, 1), &line);
            }
        })
        .revision(ComponentRevision::new(0, tick))
        .readable(ScreenSize::new(12.0, 3.0))
    }
}

impl PlaneItems for Board {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let entry = self.entries.get(&id)?;
        let tone = TONES[usize::try_from(level_of(entry.frame) % 6).unwrap_or(0)];
        let mut item = PlaneItem::new(id, entry.rect, Cow::Borrowed(entry.label.as_str()));
        item.tone = tone;
        // Panels stay plain: an emphasised item is drawn over the others, and a panel's
        // content and nested panels must stay on top of it.
        let hovered = entry.part != Part::Panel && self.hover == Some(id);
        let role = if hovered {
            ItemRole::Hovered
        } else {
            ItemRole::Other
        };
        item.emphasis = ItemEmphasis {
            hovered,
            ..ItemEmphasis::new(role)
        };
        Some(item)
    }

    fn content(&self, id: ItemId) -> Option<ItemContent<'_>> {
        let entry = self.entries.get(&id)?;
        let tone = TONES[usize::try_from(level_of(entry.frame) % 6).unwrap_or(0)];
        match entry.part {
            Part::Panel => None,
            Part::Activity => Some(self.activity(entry.frame, tone)),
            Part::Log => Some(self.log(entry.frame)),
        }
    }
}
