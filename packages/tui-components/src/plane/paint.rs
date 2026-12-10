//! The composed plane paint: zones, connectors, items, labels and controls in one pass.
//!
//! [`Plane`] borrows what a frame draws (the caller's [`PlaneItems`], the [`PlaneIndex`] over
//! them, the [`Connector`]s and the [`Zone`]s) with the [`PlaneStyles`] and [`PlaneOptions`],
//! and [`Plane::paint`] draws it into a viewport through the caller's [`PlaneState`].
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
//! 5. The overview (when [`PlaneOptions::overview`] is set and the plane does not fit) and the
//!    zoom control (when [`PlaneOptions::zoom_control`] is set and fits).
//!
//! Only items the index reports in the visible world region are drawn (culling); the overview
//! draws every indexed item. Connectors draw arrowheads, and snap their ends to ports, when any
//! connector's target is drawn larger than a point.
//!
//! # Interaction
//!
//! The viewport registers a canvas hit region first (`{prefix}.canvas`,
//! [`HitRole::DragHandle`] with an open hand pointer, or a closed one while
//! [`Plane::grabbing`]), then every drawn card and pill registers `{prefix}.item.{id}` with
//! [`HitRole::Action`] (a hand pointer) over the cells it covers, clipped to the viewport, unless
//! [`Plane::dragging`]. Live content registers its item's region over the whole item, then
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
use bmux_tui::component::Constraints;
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::pointer::{PointerIntent, PointerShape};
use bmux_tui::projection::{Projection, ProjectionClass};
use bmux_tui::style::Style;
use bmux_tui::subcell::SubcellRaster;

use super::camera::{DetailLevel, PlaneState};
use super::connectors::{Connector, ConnectorFlow, ConnectorLayer};
use super::geometry::{ItemId, WorldBounds, WorldRect};
use super::index::PlaneIndex;
use super::input::ExpandedItem;
use super::items::{ItemPainter, PlaneItem, PlaneItems, ScreenRect, is_card, screen_i32};
use super::labels::{LabelPolicy, Occupancy};
use super::live::{ContentFrame, ItemContent, LiveItem, ProjectedPictures, ThumbnailRenderer};
use super::overview::{OverviewConfig, OverviewItem, OverviewLayout};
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
    /// The item drawn wider than its world rectangle (the hovered card or pill widened to its
    /// whole name), for [`PlaneInputContext::expanded`](super::PlaneInputContext) so a click
    /// on the widened part hits it.
    pub expanded: Option<ExpandedItem>,
    /// The items painted live (`Live` or `Reflowed` content with visible cells), in paint
    /// order (the last is on top), with the layouts they were painted from, for
    /// [`LiveInput::route`](super::live::LiveInput::route).
    pub live: Vec<LiveItem>,
}

/// One visible item of a frame: its description, detail level and live content.
struct Visible<'i> {
    item: PlaneItem<'i>,
    level: DetailLevel,
    content: Option<ItemContent<'i>>,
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
/// from it onto its content rectangle on screen, or `None` when either is empty.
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
    if natural.width == 0 || natural.height == 0 || rect.width < 1 || rect.height < 1 {
        return None;
    }
    // Screen coordinates are far below 2^53, so these conversions are exact.
    #[allow(clippy::cast_precision_loss)]
    let (x, y, w, h) = (
        rect.x as f64,
        rect.y as f64,
        rect.width as f64,
        rect.height as f64,
    );
    let scale =
        Projection::scale_xy(w / f64::from(natural.width), h / f64::from(natural.height)).ok()?;
    let projection = scale.then(&Projection::translate(x, y).ok()?).ok()?;
    Some((natural, projection))
}

/// One frame of a plane. See the [module docs](self).
pub struct Plane<'a, S: PlaneItems + ?Sized> {
    items: &'a S,
    index: &'a PlaneIndex,
    connectors: &'a [Connector<'a>],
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
}

impl<'a, S: PlaneItems + ?Sized> Plane<'a, S> {
    /// A frame of `items` (looked up through `index`), without connectors or zones, with the
    /// default options and `styles`.
    #[must_use]
    pub const fn new(items: &'a S, index: &'a PlaneIndex, styles: PlaneStyles) -> Self {
        Self {
            items,
            index,
            connectors: &[],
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
        }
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
        self.connectors = connectors;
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
        let resized = state.viewport() != viewport;
        let kept = self
            .keep_in_view
            .filter(|id| resized && state.visible(self.index).contains(id))
            .and_then(|id| self.index.rect(id));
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
            expanded: None,
            live: Vec::new(),
        };
        cx.with_child(0, 0, LocalRect::terminal(viewport), |cx| {
            self.paint_inside(cx, state, viewport, &mut out);
        });
        out
    }

    fn paint_inside(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        viewport: Rect,
        out: &mut PlanePaint,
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
        let painter = ItemPainter {
            projection: state,
            palette,
            viewport,
            hits: !self.dragging,
            hit_prefix: self.hit_prefix,
            expanded: core::cell::Cell::new(None),
            painted: core::cell::RefCell::new(Vec::new()),
        };
        // Visible items in index order, with their detail levels.
        let mut supported: Vec<(ProjectionClass, bool)> = Vec::new();
        let visible: Vec<Visible<'_>> = state
            .visible(self.index)
            .into_iter()
            .filter_map(|id| self.items.item(id).map(|item| (id, item)))
            .map(|(id, item)| {
                let content = self.items.content(id);
                let level = content.as_ref().map_or_else(
                    || detail.level(item.rect.width, item.rect.height, zoom),
                    |content| self.content_level(&painter, &item, content, zoom, &mut supported),
                );
                Visible {
                    item,
                    level,
                    content,
                }
            })
            .collect();
        self.paint_raster(cx, state, viewport, &painter, &visible);
        self.paint_items(cx, &painter, &visible, out);
        out.expanded = painter.expanded.get();
        // Labels never cover items, nor each other.
        let mut occupancy = Occupancy::new(viewport);
        for v in &visible {
            let n = v.item.rect;
            let (sx, sy) = state.to_screen(n.x, n.y);
            let (ex, ey) = state.to_screen(n.x + n.width, n.y + n.height);
            // Pills are one row, centred.
            let rows = n.height * zoom;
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
        zones.labels(cx, self.zones, &mut occupancy);
        let points: Vec<PlaneItem<'_>> = visible
            .iter()
            .filter(|v| v.level == DetailLevel::Point)
            .map(|v| v.item.clone())
            .collect();
        if !points.is_empty() {
            self.options
                .labels
                .place(cx, viewport, state, zoom, &points, palette, &mut occupancy);
        }
        self.paint_controls(cx, state, viewport, out);
    }

    /// Connectors, points and arrowheads, on one raster.
    fn paint_raster(
        &self,
        cx: &mut PaintCx<'_, '_>,
        state: &PlaneState,
        viewport: Rect,
        painter: &ItemPainter<'_, PlaneState>,
        visible: &[Visible<'_>],
    ) {
        let zoom = state.camera().zoom;
        let detail = state.config.detail;
        let arrowheads = self
            .connectors
            .iter()
            .any(|c| detail.level(c.target.width, c.target.height, zoom) != DetailLevel::Point);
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
        let mut raster: SubcellRaster = layer.raster();
        layer.draw_strokes(&mut raster, self.connectors);
        for v in visible {
            if v.level == DetailLevel::Point {
                painter.point(&mut raster, (viewport.x, viewport.y), &v.item);
            }
        }
        if arrowheads {
            layer.draw_arrowheads(&mut raster, self.connectors);
        }
        raster.paint(cx, i32::from(viewport.x), i64::from(viewport.y));
    }

    /// Cards, pills and live content, the selection last so it sits on top.
    fn paint_items(
        &self,
        cx: &mut PaintCx<'_, '_>,
        painter: &ItemPainter<'_, PlaneState>,
        visible: &[Visible<'_>],
        out: &mut PlanePaint,
    ) {
        let mut order: Vec<&Visible<'_>> = visible
            .iter()
            .filter(|v| v.level != DetailLevel::Point)
            .collect();
        order.sort_by_key(|v| (v.item.layer, std::cmp::Reverse(v.item.emphasis.role)));
        // Each live item with how many items had been drawn when its content was.
        let mut marks: Vec<(usize, usize)> = Vec::new();
        for v in order {
            let item = &v.item;
            if let Some(content) = &v.content {
                let live = out.live.len();
                self.paint_content(cx, painter, item, v.level, content, out);
                if out.live.len() > live {
                    marks.push((live, painter.painted.borrow().len()));
                }
            } else if is_card(v.level) {
                painter.card(cx, item, |interior| {
                    self.items.card_lines(item.id, interior)
                });
            } else {
                painter.pill(cx, item);
            }
        }
        // What was drawn after a live item's content covers it: those cells show the later
        // item (whose hit region is on top), so input there is not the content's.
        let drawn = painter.painted.borrow();
        for (live, mark) in marks {
            let live = &mut out.live[live];
            live.covered = drawn[mark..]
                .iter()
                .map(|rect| rect.intersection(live.clip))
                .filter(|rect| !rect.is_empty())
                .collect();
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
    fn paint_content(
        &self,
        cx: &mut PaintCx<'_, '_>,
        painter: &ItemPainter<'_, PlaneState>,
        item: &PlaneItem<'_>,
        level: DetailLevel,
        content: &ItemContent<'_>,
        out: &mut PlanePaint,
    ) {
        let palette = painter.palette;
        let focused = self.focused == Some(item.id);
        match level {
            DetailLevel::Live | DetailLevel::Reflowed => {
                let Some((rect, bg)) = painter.frame(cx, item, content.framed, focused) else {
                    return;
                };
                let size = rect.size();
                let layout = content
                    .body
                    .layout(Constraints::tight(size), &mut cx.layout_cx());
                let (x, y) = (screen_i32(rect.x), rect.y);
                cx.with_child(x, y, LocalRect::new(0, 0, size.width, size.height), |cx| {
                    cx.with_style(Style::new().bg(bg), |cx| content.body.paint(&layout, cx));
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
                let Some((rect, bg)) = painter.frame(cx, item, content.framed, focused) else {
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
                let Some((natural, projection)) =
                    thumbnail_projection(painter, item, content.framed)
                else {
                    return;
                };
                // Recorded under the card background, as the live paint is.
                let mut recorded = None;
                cx.with_style(Style::new().bg(bg), |cx| {
                    recorded = cx
                        .record_component(content.body.as_component(), natural)
                        .ok();
                });
                let Some(picture) = recorded else {
                    return;
                };
                cx.with_child(
                    0,
                    0,
                    LocalRect::terminal(rect.visible(painter.viewport)),
                    |cx| {
                        // A picture the renderer cannot draw leaves the framed background: the
                        // renderer said it could, so this is only a budget or range failure.
                        let _ = self.thumbnails.draw(cx, &picture, &projection);
                    },
                );
            }
            DetailLevel::Label | DetailLevel::Point => {
                let Some(paint) = &content.summary else {
                    painter.pill(cx, item);
                    return;
                };
                let row = painter.pill_row(item);
                painter.pointer_over(cx, item, row);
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
                let items = self.index.iter().map(|(id, rect)| {
                    let emphasis = self
                        .items
                        .item(id)
                        .map(|item| item.emphasis.role.overview_emphasis())
                        .unwrap_or_default();
                    OverviewItem::new(rect, emphasis)
                });
                overview.paint(cx, items, visible_world, &self.styles.overview);
                out.overview = Some(overview);
            }
        }
        if let Some(control) = &self.options.zoom_control {
            out.zoom_control =
                control.paint(cx, viewport, state.camera().zoom, &self.styles.zoom_control);
        }
    }
}
