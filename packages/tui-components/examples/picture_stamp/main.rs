//! One component (the orders table in a frame) recorded into a picture once and stamped around
//! the screen at whole-cell offsets, some partly off screen and some under a clip window, with a
//! HUD comparing the time to replay every stamp against painting the component at each.
//!
//! Run with (release, for meaningful times)
//! `cargo run --release -p bmux_tui_components --example picture_stamp --features table,chart,source-viewer,text-view`.
//!
//! Keys: `+` / `-` add and remove stamps, arrows move the active stamp, Tab picks the next one,
//! `m` switches between showing the replays and the paints (they look the same), and `q` or Esc
//! quits. Mouse: a press picks the stamp under it and dragging moves it; the wheel adds and
//! removes stamps.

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

use scene::Stamps;
use support::Handled;

impl run::Demo for Stamps {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        Self::render(self, cx, area);
    }

    fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        Self::handle(self, event, now)
    }
}

fn main() -> std::io::Result<()> {
    run::run(Stamps::new())
}
