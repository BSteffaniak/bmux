//! What a pass turns out to use.

use std::collections::BTreeSet;

/// Times of single events. A shader that reads them reacts to something and then ends.
const EVENTS: [&str; 6] = [
    "cursor_change_time",
    "focus_time",
    "unfocus_time",
    "key_time",
    "output_time",
    "bell_time",
];

/// What a pass uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// Fields of the frame's uniforms it reads.
    pub frame: BTreeSet<&'static str>,
    /// Whether it reads the theme's colours.
    pub theme: bool,
    /// Statements and expressions of every function it can reach.
    pub instructions: usize,
    pub loop_depth: usize,
    /// Texture reads inside loops, a sign of an expensive pass.
    pub samples_in_loops: usize,
}

impl Facts {
    /// Fields that change with every frame that is drawn.
    pub const MOVING: [&str; 5] = ["time", "time_delta", "frame", "date", "channel_time"];

    /// Whether two frames of the same content can differ.
    #[must_use]
    pub fn moves(&self) -> bool {
        Self::MOVING.iter().any(|field| self.frame.contains(field))
    }

    /// Whether it moves in answer to an event, rather than all the time.
    #[must_use]
    pub fn reacts(&self) -> bool {
        self.moves() && EVENTS.iter().any(|field| self.frame.contains(field))
    }
}
