//! Live components on planes in a 3D world: a gallery of panels (a table, source code, a chart
//! and styled text) on an arc over a floor holding a small plane, orbited by a camera you control,
//! with clicks routed through each panel's perspective to the row they show.
//!
//! Run with
//! `cargo run -p bmux_tui_components --example world_showcase --features world,plane,table,chart,source-viewer,text-view`.
//!
//! Keys: arrows orbit, shift + arrows pan, `+` / `-` dolly, `[` / `]` change the field of view,
//! Tab faces the next panel head-on (drawn exactly, cell for cell), `f` fits everything, space
//! spins the view, Esc leaves a focused panel (or quits), `q` quits. Mouse: dragging
//! orbits, a right or middle drag (or shift + drag) pans, the wheel dollies (or scrolls a
//! focused panel), and a click focuses the panel under it and reaches its row.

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

use scene::Showcase;
use support::Handled;

impl run::Demo for Showcase {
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
    run::run(Showcase::new())
}
