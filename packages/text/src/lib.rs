//! `bmux_text`: an owned text engine for CSS inline layout.
//!
//! * [`props`]: Unicode 18 character properties from compact generated tables.
//! * [`bidi`]: the Unicode Bidirectional Algorithm (UAX #9).
//! * [`word`] and [`dictionary`]: word boundaries (UAX #29) with dictionary-based segmentation
//!   for Thai, Lao, Khmer and Myanmar.
//! * [`linebreak`]: line breaking (UAX #14) with CSS `line-break`, `word-break` and `hyphens`.
//! * [`case`] and [`whitespace`]: CSS `text-transform` (full case mapping) and white space
//!   processing; [`mapped`] keeps output offsets mapped to the source text.
//! * [`font`], [`shape`] and [`itemize`]: the font boundary ([`font::ShapingFont`],
//!   [`font::FontProvider`]), a basic shaper and run itemization.
//! * [`layout`]: CSS inline layout of a paragraph into line boxes, in CSS px or snapped to
//!   terminal cells.
//! * [`vertical`]: which clusters of a vertical line stand upright (UAX #50, CSS
//!   `text-orientation`); [`shape::shape_upright`] shapes them top to bottom.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod bidi;
pub mod case;
pub mod dictionary;
pub mod font;
pub mod itemize;
pub mod layout;
pub mod linebreak;
pub mod mapped;
pub mod props;
pub mod shape;
mod tables;
pub mod vertical;
pub mod whitespace;
pub mod word;

pub use props::UNICODE_VERSION;
