//! The plane camera: world ↔ screen mapping, eased motion, zoom, pan, framing and navigation.

use std::collections::BTreeSet;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_tui::clock::PresentationClock;
use bmux_tui::geometry::Rect;
use bmux_tui::projection::{Projection, ProjectionError};

use super::geometry::{Heading, ItemId, WorldBounds, WorldRect, WorldTransform};
use super::index::PlaneIndex;

/// Where a camera looks: the world point drawn at the viewport's center, and the zoom.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneCamera {
    /// World x at the viewport center.
    pub x: f64,
    /// World y at the viewport center.
    pub y: f64,
    /// Cells per world unit.
    pub zoom: f64,
}

impl PlaneCamera {
    /// A camera centered on `(x, y)` at `zoom`.
    #[must_use]
    pub const fn new(x: f64, y: f64, zoom: f64) -> Self {
        Self { x, y, zoom }
    }
}

impl PlaneCamera {
    /// This camera re-expressed through `map`: its world point mapped, its zoom divided by the
    /// scale, so it draws the mapped world exactly as it drew the original one.
    #[must_use]
    pub fn mapped(self, map: &WorldTransform) -> Self {
        let (x, y) = map.apply(self.x, self.y);
        Self::new(x, y, self.zoom / map.scale)
    }

    /// Screen → world for this camera drawn in `viewport`, with the formula of
    /// [`PlaneState::to_world`].
    #[must_use]
    pub fn to_world(self, viewport: Rect, sx: f64, sy: f64) -> (f64, f64) {
        let (cx, cy) = viewport_center(viewport);
        (
            (sx - cx) / self.zoom + self.x,
            (sy - cy) / self.zoom + self.y,
        )
    }

    /// World → screen for this camera drawn in `viewport`, with the formula of
    /// [`PlaneState::to_screen`].
    #[must_use]
    pub fn to_screen(self, viewport: Rect, wx: f64, wy: f64) -> (f64, f64) {
        let (cx, cy) = viewport_center(viewport);
        (
            (wx - self.x).mul_add(self.zoom, cx),
            (wy - self.y).mul_add(self.zoom, cy),
        )
    }

    /// The world region this camera shows in `viewport` (as [`PlaneState::visible_world`]
    /// computes it for the drawn camera).
    #[must_use]
    pub fn visible_world(self, viewport: Rect) -> WorldBounds {
        let (min_x, min_y) = self.to_world(viewport, f64::from(viewport.x), f64::from(viewport.y));
        let (max_x, max_y) = self.to_world(
            viewport,
            f64::from(viewport.right()),
            f64::from(viewport.bottom()),
        );
        WorldBounds {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// The camera at which `rect` fills `viewport` exactly: centered on the rectangle, at the
    /// largest zoom that shows it whole (`min(columns / width, rows / height)`). A rectangle of
    /// the viewport's aspect maps onto it edge to edge. The zoom is not clamped to any limits;
    /// an empty viewport or rectangle keeps zoom 1.
    #[must_use]
    pub fn filling(rect: &WorldRect, viewport: Rect) -> Self {
        let (x, y) = rect.center();
        let (columns, rows) = (f64::from(viewport.width), f64::from(viewport.height));
        let zoom = if rect.width > 0.0 && rect.height > 0.0 && columns > 0.0 && rows > 0.0 {
            (columns / rect.width).min(rows / rect.height)
        } else {
            1.0
        };
        Self::new(x, y, zoom)
    }
}

/// The center of `viewport` in cells.
fn viewport_center(viewport: Rect) -> (f64, f64) {
    (
        f64::from(viewport.x) + f64::from(viewport.width) / 2.0,
        f64::from(viewport.y) + f64::from(viewport.height) / 2.0,
    )
}

/// An item visible from a camera (see [`PlaneState::visible_from`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisibleItem {
    /// The item.
    pub id: ItemId,
    /// Its world rectangle.
    pub rect: WorldRect,
    /// Its size on screen from that camera, in cells.
    pub size: ScreenSize,
    /// Its detail level from that camera ([`DetailThresholds::level`]).
    pub level: DetailLevel,
}

impl Default for PlaneCamera {
    /// The world origin at zoom 1.
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            zoom: 1.0,
        }
    }
}

/// The zoom range a camera may take.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoomLimits {
    /// Smallest zoom (a large plane as a density map).
    pub min: f64,
    /// Largest zoom.
    pub max: f64,
}

impl ZoomLimits {
    /// `0.004` to `3.0`.
    pub const DEFAULT: Self = Self {
        min: 0.004,
        max: 3.0,
    };

    /// `zoom` clamped to the range.
    #[must_use]
    pub const fn clamp(self, zoom: f64) -> f64 {
        zoom.clamp(self.min, self.max)
    }

    /// Where `zoom` lies between the limits in log-zoom, from `0` (min) to `1` (max); not
    /// clamped.
    #[must_use]
    pub fn fraction(self, zoom: f64) -> f64 {
        let (min, max) = (libm::log(self.min), libm::log(self.max));
        (libm::log(zoom) - min) / (max - min)
    }

    /// The zoom at log-zoom `fraction` between the limits (the inverse of [`Self::fraction`]).
    #[must_use]
    pub fn at_fraction(self, fraction: f64) -> f64 {
        let (min, max) = (libm::log(self.min), libm::log(self.max));
        libm::exp((max - min).mul_add(fraction, min))
    }
}

impl Default for ZoomLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Cells left free around bounds framed by [`PlaneState::frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FitMargin {
    /// Columns subtracted from the viewport width.
    pub columns: u16,
    /// Rows subtracted from the viewport height.
    pub rows: u16,
}

/// How the drawn camera follows its target.
///
/// Each step moves the camera a fraction `1 - exp(-dt · rate)` of the remaining way, in
/// log-zoom and in position (or, for a zoom around a point, keeps that point fixed), where `dt`
/// is the time since the previous step in seconds, clamped to `0..=max_step`. The log-zoom step
/// is at most `max_log_zoom_speed · dt`, so a long dive (many nested levels) moves through the
/// zooms at a steady, legible pace instead of jumping most of the way in its first frame; short
/// moves, whose exponential pace is under the cap, are unchanged. The camera snaps
/// to the target once the log-zoom differs by less than `settle_log_zoom` and the position by
/// less than `settle_cells` on screen.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneMotion {
    /// Convergence rate per second (`14`: about 90% of the way in 160 ms).
    pub rate: f64,
    /// Longest step, in seconds; a late frame moves no further than this.
    pub max_step: f64,
    /// The step, in seconds, assumed for the first frame of a motion.
    pub first_step: f64,
    /// Log-zoom difference under which the zoom has arrived.
    pub settle_log_zoom: f64,
    /// On-screen distance, in cells, under which the position has arrived.
    pub settle_cells: f64,
    /// Fastest log-zoom change per second (`None`: unbounded). `9.0` zooms about 8000-fold per
    /// second.
    #[serde(default)]
    pub max_log_zoom_speed: Option<f64>,
}

impl PlaneMotion {
    /// The defaults described on [`PlaneMotion`].
    pub const DEFAULT: Self = Self {
        rate: 14.0,
        max_step: 0.1,
        first_step: 1.0 / 60.0,
        settle_log_zoom: 0.002,
        settle_cells: 0.05,
        max_log_zoom_speed: None,
    };
}

impl Default for PlaneMotion {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// How [`PlaneState::neighbor`] scores candidates.
///
/// Offsets are measured between item centers, with vertical offsets multiplied by
/// `row_aspect` (terminal rows are about twice as tall as columns are wide). A candidate must
/// lie more than `min_along` ahead along the heading; its score is
/// `along + across_weight · |across|`, multiplied by `linked_factor` for items the caller
/// names as linked in that direction. The lowest score wins; ties go to the earliest item.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NavigationScoring {
    /// Vertical offsets count this many times.
    pub row_aspect: f64,
    /// How far ahead a candidate must be.
    pub min_along: f64,
    /// Weight of the sideways distance.
    pub across_weight: f64,
    /// Score multiplier for linked items.
    pub linked_factor: f64,
}

impl NavigationScoring {
    /// Rows count double, half a unit ahead, sideways 2.5×, linked 0.35×.
    pub const DEFAULT: Self = Self {
        row_aspect: 2.0,
        min_along: 0.5,
        across_weight: 2.5,
        linked_factor: 0.35,
    };
}

impl Default for NavigationScoring {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// An on-screen size in (fractional) cells.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenSize {
    /// Columns.
    pub columns: f64,
    /// Rows.
    pub rows: f64,
}

impl ScreenSize {
    /// `columns × rows`.
    #[must_use]
    pub const fn new(columns: f64, rows: f64) -> Self {
        Self { columns, rows }
    }
}

/// How an item is drawn at the current zoom, from the most to the least detailed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DetailLevel {
    /// Painted live at its natural size: the zoom is within [`DetailThresholds::live`] of 1 and
    /// the item is at least [`DetailThresholds::reflowed`] on screen.
    Live,
    /// Painted live, its content reflowed to its on-screen size.
    Reflowed,
    /// A scaled picture of its content.
    Thumbnail,
    /// One row with a mark and as much of its label as fits.
    Label,
    /// Sub-cell dots: the plane as a density map.
    Point,
}

/// Minimum on-screen sizes for each [`DetailLevel`].
///
/// [`Self::level`] picks the first level whose condition holds:
/// `Live` when the item is `reflowed` or larger and the zoom is within `live` of 1, `Reflowed` at
/// `reflowed` or larger, `Thumbnail` at `thumbnail` or larger (when set), `Label` at `label_rows`
/// rows or taller, else `Point`.
///
/// `Live` and `Reflowed` share a size floor, so an item too small to reflow is never live: at
/// zoom 1 a 12 × 2 item is a `Label`, as bdag draws it (a card needs 3 rows and 10 columns,
/// whatever the zoom). With the defaults, `Live | Reflowed` is bdag's card, `Label` its pill
/// and `Point` its dot.
///
/// Items with live content ([`ItemContent`](super::live::ItemContent)) take their level from
/// [`Self::content_level`] instead, with the [`ContentThresholds`] in [`Self::content`].
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailThresholds {
    /// Largest distance of the zoom from 1 at which items of at least `reflowed` size are
    /// painted live; `None` never.
    pub live: Option<f64>,
    /// Smallest on-screen size of a reflowed item.
    pub reflowed: ScreenSize,
    /// Smallest on-screen size of a thumbnail; `None` skips thumbnails.
    pub thumbnail: Option<ScreenSize>,
    /// Smallest on-screen height, in rows, of a label.
    pub label_rows: f64,
    /// Detail of items with live content (embedded components).
    #[serde(default)]
    pub content: ContentThresholds,
}

impl DetailThresholds {
    /// Reflowed from 10 × 3 cells and live when also at exactly zoom 1, no thumbnails, labels
    /// from 0.8 rows.
    pub const DEFAULT: Self = Self {
        live: Some(0.0),
        reflowed: ScreenSize::new(10.0, 3.0),
        thumbnail: None,
        label_rows: 0.8,
        content: ContentThresholds::DEFAULT,
    };

    /// The level of an item `width × height` world units drawn at `zoom`.
    #[must_use]
    pub fn level(&self, width: f64, height: f64, zoom: f64) -> DetailLevel {
        let (columns, rows) = (width * zoom, height * zoom);
        if rows >= self.reflowed.rows && columns >= self.reflowed.columns {
            if self.live.is_some_and(|band| (zoom - 1.0).abs() <= band) {
                DetailLevel::Live
            } else {
                DetailLevel::Reflowed
            }
        } else if self
            .thumbnail
            .is_some_and(|size| rows >= size.rows && columns >= size.columns)
        {
            DetailLevel::Thumbnail
        } else if rows >= self.label_rows {
            DetailLevel::Label
        } else {
            DetailLevel::Point
        }
    }
}

impl Default for DetailThresholds {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Minimum on-screen sizes of the content of items that embed a component (see
/// [`DetailThresholds::content_level`]). Sizes are of the component's own rectangle: inside the
/// item's frame when it has one.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentThresholds {
    /// Smallest rectangle a component is still readable in, so is repainted (reflowed) at the
    /// size it gets; an item can set its own
    /// ([`ItemContent::readable`](super::live::ItemContent::readable)).
    pub reflowed: ScreenSize,
    /// Smallest rectangle a thumbnail (a scaled picture of the component's live paint) is drawn
    /// in; `None` skips thumbnails.
    pub thumbnail: Option<ScreenSize>,
}

impl ContentThresholds {
    /// Reflowed from 16 × 4 cells, thumbnails from 4 × 2.
    pub const DEFAULT: Self = Self {
        reflowed: ScreenSize::new(16.0, 4.0),
        thumbnail: Some(ScreenSize::new(4.0, 2.0)),
    };
}

impl Default for ContentThresholds {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl DetailThresholds {
    /// The level of an item `width × height` world units drawn at `zoom` whose content is
    /// inset by `inset` cells on every side (its frame: 1, or 0 unframed), with content
    /// readable from `readable` (by default [`ContentThresholds::reflowed`]).
    ///
    /// The content's on-screen size is `(width × zoom − 2 × inset) × (height × zoom − 2 ×
    /// inset)`. The first level whose condition holds:
    ///
    /// - `Live` when the zoom is within [`Self::live`] of 1 (at least one cell of content);
    /// - `Reflowed` when the content is at least `readable` (and one cell);
    /// - `Thumbnail` when it is at least [`ContentThresholds::thumbnail`] (when set);
    /// - `Label` when the whole item is at least [`Self::label_rows`] tall;
    /// - else `Point`.
    #[must_use]
    pub fn content_level(
        &self,
        width: f64,
        height: f64,
        inset: f64,
        zoom: f64,
        readable: Option<ScreenSize>,
    ) -> DetailLevel {
        let columns = width.mul_add(zoom, -2.0 * inset);
        let rows = height.mul_add(zoom, -2.0 * inset);
        let readable = readable.unwrap_or(self.content.reflowed);
        if columns >= 1.0 && rows >= 1.0 && self.live.is_some_and(|band| (zoom - 1.0).abs() <= band)
        {
            DetailLevel::Live
        } else if columns >= readable.columns.max(1.0) && rows >= readable.rows.max(1.0) {
            DetailLevel::Reflowed
        } else if self
            .content
            .thumbnail
            .is_some_and(|size| columns >= size.columns && rows >= size.rows)
        {
            DetailLevel::Thumbnail
        } else if height * zoom >= self.label_rows {
            DetailLevel::Label
        } else {
            DetailLevel::Point
        }
    }
}

/// Everything about a plane camera's behaviour that is policy rather than state.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneConfig {
    /// The zoom range.
    pub zoom: ZoomLimits,
    /// Largest zoom [`PlaneState::fit_zoom`] picks (small content is not blown up).
    pub fit_max_zoom: f64,
    /// Cells left free around framed bounds.
    pub fit_margin: FitMargin,
    /// Cells [`PlaneState::reveal`] keeps between a revealed item and the viewport edge,
    /// `(columns, rows)`, each at most a quarter of the viewport.
    pub reveal_margin: (f64, f64),
    /// How the drawn camera follows its target.
    pub motion: PlaneMotion,
    /// Spatial navigation scoring.
    pub navigation: NavigationScoring,
    /// Detail levels by on-screen size.
    pub detail: DetailThresholds,
}

impl PlaneConfig {
    /// Zoom `0.004..=3`, fit up to `1.25` with a 4 × 2 cell margin, reveal margins of 6 × 2
    /// cells, and the defaults of the other parts.
    pub const DEFAULT: Self = Self {
        zoom: ZoomLimits::DEFAULT,
        fit_max_zoom: 1.25,
        fit_margin: FitMargin {
            columns: 4,
            rows: 2,
        },
        reveal_margin: (6.0, 2.0),
        motion: PlaneMotion::DEFAULT,
        navigation: NavigationScoring::DEFAULT,
        detail: DetailThresholds::DEFAULT,
    };
}

impl Default for PlaneConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A zoom that keeps one world point under one screen point while it animates.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchor {
    world: (f64, f64),
    /// Screen offset from the viewport center, in cells.
    offset: (f64, f64),
}

impl Anchor {
    const fn mapped(self, map: &WorldTransform) -> Self {
        Self {
            world: map.apply(self.world.0, self.world.1),
            offset: self.offset,
        }
    }
}

/// Squared visual distance between `point` and `(cx, cy)`, with vertical offsets multiplied by
/// `row_aspect` (terminal rows are taller than columns are wide).
#[must_use]
pub fn visual_distance_squared(point: (f64, f64), cx: f64, cy: f64, row_aspect: f64) -> f64 {
    let (dx, dy) = (point.0 - cx, (point.1 - cy) * row_aspect);
    dx.mul_add(dx, dy * dy)
}

/// Caller-owned state of a plane camera: the drawn camera, the camera it is heading for, and
/// the viewport it is drawn in.
///
/// The viewport is layout write-back (set it with [`Self::set_viewport`] each frame before
/// using screen coordinates) and the last step time is transient; neither is serialized.
/// Everything else round-trips through serde.
///
/// # Re-expressing the world
///
/// [`Self::rebase`] maps the drawn camera, the target, a zoom's fixed point and the lock through
/// a [`WorldTransform`] together, so the plane draws exactly what it drew before and a motion in
/// flight carries on along the mapped path: the easing (log-zoom and position each moved a
/// fraction of the remaining way, or a zoom about a fixed point) commutes with a uniform scale
/// plus translation, up to floating-point rounding. [`FrameStack`](super::FrameStack) uses it
/// to move the camera between nested frames without anything visibly moving.
///
/// # Lock
///
/// [`Self::lock`] flies to the camera at which a world rectangle fills the viewport exactly
/// ([`PlaneCamera::filling`]) and then keeps it there: [`Self::set_viewport`] with another size
/// re-places the camera exactly at once (no animation) when it has arrived, or re-aims the
/// flight while it is under way, and [`Self::set_lock_rect`] follows a rectangle that moves or
/// changes size the same way. Manual camera changes (pan, zoom, drag, jumps, framing, focusing,
/// revealing, setting the camera or target) release the lock. A locked camera's zoom is not
/// clamped to [`ZoomLimits`]: the fill is exact.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneState {
    /// Behaviour.
    pub config: PlaneConfig,
    camera: PlaneCamera,
    target: PlaneCamera,
    anchor: Option<Anchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock: Option<WorldRect>,
    #[serde(skip)]
    last_step: Option<Instant>,
    #[serde(skip)]
    viewport: Rect,
}

impl Default for PlaneState {
    fn default() -> Self {
        Self::new(PlaneConfig::DEFAULT)
    }
}

impl PlaneState {
    /// A camera at the world origin, zoom 1, at rest, with `config`.
    #[must_use]
    pub fn new(config: PlaneConfig) -> Self {
        Self {
            config,
            camera: PlaneCamera::default(),
            target: PlaneCamera::default(),
            anchor: None,
            lock: None,
            last_step: None,
            viewport: Rect::default(),
        }
    }

    /// The camera as drawn.
    #[must_use]
    pub const fn camera(&self) -> PlaneCamera {
        self.camera
    }

    /// The camera the drawn one is heading for.
    #[must_use]
    pub const fn target(&self) -> PlaneCamera {
        self.target
    }

    /// Head for `target` (zoom clamped to the limits) from wherever the camera is drawn.
    /// Releases the lock.
    pub const fn set_target(&mut self, target: PlaneCamera) {
        self.anchor = None;
        self.lock = None;
        self.target = PlaneCamera {
            zoom: self.config.zoom.clamp(target.zoom),
            ..target
        };
    }

    /// Put the drawn camera and the target at `camera` at once (zoom clamped), for example to
    /// restore a saved view. Releases the lock.
    pub const fn set_camera(&mut self, camera: PlaneCamera) {
        self.set_target(camera);
        self.settle();
    }

    /// The viewport, in screen cells.
    #[must_use]
    pub const fn viewport(&self) -> Rect {
        self.viewport
    }

    /// Record the viewport the plane is drawn in (layout write-back).
    ///
    /// While locked ([`Self::lock`]), a changed viewport re-derives the fill camera: a camera
    /// that has arrived is placed there exactly at once, one still flying heads there instead.
    pub fn set_viewport(&mut self, viewport: Rect) {
        let changed = viewport != self.viewport;
        self.viewport = viewport;
        if changed && let Some(rect) = self.lock {
            self.follow_lock(rect);
        }
    }

    /// Viewport center in cells.
    #[must_use]
    pub fn center(&self) -> (f64, f64) {
        let v = self.viewport;
        (
            f64::from(v.x) + f64::from(v.width) / 2.0,
            f64::from(v.y) + f64::from(v.height) / 2.0,
        )
    }

    /// World → screen (fractional cells) with the drawn camera: [`Self::projection`]'s map,
    /// evaluated inline (no projection is built per point), equal to it bit for bit.
    #[must_use]
    pub fn to_screen(&self, wx: f64, wy: f64) -> (f64, f64) {
        let (cx, cy) = self.center();
        (
            (wx - self.camera.x).mul_add(self.camera.zoom, cx),
            (wy - self.camera.y).mul_add(self.camera.zoom, cy),
        )
    }

    /// Screen → world with the drawn camera: [`Self::projection`]'s inverse formula
    /// ([`Projection::apply_inverse`]), evaluated inline, equal to it bit for bit.
    #[must_use]
    pub fn to_world(&self, sx: f64, sy: f64) -> (f64, f64) {
        let (cx, cy) = self.center();
        (
            (sx - cx) / self.camera.zoom + self.camera.x,
            (sy - cy) / self.camera.zoom + self.camera.y,
        )
    }

    /// The world → screen mapping of the drawn camera as a [`Projection`]: a uniform scale by
    /// the zoom about the camera's world point, placed at the viewport's centre
    /// ([`Projection::scale_from`]). Its [`Projection::apply`] is [`Self::to_screen`] and its
    /// [`Projection::apply_inverse`] is [`Self::to_world`], bit for bit, so pictures, input and
    /// metadata mapped through it land exactly where the plane draws its geometry.
    ///
    /// # Errors
    ///
    /// When the camera is outside the projection limits (a non-finite coordinate, or a zoom
    /// or translation beyond [`bmux_tui::projection::ProjectionLimits::DEFAULT`]).
    pub fn projection(&self) -> Result<Projection, ProjectionError> {
        Projection::scale_from(
            self.camera.zoom,
            [self.camera.x, self.camera.y],
            self.center().into(),
        )
    }

    /// The world region the viewport shows with the drawn camera.
    #[must_use]
    pub fn visible_world(&self) -> WorldBounds {
        let v = self.viewport;
        let (min_x, min_y) = self.to_world(f64::from(v.x), f64::from(v.y));
        let (max_x, max_y) = self.to_world(f64::from(v.right()), f64::from(v.bottom()));
        WorldBounds {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// The detail level of an item of `rect`'s size with the drawn camera.
    #[must_use]
    pub fn detail_level(&self, rect: &WorldRect) -> DetailLevel {
        self.config
            .detail
            .level(rect.width, rect.height, self.camera.zoom)
    }

    /// Whether the running animation is a zoom that keeps one world point under one screen
    /// point (see [`Self::zoom_by`]).
    #[must_use]
    pub const fn is_anchored(&self) -> bool {
        self.anchor.is_some()
    }

    /// Whether the camera is still moving.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.camera != self.target
    }

    /// Advance the animation to `now`. Returns whether the camera is still moving.
    ///
    /// The step's length is the time since the previous step ([`PlaneMotion::first_step`] for
    /// the first), clamped from zero to [`PlaneMotion::max_step`]. A camera at rest forgets the
    /// previous step, so the next motion starts with a first step again.
    pub fn step(&mut self, now: Instant) -> bool {
        let motion = self.config.motion;
        let dt = self
            .last_step
            .map_or(motion.first_step, |t| {
                now.saturating_duration_since(t).as_secs_f64()
            })
            .clamp(0.0, motion.max_step);
        self.last_step = Some(now);
        if !self.is_animating() {
            self.last_step = None;
            return false;
        }
        let k = 1.0 - libm::exp(-dt * motion.rate);
        let (lz, ltz) = (libm::log(self.camera.zoom), libm::log(self.target.zoom));
        // The uncapped step stays fused (one rounding), as bdag computes it: the interaction
        // parity fixture matches it bit for bit.
        let mut log_zoom = (ltz - lz).mul_add(k, lz);
        if let Some(speed) = motion.max_log_zoom_speed.filter(|speed| *speed > 0.0) {
            let most = speed * dt;
            if ((ltz - lz) * k).abs() > most {
                log_zoom = lz + most.copysign(ltz - lz);
            }
        }
        let zoom = libm::exp(log_zoom);
        self.camera.zoom = zoom;
        if let Some(anchor) = self.anchor {
            self.camera.x = anchor.world.0 - anchor.offset.0 / zoom;
            self.camera.y = anchor.world.1 - anchor.offset.1 / zoom;
        } else {
            self.camera.x = (self.target.x - self.camera.x).mul_add(k, self.camera.x);
            self.camera.y = (self.target.y - self.camera.y).mul_add(k, self.camera.y);
        }
        let close = (lz - ltz).abs() < motion.settle_log_zoom
            && ((self.camera.x - self.target.x) * zoom).abs() < motion.settle_cells
            && ((self.camera.y - self.target.y) * zoom).abs() < motion.settle_cells;
        if close {
            self.settle();
            return false;
        }
        true
    }

    /// Advance the animation to `now` and return when the next frame is due: `frame_interval`
    /// later while the camera moves, `None` once it has arrived (or was at rest).
    pub fn advance(&mut self, now: Instant, frame_interval: Duration) -> Option<Instant> {
        self.step(now)
            .then(|| now.checked_add(frame_interval).unwrap_or(now))
    }

    /// [`Self::advance`] to a frame's presentation instant.
    pub fn advance_to(
        &mut self,
        clock: PresentationClock,
        frame_interval: Duration,
    ) -> Option<Instant> {
        self.advance(clock.now(), frame_interval)
    }

    /// When the next frame is due if the camera is moving (one `frame_interval` after `now`),
    /// without stepping; use it to start a motion's frames after changing the target.
    #[must_use]
    pub fn next_frame(&self, now: Instant, frame_interval: Duration) -> Option<Instant> {
        self.is_animating()
            .then(|| now.checked_add(frame_interval).unwrap_or(now))
    }

    /// Move the camera (at its zoom, without animating) so `world` is drawn at `screen`.
    /// Releases the lock.
    pub fn place(&mut self, world: (f64, f64), screen: (f64, f64)) {
        self.lock = None;
        let (cx, cy) = self.center();
        let zoom = self.camera.zoom;
        self.camera = PlaneCamera {
            x: world.0 - (screen.0 - cx) / zoom,
            y: world.1 - (screen.1 - cy) / zoom,
            zoom,
        };
        self.target = self.camera;
        self.anchor = None;
    }

    /// Jump straight to the target (a lock stays, now engaged).
    pub const fn settle(&mut self) {
        self.camera = self.target;
        self.anchor = None;
        self.last_step = None;
    }

    /// Zoom the target by `factor` (clamped to the limits), keeping the world point under `at`
    /// (screen cells) fixed, or under the viewport center when `None`.
    ///
    /// The point is taken as the *target* camera sees it, so repeated zooms compose even
    /// mid-animation. When the drawn camera shows the same world point there (within half a
    /// cell), the animation keeps it fixed throughout, so the motion is a pure zoom.
    ///
    /// Releases the lock.
    pub fn zoom_by(&mut self, factor: f64, at: Option<(f64, f64)>) {
        self.lock = None;
        let zoom = self.config.zoom.clamp(self.target.zoom * factor);
        let (cx, cy) = self.center();
        let (sx, sy) = at.unwrap_or((cx, cy));
        let offset = (sx - cx, sy - cy);
        let world = (
            offset.0 / self.target.zoom + self.target.x,
            offset.1 / self.target.zoom + self.target.y,
        );
        self.target = PlaneCamera {
            x: world.0 - offset.0 / zoom,
            y: world.1 - offset.1 / zoom,
            zoom,
        };
        let drawn_world = (
            offset.0 / self.camera.zoom + self.camera.x,
            offset.1 / self.camera.zoom + self.camera.y,
        );
        if (drawn_world.0 - world.0).abs() * zoom < 0.5
            && (drawn_world.1 - world.1).abs() * zoom < 0.5
        {
            self.anchor = Some(Anchor { world, offset });
        } else {
            self.anchor = None;
        }
    }

    /// Zoom by `factor` around the world point `around` when it is drawn inside the viewport,
    /// else around the viewport center (zooming toward a selected item that is on screen).
    pub fn zoom_toward(&mut self, factor: f64, around: Option<(f64, f64)>) {
        let at = around.and_then(|(x, y)| {
            let (sx, sy) = self.to_screen(x, y);
            let v = self.viewport;
            let inside = sx >= f64::from(v.x)
                && sx < f64::from(v.right())
                && sy >= f64::from(v.y)
                && sy < f64::from(v.bottom());
            inside.then_some((sx, sy))
        });
        self.zoom_by(factor, at);
    }

    /// Pan the target by screen cells. Releases the lock.
    pub fn pan_by(&mut self, dx: f64, dy: f64) {
        self.anchor = None;
        self.lock = None;
        self.target.x += dx / self.target.zoom;
        self.target.y += dy / self.target.zoom;
    }

    /// Pan the target a page step toward `heading`: a third of the viewport across, half of it
    /// down.
    pub fn pan_step(&mut self, heading: Heading) {
        let (vw, vh) = (
            f64::from(self.viewport.width),
            f64::from(self.viewport.height),
        );
        match heading {
            Heading::Left => self.pan_by(-vw / 3.0, 0.0),
            Heading::Right => self.pan_by(vw / 3.0, 0.0),
            Heading::Up => self.pan_by(0.0, -vh / 2.0),
            Heading::Down => self.pan_by(0.0, vh / 2.0),
        }
    }

    /// Pan immediately while dragging: the drawn camera is `from` (the camera when the drag
    /// started) moved by the pointer's travel `(dx, dy)` in cells, and becomes the target.
    /// Releases the lock.
    pub const fn drag_to(&mut self, from: PlaneCamera, dx: f64, dy: f64) {
        self.anchor = None;
        self.lock = None;
        self.camera.x = from.x - dx / from.zoom;
        self.camera.y = from.y - dy / from.zoom;
        self.camera.zoom = from.zoom;
        self.target = self.camera;
    }

    /// Center the camera on `world` at once, at the target zoom (an overview jump). Releases
    /// the lock.
    pub const fn jump_to(&mut self, world: (f64, f64)) {
        self.lock = None;
        self.target.x = world.0;
        self.target.y = world.1;
        self.settle();
    }

    /// The zoom that fits `bounds` in the viewport less the fit margin, at most
    /// [`PlaneConfig::fit_max_zoom`].
    #[must_use]
    pub fn fit_zoom(&self, bounds: WorldBounds) -> f64 {
        let margin = self.config.fit_margin;
        let w = f64::from(self.viewport.width.saturating_sub(margin.columns)).max(1.0);
        let h = f64::from(self.viewport.height.saturating_sub(margin.rows)).max(1.0);
        (w / bounds.width().max(1.0))
            .min(h / bounds.height().max(1.0))
            .clamp(self.config.zoom.min, self.config.fit_max_zoom)
    }

    /// Head for a camera that shows `bounds` whole. Releases the lock.
    pub fn frame(&mut self, bounds: WorldBounds) {
        self.anchor = None;
        self.lock = None;
        let (x, y) = bounds.center();
        self.target = PlaneCamera {
            x,
            y,
            zoom: self.fit_zoom(bounds),
        };
    }

    /// Head for a camera that shows every rectangle in `rects` (nothing for none).
    pub fn frame_rects(&mut self, rects: impl IntoIterator<Item = WorldRect>) {
        let bounds = WorldBounds::union_of(rects);
        if bounds.min_x.is_finite() {
            self.frame(bounds);
        }
    }

    /// Head for a camera that shows the indexed items `ids` (unknown ids are skipped).
    pub fn frame_items(&mut self, index: &PlaneIndex, ids: impl IntoIterator<Item = ItemId>) {
        self.frame_rects(ids.into_iter().filter_map(|id| index.rect(id)));
    }

    /// Head for a camera centered on `rect` at `zoom` (or the target zoom), clamped. Releases
    /// the lock.
    pub fn focus(&mut self, rect: &WorldRect, zoom: Option<f64>) {
        let (x, y) = rect.center();
        self.anchor = None;
        self.lock = None;
        self.target = PlaneCamera {
            x,
            y,
            zoom: self.config.zoom.clamp(zoom.unwrap_or(self.target.zoom)),
        };
    }

    /// Pan the target just enough to bring `rect` inside the viewport with the reveal margin
    /// (releasing the lock when it pans).
    ///
    /// A rectangle wider (or taller) than the viewport less its margins is aligned to the left
    /// (or top) edge.
    pub fn reveal(&mut self, rect: &WorldRect) {
        let z = self.target.zoom;
        let (vw, vh) = (
            f64::from(self.viewport.width) / z,
            f64::from(self.viewport.height) / z,
        );
        let margin_x = (self.config.reveal_margin.0 / z).min(vw / 4.0);
        let margin_y = (self.config.reveal_margin.1 / z).min(vh / 4.0);
        let (left, right) = (self.target.x - vw / 2.0, self.target.x + vw / 2.0);
        let (top, bottom) = (self.target.y - vh / 2.0, self.target.y + vh / 2.0);
        let mut dx = 0.0;
        if rect.x - margin_x < left {
            dx = rect.x - margin_x - left;
        } else if rect.x + rect.width + margin_x > right {
            dx = (rect.x + rect.width + margin_x - right).min(rect.x - margin_x - left);
        }
        let mut dy = 0.0;
        if rect.y - margin_y < top {
            dy = rect.y - margin_y - top;
        } else if rect.y + rect.height + margin_y > bottom {
            dy = (rect.y + rect.height + margin_y - bottom).min(rect.y - margin_y - top);
        }
        if dx != 0.0 || dy != 0.0 {
            self.anchor = None;
            self.lock = None;
            self.target.x += dx;
            self.target.y += dy;
        }
    }

    /// Re-express the world through `map`: the drawn camera, the target, the fixed point of a
    /// zoom in flight and the locked rectangle all map together, so nothing drawn moves and a
    /// motion in flight continues along the mapped path. Zooms are not clamped to the limits
    /// here (they apply to the next manual zoom). An invalid `map` (see
    /// [`WorldTransform::is_valid`]) is ignored.
    ///
    /// Map anything else that holds world coordinates through the same transform at the same
    /// time: a [`PlaneController`](super::PlaneController)'s gesture
    /// ([`PlaneController::rebase`](super::PlaneController::rebase)), an
    /// [`ItemTransitions`](super::ItemTransitions) ([`ItemTransitions::rebase`](super::ItemTransitions::rebase)),
    /// an [`ItemLift`](super::ItemLift) ([`ItemLift::rebase`](super::ItemLift::rebase)),
    /// and the caller's own world rectangles.
    pub fn rebase(&mut self, map: &WorldTransform) {
        if !map.is_valid() {
            return;
        }
        self.camera = self.camera.mapped(map);
        self.target = self.target.mapped(map);
        self.anchor = self.anchor.map(|anchor| anchor.mapped(map));
        self.lock = self.lock.map(|rect| map.apply_rect(&rect));
    }

    /// The camera at which `rect` fills the viewport exactly ([`PlaneCamera::filling`]).
    #[must_use]
    pub fn fill_camera(&self, rect: &WorldRect) -> PlaneCamera {
        PlaneCamera::filling(rect, self.viewport)
    }

    /// Fly to `target` (zoom not clamped), as a zoom about the world point that the drawn and
    /// the target camera draw at the same screen point when that point lies inside the
    /// viewport (so whatever lies between stays on screen throughout), else as a plain eased
    /// move. Keeps the lock; [`Self::set_target`] releases it.
    pub fn fly_to(&mut self, target: PlaneCamera) {
        self.target = target;
        self.anchor = self.fixed_point();
    }

    /// The point the drawn and target cameras draw at the same screen point, as an anchor,
    /// when the zooms differ and it lies inside the viewport.
    fn fixed_point(&self) -> Option<Anchor> {
        let (c, t) = (self.camera, self.target);
        let ratio = libm::log(c.zoom / t.zoom);
        if !ratio.is_finite() || ratio.abs() < 1e-6 {
            return None;
        }
        let world = (
            c.x.mul_add(c.zoom, -t.x * t.zoom) / (c.zoom - t.zoom),
            c.y.mul_add(c.zoom, -t.y * t.zoom) / (c.zoom - t.zoom),
        );
        let offset = ((world.0 - c.x) * c.zoom, (world.1 - c.y) * c.zoom);
        let (half_w, half_h) = (
            f64::from(self.viewport.width) / 2.0,
            f64::from(self.viewport.height) / 2.0,
        );
        let inside = offset.0.is_finite()
            && offset.1.is_finite()
            && offset.0.abs() <= half_w
            && offset.1.abs() <= half_h;
        inside.then_some(Anchor { world, offset })
    }

    /// Fly to the camera at which `rect` fills the viewport exactly and lock there (see the
    /// [lock](Self#lock)). The flight is [`Self::fly_to`]'s; once it arrives the lock is engaged.
    pub fn lock(&mut self, rect: WorldRect) {
        self.lock = Some(rect);
        let target = self.fill_camera(&rect);
        self.fly_to(target);
    }

    /// Move the locked rectangle to `rect` (a rectangle that morphs or moves): an engaged lock
    /// re-places the camera exactly at once, a flight re-aims. Returns whether the plane was
    /// locked; when it was not, nothing changes.
    pub fn set_lock_rect(&mut self, rect: WorldRect) -> bool {
        if self.lock.is_none() {
            return false;
        }
        self.lock = Some(rect);
        self.follow_lock(rect);
        true
    }

    /// Re-derive the fill camera of the locked `rect`: exactly at once when the camera has
    /// arrived, as a new flight target when it has not.
    fn follow_lock(&mut self, rect: WorldRect) {
        let target = self.fill_camera(&rect);
        if self.is_animating() {
            self.fly_to(target);
        } else {
            self.target = target;
            self.camera = target;
            self.anchor = None;
        }
    }

    /// Release the lock, leaving the camera and any flight as they are.
    pub const fn unlock(&mut self) {
        self.lock = None;
    }

    /// The locked rectangle, while locked (flying there or arrived).
    #[must_use]
    pub const fn locked(&self) -> Option<WorldRect> {
        self.lock
    }

    /// Whether the plane is locked and the camera has arrived: the rectangle fills the
    /// viewport exactly.
    #[must_use]
    pub fn is_lock_engaged(&self) -> bool {
        self.lock.is_some() && !self.is_animating()
    }

    /// The items visible from `camera` drawn in `viewport`, in index order, with their
    /// on-screen sizes and detail levels, without changing anything: for example what a flight
    /// will show when it lands ([`Self::target`]), to prepare it before it arrives. Uses this
    /// state's [`DetailThresholds`].
    #[must_use]
    pub fn visible_from(
        &self,
        index: &PlaneIndex,
        camera: PlaneCamera,
        viewport: Rect,
    ) -> Vec<VisibleItem> {
        let mut found = Vec::new();
        index.query_into(camera.visible_world(viewport), &mut found);
        found
            .into_iter()
            .map(|(id, rect)| VisibleItem {
                id,
                rect,
                size: ScreenSize::new(rect.width * camera.zoom, rect.height * camera.zoom),
                level: self
                    .config
                    .detail
                    .level(rect.width, rect.height, camera.zoom),
            })
            .collect()
    }

    /// The best item to move to from `from` toward `heading`, scored by
    /// [`NavigationScoring`]; `linked` names the items connected to `from` in that direction
    /// (they are preferred). `None` when `from` is not indexed or nothing lies ahead.
    #[must_use]
    pub fn neighbor(
        &self,
        index: &PlaneIndex,
        from: ItemId,
        heading: Heading,
        linked: &BTreeSet<ItemId>,
    ) -> Option<ItemId> {
        let scoring = self.config.navigation;
        let (fx, fy) = index.rect(from)?.center();
        let mut best: Option<(f64, ItemId)> = None;
        for (id, rect) in index.iter() {
            if id == from {
                continue;
            }
            let (x, y) = rect.center();
            let (dx, dy) = (x - fx, (y - fy) * scoring.row_aspect);
            let (along, across) = match heading {
                Heading::Left => (-dx, dy.abs()),
                Heading::Right => (dx, dy.abs()),
                Heading::Up => (-dy, dx.abs()),
                Heading::Down => (dy, dx.abs()),
            };
            if along <= scoring.min_along {
                continue;
            }
            let mut score = across.mul_add(scoring.across_weight, along);
            if linked.contains(&id) {
                score *= scoring.linked_factor;
            }
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, id));
            }
        }
        best.map(|(_, id)| id)
    }

    /// Items whose rectangles touch the viewport with the drawn camera, in index order.
    #[must_use]
    pub fn visible(&self, index: &PlaneIndex) -> Vec<ItemId> {
        let mut found = Vec::new();
        self.visible_into(index, &mut found);
        found.into_iter().map(|(id, _)| id).collect()
    }

    /// [`Self::visible`] with each item's rectangle, into `found` (cleared first), so a caller
    /// asking every frame reuses one vector.
    pub fn visible_into(&self, index: &PlaneIndex, found: &mut Vec<(ItemId, WorldRect)>) {
        index.query_into(self.visible_world(), found);
    }

    /// Visible items ordered by visual distance from the camera center
    /// ([`visual_distance_squared`]), nearest first; equal distances keep index order.
    #[must_use]
    pub fn visible_by_distance(&self, index: &PlaneIndex) -> Vec<ItemId> {
        let area = self.visible_world();
        let (cx, cy) = (self.camera.x, self.camera.y);
        let aspect = self.config.navigation.row_aspect;
        let mut visible = Vec::new();
        index.query_into(area, &mut visible);
        // Each distance once, then a stable sort by it: equal distances keep index order.
        let mut keyed: Vec<(f64, ItemId)> = visible
            .iter()
            .map(|(id, rect)| (visual_distance_squared(rect.center(), cx, cy, aspect), *id))
            .collect();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
        keyed.into_iter().map(|(_, id)| id).collect()
    }

    /// The visible item nearest the camera center (where keyboard navigation starts when
    /// nothing is selected); the earliest of equally near items.
    #[must_use]
    pub fn nearest_visible(&self, index: &PlaneIndex) -> Option<ItemId> {
        let area = self.visible_world();
        let (cx, cy) = (self.camera.x, self.camera.y);
        let aspect = self.config.navigation.row_aspect;
        index
            .query(area)
            .into_iter()
            .min_by(|a, b| {
                visual_distance_squared(a.1.center(), cx, cy, aspect)
                    .total_cmp(&visual_distance_squared(b.1.center(), cx, cy, aspect))
            })
            .map(|(id, _)| id)
    }

    /// The topmost item (last in index order) at screen cell `(sx, sy)`.
    ///
    /// The cell's center is tested. Items get at least a one-cell target: rectangles are
    /// widened by half a cell on each side, and items less than one row tall are also heightened
    /// by half a cell above and below.
    #[must_use]
    pub fn item_at(&self, index: &PlaneIndex, sx: u16, sy: u16) -> Option<ItemId> {
        self.item_at_except(index, sx, sy, None)
    }

    /// [`Self::item_at`], passing over `except`.
    pub(crate) fn item_at_except(
        &self,
        index: &PlaneIndex,
        sx: u16,
        sy: u16,
        except: Option<ItemId>,
    ) -> Option<ItemId> {
        let zoom = self.camera.zoom;
        let (px, py) = (f64::from(sx) + 0.5, f64::from(sy) + 0.5);
        let pad = (0.5 / zoom).max(0.0);
        let (wx, wy) = self.to_world(px, py);
        // A conservative search box: the padded test below can accept a rectangle up to `pad`
        // (plus rounding) away from the point.
        let slack = pad.mul_add(2.0, 1e-9 * (1.0 + wx.abs().max(wy.abs())));
        let area = WorldBounds::new(wx - slack, wy - slack, wx + slack, wy + slack);
        let hit = |n: &WorldRect| {
            let pad_y = if zoom * n.height < 1.0 { pad } else { 0.0 };
            wx >= n.x - pad
                && wx <= n.x + n.width + pad
                && wy >= n.y - pad_y
                && wy <= n.y + n.height + pad_y
        };
        index
            .query_where(area, hit)
            .iter()
            .rev()
            .map(|(id, _)| *id)
            .find(|id| Some(*id) != except)
    }
}
