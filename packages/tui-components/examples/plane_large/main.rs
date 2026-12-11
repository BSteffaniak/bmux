//! A large generated plane: a seeded synthetic DAG of thousands of items arranged by
//! `bmux_arrange` into nested zones with connectors, a mix of cards, pills and points and a few
//! live tables and charts, with smooth pan and zoom, the overview, hover, click and box selection,
//! and a HUD of the visible item count, the spatial index's query counts and the frame time.
//!
//! Run with (release, for smooth motion)
//! `cargo run --release -p bmux_tui_components --example plane_large --features plane-arrange,table,chart,source-viewer,text-view`.
//!
//! Mouse: the wheel zooms around the pointer, dragging pans, a click selects (ctrl + click adds),
//! ctrl + drag draws a selection box, a click on the selected item zooms to it, a click in the
//! overview jumps there, and a click inside a live item hands it the mouse and keyboard. Keys:
//! arrows pan, `+` / `-` zoom, `f` fits the plane, Tab selects the next visible item, Enter opens
//! it, `b` makes plain drags draw boxes, `o` toggles the overview, Esc hands the keys back from a
//! live item, and `q` or Esc quits.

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

use scene::LargePlane;
use support::Handled;

impl run::Demo for LargePlane {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        Self::render(self, cx, area);
    }

    fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        Self::handle(self, event, now)
    }

    fn frame(&mut self, now: Instant) -> Option<Instant> {
        Self::frame(self, now)
    }

    fn presented<W: Write>(&mut self, _terminal: &Terminal<W>, paint: Duration, draw: Duration) {
        self.timing = Some((paint, draw));
    }
}

fn main() -> std::io::Result<()> {
    run::run(LargePlane::new())
}
