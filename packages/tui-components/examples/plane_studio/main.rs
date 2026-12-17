//! A plane edited in place and snapped open: a few cards and a live notes panel, linked.
//!
//! Hover a card to see its resize handles (its border lights up): drag a corner or an edge to
//! resize it (a live preview while held), its middle to move it, a port (`○` / `●`) to link it
//! to another item. Select an item and press Enter (or click it again) to snap it open: it
//! lifts out of its slot, which keeps its place, and grows to fill the screen while the camera
//! flies there and locks. Resizing the terminal keeps it filling the screen exactly; Esc, or
//! any manual pan or zoom, lands it back in its slot. Inside the snapped notes, a click hands
//! them the wheel. `f` fits the plane and `q` quits.
//!
//! Run with
//! `cargo run -p bmux_tui_components --example plane_studio --features plane,chart,source-viewer,table,text-view`.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

#[path = "../showcase_support/run.rs"]
mod run;
mod scene;
// Each showcase uses part of the shared support.
#[allow(dead_code)]
#[path = "../showcase_support/mod.rs"]
mod support;

use std::time::Instant;

use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

use scene::Studio;
use support::Handled;

impl run::Demo for Studio {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        Self::render(self, cx, area);
    }

    fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        Self::handle(self, event, now)
    }

    fn frame(&mut self, now: Instant) -> Option<Instant> {
        Self::frame(self, now)
    }
}

fn main() -> std::io::Result<()> {
    run::run(Studio::new(Instant::now()))
}
