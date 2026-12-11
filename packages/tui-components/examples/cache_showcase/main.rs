//! A busy dashboard of panels (tables, charts, code, styled text and a ticking clock) painted
//! through the picture cache, with its counters and the frame's paint time live in a HUD. Every
//! panel reports an honest `ComponentRevision`, so only the clock (and the first chart, every two
//! seconds) is painted each tick while the rest is drawn from pictures.
//!
//! Run with (release, for meaningful paint times)
//! `cargo run --release -p bmux_tui_components --example cache_showcase --features table,chart,source-viewer,text-view`.
//!
//! Keys: `c` turns the cache on and off (`Terminal::set_picture_cache`), `v` verifies every reuse
//! instead of drawing it, `e` makes everything change on every tick (the cache steps aside), space
//! pauses the clock, and `q` or Esc quits. Mouse: a click on a table selects its row, the wheel
//! scrolls the text panels.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

#[path = "../showcase_support/run.rs"]
mod run;
mod scene;
// Each showcase uses part of the shared support.
#[allow(dead_code)]
#[path = "../showcase_support/mod.rs"]
mod support;

use std::io::Write;
use std::time::{Duration, Instant};

use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::terminal::Terminal;

use scene::Dashboard;
use support::Handled;

impl run::Demo for Dashboard {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        Self::render(self, cx, area);
    }

    fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        Self::handle(self, event, now)
    }

    fn start(&mut self, now: Instant) -> Option<Instant> {
        Self::start(self, now)
    }

    fn frame(&mut self, now: Instant) -> Option<Instant> {
        Self::frame(self, now)
    }

    fn prepare<W: Write>(&mut self, terminal: &mut Terminal<W>) {
        Self::prepare(self, terminal);
    }

    fn presented<W: Write>(&mut self, terminal: &Terminal<W>, paint: Duration, draw: Duration) {
        Self::presented(self, terminal, Some(paint), Some(draw));
    }
}

fn main() -> std::io::Result<()> {
    run::run(Dashboard::new())
}
