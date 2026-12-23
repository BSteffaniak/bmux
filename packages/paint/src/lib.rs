//! Painting for BMUX's owned web engine.
//!
//! [`build`] turns a `bmux_layout` fragment tree into a backend-neutral [`DisplayList`]
//! (backgrounds, borders, text runs, controls, raster islands, outlines and focus rings, in
//! CSS paint order with their clips and group opacity), asking the document for styles and
//! element semantics through [`PaintSource`]. A display list has two outputs:
//!
//! * [`cells::project`]: the cell projection, snapping it onto the terminal grid as a
//!   `bmux_html_models::LayoutSnapshot` (box-drawing borders and rules, grapheme clusters,
//!   link regions, focus targets, anchors).
//! * [`raster::rasterize`] (feature `raster`): pixels in a `bmux_raster` `Pixmap`, drawn with
//!   the shared anti-aliased path rasterizer and `bmux_fonts` glyphs, for screenshots and
//!   raster islands.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod build;
pub mod cells;
mod list;
pub mod query;
#[cfg(feature = "raster")]
pub mod raster;
mod source;
pub mod style;
mod table;

pub use build::{
    build, build_deferred, has_stale, realize, realize_all, realize_metadata, update,
    update_deferred,
};
pub use list::{
    BoxItem, BoxRole, ControlItem, ControlText, DisplayItem, DisplayList, IslandItem, Link,
    NodeItems, OutlineItem, TextItem, VerticalText,
};
pub use source::{ControlContent, IslandContent, PaintSource, Pseudo, Resolved, Semantics};
