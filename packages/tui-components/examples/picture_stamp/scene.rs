//! The picture stamp's scene: one component recorded into a picture once and stamped around the
//! screen at whole-cell offsets (some partly off screen, some under a clip), against painting
//! the component at each place.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use bmux_keyboard::KeyCode;
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode};
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::{Picture, ReplayPath};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::table::{TableRow, TableState};

use crate::support::samples::{self, Body, Panel};
use crate::support::{self, ACCENT, Handled, Lcg};

/// The stamped component's size.
pub const STAMP: Size = Size::new(34, 8);

/// The most stamps.
pub const MAX_STAMPS: usize = 400;

/// How many stamps `+` and `-` add and remove.
const STEP: usize = 4;

/// The HUD's entries at their widest.
pub const HUD: &support::Hud<'static> = &[
    ("stamps", "400"),
    ("replay", "99.99 ms"),
    ("paint", "99.99 ms"),
    ("speed-up", "99.9x"),
    ("showing", "replays"),
    ("drawn/clipped", "400/400"),
    ("active", "#399 at -99,-99"),
];

/// The help, most important first.
pub const KEYS: &support::Keys<'static> = &[
    ("q/Esc", "quit"),
    ("+/-", "stamps"),
    ("arrows/drag", "move"),
    ("Tab", "next stamp"),
    ("m", "replay/paint"),
    ("click", "pick"),
];

/// The clip window: stamps drawn under it show only inside it (screen cells).
pub const WINDOW: Rect = Rect::new(52, 6, 40, 13);

/// How a frame puts the stamps on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Draw the recorded picture at each stamp.
    Replay,
    /// Lay out and paint the component at each stamp.
    Paint,
}

/// The last frame's measurements: drawing every stamp both ways, off screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timing {
    /// Drawing the picture at every stamp.
    pub replay: Duration,
    /// Painting the component at every stamp.
    pub paint: Duration,
}

/// A drag of a stamp: the stamp, where the drag started and the stamp's position then.
#[derive(Debug, Clone, Copy)]
struct Drag {
    stamp: usize,
    start: Point,
    from: (i32, i64),
}

/// The stamps, the picture and the measurements.
pub struct Stamps {
    rows: Vec<TableRow>,
    table: RefCell<TableState>,
    /// Every stamp's top-left cell (screen), in drawing order; the first `count` are drawn.
    pub positions: Vec<(i32, i64)>,
    /// How many stamps are drawn.
    pub count: usize,
    /// The stamp the arrows move.
    pub active: usize,
    /// How stamps are put on screen.
    pub mode: Mode,
    /// Measure both ways each frame (off in the frame snapshots, whose times would vary).
    pub measure: bool,
    /// The last frame's measurements.
    pub timing: Option<Timing>,
    /// How the last frame's draws went: drawn (whole or in part), and clipped away entirely.
    pub paths: (usize, usize),
    picture: Option<Picture>,
    drag: Option<Drag>,
}

impl Stamps {
    /// Twelve stamps, a few partly off screen and a few under the clip window.
    #[must_use]
    pub fn new() -> Self {
        let mut positions = vec![
            // Partly off the left and top edges, and the bottom right corner.
            (-14, -3),
            (6, 3),
            (60, 9),
            (-10, 20),
            (80, -4),
            (40, 25),
        ];
        let mut lcg = Lcg::new(0x5eed);
        while positions.len() < MAX_STAMPS {
            let x = i32::try_from(lcg.below(130)).unwrap_or(0) - 20;
            let y = i64::from(lcg.below(40)) - 6;
            positions.push((x, y));
        }
        Self {
            rows: samples::order_rows(),
            table: RefCell::new(TableState::new(Some(2))),
            positions,
            count: 12,
            active: 0,
            mode: Mode::Replay,
            measure: true,
            timing: None,
            paths: (0, 0),
            picture: None,
            drag: None,
        }
    }

    fn panel(&self) -> Panel<'_> {
        Panel::new(
            "stamp",
            "orders",
            Color::Rgb(110, 210, 140),
            Body::Table {
                rows: &self.rows,
                state: &self.table,
            },
        )
    }

    /// Whether stamp `index` is drawn under the clip window (every third one).
    #[must_use]
    pub const fn clipped(index: usize) -> bool {
        index % 3 == 2
    }

    /// The stamp's cells on screen, unclipped, as `(x, y)` and the size.
    fn rect(&self, index: usize) -> (i32, i64) {
        self.positions[index]
    }

    /// The topmost drawn stamp showing screen cell `point`.
    #[must_use]
    pub fn stamp_at(&self, point: Point) -> Option<usize> {
        let (px, py) = (i32::from(point.x), i64::from(point.y));
        (0..self.count).rev().find(|&index| {
            let (x, y) = self.rect(index);
            let inside = px >= x
                && px < x + i32::from(STAMP.width)
                && py >= y
                && py < y + i64::from(STAMP.height);
            inside && (!Self::clipped(index) || WINDOW.contains(point))
        })
    }

    /// Draw stamp `index` in `cx` (whose origin is the screen's) by `mode`, under the clip
    /// window when it belongs there.
    fn stamp(
        &self,
        cx: &mut PaintCx<'_, '_>,
        index: usize,
        picture: &Picture,
        layout: &LayoutNode,
        mode: Mode,
        viewport: Rect,
    ) -> ReplayPath {
        let (x, y) = self.rect(index);
        let clip = if Self::clipped(index) {
            WINDOW.intersection(viewport)
        } else {
            viewport
        };
        let mut path = ReplayPath::Clipped;
        cx.with_child(0, 0, LocalRect::terminal(clip), |cx| match mode {
            Mode::Replay => path = cx.draw_picture(picture, x, y),
            Mode::Paint => {
                let panel = self.panel();
                cx.with_child(
                    x,
                    y,
                    LocalRect::new(0, 0, STAMP.width, STAMP.height),
                    |cx| {
                        // Painted directly (not through the frame's picture cache), as a
                        // component without a picture would be.
                        panel.paint(layout, cx);
                        path = ReplayPath::Operations;
                    },
                );
            }
        });
        path
    }

    /// Draw every stamp by `mode` into `cx`, within `viewport`; returns the stamps drawn (whole
    /// or in part) and the stamps clipped away entirely.
    fn draw_all(
        &self,
        cx: &mut PaintCx<'_, '_>,
        picture: &Picture,
        layout: &LayoutNode,
        mode: Mode,
        viewport: Rect,
    ) -> (usize, usize) {
        let mut paths = (0, 0);
        for index in 0..self.count {
            match self.stamp(cx, index, picture, layout, mode, viewport) {
                ReplayPath::Clipped => paths.1 += 1,
                ReplayPath::Cells | ReplayPath::Operations | ReplayPath::Resampled => paths.0 += 1,
            }
        }
        paths
    }

    /// Time drawing every stamp both ways into an off-screen frame of `area`'s size.
    #[must_use]
    pub fn time(&self, area: Rect) -> Option<Timing> {
        let picture = self.picture.as_ref()?;
        let layout = self.layout();
        let mut timing = Timing::default();
        for (mode, out) in [
            (Mode::Replay, &mut timing.replay),
            (Mode::Paint, &mut timing.paint),
        ] {
            let mut buffer = Buffer::empty(area);
            let mut frame = Frame::new(&mut buffer);
            let mut cx = PaintCx::new(&mut frame);
            let started = Instant::now();
            let _ = self.draw_all(&mut cx, picture, &layout, mode, area);
            *out = started.elapsed();
        }
        Some(timing)
    }

    fn layout(&self) -> LayoutNode {
        self.panel()
            .layout(Constraints::tight(STAMP), &mut LayoutCx::new())
    }

    /// Paint the stamps, the clip window and the HUD into `area`.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        support::clear(cx, area);
        let hud = support::hud_rows(area.width, HUD);
        let keys = support::key_rows(area.width, KEYS);
        let (viewport, footer) = support::split_footer(area, hud + keys);
        if self.picture.is_none() {
            let panel = self.panel();
            self.picture = cx.record_component(&panel, STAMP).ok();
        }
        let window = WINDOW.intersection(viewport);
        cx.fill(
            LocalRect::terminal(window),
            "·",
            Style::new()
                .fg(Color::Rgb(50, 54, 66))
                .bg(Color::Rgb(22, 24, 30)),
        );
        let layout = self.layout();
        if let Some(picture) = self.picture.clone() {
            self.paths = self.draw_all(cx, &picture, &layout, self.mode, viewport);
            self.mark_active(cx, viewport);
        }
        if !window.is_empty() {
            samples::frame(
                cx,
                Rect::new(
                    window.x.saturating_sub(1),
                    window.y.saturating_sub(1),
                    window.width + 2,
                    window.height + 2,
                )
                .intersection(viewport),
                "clip window",
                ACCENT,
                Style::new().bg(support::CANVAS),
            );
        }
        if self.measure {
            self.timing = self.time(area);
        }
        self.paint_hud(cx, footer);
    }

    /// Outline the active stamp's title row in the accent colour.
    fn mark_active(&self, cx: &mut PaintCx<'_, '_>, viewport: Rect) {
        if self.active >= self.count {
            return;
        }
        let (x, y) = self.rect(self.active);
        let clip = if Self::clipped(self.active) {
            WINDOW.intersection(viewport)
        } else {
            viewport
        };
        cx.with_child(0, 0, LocalRect::terminal(clip), |cx| {
            cx.restyle(
                LocalRect::new(x, y, STAMP.width, 1),
                Style::new()
                    .fg(Color::Rgb(16, 17, 22))
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            );
        });
    }

    fn paint_hud(&self, cx: &mut PaintCx<'_, '_>, footer: Rect) {
        let (replay, paint, ratio) = self.timing.map_or_else(
            || ("-".to_owned(), "-".to_owned(), "-".to_owned()),
            |t| {
                let ratio = if t.replay.is_zero() {
                    "-".to_owned()
                } else {
                    format!("{:.1}x", t.paint.as_secs_f64() / t.replay.as_secs_f64())
                };
                (
                    support::millis(Some(t.replay)),
                    support::millis(Some(t.paint)),
                    ratio,
                )
            },
        );
        let active = self.positions.get(self.active).map_or_else(
            || "-".to_owned(),
            |(x, y)| format!("#{} at {x},{y}", self.active),
        );
        let hud = support::hud_rows(footer.width, HUD);
        support::hud(
            cx,
            support::rows(footer, 0, hud),
            HUD,
            &[
                self.count.to_string(),
                replay,
                paint,
                ratio,
                match self.mode {
                    Mode::Replay => "replays",
                    Mode::Paint => "paints",
                }
                .to_owned(),
                format!("{}/{}", self.paths.0, self.paths.1),
                active,
            ],
        );
        let keys = Rect::new(
            footer.x,
            footer.y + hud,
            footer.width,
            footer.height.saturating_sub(hud),
        );
        support::keys(cx, keys, KEYS);
    }

    /// Handle one terminal event.
    pub fn handle(&mut self, event: &Event, _now: Instant) -> Handled {
        match event {
            Event::Key(key) => self.key(key.key),
            Event::Mouse(mouse) => self.mouse(*mouse),
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    fn key(&mut self, key: KeyCode) -> Handled {
        match key {
            KeyCode::Char('q') | KeyCode::Escape => return Handled::QUIT,
            KeyCode::Char('+' | '=') => self.count = (self.count + STEP).min(MAX_STAMPS),
            KeyCode::Char('-' | '_') => {
                self.count = self.count.saturating_sub(STEP).max(1);
                self.active = self.active.min(self.count - 1);
            }
            KeyCode::Tab => self.active = (self.active + 1) % self.count,
            KeyCode::Char('m') => {
                self.mode = match self.mode {
                    Mode::Replay => Mode::Paint,
                    Mode::Paint => Mode::Replay,
                };
            }
            KeyCode::Left => self.nudge(-2, 0),
            KeyCode::Right => self.nudge(2, 0),
            KeyCode::Up => self.nudge(0, -1),
            KeyCode::Down => self.nudge(0, 1),
            _ => return Handled::NONE,
        }
        Handled::REDRAW
    }

    fn nudge(&mut self, dx: i32, dy: i64) {
        if let Some((x, y)) = self.positions.get_mut(self.active) {
            *x += dx;
            *y += dy;
        }
    }

    fn mouse(&mut self, mouse: MouseEvent) -> Handled {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(stamp) = self.stamp_at(mouse.position) else {
                    return Handled::NONE;
                };
                self.active = stamp;
                self.drag = Some(Drag {
                    stamp,
                    start: mouse.position,
                    from: self.positions[stamp],
                });
                Handled::REDRAW
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(drag) = self.drag else {
                    return Handled::NONE;
                };
                let dx = i32::from(mouse.position.x) - i32::from(drag.start.x);
                let dy = i64::from(mouse.position.y) - i64::from(drag.start.y);
                self.positions[drag.stamp] = (drag.from.0 + dx, drag.from.1 + dy);
                Handled::REDRAW
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag = None;
                Handled::NONE
            }
            MouseEventKind::ScrollUp => self.key(KeyCode::Char('+')),
            MouseEventKind::ScrollDown => self.key(KeyCode::Char('-')),
            _ => Handled::NONE,
        }
    }
}

impl Default for Stamps {
    fn default() -> Self {
        Self::new()
    }
}
