//! Showing a recording again: its screens over time, a player for them, and
//! what differs between two recordings.
//!
//! Recorded bytes only ever reach a terminal grid. What a terminal or a file
//! gets is drawn from that grid, so no recorded query or mode reaches it.

mod compare;
mod player;
mod timeline;

pub(crate) use compare::{Difference, compare_output};
pub(crate) use player::{IdleLimit, Player, parse_speed, play};
pub(crate) use timeline::{PaneChoice, Screen, Timeline};

/// Recorded time as `minutes:seconds.milliseconds`.
pub(crate) fn format_time(ns: u64) -> String {
    let ms = ns / 1_000_000;
    format!("{}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}
