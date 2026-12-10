//! Plane foundations: the camera, the spatial index and the overview of a zoomable, pannable
//! surface (feature `plane`).
//!
//! A plane places *items* (identified by stable, caller-owned [`ItemId`]s) at rectangles in
//! *world* coordinates. One world unit is one terminal cell at zoom 1. This module holds the
//! pieces that do not depend on how items are drawn:
//!
//! - [`PlaneState`]: caller-owned camera state ([`PlaneCamera`], serializable like
//!   `ScrollViewState`). It maps world to screen and back, animates toward a target camera with
//!   exponential easing in log-zoom, zooms around a screen point (composing repeated zooms
//!   mid-animation through the *target* camera), pans, drags, frames bounds, focuses and
//!   reveals items, scores spatial navigation ([`Heading`]), reports visible items and hit
//!   tests with a minimum one-cell target for small items.
//! - [`PlaneIndex`]: a deterministic uniform grid over item rectangles (`BTreeMap` buckets),
//!   so visibility culling and hit testing examine what is near the viewport rather than every
//!   item.
//! - [`OverviewLayout`] and [`ZoomControl`]: the overview (the small map of the whole plane with
//!   the visible region outlined) and the zoom slider, painted on a
//!   [`SubcellRaster`](bmux_tui::subcell::SubcellRaster) with caller-supplied
//!   [`PlaneStyles`], with their hit regions and pointer mapping.
//! - [`connectors`]: the lines between items ([`ConnectorLayer`]), drawn under them on a
//!   sub-cell raster through a [`WorldToScreen`] projection such as [`PlaneState`].
//! - [`PlaneConfig`]: zoom limits, fitting and reveal margins, motion constants, navigation
//!   scoring and the [`DetailThresholds`] that choose an item's [`DetailLevel`] (`live`,
//!   `reflowed`, `thumbnail`, `label`, `point`) from its on-screen size.
//!
//! # Time
//!
//! BMUX never reads a clock here. [`PlaneState::advance`] takes the caller's instant (a frame's
//! [`PresentationClock`](bmux_tui::clock::PresentationClock), a runtime's `now`, or a test
//! clock), moves the drawn camera toward the target and returns when the next frame is due, or
//! `None` once the camera has arrived, as `VirtualListState::advance_motion` does. Schedule the
//! returned instant with a keyed runtime timer; nothing here starts a timer.
//!
//! # Determinism
//!
//! All arithmetic is IEEE basic operations, fused multiply-adds and `libm` (`exp`, `log`), so
//! results are bit-identical on every system. Collections are `BTreeMap`/`BTreeSet`, and every
//! query returns items in their index order (the order they were first inserted, which is the
//! paint order: later items are drawn on top).
//!
//! # Parity
//!
//! The defaults reproduce the asset graph canvas of bdag (a Dagster TUI) exactly: the
//! `plane_parity` integration test replays scenarios recorded from bdag's own camera, overview
//! and zoom-slider code and compares every camera value bit for bit and every painted cell.

mod camera;
pub mod connectors;
mod geometry;
mod index;
mod overview;
mod styles;
mod zoom_control;

pub use camera::{
    DetailLevel, DetailThresholds, FitMargin, NavigationScoring, PlaneCamera, PlaneConfig,
    PlaneMotion, PlaneState, ScreenSize, ZoomLimits, visual_distance_squared,
};
pub use connectors::{
    Connector, ConnectorFlow, ConnectorInk, ConnectorLayer, ItemBounds, WorldToScreen,
};
pub use geometry::{Heading, ItemId, WorldBounds, WorldRect};
pub use index::{PlaneIndex, PlaneQueryStats};
pub use overview::{OverviewConfig, OverviewEmphasis, OverviewItem, OverviewLayout};
pub use styles::{OverviewStyles, PlaneStyles, ZoomControlStyles};
pub use zoom_control::{ZoomControl, ZoomControlHit, ZoomControlLayout};

/// The plane's camera projects connectors: its drawn camera maps world to screen.
impl WorldToScreen for PlaneState {
    fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        Self::to_screen(self, x, y)
    }
}

#[cfg(test)]
mod tests;
