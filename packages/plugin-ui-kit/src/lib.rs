#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The shared pieces of bmux's panels, over [`bmux_plugin_ui`].
//!
//! - [`Palette`]: a panel's colors, derived from the active theme and always readable.
//! - [`text`]: text measured, cut and wrapped in cells.
//! - [`Paint`]: drawing into one element.
//! - [`card`]: cards with a focus ring, and the grid they are in.
//! - [`control`]: buttons, choices, fields and scrollbars.
//! - [`slider`]: a slider whose track shows the colors it leads to.
//! - [`picker`]: a color picker in hue, chroma and lightness.
//!
//! All of it is made of cells and none of it keeps state of its own, apart from what the
//! picker's caller holds in a [`picker::Picker`].

pub mod card;
pub mod control;
mod paint;
mod palette;
pub mod picker;
pub mod slider;
pub mod text;

pub use paint::{Paint, Placed, hover, kept_hover, on, paint};
pub use palette::Palette;
