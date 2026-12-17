//! Panels nested fourteen levels deep, each a fifth of its parent, with live content at every
//! level: one plane through a `FrameStack`, so the camera stays precise at any depth. A click
//! flies to a panel, re-rooting into each level it passes, while the panel morphs to the
//! viewport's shape; the camera then locks onto it and stays exact across terminal resizes.
//!
//! Run with
//! `cargo run -p bmux_tui_components --example plane_nested --features plane,table,chart,source-viewer,text-view`
//! (the features the showcases' shared support needs).
//!
//! Mouse: a click on a panel (or its content) flies there, the wheel zooms around the pointer
//! and dragging pans (both release the lock). Keys: Esc flies to the parent panel, `d` dives to
//! the deepest panel, `r` flies back to the root, arrows pan, `+` / `-` zoom, `q` quits.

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

use scene::Nested;
use support::Handled;

impl run::Demo for Nested {
    fn render(&mut self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        Self::render(self, cx, area);
    }

    fn handle(&mut self, event: &Event, now: Instant) -> Handled {
        Self::handle(self, event, now)
    }

    fn start(&mut self, now: Instant) -> Option<Instant> {
        self.epoch = now;
        self.now = now;
        Some(Self::start(self))
    }

    fn frame(&mut self, now: Instant) -> Option<Instant> {
        Self::frame(self, now)
    }
}

fn main() -> std::io::Result<()> {
    run::run(Nested::new(Instant::now()))
}
