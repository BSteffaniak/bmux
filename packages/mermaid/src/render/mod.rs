//! Renderers (features `svg` and `cells`): SVG text and terminal cell grids, plus themes.

#[cfg(feature = "cells")]
pub mod cells;
#[cfg(feature = "svg")]
pub mod svg;
pub use crate::theme;
