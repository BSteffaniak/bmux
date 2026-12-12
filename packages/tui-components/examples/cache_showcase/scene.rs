//! The cache showcase's scene: a busy dashboard of panels (tables, charts, code, styled text and
//! a ticking clock) whose panels report honest revisions, with the picture cache's counters and
//! the frame's paint time in a HUD.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::time::{Duration, Instant};

use bmux_keyboard::KeyCode;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
use bmux_tui::event::{Event, EventOutcome, MouseEvent};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::picture::cache::{PictureCacheConfig, PictureCacheStats};
use bmux_tui::style::Color;
use bmux_tui::terminal::Terminal;
use bmux_tui::text::Line;
use bmux_tui_components::chart::ChartPoint;
use bmux_tui_components::scroll_view::ScrollViewState;
use bmux_tui_components::table::{TableRow, TableState};

use crate::support::samples::{self, Body, Panel};
use crate::support::{self, Handled};

/// How often the dashboard ticks.
pub const TICK: Duration = Duration::from_millis(100);

/// How many ticks the live chart waits between new points.
const CHART_EVERY: u64 = 20;

/// What each grid panel shows, in order (the grid repeats them when it has more cells).
const KINDS: [Kind; 10] = [
    Kind::Table,
    Kind::Chart,
    Kind::Code,
    Kind::Text,
    Kind::Chart,
    Kind::Table,
    Kind::Text,
    Kind::Chart,
    Kind::Code,
    Kind::Table,
];

const TONES: [Color; 5] = [
    Color::Rgb(110, 210, 140),
    Color::Rgb(240, 120, 150),
    Color::Rgb(230, 180, 90),
    Color::Rgb(180, 140, 250),
    Color::Rgb(110, 200, 250),
];

/// The most grid panels the dashboard lays out.
const MAX_PANELS: usize = 24;

/// The HUD's entries at their widest.
pub const HUD: &support::Hud<'static> = &[
    ("", "cache on, verifying"),
    ("hits", "9999 +99"),
    ("misses", "9999 +99"),
    ("recorded", "9999 +99"),
    ("confirmed", "9999 +99"),
    ("declined", "9999 +99"),
    ("mismatches", "999 +99"),
    ("evicted", "999 +99"),
    ("pictures", "9999 KiB in 99"),
    ("paint", "99.99 ms"),
    ("avg", "99.99 ms"),
    ("draw", "99.99 ms"),
    ("panels", "24"),
];

/// The help, most important first.
pub const KEYS: &support::Keys<'static> = &[
    ("q/Esc", "quit"),
    ("c", "cache on/off"),
    ("e", "everything changes"),
    ("v", "verify"),
    ("space", "pause clock"),
    ("click", "select a row"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Table,
    Chart,
    Code,
    Text,
}

/// The cache configuration the dashboard asks the terminal for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheMode {
    /// Paint frames with a picture cache.
    pub enabled: bool,
    /// Verify every reuse instead of drawing it ([`PictureCacheConfig::verify`]).
    pub verify: bool,
}

impl CacheMode {
    /// The terminal configuration for this mode.
    #[must_use]
    pub const fn config(self) -> Option<PictureCacheConfig> {
        if self.enabled {
            Some(PictureCacheConfig {
                verify: self.verify,
                ..PictureCacheConfig::DEFAULT
            })
        } else {
            None
        }
    }
}

/// The dashboard: its panels' caller-owned state, the clock, and the measurements.
pub struct Dashboard {
    /// Ticks so far (the clock and the live chart follow it).
    pub tick: u64,
    /// Every panel changes on every tick.
    pub everything: bool,
    /// The clock is stopped.
    pub paused: bool,
    /// The cache configuration asked for.
    pub mode: CacheMode,
    applied: Option<CacheMode>,
    rows: Vec<TableRow>,
    tables: Vec<RefCell<TableState>>,
    lines: Vec<Line>,
    scrolls: Vec<Cell<ScrollViewState>>,
    /// The cache's counters after the last frame (`None` without a cache).
    pub stats: Option<PictureCacheStats>,
    previous: Option<PictureCacheStats>,
    /// The last frame's paint time.
    pub paint: Option<Duration>,
    /// A moving average of paint times since the mode last changed.
    pub average: Option<Duration>,
    /// The last frame's whole draw time (paint, diff and output).
    pub draw: Option<Duration>,
    /// Panels the last paint laid out.
    pub panels: usize,
    /// Where the last paint put each grid panel.
    cells: Vec<Rect>,
}

impl Dashboard {
    /// The dashboard with the cache on and verification off.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tick: 0,
            everything: false,
            paused: false,
            mode: CacheMode {
                enabled: true,
                verify: false,
            },
            applied: None,
            rows: samples::order_rows(),
            tables: (0..MAX_PANELS)
                .map(|i| RefCell::new(TableState::new(Some(i % 12))))
                .collect(),
            lines: samples::styled_text(),
            scrolls: (0..MAX_PANELS)
                .map(|_| Cell::new(ScrollViewState::new()))
                .collect(),
            stats: None,
            previous: None,
            paint: None,
            average: None,
            draw: None,
            panels: 0,
            cells: Vec::new(),
        }
    }

    /// Ask `terminal` for the configured cache when it changed.
    pub fn prepare<W: Write>(&mut self, terminal: &mut Terminal<W>) {
        if self.applied != Some(self.mode) {
            terminal.set_picture_cache(self.mode.config());
            self.applied = Some(self.mode);
            self.stats = None;
            self.previous = None;
            self.average = None;
        }
    }

    /// A frame was drawn on `terminal`, painting in `paint` and drawing in `draw`.
    pub fn presented<W: Write>(
        &mut self,
        terminal: &Terminal<W>,
        paint: Option<Duration>,
        draw: Option<Duration>,
    ) {
        self.previous = self.stats;
        self.stats = terminal.picture_cache_stats();
        self.paint = paint;
        self.draw = draw;
        self.average = match (self.average, paint) {
            (Some(average), Some(paint)) => Some((average * 7 + paint) / 8),
            (None, paint) => paint,
            (average, None) => average,
        };
    }

    /// The counters' change over the last frame.
    #[must_use]
    pub fn delta(&self) -> Option<PictureCacheStats> {
        let now = self.stats?;
        let before = self.previous.unwrap_or_default();
        Some(PictureCacheStats {
            hits: now.hits.saturating_sub(before.hits),
            misses: now.misses.saturating_sub(before.misses),
            recorded: now.recorded.saturating_sub(before.recorded),
            declined: now.declined.saturating_sub(before.declined),
            replay_declines: now.replay_declines.saturating_sub(before.replay_declines),
            confirmed: now.confirmed.saturating_sub(before.confirmed),
            revision_mismatches: now
                .revision_mismatches
                .saturating_sub(before.revision_mismatches),
            evicted: now.evicted.saturating_sub(before.evicted),
            entries: now.entries,
            bytes: now.bytes,
        })
    }

    /// One tick: the clock moves, and so does whatever follows it.
    pub fn step(&mut self) {
        self.tick += 1;
        if self.everything {
            let tick = usize::try_from(self.tick).unwrap_or(0);
            for (i, table) in self.tables.iter().enumerate() {
                table
                    .borrow_mut()
                    .set_selected(Some(tick.wrapping_add(i) % 12));
            }
            for scroll in &self.scrolls {
                let mut state = scroll.get();
                state.set_vertical_offset(u64::try_from(tick % 4).unwrap_or(0));
                scroll.set(state);
            }
        }
    }

    /// The series of chart panel `index` now.
    fn series(&self, index: usize) -> Vec<ChartPoint> {
        let seed = u64::try_from(index).unwrap_or(0);
        let start = if self.everything {
            self.tick + seed
        } else if index == 1 {
            // The first chart is live: a new point every few seconds.
            self.tick / CHART_EVERY
        } else {
            0
        };
        samples::series(seed, start, 40)
    }

    /// The grid of panel rectangles inside `area`.
    fn grid(area: Rect) -> Vec<Rect> {
        let columns = (area.width / 30).clamp(1, 6);
        let rows = (area.height / 8).clamp(1, 4);
        let mut cells = Vec::new();
        for row in 0..rows {
            let y0 = area.y + area.height * row / rows;
            let y1 = area.y + area.height * (row + 1) / rows;
            for column in 0..columns {
                let x0 = area.x + area.width * column / columns;
                let x1 = area.x + area.width * (column + 1) / columns;
                cells.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
            }
        }
        cells.truncate(MAX_PANELS);
        cells
    }

    /// Paint the dashboard into `area`: the clock strip, the panel grid and the HUD.
    pub fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        support::clear(cx, area);
        let hud = support::hud_rows(area.width, HUD);
        let keys = support::key_rows(area.width, KEYS);
        let (content, footer) = support::split_footer(area, hud + keys);
        let strip = Rect::new(
            content.x,
            content.y,
            content.width.min(24),
            content.height.min(3),
        );
        let clock = Panel::new(
            "clock",
            "clock",
            Color::Rgb(250, 210, 80),
            Body::Clock { tick: self.tick },
        );
        cx.paint_component(&clock, strip);
        let title = Rect::new(
            strip.right() + 1,
            content.y + 1,
            content.width.saturating_sub(strip.width + 1),
            1,
        );
        support::hud(
            cx,
            title,
            &[("", "")],
            &[if self.everything {
                "everything changes every tick: the cache steps aside".to_owned()
            } else {
                "only the clock changes every tick; the first chart every 2 s".to_owned()
            }],
        );
        let grid_area = Rect::new(
            content.x,
            content.y + strip.height,
            content.width,
            content.height.saturating_sub(strip.height),
        );
        let cells = Self::grid(grid_area);
        self.panels = cells.len();
        for (i, cell) in cells.iter().enumerate() {
            self.with_panel(i, |panel| cx.paint_component(panel, *cell));
        }
        self.cells = cells;
        self.paint_hud(cx, footer);
    }

    /// The name of grid panel `index`.
    fn name(&self, index: usize) -> String {
        let name = match KINDS[index % KINDS.len()] {
            Kind::Table => "orders",
            Kind::Chart => "revenue",
            Kind::Code => "pipeline.rs",
            Kind::Text => "notes",
        };
        if self.everything {
            format!("{name} #{index} @{}", self.tick)
        } else {
            format!("{name} #{index}")
        }
    }

    /// Build grid panel `index` from the caller-owned state and hand it to `f`.
    fn with_panel<R>(&self, index: usize, f: impl FnOnce(&Panel<'_>) -> R) -> R {
        let id = format!("tile{index}");
        let name = self.name(index);
        let series = self.series(index);
        let state = index % MAX_PANELS;
        let body = match KINDS[index % KINDS.len()] {
            Kind::Table => Body::Table {
                rows: &self.rows,
                state: &self.tables[state],
            },
            Kind::Chart => Body::Chart { series: &series },
            Kind::Code => Body::Code {
                source: samples::CODE,
            },
            Kind::Text => Body::Text {
                lines: &self.lines,
                scroll: &self.scrolls[state],
            },
        };
        f(&Panel::new(&id, &name, TONES[index % TONES.len()], body))
    }

    /// Hand a mouse event to the panel under it, through the layout it was painted with.
    fn mouse(&self, mouse: MouseEvent) -> Handled {
        let Some((index, cell)) = self
            .cells
            .iter()
            .enumerate()
            .find(|(_, cell)| cell.contains(mouse.position))
        else {
            return Handled::NONE;
        };
        let outcome = self.with_panel(index, |panel| {
            let layout = panel.layout(Constraints::tight(cell.size()), &mut LayoutCx::new());
            let mut cx = EventCx::with_clip(&layout, *cell);
            cx.with_transform(0, 0, i32::from(cell.x), i64::from(cell.y), *cell, |cx| {
                panel.event(&Event::Mouse(mouse), &layout, cx)
            })
        });
        if outcome == EventOutcome::Ignored {
            Handled::NONE
        } else {
            Handled::REDRAW
        }
    }

    fn paint_hud(&self, cx: &mut PaintCx<'_, '_>, footer: Rect) {
        let mode = match (self.mode.enabled, self.mode.verify) {
            (false, _) => "cache off".to_owned(),
            (true, false) => "cache on".to_owned(),
            (true, true) => "cache on, verifying".to_owned(),
        };
        let delta = self.delta();
        let count = |pick: fn(&PictureCacheStats) -> u64| {
            self.stats.map_or_else(
                || "-".to_owned(),
                |stats| {
                    let step = delta.map_or(0, |d| pick(&d));
                    format!("{} +{step}", pick(&stats))
                },
            )
        };
        let bytes = self.stats.map_or_else(
            || "-".to_owned(),
            |stats| format!("{} KiB in {}", stats.bytes.div_ceil(1024), stats.entries),
        );
        let hud = support::hud_rows(footer.width, HUD);
        support::hud(
            cx,
            support::rows(footer, 0, hud),
            HUD,
            &[
                mode,
                count(|s| s.hits),
                count(|s| s.misses),
                count(|s| s.recorded),
                count(|s| s.confirmed),
                count(|s| s.declined + s.replay_declines),
                count(|s| s.revision_mismatches),
                count(|s| s.evicted),
                bytes,
                support::millis(self.paint),
                support::millis(self.average),
                support::millis(self.draw),
                self.panels.to_string(),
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

    /// Handle one terminal event at `now`.
    pub fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        match event {
            Event::Key(key) => match key.key {
                KeyCode::Char('q') | KeyCode::Escape => Handled::QUIT,
                KeyCode::Char('c') => {
                    self.mode.enabled = !self.mode.enabled;
                    Handled::REDRAW
                }
                KeyCode::Char('v') => {
                    self.mode.verify = !self.mode.verify;
                    Handled::REDRAW
                }
                KeyCode::Char('e') => {
                    self.everything = !self.everything;
                    Handled::REDRAW
                }
                KeyCode::Char(' ') => {
                    self.paused = !self.paused;
                    Handled::animate((!self.paused).then(|| now + TICK))
                }
                _ => Handled::NONE,
            },
            Event::Mouse(mouse) => self.mouse(*mouse),
            Event::Resize(_) => Handled::REDRAW,
            _ => Handled::NONE,
        }
    }

    /// The selected row of the table in grid panel `index`.
    #[must_use]
    // Shared with the frame snapshots only; the example itself does not call it.
    #[allow(dead_code)]
    pub fn table_selection(&self, index: usize) -> Option<usize> {
        self.tables.get(index).and_then(|t| t.borrow().selected())
    }

    /// The first tick's time, from `now`.
    #[must_use]
    // Shared with the example's runtime loop only; the frame snapshots step the clock directly.
    #[allow(dead_code)]
    pub fn start(&self, now: Instant) -> Option<Instant> {
        (!self.paused).then(|| now + TICK)
    }

    /// A tick fired at `now`.
    // Shared with the example's runtime loop only; the frame snapshots step the clock directly.
    #[allow(dead_code)]
    pub fn frame(&mut self, now: Instant) -> Option<Instant> {
        if self.paused {
            return None;
        }
        self.step();
        Some(now + TICK)
    }
}

impl Default for Dashboard {
    fn default() -> Self {
        Self::new()
    }
}
