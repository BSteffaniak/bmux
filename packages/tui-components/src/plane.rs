//! A zoomable, pannable surface (feature `plane`): its camera, spatial index, overview,
//! connectors, items, labels, zones and the composed paint.
//!
//! A plane places *items* (identified by stable, caller-owned [`ItemId`]s) at rectangles in
//! *world* coordinates. One world unit is one terminal cell at zoom 1. Its parts:
//!
//! - [`PlaneState`]: caller-owned camera state ([`PlaneCamera`], serializable like
//!   `ScrollViewState`). It maps world to screen and back, animates toward a target camera with
//!   exponential easing in log-zoom, zooms around a screen point (composing repeated zooms
//!   mid-animation through the *target* camera), pans, drags, frames bounds, focuses and
//!   reveals items, scores spatial navigation ([`Heading`]), reports visible items and hit
//!   tests with a minimum one-cell target for small items. It re-expresses its world through
//!   a [`WorldTransform`] without anything visibly moving ([`PlaneState::rebase`]), locks onto
//!   a rectangle that fills the viewport exactly across resizes ([`PlaneState::lock`]), and
//!   lists what any camera, such as the target, would show ([`PlaneState::visible_from`]).
//! - [`frames`]: [`FrameStack`], nested worlds of unbounded depth. Caller-supplied
//!   [`Frame`]s each have their own coordinates; the camera lives in an anchor frame that
//!   follows it (re-rooting with hysteresis through [`PlaneState::rebase`]), and a bounded
//!   window of frames is flattened into anchor coordinates for one index.
//! - [`PlaneIndex`]: a deterministic uniform grid over item rectangles (`BTreeMap` buckets),
//!   so visibility culling and hit testing examine what is near the viewport rather than every
//!   item.
//! - [`OverviewLayout`] and [`ZoomControl`]: the overview (the small map of the whole plane with
//!   the visible region outlined) and the zoom slider, painted on a
//!   [`SubcellRaster`](bmux_tui::subcell::SubcellRaster) with caller-supplied
//!   [`PlaneStyles`], with their hit regions and pointer mapping.
//! - [`PlaneController`]: caller-owned pointer and keyboard interaction. It turns mouse events
//!   into camera motion and [`PlaneOutcome`]s (click, activate, box-select, context menu, hover
//!   changes) without touching application state, owns drag capture, reports when animation
//!   frames are due, and offers the keyboard actions (pan, zoom, fit, focus, framing, moving the
//!   selection) as methods for the application's own keymap.
//! - [`connectors`]: the lines between items ([`ConnectorLayer`]), drawn under them on a
//!   sub-cell raster through a [`WorldToScreen`] projection such as [`PlaneState`].
//! - [`items`]: what an item looks like at each detail level (card, pill, point) and how its
//!   [`ItemRole`] and flags colour it, with hover expansion; the caller supplies items through
//!   [`PlaneItems`] and paints card interiors.
//! - [`labels`]: collision-free label placement ([`Occupancy`], [`Claim`], [`LabelPolicy`]).
//! - [`live`]: items that embed any bmux component ([`ItemContent`]), painted live at full
//!   detail with input routed into them ([`LiveInput`]), and a smart detail ladder (live,
//!   reflowed, thumbnail, label, point) so components need no custom renderer.
//! - `arrange` (feature `plane-arrange`): `ArrangedPlane`, the items, connectors and zones of a
//!   `bmux_arrange` arrangement in one call, with its direction and layer gap as plane options.
//!   Over a changing arrangement it keeps item ids stable, arranges close to the previous
//!   arrangement (`ArrangedPlane::arrange_with`), maps folds to their members and gives the
//!   selection's lineage and screen anchor.
//! - [`motion`]: [`ItemTransitions`] eases items between arrangements and fades them in and
//!   out; [`ItemLift`] lifts one item out of its arrangement (its slot stays reserved) and
//!   eases where it is drawn ([`Plane::lifted`]); [`ActivityClock`] is a caller-clocked phase
//!   (pulse, spinner) for animated status.
//! - [`clusters`]: [`ClusterSummary`] and [`ClusterItems`] draw a folded group as one item with
//!   its member count and rolled-up status.
//! - [`Lineage`] (an item's upstream and downstream items as [`ItemRole`]s) and
//!   [`PlaneAnchor`] ([`PlaneState::anchor`], [`PlaneState::restore_anchor`]: an item kept at
//!   the same screen point across a relayout).
//! - [`editing`]: [`PlaneEditor`], opt-in authoring gestures in front of the controller (move
//!   an item, connect two items from a port, resize an item from its corners and edges), with
//!   their own [`EditOutcome`]s.
//! - [`zones`]: nested [`Zone`]s drawn as tinted, bridged bands with map-like labels.
//! - [`paint`]: [`Plane`], the composed paint (zones under connectors under items, labels,
//!   then the overview and the zoom control), with hit regions and write-back.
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
//! and zoom-slider code and compares every camera value bit for bit and every painted cell, and
//! `plane_drawing_parity` replays whole canvas frames recorded from bdag's drawing code and
//! compares every cell, hit region and the overview's placement.

#[cfg(feature = "plane-arrange")]
pub mod arrange;
mod camera;
pub mod clusters;
pub mod connectors;
pub mod editing;
pub mod frames;
mod geometry;
mod index;
mod input;
pub mod items;
pub mod labels;
pub mod live;
pub mod motion;
mod overview;
pub mod paint;
mod relayout;
mod styles;
pub mod zones;
mod zoom_control;

#[cfg(feature = "plane-arrange")]
pub use arrange::{
    ArrangedConnector, ArrangedConnectors, ArrangedFold, ArrangedItem, ArrangedPlane, ArrangedZone,
};
pub use camera::{
    ContentThresholds, DetailLevel, DetailThresholds, FitMargin, NavigationScoring, PlaneCamera,
    PlaneConfig, PlaneMotion, PlaneState, ScreenSize, VisibleItem, ZoomLimits,
    visual_distance_squared,
};
pub use clusters::{ClusterItems, ClusterStyle, ClusterSummary};
pub use connectors::{
    Connector, ConnectorFlow, ConnectorInk, ConnectorLayer, ConnectorRoute, ConnectorSelection,
    ConnectorSource, ItemBounds, WorldToScreen,
};
pub use editing::{
    EditOutcome, EditResponse, ItemHandles, ItemPorts, PlaneEditor, PlaneEditorConfig,
    PlaneEditorStyles, Port, ResizeConfig, ResizeHandle,
};
pub use frames::{Frame, FrameId, FrameStack, FrameStackConfig, FrameView};
pub use geometry::{Heading, ItemId, WorldBounds, WorldRect, WorldTransform};
pub use index::{PlaneIndex, PlaneQueryStats};
pub use input::{
    ExpandedItem, PlaneController, PlaneGesture, PlaneInputConfig, PlaneInputContext, PlaneOutcome,
    PlaneResponse,
};
pub use items::{
    CardInterior, ItemEmphasis, ItemHits, ItemPainter, ItemRole, ItemSink, PlaneItem, PlaneItems,
};
pub use labels::{Claim, LabelFrame, LabelPolicy, LabelScratch, Occupancy};
pub use live::{
    ContentFrame, ContentPainter, ItemContent, LiveInput, LiveItem, LiveRouting, ProjectedPictures,
    ThumbnailRenderer,
};
pub use motion::{
    ActivityClock, ItemLift, ItemTransitions, LiftedItem, MovingItems, TransitionConfig,
};
pub use overview::{
    OverviewConfig, OverviewEmphasis, OverviewItem, OverviewLayout, OverviewShading, OverviewZone,
};
pub use paint::{
    DetailScale, InitialFraming, OVERVIEW_SHADING_THRESHOLD, Plane, PlaneOptions, PlanePaint,
    PlaneScratch,
};
pub use relayout::{Lineage, PlaneAnchor};
pub use styles::{
    OverviewStyles, PlaneCues, PlanePalette, PlaneStyles, ZoomControlStyles, blend, tint,
};
pub use zones::{Zone, ZoneConfig, ZonePainter};
pub use zoom_control::{ZoomControl, ZoomControlHit, ZoomControlLayout};

/// The plane's camera projects connectors: its drawn camera maps world to screen.
impl WorldToScreen for PlaneState {
    fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        Self::to_screen(self, x, y)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod drawing_tests;

#[cfg(test)]
mod live_tests;

#[cfg(test)]
mod source_tests;

#[cfg(test)]
mod rebase_tests;

#[cfg(test)]
mod frames_tests;
