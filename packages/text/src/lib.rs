//! `bmux_text`: an owned text engine for CSS inline layout.
//!
//! * [`props`]: Unicode 17 character properties from compact generated tables.
//! * [`bidi`]: the Unicode Bidirectional Algorithm (UAX #9).
//! * [`word`] and [`dictionary`]: word boundaries (UAX #29) with dictionary-based segmentation
//!   for Thai, Lao, Khmer and Myanmar.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod bidi;
pub mod case;
pub mod dictionary;
pub mod linebreak;
pub mod mapped;
pub mod props;
mod tables;
pub mod word;
