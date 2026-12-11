//! What the rendering showcases share: sample content (a table, source code, a chart, styled
//! text), a framed panel component that reports honest revisions, the status lines, and the
//! answer a scene gives the runtime after an event.
//!
//! The examples' `main.rs` files include this module and `run.rs` (the runtime loop); their frame
//! snapshot tests include it beside the scene they drive, without the runtime loop.

pub mod samples;

use std::time::{Duration, Instant};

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

/// A status line: `label` in the accent colour, then `value` pairs, on the bar colour.
pub fn hud(cx: &mut PaintCx<'_, '_>, row: Rect, parts: &[(&str, String)]) {
    let base = Style::new().fg(Color::Rgb(220, 222, 230)).bg(BAR);
    let mut spans = vec![Span::styled(" ", base)];
    for (index, (label, value)) in parts.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", base));
        }
        if !label.is_empty() {
            spans.push(Span::styled(format!("{label} "), base.fg(MUTED)));
        }
        spans.push(Span::styled(
            value.clone(),
            base.add_modifier(Modifier::BOLD),
        ));
    }
    cx.fill(LocalRect::terminal(row), " ", base);
    cx.write_line(LocalRect::terminal(row), &Line::from_spans(spans));
}

/// The help line: `(key, what it does)` pairs.
pub fn keys(cx: &mut PaintCx<'_, '_>, row: Rect, keys: &[(&str, &str)]) {
    let base = Style::new().fg(MUTED).bg(CANVAS);
    let mut spans = vec![Span::styled(" ", base)];
    for (index, (key, action)) in keys.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", base));
        }
        spans.push(Span::styled(
            (*key).to_owned(),
            base.fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {action}"), base));
    }
    cx.fill(LocalRect::terminal(row), " ", base);
    cx.write_line(LocalRect::terminal(row), &Line::from_spans(spans));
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
