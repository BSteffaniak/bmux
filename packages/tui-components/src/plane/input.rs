//! Pointer and keyboard interaction for a plane: [`PlaneController`].

use std::collections::BTreeSet;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind, MouseModifiers};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;

use super::camera::{PlaneCamera, PlaneState};
use super::geometry::{Heading, ItemId, WorldBounds, WorldTransform};
use super::index::PlaneIndex;
use super::overview::OverviewLayout;

/// Pointer and keyboard constants of a [`PlaneController`].
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneInputConfig {
    /// Zoom factor per wheel notch (trackpads send many small notches).
    pub wheel_zoom: f64,
    /// Zoom factor per [`PlaneController::zoom_in`] / [`PlaneController::zoom_out`].
    pub key_zoom: f64,
    /// Cells a shifted vertical wheel notch pans sideways.
    pub wheel_pan: f64,
    /// Cells a horizontal wheel notch pans.
    pub horizontal_wheel_pan: f64,
    /// Cells, along either axis, the pointer must travel from a press before it pans (or draws a
    /// box); less is a click.
    pub drag_threshold: f64,
    /// The zoom [`PlaneController::focus`] centers the selection at.
    pub focus_zoom: f64,
    /// The zoom a second [`PlaneController::focus`] goes to, when the target is already within
    /// `focus_tolerance` of `focus_zoom`.
    pub focus_detail_zoom: f64,
    /// How close to `focus_zoom` counts as already focused.
    pub focus_tolerance: f64,
    /// Time between animation frames.
    pub frame_interval: Duration,
}

impl PlaneInputConfig {
    /// bdag's: wheel zoom 1.1, key zoom 1.6, wheel pans of 8 and 6 cells, a one-cell drag
    /// threshold, focus at zoom 1 then 2.2 (within 0.05), and 16 ms frames.
    pub const DEFAULT: Self = Self {
        wheel_zoom: 1.1,
        key_zoom: 1.6,
        wheel_pan: 8.0,
        horizontal_wheel_pan: 6.0,
        drag_threshold: 1.0,
        focus_zoom: 1.0,
        focus_detail_zoom: 2.2,
        focus_tolerance: 0.05,
        frame_interval: Duration::from_millis(16),
    };
}

impl Default for PlaneInputConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// An item a hit test tries before the index, and the screen cells it covers: one drawn larger
/// than its world rectangle, or one drawn over such an item ([`PlanePaint::expanded`]).
///
/// [`PlanePaint::expanded`]: super::PlanePaint::expanded
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpandedItem {
    /// The item.
    pub id: ItemId,
    /// The cells it is drawn over, in screen coordinates.
    pub rect: Rect,
}

impl ExpandedItem {
    /// `id` drawn over `rect`.
    #[must_use]
    pub const fn new(id: ItemId, rect: Rect) -> Self {
        Self { id, rect }
    }
}

/// What the controller reads besides the camera: the items, the overview as drawn, the
/// selection and the items drawn larger than their rectangles.
#[derive(Debug, Clone, Copy)]
pub struct PlaneInputContext<'a> {
    /// The items.
    pub index: &'a PlaneIndex,
    /// The overview, when one is drawn (layout write-back of the last paint).
    pub overview: Option<&'a OverviewLayout>,
    /// The selected item: an unmodified click on it is [`PlaneOutcome::Activate`].
    pub selected: Option<ItemId>,
    /// Items drawn beyond their world rectangles, and items drawn over those, in paint order
    /// ([`PlanePaint::expanded`](super::PlanePaint::expanded)), tested before the others; the
    /// last one containing a cell wins.
    pub expanded: &'a [ExpandedItem],
    /// The item drawn lifted out of its slot ([`Plane::lifted`](super::Plane::lifted)): its
    /// rectangle in the index is only a reservation, so the index does not hit it there; it
    /// is hit where it is drawn, through [`Self::expanded`].
    pub lifted: Option<ItemId>,
}

impl<'a> PlaneInputContext<'a> {
    /// A context over `index` with no overview, no selection and no expanded items.
    #[must_use]
    pub const fn new(index: &'a PlaneIndex) -> Self {
        Self {
            index,
            overview: None,
            selected: None,
            expanded: &[],
            lifted: None,
        }
    }

    /// With the overview as drawn.
    #[must_use]
    pub const fn overview(mut self, overview: Option<&'a OverviewLayout>) -> Self {
        self.overview = overview;
        self
    }

    /// With the selected item.
    #[must_use]
    pub const fn selected(mut self, selected: Option<ItemId>) -> Self {
        self.selected = selected;
        self
    }

    /// With the items drawn beyond their rectangles.
    #[must_use]
    pub const fn expanded(mut self, expanded: &'a [ExpandedItem]) -> Self {
        self.expanded = expanded;
        self
    }

    /// With the item drawn lifted out of its slot.
    #[must_use]
    pub const fn lifted(mut self, lifted: Option<ItemId>) -> Self {
        self.lifted = lifted;
        self
    }

    fn on_overview(&self, x: u16, y: u16) -> bool {
        self.overview.is_some_and(|o| o.contains(x, y))
    }
}

/// What an event meant. See [`PlaneController`] for which event produces which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaneOutcome {
    /// Not for the plane: route the event elsewhere.
    Ignored,
    /// Consumed; nothing visible changed.
    Handled,
    /// Consumed; redraw.
    Redraw,
    /// A left or middle press started a gesture over `item` (or empty plane).
    Pressed {
        /// The item under the press.
        item: Option<ItemId>,
    },
    /// The camera (target or drawn) changed.
    CameraMoved,
    /// The hovered item changed.
    Hover(Option<ItemId>),
    /// A press and release without travel on an item, with the modifiers held at the press.
    /// bdag's policy: ctrl toggles the item in the multi-selection, alt adds the range from the
    /// anchor, otherwise the click selects it alone.
    Click {
        /// The item clicked.
        item: ItemId,
        /// Modifiers held at the press.
        modifiers: MouseModifiers,
    },
    /// An unmodified click on the selected item (bdag opens its details).
    Activate(ItemId),
    /// A click on empty plane (bdag clears the selection).
    EmptyClick,
    /// A ctrl + drag box is being drawn over `rect` (screen cells; see
    /// [`PlaneController::paint_box`]).
    BoxSelecting {
        /// The box, corners included; it may extend past the viewport.
        rect: Rect,
    },
    /// A ctrl + drag box was released: the items it touches, in index order.
    BoxSelect {
        /// Items whose rectangles touch the box (edges inclusive).
        items: Vec<ItemId>,
        /// The box, corners included.
        rect: Rect,
    },
    /// A right press inside the viewport: open a context menu at `point` for `item` (or the
    /// plane itself).
    ContextAt {
        /// The item under the pointer.
        item: Option<ItemId>,
        /// The pressed cell.
        point: Point,
    },
    /// The camera jumped to the overview point under the pointer.
    OverviewJump,
    /// A pan or overview gesture ended (bdag fetches data for what is now in view).
    DragEnded,
}

impl PlaneOutcome {
    /// Whether the event was for the plane.
    #[must_use]
    pub const fn consumed(&self) -> bool {
        !matches!(self, Self::Ignored)
    }

    /// Whether the plane should be drawn again.
    #[must_use]
    pub const fn needs_redraw(&self) -> bool {
        !matches!(self, Self::Ignored | Self::Handled)
    }
}

/// An outcome and, when the camera started animating, when its first frame is due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaneResponse {
    /// What the event meant.
    pub outcome: PlaneOutcome,
    /// Schedule a frame then (see [`PlaneController::frame`]).
    pub next_frame: Option<Instant>,
}

impl PlaneResponse {
    const fn of(outcome: PlaneOutcome) -> Self {
        Self {
            outcome,
            next_frame: None,
        }
    }
}

/// A press in progress.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneGesture {
    /// Where the button went down.
    pub start: Point,
    /// The drawn camera then.
    pub camera: PlaneCamera,
    /// The pointer travelled at least the drag threshold.
    pub moved: bool,
    /// The item under the press.
    pub item: Option<ItemId>,
    /// Modifiers held at the press.
    pub modifiers: MouseModifiers,
    /// The press landed on the overview.
    pub on_overview: bool,
    /// The far corner of a ctrl + drag box, once one is drawn.
    pub box_corner: Option<Point>,
}

impl PlaneGesture {
    /// The box-select rectangle, corners included, while one is drawn.
    #[must_use]
    pub fn box_rect(&self) -> Option<Rect> {
        self.box_corner
            .map(|corner| corners_rect(self.start, corner))
    }
}

fn corners_rect(a: Point, b: Point) -> Rect {
    let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
    let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
    Rect::new(
        x0,
        y0,
        x1.saturating_sub(x0).saturating_add(1),
        y1.saturating_sub(y0).saturating_add(1),
    )
}

/// Caller-owned interaction state of a plane: the gesture in progress, the hovered item and
/// whether an animation frame is scheduled. Only the configuration is serialized; the rest is
/// transient.
///
/// The controller turns terminal mouse events into camera motion on a [`PlaneState`] and into
/// [`PlaneOutcome`]s the application acts on (select, toggle, open, box-select, context menu).
/// It never changes application state: selection, marks, details and menus stay with the
/// caller, which reads the outcome and applies its own policy. Keys are not bound here either;
/// the keyboard actions are methods ([`PlaneController::pan`], [`PlaneController::zoom_in`],
/// [`PlaneController::fit`], [`PlaneController::focus`], [`PlaneController::frame_items`],
/// [`PlaneController::move_selection`]) that an application calls from its own keymap.
///
/// # Gestures
///
/// The controller owns drag capture (the [`InteractionRouter`](bmux_tui::interaction) does
/// not capture drags): once a press starts a gesture, drags and the release are handled even
/// when the pointer leaves the viewport.
///
/// | Event | Effect | Outcome |
/// | --- | --- | --- |
/// | Wheel up / down | zoom by [`PlaneInputConfig::wheel_zoom`] around the pointer cell's center | [`PlaneOutcome::CameraMoved`] |
/// | Shift + wheel up / down | pan [`PlaneInputConfig::wheel_pan`] cells left / right | [`PlaneOutcome::CameraMoved`] |
/// | Wheel left / right | pan [`PlaneInputConfig::horizontal_wheel_pan`] cells left / right | [`PlaneOutcome::CameraMoved`] |
/// | Left or middle press | start a gesture, recording the item under it and ctrl / alt | [`PlaneOutcome::Pressed`] |
/// | Press on the overview | center the camera on the point under it | [`PlaneOutcome::OverviewJump`] |
/// | Drag | once the pointer is [`PlaneInputConfig::drag_threshold`] cells from the press, pan with it ([`PlaneState::drag_to`]) | [`PlaneOutcome::CameraMoved`] (before: [`PlaneOutcome::Redraw`]) |
/// | Ctrl + drag | draw a box-select rectangle instead of panning | [`PlaneOutcome::BoxSelecting`] |
/// | Drag of an overview press | keep jumping (clamped to the plane) | [`PlaneOutcome::OverviewJump`] |
/// | Release of a press that did not move, on an item | ctrl: toggle, alt: range, the selected item: open, else select | [`PlaneOutcome::Click`] / [`PlaneOutcome::Activate`] |
/// | Release of a press on empty plane | clear the selection | [`PlaneOutcome::EmptyClick`] |
/// | Release of a ctrl + drag | the items the rectangle touches | [`PlaneOutcome::BoxSelect`] |
/// | Release of a pan or an overview gesture | | [`PlaneOutcome::DragEnded`] |
/// | Pointer move | track the item under the pointer, reporting only changes | [`PlaneOutcome::Hover`] (unchanged: [`PlaneOutcome::Handled`]) |
/// | Right press | the item (if any) under it, for a context menu | [`PlaneOutcome::ContextAt`] |
///
/// Events outside the viewport, with no gesture in progress, are [`PlaneOutcome::Ignored`] so
/// the application can route them elsewhere; so is a right press outside it or on the overview.
///
/// # Frames
///
/// Camera changes that animate (wheel zooms and pans, the keyboard actions) report when the
/// next frame is due in [`PlaneResponse::next_frame`], once per motion: while a frame is
/// scheduled no new one is reported. Schedule a keyed runtime timer for it and call
/// [`PlaneController::frame`] when it fires; it steps the camera and reports the next deadline,
/// or `None` once the camera has arrived. After moving the camera yourself (revealing a newly
/// selected item), call [`PlaneController::kick`].
///
/// # Hit testing
///
/// The item under a cell is [`PlaneState::item_at`] (at least a one-cell target), except that
/// [`PlaneInputContext::expanded`] items are tested first: an item drawn larger than its world
/// rectangle (bdag widens the hovered item to show its whole name) is hit wherever it is drawn,
/// and an item drawn after it over some of those cells (the selection) wins there. The drawing
/// code records those rectangles while painting (layout write-back), and the
/// application passes them back with the next event, so painting and input use one layout.
/// Cells outside the viewport, and cells on the overview, hit no item.
///
/// # Parity
///
/// With the default [`PlaneInputConfig`] and no expanded items, the controller reproduces bdag's
/// asset graph canvas (`graph_input.rs`) event for event: the `plane_interaction_parity`
/// integration test replays sessions recorded from bdag's own code and compares every camera
/// value bit for bit, every outcome, box-select set, hover change and frame request. Two
/// deliberate differences, both improvements: expanded items are hit where they are drawn
/// (bdag tests only the item's box), and a pointer outside the viewport (possible while a drag is
/// captured) hovers nothing (bdag could hover an item drawn off screen).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaneController {
    /// Constants.
    pub config: PlaneInputConfig,
    #[serde(skip)]
    gesture: Option<PlaneGesture>,
    #[serde(skip)]
    hover: Option<ItemId>,
    #[serde(skip)]
    frame_scheduled: bool,
}

impl PlaneController {
    /// An idle controller with `config`.
    #[must_use]
    pub const fn new(config: PlaneInputConfig) -> Self {
        Self {
            config,
            gesture: None,
            hover: None,
            frame_scheduled: false,
        }
    }

    /// The hovered item.
    #[must_use]
    pub const fn hover(&self) -> Option<ItemId> {
        self.hover
    }

    /// Forget the hovered item (for example when the pointer left the plane's pane); returns
    /// whether it changed.
    pub const fn clear_hover(&mut self) -> bool {
        let had = self.hover.is_some();
        self.hover = None;
        had
    }

    /// The press in progress.
    #[must_use]
    pub const fn gesture(&self) -> Option<&PlaneGesture> {
        self.gesture.as_ref()
    }

    /// Whether a press is in progress (bdag shows a closed hand while one is).
    #[must_use]
    pub const fn is_pressed(&self) -> bool {
        self.gesture.is_some()
    }

    /// The box-select rectangle being drawn, corners included.
    #[must_use]
    pub fn box_rect(&self) -> Option<Rect> {
        self.gesture.as_ref().and_then(PlaneGesture::box_rect)
    }

    /// Whether an animation frame is scheduled.
    #[must_use]
    pub const fn frame_scheduled(&self) -> bool {
        self.frame_scheduled
    }

    /// Re-express the press in progress through `map`, with the [`PlaneState::rebase`] of the
    /// same transform, so a drag under way carries on along the mapped path.
    pub fn rebase(&mut self, map: &WorldTransform) {
        if let Some(gesture) = self.gesture.as_mut()
            && map.is_valid()
        {
            gesture.camera = gesture.camera.mapped(map);
        }
    }

    /// Drop the gesture and the hovered item (after the items changed, as bdag does when a new
    /// layout arrives). A scheduled frame stays scheduled.
    pub const fn reset(&mut self) {
        self.gesture = None;
        self.hover = None;
    }

    /// The item at screen cell `(x, y)`: expanded items first (the last containing it), then
    /// [`PlaneState::item_at`] (never the [lifted](PlaneInputContext::lifted) item, whose
    /// drawn cells are among the expanded ones). Nothing outside the viewport or on the
    /// overview.
    #[must_use]
    pub fn item_at(
        &self,
        state: &PlaneState,
        context: &PlaneInputContext<'_>,
        x: u16,
        y: u16,
    ) -> Option<ItemId> {
        let point = Point::new(x, y);
        if !state.viewport().contains(point) || context.on_overview(x, y) {
            return None;
        }
        if let Some(expanded) = context
            .expanded
            .iter()
            .rev()
            .find(|e| e.rect.contains(point))
        {
            return Some(expanded.id);
        }
        state.item_at_except(context.index, x, y, context.lifted)
    }

    /// Report a frame `frame_interval` after `now` when the camera is moving and none is
    /// scheduled yet.
    pub fn kick(&mut self, state: &PlaneState, now: Instant) -> Option<Instant> {
        if state.is_animating() && !self.frame_scheduled {
            self.frame_scheduled = true;
            return Some(now.checked_add(self.config.frame_interval).unwrap_or(now));
        }
        None
    }

    /// A scheduled frame fired at `now`: step the camera and report the next frame, or `None`
    /// once it has arrived.
    pub fn frame(&mut self, state: &mut PlaneState, now: Instant) -> Option<Instant> {
        self.frame_scheduled = false;
        if state.step(now) {
            self.kick(state, now)
        } else {
            None
        }
    }

    fn moved(&mut self, state: &PlaneState, now: Instant) -> PlaneResponse {
        PlaneResponse {
            outcome: PlaneOutcome::CameraMoved,
            next_frame: self.kick(state, now),
        }
    }

    /// Handle a mouse event at `now` over the plane drawn in `state`'s viewport.
    pub fn handle_mouse(
        &mut self,
        mouse: &MouseEvent,
        state: &mut PlaneState,
        context: &PlaneInputContext<'_>,
        now: Instant,
    ) -> PlaneResponse {
        let (px, py) = (mouse.position.x, mouse.position.y);
        let inside = state.viewport().contains(mouse.position);
        let on_overview = context.on_overview(px, py);
        // A right press opens a context menu; it never touches a gesture in progress.
        if mouse.kind == MouseEventKind::Down(MouseButton::Right) {
            if !inside || on_overview {
                return PlaneResponse::of(PlaneOutcome::Ignored);
            }
            return PlaneResponse::of(PlaneOutcome::ContextAt {
                item: self.item_at(state, context, px, py),
                point: mouse.position,
            });
        }
        if !inside && self.gesture.is_none() {
            return PlaneResponse::of(PlaneOutcome::Ignored);
        }
        match mouse.kind {
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => self.wheel(mouse, state, now),
            MouseEventKind::Down(MouseButton::Left | MouseButton::Middle) => {
                let item = if on_overview {
                    None
                } else {
                    self.item_at(state, context, px, py)
                };
                self.gesture = Some(PlaneGesture {
                    start: mouse.position,
                    camera: state.camera(),
                    moved: false,
                    item,
                    modifiers: mouse.modifiers,
                    on_overview,
                    box_corner: None,
                });
                if on_overview {
                    overview_jump(state, context, px, py);
                    return PlaneResponse::of(PlaneOutcome::OverviewJump);
                }
                PlaneResponse::of(PlaneOutcome::Pressed { item })
            }
            MouseEventKind::Drag(MouseButton::Left | MouseButton::Middle) => {
                PlaneResponse::of(self.drag(mouse.position, state, context))
            }
            MouseEventKind::Up(_) => {
                let Some(gesture) = self.gesture.take() else {
                    return PlaneResponse::of(PlaneOutcome::Redraw);
                };
                PlaneResponse::of(release(&gesture, state, context))
            }
            MouseEventKind::Move => {
                let hover = self.item_at(state, context, px, py);
                if hover == self.hover {
                    PlaneResponse::of(PlaneOutcome::Handled)
                } else {
                    self.hover = hover;
                    PlaneResponse::of(PlaneOutcome::Hover(hover))
                }
            }
            MouseEventKind::Down(_) | MouseEventKind::Drag(_) => {
                PlaneResponse::of(PlaneOutcome::Handled)
            }
        }
    }

    /// A wheel notch: zoom around the pointer, or pan (shifted, or horizontal).
    fn wheel(&mut self, mouse: &MouseEvent, state: &mut PlaneState, now: Instant) -> PlaneResponse {
        let config = self.config;
        let at = (
            f64::from(mouse.position.x) + 0.5,
            f64::from(mouse.position.y) + 0.5,
        );
        match mouse.kind {
            MouseEventKind::ScrollUp if mouse.modifiers.shift => {
                state.pan_by(-config.wheel_pan, 0.0);
            }
            MouseEventKind::ScrollDown if mouse.modifiers.shift => {
                state.pan_by(config.wheel_pan, 0.0);
            }
            MouseEventKind::ScrollUp => state.zoom_by(config.wheel_zoom, Some(at)),
            MouseEventKind::ScrollDown => state.zoom_by(1.0 / config.wheel_zoom, Some(at)),
            MouseEventKind::ScrollLeft => state.pan_by(-config.horizontal_wheel_pan, 0.0),
            _ => state.pan_by(config.horizontal_wheel_pan, 0.0),
        }
        self.moved(state, now)
    }

    /// A drag of the gesture in progress to `position`.
    fn drag(
        &mut self,
        position: Point,
        state: &mut PlaneState,
        context: &PlaneInputContext<'_>,
    ) -> PlaneOutcome {
        let threshold = self.config.drag_threshold;
        let Some(gesture) = self.gesture.as_mut() else {
            return PlaneOutcome::Handled;
        };
        if gesture.on_overview {
            overview_jump(state, context, position.x, position.y);
            return PlaneOutcome::OverviewJump;
        }
        let dx = f64::from(position.x) - f64::from(gesture.start.x);
        let dy = f64::from(position.y) - f64::from(gesture.start.y);
        if !(gesture.moved || dx.abs() >= threshold || dy.abs() >= threshold) {
            return PlaneOutcome::Redraw;
        }
        gesture.moved = true;
        if gesture.modifiers.ctrl {
            gesture.box_corner = Some(position);
            return PlaneOutcome::BoxSelecting {
                rect: corners_rect(gesture.start, position),
            };
        }
        let from = gesture.camera;
        state.drag_to(from, dx, dy);
        PlaneOutcome::CameraMoved
    }

    /// Pan a page step toward `heading` ([`PlaneState::pan_step`]: a third of the viewport
    /// across, half of it down).
    pub fn pan(&mut self, state: &mut PlaneState, heading: Heading, now: Instant) -> PlaneResponse {
        state.pan_step(heading);
        self.moved(state, now)
    }

    /// Zoom in by [`PlaneInputConfig::key_zoom`] around the selected item when it is drawn
    /// inside the viewport, else around the center.
    pub fn zoom_in(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        selected: Option<ItemId>,
        now: Instant,
    ) -> PlaneResponse {
        self.zoom_key(state, index, selected, self.config.key_zoom, now)
    }

    /// Zoom out by [`PlaneInputConfig::key_zoom`] around the selected item when it is drawn
    /// inside the viewport, else around the center.
    pub fn zoom_out(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        selected: Option<ItemId>,
        now: Instant,
    ) -> PlaneResponse {
        self.zoom_key(state, index, selected, 1.0 / self.config.key_zoom, now)
    }

    fn zoom_key(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        selected: Option<ItemId>,
        factor: f64,
        now: Instant,
    ) -> PlaneResponse {
        let around = selected.and_then(|id| index.rect(id)).map(|r| r.center());
        state.zoom_toward(factor, around);
        self.moved(state, now)
    }

    /// Head for a camera that shows every item.
    pub fn fit(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        now: Instant,
    ) -> PlaneResponse {
        state.frame(fit_bounds(index));
        self.moved(state, now)
    }

    /// Focus: center the selected item at [`PlaneInputConfig::focus_zoom`], or at
    /// [`PlaneInputConfig::focus_detail_zoom`] when the target is already at the focus zoom.
    /// With nothing selected, fit `marked` (the multi-selection), or with none of those either,
    /// every item.
    pub fn focus(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        selected: Option<ItemId>,
        marked: impl IntoIterator<Item = ItemId>,
        now: Instant,
    ) -> PlaneResponse {
        let config = self.config;
        let Some(rect) = selected.and_then(|id| index.rect(id)) else {
            let marked: BTreeSet<ItemId> = marked
                .into_iter()
                .filter(|id| index.contains(*id))
                .collect();
            if marked.is_empty() {
                return self.fit(state, index, now);
            }
            return self.frame_items(state, index, marked, now);
        };
        let zoom = if (state.target().zoom - config.focus_zoom).abs() < config.focus_tolerance {
            config.focus_detail_zoom
        } else {
            config.focus_zoom
        };
        state.focus(&rect, Some(zoom));
        self.moved(state, now)
    }

    /// Head for a camera that shows `ids` (unknown ids are skipped; bdag frames the selection
    /// and its lineage this way).
    pub fn frame_items(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        ids: impl IntoIterator<Item = ItemId>,
        now: Instant,
    ) -> PlaneResponse {
        state.frame_items(index, ids);
        self.moved(state, now)
    }

    /// The item to select when moving from `selected` toward `heading`
    /// ([`PlaneState::neighbor`], preferring `linked`), or with nothing selected the visible
    /// item nearest the camera center. Selecting it (and revealing it, then [`Self::kick`]) is
    /// the caller's.
    #[must_use]
    pub fn move_selection(
        &self,
        state: &PlaneState,
        index: &PlaneIndex,
        selected: Option<ItemId>,
        heading: Heading,
        linked: &BTreeSet<ItemId>,
    ) -> Option<ItemId> {
        selected.map_or_else(
            || state.nearest_visible(index),
            |from| state.neighbor(index, from, heading, linked),
        )
    }

    /// Pan just enough to show `id` with the reveal margin (after selecting it), and report a
    /// frame if that started a motion.
    pub fn reveal(
        &mut self,
        state: &mut PlaneState,
        index: &PlaneIndex,
        id: ItemId,
        now: Instant,
    ) -> Option<Instant> {
        if let Some(rect) = index.rect(id) {
            state.reveal(&rect);
        }
        self.kick(state, now)
    }

    /// Paint the box-select rectangle being drawn, clamped to `viewport` (in the paint
    /// context's coordinates): `┄` and `┆` edges with `┌┐└┘` corners in `style`.
    pub fn paint_box(&self, cx: &mut PaintCx<'_, '_>, viewport: Rect, style: Style) {
        let Some(gesture) = self.gesture.as_ref() else {
            return;
        };
        let Some(corner) = gesture.box_corner else {
            return;
        };
        if viewport.width == 0 || viewport.height == 0 {
            return;
        }
        let (a, b) = (gesture.start, corner);
        let clamp_x = |x: u16| x.clamp(viewport.x, viewport.right().saturating_sub(1));
        let clamp_y = |y: u16| y.clamp(viewport.y, viewport.bottom().saturating_sub(1));
        let (x0, x1) = (clamp_x(a.x.min(b.x)), clamp_x(a.x.max(b.x)));
        let (y0, y1) = (clamp_y(a.y.min(b.y)), clamp_y(a.y.max(b.y)));
        for x in x0..=x1 {
            for y in [y0, y1] {
                cx.set_cell(i32::from(x), i64::from(y), "┄", style);
            }
        }
        for y in y0..=y1 {
            for x in [x0, x1] {
                cx.set_cell(i32::from(x), i64::from(y), "┆", style);
            }
        }
        for (x, y, c) in [(x0, y0, "┌"), (x1, y0, "┐"), (x0, y1, "└"), (x1, y1, "┘")] {
            cx.set_cell(i32::from(x), i64::from(y), c, style);
        }
    }
}

/// The bounds [`PlaneController::fit`] frames: every item, or the origin for none.
fn fit_bounds(index: &PlaneIndex) -> WorldBounds {
    if index.is_empty() {
        WorldBounds::default()
    } else {
        index.bounds()
    }
}

/// Center the camera on the overview point under `(x, y)`, when an overview is drawn.
fn overview_jump(state: &mut PlaneState, context: &PlaneInputContext<'_>, x: u16, y: u16) {
    if let Some(overview) = context.overview {
        state.jump_to(overview.jump(x, y));
    }
}

/// What releasing `gesture` means.
fn release(
    gesture: &PlaneGesture,
    state: &PlaneState,
    context: &PlaneInputContext<'_>,
) -> PlaneOutcome {
    let mods = gesture.modifiers;
    if gesture.moved && mods.ctrl {
        let Some(corner) = gesture.box_corner else {
            return PlaneOutcome::Redraw;
        };
        let (a, b) = (gesture.start, corner);
        let (x0, y0) = state.to_world(f64::from(a.x.min(b.x)), f64::from(a.y.min(b.y)));
        let (x1, y1) = state.to_world(f64::from(a.x.max(b.x)) + 1.0, f64::from(a.y.max(b.y)) + 1.0);
        let items = context
            .index
            .query(WorldBounds::new(x0, y0, x1, y1))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        return PlaneOutcome::BoxSelect {
            items,
            rect: corners_rect(a, b),
        };
    }
    if gesture.moved || gesture.on_overview {
        return PlaneOutcome::DragEnded;
    }
    match gesture.item {
        Some(item) if !mods.ctrl && !mods.alt && context.selected == Some(item) => {
            PlaneOutcome::Activate(item)
        }
        Some(item) => PlaneOutcome::Click {
            item,
            modifiers: mods,
        },
        None => PlaneOutcome::EmptyClick,
    }
}
