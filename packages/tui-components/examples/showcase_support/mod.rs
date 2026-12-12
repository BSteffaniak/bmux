//! What the rendering showcases share: sample content (a table, source code, a chart, styled
//! text), a framed panel component that reports honest revisions, the status lines, and the
//! answer a scene gives the runtime after an event.
//!
//! The examples' `main.rs` files include this module and `run.rs` (the runtime loop); their frame
//! snapshot tests include it beside the scene they drive, without the runtime loop.

pub mod samples;

use std::time::{Duration, Instant};

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};

/// What handling an event (or an animation frame) asks of the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Handled {
    /// Draw again.
    pub redraw: bool,
    /// Schedule an animation frame then.
    pub next_frame: Option<Instant>,
    /// Leave the example.
    pub quit: bool,
}

impl Handled {
    /// Nothing to do.
    pub const NONE: Self = Self {
        redraw: false,
        next_frame: None,
        quit: false,
    };

    /// Draw again.
    pub const REDRAW: Self = Self {
        redraw: true,
        next_frame: None,
        quit: false,
    };

    /// Leave the example.
    pub const QUIT: Self = Self {
        redraw: false,
        next_frame: None,
        quit: true,
    };

    /// Draw again, then animate from `next`.
    #[must_use]
    pub const fn animate(next: Option<Instant>) -> Self {
        Self {
            redraw: true,
            next_frame: next,
            quit: false,
        }
    }
}

/// The page colour behind every showcase.
pub const CANVAS: Color = Color::Rgb(16, 17, 22);
/// Muted text.
pub const MUTED: Color = Color::Rgb(140, 144, 160);
/// The accent colour (keys, highlights).
pub const ACCENT: Color = Color::Rgb(110, 200, 250);
/// The status bars' background.
pub const BAR: Color = Color::Rgb(34, 37, 48);

/// Fill `area` with the canvas colour.
pub fn clear(cx: &mut PaintCx<'_, '_>, area: Rect) {
    cx.fill(LocalRect::terminal(area), " ", Style::new().bg(CANVAS));
}

/// A HUD: `(label, widest value)` entries in order. The widest value reserves an entry's room,
/// so the HUD's rows, and the row each entry is on, stay put as values change.
pub type Hud<'a> = [(&'a str, &'a str)];

/// The display width of one HUD entry: `label value`, or the value alone without a label.
fn hud_entry_width((label, value): (&str, &str)) -> usize {
    let value = Span::raw(value).width();
    if label.is_empty() {
        value
    } else {
        Span::raw(label).width() + 1 + value
    }
}

/// `widths` laid out in lines of `width` columns (a leading space, two between entries),
/// wrapping between entries and never inside one; an entry wider than a whole line gets a line
/// of its own (and is cut at the edge).
fn wrap(width: u16, widths: impl IntoIterator<Item = usize>) -> Vec<Vec<usize>> {
    let width = usize::from(width);
    let mut lines: Vec<Vec<usize>> = Vec::new();
    let mut used = 0;
    for (index, entry) in widths.into_iter().enumerate() {
        match lines.last_mut() {
            Some(line) if used + 2 + entry <= width => {
                line.push(index);
                used += 2 + entry;
            }
            _ => {
                lines.push(vec![index]);
                used = 1 + entry;
            }
        }
    }
    lines
}

/// The HUD's entries laid out in lines of `width` columns at their widest (see [`wrap`]).
#[must_use]
pub fn hud_lines(width: u16, hud: &Hud<'_>) -> Vec<Vec<usize>> {
    wrap(width, hud.iter().map(|entry| hud_entry_width(*entry)))
}

/// How many rows the HUD takes at `width`: enough for every entry at its widest, at least one.
#[must_use]
pub fn hud_rows(width: u16, hud: &Hud<'_>) -> u16 {
    u16::try_from(hud_lines(width, hud).len())
        .unwrap_or(u16::MAX)
        .max(1)
}

/// A HUD on the bar colour: each entry's label muted, then its value (`values[i]` for
/// `hud[i]`) in bold, wrapped onto the rows of `rows` as [`hud_lines`] lays them out.
pub fn hud(cx: &mut PaintCx<'_, '_>, rows: Rect, hud: &Hud<'_>, values: &[String]) {
    let base = Style::new().fg(Color::Rgb(220, 222, 230)).bg(BAR);
    cx.fill(LocalRect::terminal(rows), " ", base);
    for (line_index, line) in (0..rows.height).zip(hud_lines(rows.width, hud)) {
        let mut spans = vec![Span::styled(" ", base)];
        for (position, index) in line.into_iter().enumerate() {
            let (label, _) = hud[index];
            if position > 0 {
                spans.push(Span::styled("  ", base));
            }
            if !label.is_empty() {
                spans.push(Span::styled(format!("{label} "), base.fg(MUTED)));
            }
            spans.push(Span::styled(
                values.get(index).cloned().unwrap_or_default(),
                base.add_modifier(Modifier::BOLD),
            ));
        }
        cx.write_line(
            LocalRect::terminal(row(rows, line_index)),
            &Line::from_spans(spans),
        );
    }
}

/// The most rows the help takes before it drops its last entries.
pub const MAX_KEY_ROWS: u16 = 2;

/// The help's entries, `(key, what it does)`, most important first: when they do not fit, the
/// last ones are dropped.
pub type Keys<'a> = [(&'a str, &'a str)];

/// The display width of one help entry: `key action`.
fn entry_width((key, action): (&str, &str)) -> usize {
    Span::raw(key).width() + 1 + Span::raw(action).width()
}

/// The help's entries laid out in lines of `width` columns (a leading space, two between
/// entries), wrapping between entries and never inside one. An entry wider than a whole line
/// gets a line of its own (and is cut at the edge).
#[must_use]
pub fn key_lines(width: u16, keys: &Keys<'_>) -> Vec<Vec<usize>> {
    wrap(width, keys.iter().map(|entry| entry_width(*entry)))
}

/// How many rows the help takes at `width`: enough to show every entry, at least one and at
/// most [`MAX_KEY_ROWS`].
#[must_use]
pub fn key_rows(width: u16, keys: &Keys<'_>) -> u16 {
    u16::try_from(key_lines(width, keys).len())
        .unwrap_or(u16::MAX)
        .clamp(1, MAX_KEY_ROWS)
}

/// The help: `(key, what it does)` pairs wrapped onto the rows of `rows` (see [`key_lines`]);
/// the entries that do not fit in its rows are dropped, the last ones first.
pub fn keys(cx: &mut PaintCx<'_, '_>, rows: Rect, keys: &Keys<'_>) {
    let base = Style::new().fg(MUTED).bg(CANVAS);
    cx.fill(LocalRect::terminal(rows), " ", base);
    for (line_index, line) in (0..rows.height).zip(key_lines(rows.width, keys)) {
        let mut spans = vec![Span::styled(" ", base)];
        for (position, index) in line.into_iter().enumerate() {
            let (key, action) = keys[index];
            if position > 0 {
                spans.push(Span::styled("  ", base));
            }
            spans.push(Span::styled(
                key.to_owned(),
                base.fg(ACCENT).add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(format!(" {action}"), base));
        }
        cx.write_line(
            LocalRect::terminal(row(rows, line_index)),
            &Line::from_spans(spans),
        );
    }
}

/// A duration as milliseconds with two decimals, or `-` when it was not measured.
#[must_use]
pub fn millis(duration: Option<Duration>) -> String {
    duration.map_or_else(
        || "-".to_owned(),
        |duration| format!("{:.2} ms", duration.as_secs_f64() * 1000.0),
    )
}

/// The rows of a screen: the content above `footer` status rows.
#[must_use]
pub fn split_footer(area: Rect, footer: u16) -> (Rect, Rect) {
    let footer = footer.min(area.height);
    let content = Rect::new(area.x, area.y, area.width, area.height - footer);
    let rows = Rect::new(area.x, content.bottom(), area.width, footer);
    (content, rows)
}

/// `count` rows of `rows` from row `index`.
#[must_use]
pub const fn rows(rows: Rect, index: u16, count: u16) -> Rect {
    Rect::new(rows.x, rows.y.saturating_add(index), rows.width, count).intersection(rows)
}

/// Row `index` of `rows`.
#[must_use]
pub const fn row(rows: Rect, index: u16) -> Rect {
    Rect::new(rows.x, rows.y.saturating_add(index), rows.width, 1).intersection(rows)
}

/// A tiny deterministic generator (a 64-bit linear congruential generator, Knuth's MMIX
/// constants), so generated scenes are the same on every run and every system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lcg(u64);

impl Lcg {
    /// A generator from `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next 32 random bits.
    pub const fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        // The high half of the state is the well-mixed part.
        #[allow(clippy::cast_possible_truncation)]
        let bits = (self.0 >> 32) as u32;
        bits
    }

    /// A number in `0..bound` (`0` when `bound` is `0`).
    pub const fn below(&mut self, bound: u32) -> u32 {
        if bound == 0 {
            return 0;
        }
        self.next_u32() % bound
    }
}

/// The key a stroke types: the runtime reports a shifted letter as the lowercase letter with
/// Shift held (the notation key bindings use), so Shift+J is matched here as `J`.
#[must_use]
pub const fn typed(stroke: KeyStroke) -> KeyCode {
    match stroke.key {
        KeyCode::Char(ch) if stroke.modifiers.shift && ch.is_ascii_lowercase() => {
            KeyCode::Char(ch.to_ascii_uppercase())
        }
        key => key,
    }
}
