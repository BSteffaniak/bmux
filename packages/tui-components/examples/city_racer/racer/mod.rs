//! The terminal front end of `city_racer`: the 3D scene, cameras, HUD, minimap, keys and the
//! screens around the game core. `main.rs` runs it in a terminal; `tests/city_racer_frames.rs`
//! includes it to drive it with scripted keys and a fixed clock.

pub mod app;
pub mod boards;
pub mod camera;
pub mod effects;
pub mod font;
pub mod hud;
pub mod keymap;
pub mod look;
pub mod minimap;
pub mod scene3d;

use std::time::Instant;

pub use app::{Options, Racer};

/// What handling an event (or an animation frame) asks of the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Handled {
    /// Draw again.
    pub redraw: bool,
    /// Schedule an animation frame then.
    pub next_frame: Option<Instant>,
    /// Leave the game.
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

    /// Leave the game.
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
