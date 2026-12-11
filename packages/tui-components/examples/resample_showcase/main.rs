//! A live component (a table, source code, a chart or styled text) recorded into a picture and
//! drawn through a projection you control: scale, rotation, skew and a perspective tilt, with the
//! resampler's glyph summaries, and clicks inverse-mapped through the transform into the
//! component.
//!
//! Run with
//! `cargo run -p bmux_tui_components --example resample_showcase --features table,chart,source-viewer,text-view`.
//!
//! Keys: Tab switches the sample, `+` / `-` scale, `r` / `R` rotate, `k` / `K` skew along x,
//! `j` / `J` along y, `p` tilts, space spins, `g` cycles the glyph summary, `c` the colour
//! summary, `0` resets, arrows pan, and `q` or Esc quits. Mouse: the wheel scales, dragging pans,
//! and a click selects the picture cell under it (a table row, on the table).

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

use scene::Resample;
use support::Handled;

impl run::Demo for Resample {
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
    run::run(Resample::new())
}
