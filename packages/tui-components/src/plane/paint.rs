//! The composed plane paint: zones, connectors, items, labels and controls in one pass.
//!
//! [`Plane`] borrows what a frame draws (the caller's [`PlaneItems`], the [`PlaneIndex`] over
//! them, the [`Connector`]s and the [`Zone`]s) with the [`PlaneStyles`] and [`PlaneOptions`],
//! and [`Plane::paint`] draws it into a viewport through the caller's [`PlaneState`].
//!
//! # Large planes
//!
//! A frame's work follows what is near the viewport. [`Plane::connector_source`] takes the
//! connectors as a [`ConnectorSource`]: each frame asks for every connector's bounds, for
//! targets until one is drawn larger than a point (deciding arrowheads), and for the route and
//! ink, at most once each, only of connectors whose bounds touch the viewport (grown by three
//! cells, more than any mark of a connector outside it reaches). [`Plane::paint_with_scratch`]
//! reuses a caller-owned [`PlaneScratch`] for the frame's buffers. Both paint exactly what
//! [`Plane::paint`] with a slice paints. Applications composing their own paint can use the
//! same pieces: [`ZonePainter`], [`LabelPolicy::place_by`] and [`ItemPainter`] with an
//! [`ItemSink`](super::items::ItemSink).
//!
//! # Draw order
//!
//! Inside the viewport (painting is clipped to it):
//!
//! 1. Zone bands ([`zones`](super::zones)).
//! 2. One Braille raster holding the connectors' strokes, the items drawn as points, and the
//!    connectors' arrowheads; it leaves cells without dots untouched.
//! 3. Cards, pills and items with live content ([`live`](super::live)), by layer, then least
//!    important role first (the selection on top).
//! 4. Zone labels, then point labels, sharing one [`Occupancy`] in which every visible item
//!    is blocked first (a pill as its one row).
//! 5. The [lifted item](#lifted-item), when there is one.
//! 6. The overview (when [`PlaneOptions::overview`] is set and the plane does not fit) and the
//!    zoom control (when [`PlaneOptions::zoom_control`] is set and fits).
//!
//! Only items the index reports in the visible world region are drawn (culling); the overview
//! draws every indexed item. Connectors draw arrowheads, and snap their ends to ports, when any
//! connector's target is drawn larger than a point.
//!
//! # Lifted item
//!
//! [`Plane::lifted`] takes one item out of its arrangement for the frame (see
//! [`ItemLift`](super::ItemLift), which eases it): its rectangle in the index stays a
//! reservation, so nothing else moves and nothing is drawn there, and the item is drawn at the
//! lifted rectangle instead, after the labels (and blocking them like any item), so it covers
//! connectors, items and labels alike. Its detail level, card, pill or live content follow the
//! drawn rectangle: live content is laid out at the size it is drawn. Its hit region is
//! registered after every other item's, its cells come last in [`PlanePaint::expanded`] (a
//! point's, the cell holding its centre), so the controller hits it where it is drawn (give
//! its id to [`PlaneInputContext::lifted`](super::PlaneInputContext::lifted) so its slot is
//! not hit), and it is the last of [`PlanePaint::live`], covering the live items it is drawn
//! over, so [`LiveInput`](super::live::LiveInput) routes input to it there.
//!
//! # Interaction
//!
//! The viewport registers a canvas hit region first (`{prefix}.canvas`,
//! [`HitRole::DragHandle`] with an open hand pointer, or a closed one while
//! [`Plane::grabbing`]), then every drawn card and pill registers `{prefix}.item.{id}` with
//! [`HitRole::Action`] (a hand pointer) over the cells it covers (a widened card or pill over its
//! widened cells), clipped to the viewport, unless [`Plane::dragging`]. [`PlanePaint::expanded`]
//! lists the widened items and what is drawn over them, for the controller's hit test. Live content registers its item's region over the whole item, then
//! paints its component, whose own hit regions lie above it (they register while dragging too;
//! the controller holds the pointer then). Points register nothing: hit test them with [`PlaneState::item_at`],
//! which gives small items a one-cell target. The overview and the zoom control report their
//! layouts in [`PlanePaint`]; register their hit regions from those
//! ([`OverviewLayout::hit_region`], [`ZoomControlLayout::hit_region`]) where the caller routes
//! their input. Hit regions use the same projection and clipping as the paint.
//!
//! # Write-back
//!
//! [`Plane::paint`] records the viewport in the state ([`PlaneState::set_viewport`]): the one
//! layout fact a plane writes back. Before that, when [`Plane::keep_in_view`] names an item
//! that was visible in the previous viewport and the viewport changed, the camera reveals it
//! and settles; with [`Plane::frame_initially`] it frames the plane instead
//! ([`PlaneState::frame_initial`]). The overview's rectangle comes back in [`PlanePaint`] for
//! the caller to route pointer input with, and so do the layouts of the items painted live
//! ([`PlanePaint::live`]), for [`LiveInput`](super::live::LiveInput).
//!
//! [`Occupancy`]: super::labels::Occupancy

use bmux_color::Rgb;
use bmux_tui::component::{Constraints, LayoutId, LayoutNode, LogicalSize};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::pointer::{PointerIntent, PointerShape};
use bmux_tui::projection::{Projection, ProjectionClass};
use bmux_tui::style::Style;
use bmux_tui::subcell::SubcellRaster;

use super::camera::{DetailLevel, PlaneState};
use super::connectors::{
    Connector, ConnectorFlow, ConnectorLayer, ConnectorSelection, ConnectorSource,
};
use super::geometry::{ItemId, WorldBounds, WorldRect};
use super::index::PlaneIndex;
use super::input::ExpandedItem;
use super::items::{
    ItemHits, ItemPainter, PlaneItem, PlaneItems, ScreenRect, floor_cell, is_card, screen_i32,
};
use super::labels::{LabelFrame, LabelPolicy, LabelScratch, Occupancy};
use super::live::{
    ClippedBody, ContentFrame, ItemContent, LiveItem, ProjectedPictures, Thumbnail,
    ThumbnailRenderer,
};
use super::motion::LiftedItem;
use super::overview::{
    OverviewConfig, OverviewItem, OverviewLayout, OverviewShading, OverviewZone,
};
use super::styles::PlaneStyles;
use super::zones::{Zone, ZoneConfig, ZonePainter};
use super::zoom_control::{ZoomControl, ZoomControlLayout};

/// How the first frame frames a plane ([`PlaneState::frame_initial`]).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialFraming {
    /// When the whole plane needs a zoom below this to fit, glide toward the focused item.
    pub focus_below: f64,
    /// The zoom to glide to the focused item at.
    pub focus_zoom: f64,
}

impl InitialFraming {
    /// Focus below zoom 0.5, at zoom 0.9 (bdag's).
    pub const DEFAULT: Self = Self {
        focus_below: 0.5,
        focus_zoom: 0.9,
    };
}

impl Default for InitialFraming {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl PlaneState {
    /// The opening shot: settle on the whole of `bounds`, then, when that is too far out to
    /// read (below [`InitialFraming::focus_below`]), glide toward `focus` at
    /// [`InitialFraming::focus_zoom`]. Set the viewport first.
    ///
    /// A caller restoring a saved camera sets it with [`Self::set_camera`] instead.
    pub fn frame_initial(
        &mut self,
        bounds: WorldBounds,
        focus: Option<&WorldRect>,
        framing: &InitialFraming,
    ) {
        self.frame(bounds);
        self.settle();
        if let Some(rect) = focus
            && self.target().zoom < framing.focus_below
        {
            self.focus(rect, Some(framing.focus_zoom));
        }
    }
}

/// Policy of a plane's paint: everything but the frame's content.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneOptions {
    /// Which way connectors flow (zones bridge along it).
    pub flow: ConnectorFlow,
    /// When zones and their labels appear.
    pub zones: ZoneConfig,
    /// Point labels.
    pub labels: LabelPolicy,
    /// The overview, or `None` for none.
    pub overview: Option<OverviewConfig>,
    /// The zoom control, or `None` for none.
    pub zoom_control: Option<ZoomControl>,
    /// The first frame's framing.
    pub framing: InitialFraming,
}

impl PlaneOptions {
    /// Left to right, with the default zones, labels, overview, zoom control and framing.
    pub const DEFAULT: Self = Self {
        flow: ConnectorFlow::LeftToRight,
        zones: ZoneConfig::DEFAULT,
        labels: LabelPolicy::DEFAULT,
        overview: Some(OverviewConfig::DEFAULT),
        zoom_control: Some(ZoomControl::DEFAULT),
        framing: InitialFraming::DEFAULT,
    };
}

impl Default for PlaneOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What a plane's paint reports back.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanePaint {
    /// Where the overview was drawn, if it was.
    pub overview: Option<OverviewLayout>,
    /// Where the zoom control was drawn, if it was.
    pub zoom_control: Option<ZoomControlLayout>,
    /// Whether this paint framed the plane ([`Plane::frame_initially`]).
    pub framed: bool,
    /// The items drawn wider than their world rectangles (the hovered card or pill widened to
    /// its whole name) and the items drawn after one of them over some of its cells, in paint
    /// order, each with every cell it was drawn over ([`ItemHits::expanded`]). Give them to
    /// [`PlaneInputContext::expanded`](super::PlaneInputContext::expanded): a press on a
    /// widened part hits the widened item, or whatever is drawn on top of it there.
    pub expanded: Vec<ExpandedItem>,
    /// The items painted live (`Live` or `Reflowed` content with visible cells), in paint
    /// order (the last is on top), with the layouts they were painted from, for
    /// [`LiveInput::route`](super::live::LiveInput::route).
    pub live: Vec<LiveItem>,
}

/// One visible item of a frame: its description, detail level and live content (its position
/// in the frame's content table, which holds only the items that have content).
struct Visible<'i> {
    item: PlaneItem<'i>,
    level: DetailLevel,
    content: Option<usize>,
    /// The zoom its level was chosen at: the camera's, times the detail scale when set.
    zoom: f64,
}

/// How large a region of the plane is drawn relative to the plane's own zoom, by item
/// rectangle (see [`Plane::detail_scale`]).
pub type DetailScale<'a> = &'a dyn Fn(&WorldRect) -> f64;

/// Buffers a plane's paint reuses frame after frame.
///
/// Keep one beside the [`PlaneState`] and paint with [`Plane::paint_with_scratch`], and a frame
/// allocates little once they have grown. They hold nothing between frames that the paint
/// reads: any scratch (a new one included) paints the same frame.
#[derive(Debug, Default)]
pub struct PlaneScratch {
    /// The visible items and their rectangles.
    visible: Vec<(ItemId, WorldRect)>,
    /// Positions of the cards, pills and live items, in paint order.
    order: Vec<usize>,
    /// Positions of the points.
    points: Vec<usize>,
    /// Each live item with how many items had been drawn when its content was.
    marks: Vec<(usize, usize)>,
    /// The cells of every item drawn, in paint order.
    painted: Vec<Rect>,
    /// The thumbnail renderer's answers by projection class.
    supported: Vec<(ProjectionClass, bool)>,
    raster: Option<SubcellRaster>,
    connectors: ConnectorSelection,
    occupancy: Option<Occupancy>,
    labels: LabelScratch,
}

/// The connectors a frame draws: a slice, or a source asked on demand.
#[derive(Clone, Copy)]
enum Connectors<'a> {
    Slice(&'a [Connector<'a>]),
    Source(&'a dyn ConnectorSource),
}

/// Paint `paint` in a child context whose origin is `rect`'s top-left cell, clipped to `rect`.
fn paint_in(cx: &mut PaintCx<'_, '_>, rect: ScreenRect, paint: impl FnOnce(&mut PaintCx<'_, '_>)) {
    let size = rect.size();
    cx.with_child(
        screen_i32(rect.x),
        rect.y,
        LocalRect::new(0, 0, size.width, size.height),
        paint,
    );
}

/// The natural size of `item`'s content (its content rectangle at zoom 1) and the projection
/// from it onto its content rectangle's size on screen (the thumbnail draws it there at its own
/// origin), or `None` when either is empty.
fn thumbnail_projection(
    painter: &ItemPainter<'_, PlaneState>,
    item: &PlaneItem<'_>,
    framed: bool,
) -> Option<(Size, Projection)> {
    let inset = i32::from(framed);
    let natural = |world: f64| {
        let cells = libm::round(world) - f64::from(2 * inset);
        // Item sizes are far below `u16::MAX` cells; larger ones saturate.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cells = cells.clamp(0.0, f64::from(u16::MAX)) as u16;
        cells
    };
    let natural = Size::new(natural(item.rect.width), natural(item.rect.height));
    let screen = painter.screen_rect(item);
    let rect = ScreenRect {
        x: screen.x + i64::from(inset),
        y: screen.y + i64::from(inset),
        width: screen.width - 2 * i64::from(inset),
        height: screen.height - 2 * i64::from(inset),
    };
    if rect.width < 1 || rect.height < 1 {
        return None;
    }
    Some((natural, Thumbnail::projection(natural, rect.size())?))
}

/// One frame of a plane. See the [module docs](self).
pub struct Plane<'a, S: PlaneItems + ?Sized> {
    items: &'a S,
    index: &'a PlaneIndex,
    connectors: Connectors<'a>,
    zones: &'a [Zone<'a>],
    styles: PlaneStyles,
    options: PlaneOptions,
    bounds: Option<WorldBounds>,
    selected: Option<ItemId>,
    frame_initially: bool,
    keep_in_view: Option<ItemId>,
    dragging: bool,
    grabbing: bool,
    hit_prefix: &'a str,
    focused: Option<ItemId>,
    thumbnails: &'a dyn ThumbnailRenderer,
    detail_scale: Option<DetailScale<'a>>,
    overview_shading: OverviewChoice,
    lifted: Option<LiftedItem>,
}

/// How a [`Plane`]'s overview is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OverviewChoice {
    /// Shaded with the default shading for planes of at least
    /// [`OVERVIEW_SHADING_THRESHOLD`] items, dotted below.
    ByDensity,
    /// Dotted ([`OverviewLayout::paint`]): the default.
    Dotted,
    /// Shaded ([`OverviewLayout::paint_shaded`]).
    Shaded(OverviewShading),
}

/// The fewest items for a plane's overview to be shaded when it shades by density
/// ([`Plane::overview_shaded_when_dense`]).
///
/// At that density a dotted map turns into a field of full Braille cells, while a shaded one
/// ([`Plane::overview_shading`]) still reads as density.
pub const OVERVIEW_SHADING_THRESHOLD: usize = 1024;

impl<'a, S: PlaneItems + ?Sized> Plane<'a, S> {
    /// A frame of `items` (looked up through `index`), without connectors or zones, with the
    /// default options and `styles`.
    #[must_use]
    pub const fn new(items: &'a S, index: &'a PlaneIndex, styles: PlaneStyles) -> Self {
        Self {
            items,
            index,
            connectors: Connectors::Slice(&[]),
            zones: &[],
            styles,
            options: PlaneOptions::DEFAULT,
            bounds: None,
            selected: None,
            frame_initially: false,
            keep_in_view: None,
            dragging: false,
            grabbing: false,
            hit_prefix: "plane",
            focused: None,
            thumbnails: &ProjectedPictures,
            detail_scale: None,
            overview_shading: OverviewChoice::Dotted,
            lifted: None,
        }
    }

    /// Return this frame drawing `lifted`'s item lifted out of its slot (see
    /// [Lifted item](self#lifted-item)): at its own rectangle, on top of everything but the
    /// controls, while its rectangle in the index stays a reservation nothing is drawn in.
    #[must_use]
    pub const fn lifted(mut self, lifted: Option<LiftedItem>) -> Self {
        self.lifted = lifted;
        self
    }

    /// Return this frame choosing each item's detail level at the plane's zoom times
    /// `scale(rect)` instead of at its zoom: for a plane drawn through a projection that does
    /// not draw every region at one size (a plane on a tilted surface in perspective, where
    /// near items are drawn larger than far ones), so near items are drawn in detail and far
    /// ones coarser. `scale` gets the item's world rectangle and returns how many screen cells
    /// one of the plane's cells there finally covers (1 where it is drawn as the plane paints
    /// it); a non-finite or negative answer is 0 (the item is a point). Only the level changes:
    /// items are still painted where the camera puts them. Without it (the default) the zoom
    /// is used as it is.
    #[must_use]
    pub const fn detail_scale(mut self, scale: DetailScale<'a>) -> Self {
        self.detail_scale = Some(scale);
        self
    }

    /// The zoom an item at `rect` takes its detail level at.
    fn detail_zoom(&self, rect: &WorldRect, zoom: f64) -> f64 {
        self.detail_scale.map_or(zoom, |scale| {
            let scale = scale(rect);
            if scale.is_finite() && scale > 0.0 {
                zoom * scale
            } else {
                0.0
            }
        })
    }

    /// Return this frame drawing `item`'s live content as focused (see
    /// [`LiveInput::focused`](super::live::LiveInput::focused)).
    #[must_use]
    pub const fn focused(mut self, item: Option<ItemId>) -> Self {
        self.focused = item;
        self
    }

    /// Return this frame drawing content thumbnails through `renderer` (by default
    /// [`ProjectedPictures`]).
    #[must_use]
    pub const fn thumbnails(mut self, renderer: &'a dyn ThumbnailRenderer) -> Self {
        self.thumbnails = renderer;
        self
    }

    /// Return this frame drawing `connectors` under its items.
    #[must_use]
    pub const fn connectors(mut self, connectors: &'a [Connector<'a>]) -> Self {
        self.connectors = Connectors::Slice(connectors);
        self
    }

    /// Return this frame drawing the connectors of `source` under its items, asking for the
    /// routes and inks only of those whose bounds touch the viewport, once each (see
    /// [`ConnectorSource`]). It draws exactly what the same connectors given as a slice draw.
    #[must_use]
    pub const fn connector_source(mut self, source: &'a dyn ConnectorSource) -> Self {
        self.connectors = Connectors::Source(source);
        self
    }

    /// Return this frame drawing `zones` behind everything.
    #[must_use]
    pub const fn zones(mut self, zones: &'a [Zone<'a>]) -> Self {
        self.zones = zones;
        self
    }

    /// Return this frame with `options`.
    #[must_use]
    pub const fn options(mut self, options: PlaneOptions) -> Self {
        self.options = options;
        self
    }

    /// Return this frame treating `bounds` as the plane's extent (framing and the overview);
    /// by default the index's bounds.
    #[must_use]
    pub const fn bounds(mut self, bounds: WorldBounds) -> Self {
        self.bounds = Some(bounds);
        self
    }

    /// Return this frame framing the plane before painting (the first frame), gliding toward
    /// `focus` when the whole plane is too far out to read; see [`PlaneState::frame_initial`].
    #[must_use]
    pub const fn frame_initially(mut self, focus: Option<ItemId>) -> Self {
        self.frame_initially = true;
        self.selected = focus;
        self
    }

    /// Return this frame keeping `item` in view across viewport changes (when it was in view).
    #[must_use]
    pub const fn keep_in_view(mut self, item: Option<ItemId>) -> Self {
        self.keep_in_view = item;
        self
    }

    /// Return this frame registering no item hit regions while the plane is being dragged.
    #[must_use]
    pub const fn dragging(mut self, dragging: bool) -> Self {
        self.dragging = dragging;
        self
    }

    /// Return this frame showing a closed hand over the canvas while it is being panned.
    #[must_use]
    pub const fn grabbing(mut self, grabbing: bool) -> Self {
        self.grabbing = grabbing;
        self
    }

    /// Return this frame prefixing its hit ids with `prefix` (default `plane`).
    #[must_use]
    pub const fn hit_prefix(mut self, prefix: &'a str) -> Self {
        self.hit_prefix = prefix;
        self
    }

    /// Return this frame drawing its overview shaded
    /// ([`OverviewLayout::paint_shaded`]) with `shading`: items blended in by coverage in
    /// their [`PlaneItems::overview_tone`], over the outermost zones' hues and the visible
    /// region's tint.
    ///
    /// By default the overview draws every item as dots ([`Self::overview_dotted`]);
    /// [`Self::overview_shaded_when_dense`] shades it only for large planes.
    #[must_use]
    pub const fn overview_shading(mut self, shading: OverviewShading) -> Self {
        self.overview_shading = OverviewChoice::Shaded(shading);
        self
    }

    /// Return this frame shading its overview with [`OverviewShading::DEFAULT`] when the plane
    /// has at least [`OVERVIEW_SHADING_THRESHOLD`] items, where a dotted map would be a field of
    /// full Braille cells, and drawing it as dots when it has fewer. The recommended choice for
    /// planes of any size; opt-in so an existing overview never changes with an upgrade.
    #[must_use]
    pub const fn overview_shaded_when_dense(mut self) -> Self {
        self.overview_shading = OverviewChoice::ByDensity;
        self
    }

    /// Return this frame drawing its overview as dots ([`OverviewLayout::paint`]) however many
    /// items it has (the default).
    #[must_use]
    pub const fn overview_dotted(mut self) -> Self {
        self.overview_shading = OverviewChoice::Dotted;
        self
    }

    /// The shading this frame's overview is drawn with, if any.
    const fn shading(&self) -> Option<OverviewShading> {
        match self.overview_shading {
            OverviewChoice::Shaded(shading) => Some(shading),
            OverviewChoice::ByDensity if self.index.len() >= OVERVIEW_SHADING_THRESHOLD => {
                Some(OverviewShading::DEFAULT)
            }
            OverviewChoice::ByDensity | OverviewChoice::Dotted => None,
        }
    }

    /// The plane's extent: the configured bounds or the index's.
    fn extent(&self) -> WorldBounds {
        self.bounds.unwrap_or_else(|| self.index.bounds())
    }

    /// Paint the plane into `viewport` (in `cx`'s local coordinates, which must be the screen
    /// frame the state's viewport is in) and record the viewport in `state`. See the
    /// [module docs](self).
    pub fn paint(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &mut PlaneState,
        viewport: Rect,
    ) -> PlanePaint {
        self.paint_with_scratch(cx, state, viewport, &mut PlaneScratch::default())
    }

    /// [`Self::paint`], reusing `scratch`'s buffers (keep one with the state): the same frame,
    /// with fewer allocations.
    pub fn paint_with_scratch(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &mut PlaneState,
        viewport: Rect,
        scratch: &mut PlaneScratch,
    ) -> PlanePaint {
        let resized = state.viewport() != viewport;
        // Whether the item was visible in the previous viewport ([`PlaneState::visible`]).
        let kept = self
            .keep_in_view
            .filter(|_| resized)
            .and_then(|id| self.index.rect(id))
            .filter(|rect| rect.intersects(&state.visible_world()));
        state.set_viewport(viewport);
        cx.push_hit(
            HitRegion::new(format!("{}.canvas", self.hit_prefix), viewport)
                .role(HitRole::DragHandle)
                .pointer_intent(PointerIntent::Shape(if self.grabbing {
                    PointerShape::Grabbing
                } else {
                    PointerShape::Grab
                })),
        );
        let framed = self.frame_initially;
        if framed {
            let focus = self.selected.and_then(|id| self.index.rect(id));
            state.frame_initial(self.extent(), focus.as_ref(), &self.options.framing);
        } else if let Some(rect) = kept {
            state.reveal(&rect);
            state.settle();
        }
        let state = &*state;
        let mut out = PlanePaint {
            overview: None,
            zoom_control: None,
            framed,
            expanded: Vec::new(),
            live: Vec::new(),
        };
        cx.with_child(0, 0, LocalRect::terminal(viewport), |cx| {
            self.paint_inside(cx, state, viewport, &mut out, scratch);
        });
        out
    }

    fn paint_inside(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        viewport: Rect,
        out: &mut PlanePaint,
        scratch: &mut PlaneScratch,
    ) {
        let palette = &self.styles.palette;
        let zoom = state.camera().zoom;
        let detail = state.config.detail;
        let zones = ZonePainter {
            projection: state,
            palette,
            config: &self.options.zones,
            flow: self.options.flow,
            viewport,
            zoom,
        };
        zones.bands(cx, self.zones);
        let painter = ItemPainter::new(state, palette, viewport);
        let mut sink = ItemHits::new(self.hit_prefix, !self.dragging)
            .with_painted(std::mem::take(&mut scratch.painted));
        // Visible items in index order, with their detail levels.
        state.visible_into(self.index, &mut scratch.visible);
        if let Some(lifted) = &self.lifted {
            // Its slot is a reservation: nothing is drawn there.
            scratch.visible.retain(|(id, _)| *id != lifted.id);
        }
        let (visible, contents) = self.describe_visible(&painter, scratch);
        let lifted = self.describe_lifted(&painter);
        match self.connectors {
            Connectors::Slice(connectors) => {
                self.paint_raster(cx, state, viewport, &painter, &visible, connectors, scratch);
            }
            Connectors::Source(source) => {
                self.paint_raster(cx, state, viewport, &painter, &visible, source, scratch);
            }
        }
        self.paint_items(cx, &painter, &mut sink, &visible, &contents, out, scratch);
        // Labels never cover items, nor each other.
        let occupancy = match scratch.occupancy.as_mut() {
            Some(occupancy) => {
                occupancy.reset(viewport);
                occupancy
            }
            None => scratch.occupancy.insert(Occupancy::new(viewport)),
        };
        for v in visible.iter().chain(lifted.as_ref().map(|(v, _)| v)) {
            let n = v.item.rect;
            let (sx, sy) = state.to_screen(n.x, n.y);
            let (ex, ey) = state.to_screen(n.x + n.width, n.y + n.height);
            // Pills are one row, centred.
            let rows = n.height * v.zoom;
            let pill = if v.content.is_some() {
                v.level == DetailLevel::Label
            } else {
                rows >= detail.label_rows && rows < detail.reflowed.rows
            };
            let (sy, ey) = if pill {
                let mid = f64::midpoint(sy, ey).floor();
                (mid, mid + 1.0)
            } else {
                (sy, ey)
            };
            occupancy.block(sx, sy, ex, ey);
        }
        zones.labels(cx, self.zones, occupancy);
        scratch.points.clear();
        scratch.points.extend(
            visible
                .iter()
                .enumerate()
                .filter(|(_, v)| v.level == DetailLevel::Point)
                .map(|(k, _)| k),
        );
        if !scratch.points.is_empty() {
            let points = &scratch.points;
            self.options.labels.place_by(
                cx,
                &LabelFrame {
                    area: viewport,
                    zoom,
                    palette,
                },
                state,
                points.len(),
                |k| &visible[points[k]].item,
                occupancy,
                &mut scratch.labels,
            );
        }
        if let Some((v, content)) = &lifted {
            self.paint_lifted(cx, &painter, &mut sink, v, content.as_ref(), out, scratch);
        }
        // What was drawn after a live item's content covers it: those cells show the later
        // item (whose hit region is on top), so input there is not the content's.
        let drawn = &sink.painted;
        for &(live, mark) in &scratch.marks {
            let live = &mut out.live[live];
            live.covered = drawn[mark..]
                .iter()
                .map(|rect| rect.intersection(live.clip))
                .filter(|rect| !rect.is_empty())
                .collect();
        }
        out.expanded = sink.expanded;
        scratch.painted = sink.painted;
        self.paint_controls(cx, state, viewport, out);
    }

    /// The lifted item described at its drawn rectangle, when it is in view, with its
    /// content.
    fn describe_lifted(
        &self,
        painter: &ItemPainter<'_, PlaneState>,
    ) -> Option<(Visible<'a>, Option<ItemContent<'a>>)> {
        let lifted = self.lifted?;
        let state = painter.projection;
        if !lifted.rect.intersects(&state.visible_world()) {
            return None;
        }
        let mut item = self.items.item(lifted.id)?;
        item.rect = lifted.rect;
        let zoom = self.detail_zoom(&item.rect, state.camera().zoom);
        let detail = state.config.detail;
        let content = self.items.content(lifted.id);
        let level = match &content {
            None => detail.level(item.rect.width, item.rect.height, zoom),
            Some(content) => {
                let mut supported = Vec::new();
                self.content_level(painter, &item, content, zoom, &mut supported)
            }
        };
        let v = Visible {
            item,
            level,
            content: content.is_some().then_some(0),
            zoom,
        };
        Some((v, content))
    }

    /// Paint the lifted item over everything drawn so far, and report its cells to the hit
    /// test ([`PlanePaint::expanded`]) and over every live item ([`LiveItem::covered`]).
    // Each argument is a distinct input of the frame.
    #[allow(clippy::too_many_arguments)]
    fn paint_lifted(
        &self,
        cx: &mut PaintCx<'_, '_>,
        painter: &ItemPainter<'_, PlaneState>,
        sink: &mut ItemHits<'_>,
        v: &Visible<'_>,
        content: Option<&ItemContent<'_>>,
        out: &mut PlanePaint,
        scratch: &mut PlaneScratch,
    ) {
        let state = painter.projection;
        let viewport = painter.viewport;
        if v.level == DetailLevel::Point {
            let mut raster = ConnectorLayer::new(state, viewport).raster();
            painter.point(&mut raster, (viewport.x, viewport.y), &v.item);
            raster.paint(cx, i32::from(viewport.x), i64::from(viewport.y));
            // A point is hit at the cell holding its centre.
            let (x, y) = v.item.rect.center();
            let (sx, sy) = state.to_screen(x, y);
            let cell = ScreenRect {
                x: floor_cell(sx),
                y: floor_cell(sy),
                width: 1,
                height: 1,
            }
            .visible(viewport);
            if !cell.is_empty() {
                sink.expanded.push(ExpandedItem::new(v.item.id, cell));
            }
            return;
        }
        let before = sink.painted.len();
        let live = out.live.len();
        self.paint_item(cx, painter, sink, v, content, out);
        if out.live.len() > live {
            scratch.marks.push((live, sink.painted.len()));
        }
        let id = v.item.id;
        let drawn: Vec<Rect> = sink.painted[before..].to_vec();
        sink.expanded
            .extend(drawn.into_iter().map(|rect| ExpandedItem::new(id, rect)));
    }

    /// The visible items (`scratch.visible`) described, with their detail levels, and the
    /// content of those that have it.
    fn describe_visible(
        &self,
        painter: &ItemPainter<'_, PlaneState>,
        scratch: &mut PlaneScratch,
    ) -> (Vec<Visible<'a>>, Vec<ItemContent<'a>>) {
        let zoom = painter.projection.camera().zoom;
        let detail = painter.projection.config.detail;
        scratch.supported.clear();
        let mut contents: Vec<ItemContent<'a>> = Vec::new();
        let mut visible: Vec<Visible<'a>> = Vec::with_capacity(scratch.visible.len());
        for (k, &(id, _)) in scratch.visible.iter().enumerate() {
            let Some(item) = self.items.item(id) else {
                continue;
            };
            let zoom = self.detail_zoom(&item.rect, zoom);
            let (level, content) = match self.items.content(id) {
                None => (detail.level(item.rect.width, item.rect.height, zoom), None),
                Some(content) => {
                    if contents.is_empty() {
                        // Room for every item left: one allocation, not a doubling series.
                        contents.reserve_exact(scratch.visible.len() - k);
                    }
                    let level =
                        self.content_level(painter, &item, &content, zoom, &mut scratch.supported);
                    contents.push(content);
                    (level, Some(contents.len() - 1))
                }
            };
            visible.push(Visible {
                item,
                level,
                content,
                zoom,
            });
        }
        (visible, contents)
    }

    /// Connectors, points and arrowheads, on one raster.
    // Each argument is a distinct input of the frame.
    #[allow(clippy::too_many_arguments)]
    fn paint_raster<C: ConnectorSource + ?Sized>(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        viewport: Rect,
        painter: &ItemPainter<'_, PlaneState>,
        visible: &[Visible<'_>],
        connectors: &C,
        scratch: &mut PlaneScratch,
    ) {
        let zoom = state.camera().zoom;
        let detail = state.config.detail;
        // A level only rises with an item's size at a zoom that is not negative, so a target as
        // large as the largest of each side bounds them all (an empty source offers (0, 0)).
        let all_points = zoom >= 0.0
            && connectors.target_extent().is_some_and(|(width, height)| {
                detail.level(width, height, zoom) == DetailLevel::Point
            });
        let arrowheads = !all_points
            && (0..connectors.connector_count()).any(|index| {
                let target = connectors.target(index);
                detail.level(target.width, target.height, zoom) != DetailLevel::Point
            });
        let fade_toward = self
            .styles
            .palette
            .canvas
            .approximate_rgb()
            .unwrap_or(Rgb::new(0, 0, 0));
        let layer = ConnectorLayer::new(state, viewport)
            .flow(self.options.flow)
            .arrowheads(arrowheads)
            .fade_toward(fade_toward);
        let mut raster = scratch
            .raster
            .take()
            .map_or_else(|| layer.raster(), |raster| layer.reuse_raster(raster));
        // Connectors whose bounds lie more than three cells off the viewport leave no mark on
        // it: their snapped ends stay within a cell of their items, and arrowheads within two.
        let margin = 3.0 / zoom;
        let near = margin.is_finite().then(|| {
            let world = state.visible_world();
            WorldBounds::new(
                world.min_x - margin,
                world.min_y - margin,
                world.max_x + margin,
                world.max_y + margin,
            )
        });
        let selection = &mut scratch.connectors;
        selection.select(connectors, near);
        layer.draw_selected_strokes(&mut raster, connectors, selection);
        for v in visible {
            if v.level == DetailLevel::Point {
                painter.point(&mut raster, (viewport.x, viewport.y), &v.item);
            }
        }
        if arrowheads {
            layer.draw_selected_arrowheads(&mut raster, connectors, selection);
        }
        raster.paint(cx, i32::from(viewport.x), i64::from(viewport.y));
        scratch.raster = Some(raster);
    }

    /// Cards, pills and live content, the selection last so it sits on top.
    // Each argument is a distinct input of the frame.
    #[allow(clippy::too_many_arguments)]
    fn paint_items(
        &self,
        cx: &mut PaintCx<'_, '_>,
        painter: &ItemPainter<'_, PlaneState>,
        sink: &mut ItemHits<'_>,
        visible: &[Visible<'_>],
        contents: &[ItemContent<'_>],
        out: &mut PlanePaint,
        scratch: &mut PlaneScratch,
    ) {
        let order = &mut scratch.order;
        order.clear();
        order.extend(
            visible
                .iter()
                .enumerate()
                .filter(|(_, v)| v.level != DetailLevel::Point)
                .map(|(k, _)| k),
        );
        // By layer, then least important role first; equal keys keep index order.
        order.sort_unstable_by_key(|&k| {
            let item = &visible[k].item;
            (item.layer, std::cmp::Reverse(item.emphasis.role), k)
        });
        let marks = &mut scratch.marks;
        marks.clear();
        for &k in order.iter() {
            let v = &visible[k];
            let live = out.live.len();
            let content = v.content.and_then(|c| contents.get(c));
            self.paint_item(cx, painter, sink, v, content, out);
            if out.live.len() > live {
                marks.push((live, sink.painted.len()));
            }
        }
    }

    /// Paint one card, pill or item with live content.
    fn paint_item(
        &self,
        cx: &mut PaintCx<'_, '_>,
        painter: &ItemPainter<'_, PlaneState>,
        sink: &mut ItemHits<'_>,
        v: &Visible<'_>,
        content: Option<&ItemContent<'_>>,
        out: &mut PlanePaint,
    ) {
        let item = &v.item;
        if let Some(content) = content {
            self.paint_content(cx, painter, sink, item, v.level, content, out);
        } else if is_card(v.level) {
            painter.card(cx, sink, item, |interior| {
                self.items.card_lines(item.id, interior)
            });
        } else {
            painter.pill(cx, sink, item);
        }
    }

    /// The detail level of an item with live content: [`DetailThresholds::content_level`],
    /// where a thumbnail the renderer cannot draw (and the item does not paint itself) is a
    /// label. `supported` remembers the renderer's answers by projection class.
    ///
    /// [`DetailThresholds::content_level`]: super::DetailThresholds::content_level
    fn content_level(
        &self,
        painter: &ItemPainter<'_, PlaneState>,
        item: &PlaneItem<'_>,
        content: &ItemContent<'_>,
        zoom: f64,
        supported: &mut Vec<(ProjectionClass, bool)>,
    ) -> DetailLevel {
        let inset = if content.framed { 1.0 } else { 0.0 };
        let detail = &painter.projection.config.detail;
        let level = detail.content_level(
            item.rect.width,
            item.rect.height,
            inset,
            zoom,
            content.readable,
        );
        if level != DetailLevel::Thumbnail || content.thumbnail.is_some() {
            return level;
        }
        let Some((_, projection)) = thumbnail_projection(painter, item, content.framed) else {
            return DetailLevel::Label;
        };
        let class = projection.class();
        let ok = if let Some((_, ok)) = supported.iter().find(|(c, _)| *c == class) {
            *ok
        } else {
            let ok = self.thumbnails.supports(&projection);
            supported.push((class, ok));
            ok
        };
        if ok { level } else { DetailLevel::Label }
    }

    /// Paint `item`'s live content at `level`: the component (live or reflowed), its thumbnail,
    /// or its label.
    // Each argument is a distinct input of the item's paint.
    #[allow(clippy::too_many_arguments)]
    fn paint_content(
        &self,
        cx: &mut PaintCx<'_, '_>,
        painter: &ItemPainter<'_, PlaneState>,
        sink: &mut ItemHits<'_>,
        item: &PlaneItem<'_>,
        level: DetailLevel,
        content: &ItemContent<'_>,
        out: &mut PlanePaint,
    ) {
        let palette = painter.palette;
        let focused = self.focused == Some(item.id);
        match level {
            DetailLevel::Live | DetailLevel::Reflowed => {
                let Some((rect, bg, _)) = painter.frame(cx, sink, item, content.framed, focused)
                else {
                    return;
                };
                let size = rect.size();
                let layout = content
                    .body
                    .layout(Constraints::tight(size), &mut cx.layout_cx());
                let (x, y) = (screen_i32(rect.x), rect.y);
                cx.with_style(Style::new().bg(bg), |cx| {
                    if layout.size == LogicalSize::terminal(size) && content.revision.is_none() {
                        // The body's own revision is the content's: its own cache entry.
                        cx.paint_retained_at(&content.body, x, y, &layout);
                    } else {
                        // A body that ignored its tight constraints paints clipped to the item,
                        // and a body whose revision the content declares paints under it; both
                        // keyed by the item and both sizes.
                        let id =
                            LayoutId::new(format!("{}.item.{}.body", self.hit_prefix, item.id.0));
                        let node = ClippedBody::node(id, size, layout.clone());
                        cx.paint_retained_at(&ClippedBody { content }, x, y, &node);
                    }
                });
                let clip = rect.visible(painter.viewport);
                if !clip.is_empty() {
                    out.live.push(LiveItem {
                        id: item.id,
                        level,
                        x,
                        y,
                        size,
                        clip,
                        interactive: content.interactive,
                        covered: Vec::new(),
                        layout,
                    });
                }
            }
            DetailLevel::Thumbnail => {
                let Some((rect, bg, fill)) = painter.frame(cx, sink, item, content.framed, focused)
                else {
                    return;
                };
                let frame = ContentFrame {
                    size: rect.size(),
                    level,
                    emphasis: item.emphasis,
                    background: bg,
                    palette,
                };
                if let Some(paint) = &content.thumbnail {
                    paint_in(cx, rect, |cx| paint(cx, &frame));
                    return;
                }
                let Some((natural, _)) = thumbnail_projection(painter, item, content.framed) else {
                    return;
                };
                let thumbnail = Thumbnail {
                    id: LayoutId::new(format!("{}.item.{}.thumbnail", self.hit_prefix, item.id.0)),
                    content,
                    natural,
                    fill,
                    renderer: self.thumbnails,
                };
                let node =
                    LayoutNode::leaf(thumbnail.id.clone(), LogicalSize::terminal(rect.size()));
                // Recorded under the card background, as the live paint is; the scaled drawing
                // replays exactly wherever the item moves by whole cells.
                cx.with_style(Style::new().bg(bg), |cx| {
                    cx.paint_retained_at(&thumbnail, screen_i32(rect.x), rect.y, &node);
                });
            }
            DetailLevel::Label | DetailLevel::Point => {
                let Some(paint) = &content.summary else {
                    painter.pill(cx, sink, item);
                    return;
                };
                let row = painter.pill_row(item);
                painter.pointer_over(cx, sink, item, row);
                let frame = ContentFrame {
                    size: row.size(),
                    level: DetailLevel::Label,
                    emphasis: item.emphasis,
                    background: palette.surface,
                    palette,
                };
                paint_in(cx, row, |cx| paint(cx, &frame));
            }
        }
    }

    /// The overview and the zoom control.
    fn paint_controls(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        viewport: Rect,
        out: &mut PlanePaint,
    ) {
        if let Some(config) = &self.options.overview {
            let visible_world = state.visible_world();
            if let Some(overview) =
                OverviewLayout::compute(self.extent(), visible_world, viewport, config)
            {
                if let Some(shading) = &self.shading() {
                    let items = self.index.iter().map(|(id, rect)| {
                        OverviewItem::new(rect, self.items.overview_emphasis(id))
                            .tone(self.items.overview_tone(id))
                    });
                    let palette = &self.styles.palette;
                    let zones = self
                        .zones
                        .iter()
                        .filter(|zone| zone.depth == 0)
                        .flat_map(|zone| {
                            let hue = palette.zone_hue(zone.outer);
                            zone.spans
                                .iter()
                                .map(move |span| OverviewZone::new(*span, hue))
                        });
                    overview.paint_shaded(
                        cx,
                        items,
                        zones,
                        visible_world,
                        &self.styles.overview,
                        shading,
                    );
                } else {
                    let items = self.index.iter().map(|(id, rect)| {
                        OverviewItem::new(rect, self.items.overview_emphasis(id))
                    });
                    overview.paint(cx, items, visible_world, &self.styles.overview);
                }
                out.overview = Some(overview);
            }
        }
        if let Some(control) = &self.options.zoom_control {
            out.zoom_control =
                control.paint(cx, viewport, state.camera().zoom, &self.styles.zoom_control);
        }
    }
}
