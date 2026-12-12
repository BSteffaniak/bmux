//! Interactive state and policy for arbitrary measured scroll content.

use std::hash::{Hash, Hasher};

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, EventCx, LayoutId, LayoutNode,
    LogicalRect, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::selection::{
    SelectionAutoScrollRequest, SelectionScrollAxis, SelectionScrollDirection,
};
use bmux_tui::semantic::SemanticRegion;
use bmux_tui::source_map::SourceMapped;
use bmux_tui::style::Style;

use crate::common::{local_area_of, local_rect};

use crate::common::InteractionState;
use crate::scrollbar::{
    Scrollbar, ScrollbarOrientation, ScrollbarOutcome, ScrollbarPolicy, ScrollbarState,
    ScrollbarStyles,
};
pub(crate) use crate::scrollbar::{logical_offset_from_scrollbar, scrollbar_state};
use crate::scrollbar_layout::{ScrollbarAxisLayoutMode, ScrollbarLayoutPolicy, scrollbar_layout};

/// Admission policy for a viewport that preserves whole measured items.
#[derive(Debug, Clone, Copy)]
pub struct ItemViewportPolicy {
    /// Available main-axis cells, including caller-owned chrome.
    pub extent: u64,
    /// Maximum admitted items; zero is treated as one for the anchor.
    pub maximum_items: usize,
    /// Allow items before the anchor (false pins the anchor to the start).
    pub extend_before: bool,
    /// Prefer extending before the anchor first, then alternate directions.
    pub prefer_before: bool,
}

/// Stable layout identity and viewport-relative position used across relayout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollAnchor {
    id: LayoutId,
    viewport_column: i64,
    viewport_row: i64,
}

impl ScrollAnchor {
    /// Stable identity retained by this anchor.
    #[must_use]
    pub const fn id(&self) -> &LayoutId {
        &self.id
    }

    /// Signed target column relative to the viewport left edge.
    #[must_use]
    pub const fn viewport_column(&self) -> i64 {
        self.viewport_column
    }

    /// Signed target row relative to the viewport top.
    #[must_use]
    pub const fn viewport_row(&self) -> i64 {
        self.viewport_row
    }
}

/// A reading position stored as an opaque caller source position.
///
/// Unlike [`ScrollAnchor`], which follows a stable layout identity, a source
/// anchor follows a position *inside* content (for example a byte offset in a
/// wrapped text block), so the same source stays at the same viewport row when
/// a width change or other reflow moves it to a different content row. Capture
/// it with [`ScrollView::capture_source_anchor`] before reflow and restore it
/// with [`ScrollView::restore_source_anchor`] against the new layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollSourceAnchor<S> {
    position: S,
    row_delta: u64,
    viewport_row: u64,
}

impl<S> ScrollSourceAnchor<S> {
    /// Caller source position the anchor follows.
    #[must_use]
    pub const fn position(&self) -> &S {
        &self.position
    }

    /// Rows below the row where [`Self::position`] begins.
    #[must_use]
    pub const fn row_delta(&self) -> u64 {
        self.row_delta
    }

    /// Viewport row (from the viewport top) the anchored row is kept on.
    #[must_use]
    pub const fn viewport_row(&self) -> u64 {
        self.viewport_row
    }
}

/// Caller-owned logical scroll state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrollViewState {
    /// Common enabled and focus state.
    pub interaction: InteractionState,
    vertical_offset: u64,
    horizontal_offset: u64,
    follow_bottom: bool,
    dragging: Option<ScrollbarOrientation>,
}

impl ScrollViewState {
    /// Create enabled scroll state at the top.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            interaction: InteractionState::new(),
            vertical_offset: 0,
            horizontal_offset: 0,
            follow_bottom: false,
            dragging: None,
        }
    }

    /// Current logical vertical offset.
    #[must_use]
    pub const fn vertical_offset(self) -> u64 {
        self.vertical_offset
    }

    /// Set a logical vertical offset before clamping against layout.
    pub const fn set_vertical_offset(&mut self, offset: u64) {
        self.vertical_offset = offset;
        self.follow_bottom = false;
    }

    /// Current logical horizontal offset.
    #[must_use]
    pub const fn horizontal_offset(self) -> u64 {
        self.horizontal_offset
    }

    /// Set a logical horizontal offset before clamping against layout.
    pub const fn set_horizontal_offset(&mut self, offset: u64) {
        self.horizontal_offset = offset;
    }

    /// Select whether layout changes remain anchored at the bottom.
    pub const fn set_follow_bottom(&mut self, follow: bool) {
        self.follow_bottom = follow;
    }

    /// Whether layout changes remain bottom anchored.
    #[must_use]
    pub const fn follows_bottom(self) -> bool {
        self.follow_bottom
    }

    /// Whether an integrated scrollbar thumb is currently being dragged.
    #[must_use]
    pub const fn dragging_scrollbar(self) -> bool {
        self.dragging.is_some()
    }

    /// Release any integrated scrollbar drag capture.
    #[cfg(feature = "virtual-list")]
    pub(crate) const fn release_scrollbar(&mut self) {
        self.dragging = None;
    }
}

impl Default for ScrollViewState {
    fn default() -> Self {
        Self::new()
    }
}

/// Caller-owned storage holding a [`ScrollViewState`].
///
/// The state may sit inside a larger component state; chrome outside the scrolled
/// component (such as a pane border scrollbar) reads and changes it through this trait.
pub trait ScrollSource {
    /// Current scroll state.
    fn scroll_state(&self) -> ScrollViewState;
    /// Replace the scroll state.
    fn set_scroll_state(&self, state: ScrollViewState);
}

impl ScrollSource for std::cell::Cell<ScrollViewState> {
    fn scroll_state(&self) -> ScrollViewState {
        self.get()
    }

    fn set_scroll_state(&self, state: ScrollViewState) {
        self.set(state);
    }
}

/// Vertical extent of a measured viewport: the height of its content and of the visible
/// window onto it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ScrollExtent {
    /// Content height in logical rows.
    pub content: u64,
    /// Visible height in logical rows.
    pub viewport: u64,
}

impl ScrollExtent {
    /// Extent of an authoritative viewport node (one whose first child is the measured
    /// content, as built by [`ScrollViewComponent::viewport_layout`]).
    #[must_use]
    pub fn of(viewport: &LayoutNode) -> Self {
        Self {
            content: content_height(viewport),
            viewport: viewport.size.height,
        }
    }

    /// Largest vertical offset.
    #[must_use]
    pub const fn max_offset(self) -> u64 {
        self.content.saturating_sub(self.viewport)
    }

    /// Whether the content is taller than the viewport.
    #[must_use]
    pub const fn overflows(self) -> bool {
        self.max_offset() > 0
    }

    /// Move `state` vertically by a signed number of rows, clamped to this extent.
    pub fn scroll_by(self, state: &mut ScrollViewState, delta: i64) -> ScrollViewOutcome {
        let maximum = self.max_offset();
        let old = state.vertical_offset.min(maximum);
        state.vertical_offset = if delta < 0 {
            old.saturating_sub(delta.unsigned_abs())
        } else {
            old.saturating_add(delta.unsigned_abs())
        }
        .min(maximum);
        state.follow_bottom = state.vertical_offset == maximum && delta > 0;
        outcome(old, state.vertical_offset)
    }
}

/// A vertical scrollbar on a track outside the viewport it scrolls, such as a pane border.
///
/// It draws and responds only while the content overflows, so callers can keep it
/// permanently configured. Painting and input use the same track rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackScrollbar {
    policy: ScrollbarPolicy,
    styles: ScrollbarStyles,
}

impl TrackScrollbar {
    /// Vertical track scrollbar with the default policy and styles.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            policy: ScrollbarPolicy::vertical(),
            styles: ScrollbarStyles::new(),
        }
    }

    /// Replace symbols and drag policy. The orientation is always vertical.
    #[must_use]
    pub const fn policy(mut self, policy: ScrollbarPolicy) -> Self {
        self.policy = policy;
        self.policy.orientation = ScrollbarOrientation::Vertical;
        self
    }

    /// Replace styles.
    #[must_use]
    pub const fn styles(mut self, styles: ScrollbarStyles) -> Self {
        self.styles = styles;
        self
    }

    /// Whether the scrollbar is shown on `track` for `extent`.
    #[must_use]
    pub const fn visible(track: Rect, extent: ScrollExtent) -> bool {
        !track.is_empty() && extent.overflows()
    }

    /// Paint onto `track` (local coordinates) when the content overflows.
    pub fn paint(
        &self,
        track: Rect,
        extent: ScrollExtent,
        state: &ScrollViewState,
        cx: &mut PaintCx<'_, '_>,
    ) {
        if !Self::visible(track, extent) {
            return;
        }
        let scrollbar = scrollbar_state(
            extent.content,
            extent.viewport,
            state.vertical_offset.min(extent.max_offset()),
        );
        Scrollbar::new()
            .policy(self.policy)
            .styles(self.styles)
            .paint(track, &scrollbar, cx);
    }

    /// Route thumb dragging and track clicks on `track` (terminal coordinates) into
    /// `state`. A drag keeps control until the button is released, even outside the track.
    pub fn handle_event(
        &self,
        track: Rect,
        extent: ScrollExtent,
        state: &mut ScrollViewState,
        event: &Event,
    ) -> ScrollViewOutcome {
        let dragging = state.dragging == Some(ScrollbarOrientation::Vertical);
        if state.interaction.disabled || !Self::visible(track, extent) {
            if dragging {
                state.dragging = None;
            }
            return ScrollViewOutcome::Ignored;
        }
        let maximum = extent.max_offset();
        let old = state.vertical_offset.min(maximum);
        let model = scrollbar_state(extent.content, extent.viewport, old);
        match route_vertical_track(self.policy, track, model, state, event) {
            ScrollbarOutcome::Changed { offset } => {
                state.vertical_offset = logical_offset_from_scrollbar(
                    u64::from(offset),
                    u64::from(model.max_offset()),
                    maximum,
                );
                state.follow_bottom = state.vertical_offset == maximum;
                outcome(old, state.vertical_offset)
            }
            ScrollbarOutcome::Redraw | ScrollbarOutcome::Ignored => ScrollViewOutcome::Ignored,
        }
    }
}

impl Default for TrackScrollbar {
    fn default() -> Self {
        Self::new()
    }
}

/// Generic scroll behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollViewPolicy {
    /// Keyboard navigation enabled.
    pub keyboard: bool,
    /// Mouse-wheel navigation enabled.
    pub mouse_wheel: bool,
    /// Integrated vertical scrollbar layout mode.
    pub vertical_scrollbar: ScrollbarAxisLayoutMode,
    /// Integrated horizontal scrollbar layout mode.
    pub horizontal_scrollbar: ScrollbarAxisLayoutMode,
    /// Logical rows per wheel event.
    pub wheel_rows: u64,
}

impl ScrollViewPolicy {
    /// Common keyboard and mouse behavior with a vertical gutter scrollbar.
    #[must_use]
    pub const fn interactive() -> Self {
        Self {
            keyboard: true,
            mouse_wheel: true,
            vertical_scrollbar: ScrollbarAxisLayoutMode::Gutter,
            horizontal_scrollbar: ScrollbarAxisLayoutMode::Hidden,
            wheel_rows: 3,
        }
    }

    /// Non-interactive viewport with no integrated scrollbars.
    #[must_use]
    pub const fn bare() -> Self {
        Self {
            keyboard: false,
            mouse_wheel: false,
            vertical_scrollbar: ScrollbarAxisLayoutMode::Hidden,
            horizontal_scrollbar: ScrollbarAxisLayoutMode::Hidden,
            wheel_rows: 3,
        }
    }

    /// Return this policy with the integrated vertical scrollbar mode changed.
    #[must_use]
    pub const fn vertical_scrollbar(mut self, mode: ScrollbarAxisLayoutMode) -> Self {
        self.vertical_scrollbar = mode;
        self
    }

    /// Return this policy with the integrated horizontal scrollbar mode changed.
    #[must_use]
    pub const fn horizontal_scrollbar(mut self, mode: ScrollbarAxisLayoutMode) -> Self {
        self.horizontal_scrollbar = mode;
        self
    }

    const fn scrollbar_layout(self) -> ScrollbarLayoutPolicy {
        ScrollbarLayoutPolicy::new(self.vertical_scrollbar, self.horizontal_scrollbar)
    }
}

impl Default for ScrollViewPolicy {
    fn default() -> Self {
        Self::interactive()
    }
}

/// Result of handling one scroll event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollViewOutcome {
    /// Event was ignored.
    Ignored,
    /// Logical vertical offset changed.
    Scrolled { vertical_offset: u64 },
    /// Logical horizontal offset changed.
    HorizontalScrolled { horizontal_offset: u64 },
}

/// Result of routing one event through nested vertical scroll views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedScrollOutcome {
    /// Neither viewport consumed the event.
    Ignored,
    /// The innermost viewport consumed the event.
    Inner(ScrollViewOutcome),
    /// The enclosing viewport consumed an event handed off at the inner edge.
    Outer(ScrollViewOutcome),
}

/// A generic scroll viewport over one arbitrary component subtree.
pub struct ScrollViewComponent<'a> {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    id: LayoutId,
    viewport: LogicalSize,
    content_width: u16,
    offset_x: u64,
    offset_y: u64,
    child: Element<'a>,
    follow_bottom: bool,
    reveal: Option<LayoutId>,
    reveal_end: bool,
    retained_state: Option<&'a std::cell::Cell<ScrollViewState>>,
    fill: bool,
}

impl<'a> ScrollViewComponent<'a> {
    /// Override pointer presentation without changing input routing or mouse policy.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Create a viewport with caller-owned logical offsets.
    #[must_use]
    pub fn new(
        id: impl Into<LayoutId>,
        viewport: LogicalSize,
        state: ScrollViewState,
        child: impl Component + 'a,
    ) -> Self {
        Self {
            id: id.into(),
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            viewport,
            content_width: u16::try_from(viewport.width).unwrap_or(u16::MAX),
            offset_x: state.horizontal_offset(),
            offset_y: state.vertical_offset(),
            child: Element::new(child),
            follow_bottom: state.follows_bottom(),
            reveal: None,
            reveal_end: false,
            retained_state: None,
            fill: false,
        }
    }

    /// Fill the area layout gives it: the viewport takes the constraints' size (the content's
    /// height when height is unbounded) and the content is measured at their width, instead
    /// of the viewport size and content width given at construction.
    #[must_use]
    pub const fn fill(mut self) -> Self {
        self.fill = true;
        self
    }

    /// Keep a measured descendant visible on both axes in the allocated viewport.
    #[must_use]
    pub fn reveal(mut self, id: impl Into<LayoutId>) -> Self {
        self.reveal = Some(id.into());
        self.reveal_end = false;
        self
    }

    /// Reveal the trailing edges of a descendant, including when it is wider or
    /// taller than the viewport. Useful for reaching the end of scrollable content.
    #[must_use]
    pub fn reveal_end(mut self, id: impl Into<LayoutId>) -> Self {
        self.reveal = Some(id.into());
        self.reveal_end = true;
        self
    }

    /// Retain the revealed viewport offset in caller-owned state after painting.
    ///
    /// Reuse this state when constructing subsequent frames so focus moves
    /// within the existing viewport before scrolling at its edges.
    #[must_use]
    pub const fn retain_state(mut self, state: &'a std::cell::Cell<ScrollViewState>) -> Self {
        self.offset_x = state.get().horizontal_offset();
        self.offset_y = state.get().vertical_offset();
        self.follow_bottom = state.get().follows_bottom();
        self.retained_state = Some(state);
        self
    }

    pub(crate) fn effective_state(&self, layout: &LayoutNode) -> ScrollViewState {
        let mut state = self
            .retained_state
            .map_or_else(ScrollViewState::new, std::cell::Cell::get);
        let maximum_x = ScrollView::max_horizontal_offset(layout);
        let maximum_y = ScrollView::max_vertical_offset(layout);
        let revealed = layout.children.first().and_then(|child| {
            self.reveal
                .as_ref()
                .and_then(|id| child.node.find_logical_rect(id))
        });
        state.horizontal_offset = self.offset_x.min(maximum_x);
        state.follow_bottom = self.follow_bottom && revealed.is_none();
        state.vertical_offset = if state.follow_bottom {
            maximum_y
        } else {
            self.offset_y.min(maximum_y)
        };
        if let Some(rect) = revealed {
            state.horizontal_offset = self.reveal_axis_offset(
                state.horizontal_offset,
                layout.size.width,
                rect.x,
                rect.width,
                maximum_x,
            );
            state.vertical_offset = self.reveal_axis_offset(
                state.vertical_offset,
                layout.size.height,
                rect.y,
                rect.height,
                maximum_y,
            );
        }
        state
    }

    fn reveal_axis_offset(
        &self,
        offset: u64,
        viewport: u64,
        start: u64,
        extent: u64,
        maximum: u64,
    ) -> u64 {
        if self.reveal_end {
            let end = start.saturating_add(extent);
            if end > offset.saturating_add(viewport) || end <= offset {
                return end.saturating_sub(viewport).min(maximum);
            }
            offset
        } else {
            reveal_offset(offset, viewport, start, extent.min(viewport)).min(maximum)
        }
    }

    /// Set the logical content width used to measure the child subtree.
    #[must_use]
    pub const fn content_width(mut self, width: u16) -> Self {
        self.content_width = width;
        self
    }

    /// Build the authoritative viewport node over an already measured child.
    ///
    /// This is the single owner of the viewport layout shape consumed by
    /// [`ScrollView`] and by composite components that must measure their
    /// content once before deciding the viewport size.
    #[must_use]
    pub fn viewport_layout(id: LayoutId, viewport: LogicalSize, child: LayoutNode) -> LayoutNode {
        LayoutNode::with_children(id, viewport, vec![ChildLayout::new(0, 0, child)])
    }
}

impl Component for ScrollViewComponent<'_> {
    fn revision(&self) -> ComponentRevision {
        let child = self.child.revision();
        if !child.is_declared() {
            // What the viewport paints is its content's: undeclared with it.
            return ComponentRevision::default();
        }
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut layout);
        self.viewport.hash(&mut layout);
        self.content_width.hash(&mut layout);
        self.fill.hash(&mut layout);
        child.layout.hash(&mut layout);

        let mut paint = std::collections::hash_map::DefaultHasher::new();
        crate::common::hash_text(format_args!("{:?}", self.pointer_intent), &mut paint);
        self.offset_x.hash(&mut paint);
        self.offset_y.hash(&mut paint);
        self.follow_bottom.hash(&mut paint);
        self.reveal.hash(&mut paint);
        self.reveal_end.hash(&mut paint);
        child.paint.hash(&mut paint);
        ComponentRevision::new(layout.finish(), paint.finish())
    }

    fn layout(
        &self,
        constraints: Constraints,
        cx: &mut bmux_tui::component::LayoutCx,
    ) -> LayoutNode {
        if self.fill {
            let width = constraints.max_width();
            let child = self.child.layout(Constraints::for_width(width), cx);
            let height = constraints.max_height().unwrap_or(child.size.height);
            let viewport = constraints.constrain(LogicalSize::new(width, height));
            return Self::viewport_layout(self.id.clone(), viewport, child);
        }
        let child = self
            .child
            .layout(Constraints::for_width(self.content_width.into()), cx);
        Self::viewport_layout(self.id.clone(), constraints.constrain(self.viewport), child)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let Some(child) = layout.children.first() else {
            return;
        };
        let resolved = self.effective_state(layout);
        // A standalone viewport is normally passive. Explicit overrides remain
        // below child controls so composition does not mask their intent.
        if !matches!(self.pointer_intent, bmux_tui::pointer::PointerIntent::Auto) {
            cx.push_hit(
                HitRegion::new(self.id.as_str(), local_area_of(layout.size))
                    .role(HitRole::Scroll)
                    .pointer_intent(self.pointer_intent)
                    .enabled(!resolved.interaction.disabled),
            );
        }
        let offset = resolved.vertical_offset();
        let horizontal_offset = resolved.horizontal_offset();
        if let Some(state) = self.retained_state {
            state.set(resolved);
        }
        cx.with_child_size(0, 0, layout.size, |cx| {
            let viewport = cx.area();
            let dx = i32::try_from(horizontal_offset).unwrap_or(i32::MAX);
            let dy = i64::try_from(offset).unwrap_or(i64::MAX);
            cx.with_child(
                -dx,
                -dy,
                LocalRect::new(
                    viewport.x.saturating_add(dx),
                    viewport.y.saturating_add(dy),
                    viewport.width,
                    viewport.height,
                ),
                |cx| {
                    cx.paint_retained_at(&self.child, 0, 0, &child.node);
                },
            );
        });
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Some(child) = layout.children.first() else {
            return EventOutcome::Ignored;
        };
        let clip = cx.visible_rect(LogicalRect::new(
            0,
            0,
            layout.size.width,
            layout.size.height,
        ));
        let resolved = self.effective_state(layout);
        let horizontal_offset = resolved.horizontal_offset();
        let vertical_offset = resolved.vertical_offset();
        cx.with_transform(
            0,
            0,
            -i32::try_from(horizontal_offset).unwrap_or(i32::MAX),
            -i64::try_from(vertical_offset).unwrap_or(i64::MAX),
            clip,
            |cx| {
                let clip = cx.visible_rect(LogicalRect::new(
                    0,
                    0,
                    child.node.size.width,
                    child.node.size.height,
                ));
                if clip.is_empty()
                    || matches!(event, Event::Mouse(mouse) if !clip.contains(mouse.position))
                {
                    return EventOutcome::Ignored;
                }
                cx.with_transform(0, 0, 0, 0, clip, |cx| {
                    cx.with_root(&child.node, |cx| self.child.event(event, &child.node, cx))
                })
            },
        )
    }
}

/// Generic interaction controller for one measured scroll viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollView {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    policy: ScrollViewPolicy,
    scrollbar_styles: ScrollbarStyles,
    vertical_scrollbar_policy: ScrollbarPolicy,
    horizontal_scrollbar_policy: ScrollbarPolicy,
}

impl ScrollView {
    /// Override viewport pointer presentation; scrollbar gutters retain their own intent.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Create an interactive scroll controller.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            policy: ScrollViewPolicy::interactive(),
            scrollbar_styles: ScrollbarStyles::new(),
            vertical_scrollbar_policy: ScrollbarPolicy::vertical(),
            horizontal_scrollbar_policy: ScrollbarPolicy::horizontal(),
        }
    }

    /// Set the glyph, minimum-thumb, and drag policies used for the integrated
    /// scrollbars.
    ///
    /// Orientation is owned by the axis each policy paints, so it is forced to
    /// match regardless of the supplied value.
    #[must_use]
    pub const fn scrollbar_policies(
        mut self,
        mut vertical: ScrollbarPolicy,
        mut horizontal: ScrollbarPolicy,
    ) -> Self {
        vertical.orientation = ScrollbarOrientation::Vertical;
        horizontal.orientation = ScrollbarOrientation::Horizontal;
        self.vertical_scrollbar_policy = vertical;
        self.horizontal_scrollbar_policy = horizontal;
        self
    }

    /// Set scroll behavior.
    #[must_use]
    pub const fn policy(mut self, policy: ScrollViewPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set scrollbar styles.
    #[must_use]
    pub const fn scrollbar_styles(mut self, styles: ScrollbarStyles) -> Self {
        self.scrollbar_styles = styles;
        self
    }

    /// Content viewport after reserving integrated scrollbar gutters.
    #[must_use]
    pub const fn content_area(&self, area: Rect) -> Rect {
        scrollbar_layout(area, self.policy.scrollbar_layout()).content
    }

    /// Integrated vertical scrollbar area when enabled.
    #[must_use]
    pub const fn scrollbar_area(&self, area: Rect) -> Option<Rect> {
        scrollbar_layout(area, self.policy.scrollbar_layout()).vertical_scrollbar
    }

    /// Integrated horizontal scrollbar area when enabled.
    #[must_use]
    pub const fn horizontal_scrollbar_area(&self, area: Rect) -> Option<Rect> {
        scrollbar_layout(area, self.policy.scrollbar_layout()).horizontal_scrollbar
    }

    /// Corner cell reserved when both gutter scrollbars are enabled.
    #[must_use]
    pub const fn scrollbar_corner(&self, area: Rect) -> Option<Rect> {
        scrollbar_layout(area, self.policy.scrollbar_layout()).corner
    }

    /// Register the scroll viewport and paint integrated scrollbars.
    ///
    /// `area` is the complete local viewport rectangle (content plus gutters)
    /// and `layout` is the authoritative [`ScrollViewComponent`] layout for its
    /// content area.
    pub fn paint_chrome(
        &self,
        id: impl Into<String>,
        area: Rect,
        layout: &LayoutNode,
        state: &ScrollViewState,
        cx: &mut PaintCx<'_, '_>,
    ) {
        let content = self.content_area(area);
        let id = id.into();
        let content_local = Rect::new(
            content.x.saturating_sub(area.x),
            content.y.saturating_sub(area.y),
            content.width,
            content.height,
        );
        cx.push_hit(
            HitRegion::new(id.clone(), content_local)
                .role(HitRole::Scroll)
                .pointer_intent(self.pointer_intent)
                .pointer_events(self.policy.mouse_wheel)
                .focusable(self.policy.keyboard)
                .enabled(!state.interaction.disabled),
        );
        cx.push_semantic(SemanticRegion::new(id, content_local, "scroll"));
        self.paint_scrollbars(area, layout, state, cx);
    }

    /// Paint integrated scrollbars and the gutter corner without registering
    /// the viewport as a scroll region.
    ///
    /// Composite controls whose interaction region carries its own role (for
    /// example a focusable list) use this so the shared gutter geometry is
    /// painted from the authoritative viewport layout while hit ownership
    /// stays with the control.
    pub fn paint_scrollbars(
        &self,
        area: Rect,
        layout: &LayoutNode,
        state: &ScrollViewState,
        cx: &mut PaintCx<'_, '_>,
    ) {
        let resolved = scrollbar_layout(area, self.policy.scrollbar_layout());
        if let Some(scrollbar_area) = resolved.vertical_scrollbar
            && (self.policy.vertical_scrollbar.shown_without_overflow()
                || Self::max_vertical_offset(layout) > 0)
        {
            let scrollbar = scrollbar_state(
                content_height(layout),
                layout.size.height,
                state.vertical_offset,
            );
            Scrollbar::new()
                .policy(self.vertical_scrollbar_policy)
                .styles(self.scrollbar_styles)
                .paint(local_rect(area, scrollbar_area), &scrollbar, cx);
        }
        if let Some(scrollbar_area) = resolved.horizontal_scrollbar
            && (self.policy.horizontal_scrollbar.shown_without_overflow()
                || Self::max_horizontal_offset(layout) > 0)
        {
            let scrollbar = scrollbar_state(
                content_width(layout),
                layout.size.width,
                state.horizontal_offset,
            );
            Scrollbar::new()
                .policy(self.horizontal_scrollbar_policy)
                .styles(self.scrollbar_styles)
                .paint(local_rect(area, scrollbar_area), &scrollbar, cx);
        }
        if let Some(corner) = resolved.corner {
            let corner = local_rect(area, corner);
            cx.fill(
                LocalRect::new(
                    i32::from(corner.x),
                    i64::from(corner.y),
                    corner.width,
                    corner.height,
                ),
                " ",
                Style::new(),
            );
        }
    }

    /// Route integrated scrollbar dragging into logical scroll state.
    ///
    /// `area` is the complete terminal-space viewport rectangle the chrome was
    /// painted into.
    pub fn handle_scrollbar_event(
        &self,
        area: Rect,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        event: &Event,
    ) -> ScrollViewOutcome {
        if state.interaction.disabled {
            state.dragging = None;
            return ScrollViewOutcome::Ignored;
        }
        let resolved = scrollbar_layout(area, self.policy.scrollbar_layout());
        let capture_available = match state.dragging {
            Some(ScrollbarOrientation::Vertical) => {
                self.vertical_scrollbar_policy.mouse_drag
                    && resolved
                        .vertical_scrollbar
                        .is_some_and(|area| !area.is_empty())
            }
            Some(ScrollbarOrientation::Horizontal) => {
                self.horizontal_scrollbar_policy.mouse_drag
                    && resolved
                        .horizontal_scrollbar
                        .is_some_and(|area| !area.is_empty())
            }
            None => true,
        };
        if !capture_available {
            state.dragging = None;
        }
        if let Some(scrollbar_area) = resolved.vertical_scrollbar
            && state.dragging != Some(ScrollbarOrientation::Horizontal)
        {
            let model = scrollbar_state(
                content_height(layout),
                layout.size.height,
                state.vertical_offset,
            );
            match route_vertical_track(
                self.vertical_scrollbar_policy,
                scrollbar_area,
                model,
                state,
                event,
            ) {
                ScrollbarOutcome::Changed { offset } => {
                    let old = state.vertical_offset;
                    let maximum = Self::max_vertical_offset(layout);
                    state.vertical_offset = logical_offset_from_scrollbar(
                        u64::from(offset),
                        u64::from(model.max_offset()),
                        maximum,
                    );
                    state.follow_bottom = state.vertical_offset == maximum;
                    return outcome(old, state.vertical_offset);
                }
                ScrollbarOutcome::Redraw => return ScrollViewOutcome::Ignored,
                ScrollbarOutcome::Ignored => {}
            }
        }
        if let Some(scrollbar_area) = resolved.horizontal_scrollbar
            && state.dragging != Some(ScrollbarOrientation::Vertical)
        {
            let mut scrollbar = scrollbar_state(
                content_width(layout),
                layout.size.width,
                state.horizontal_offset,
            );
            scrollbar.dragging = state.dragging == Some(ScrollbarOrientation::Horizontal);
            let result = Scrollbar::new()
                .policy(self.horizontal_scrollbar_policy)
                .handle_event(scrollbar_area, &mut scrollbar, event);
            state.dragging = scrollbar
                .dragging
                .then_some(ScrollbarOrientation::Horizontal);
            match result {
                ScrollbarOutcome::Changed { offset } => {
                    let old = state.horizontal_offset;
                    state.horizontal_offset = logical_offset_from_scrollbar(
                        u64::from(offset),
                        u64::from(scrollbar.max_offset()),
                        Self::max_horizontal_offset(layout),
                    );
                    return horizontal_outcome(old, state.horizontal_offset);
                }
                ScrollbarOutcome::Redraw | ScrollbarOutcome::Ignored => {}
            }
        }
        ScrollViewOutcome::Ignored
    }

    /// Project a content row range into viewport-local rows, clipping both ends.
    /// Empty and entirely hidden ranges produce no geometry. Use the same result
    /// for painting and interaction regions when adapting retained content.
    #[must_use]
    pub fn project_rows(
        visible: &std::ops::Range<u64>,
        content: std::ops::Range<u64>,
    ) -> Option<std::ops::Range<u64>> {
        let start = content.start.max(visible.start);
        let end = content.end.min(visible.end);
        (start < end).then(|| start - visible.start..end - visible.start)
    }

    /// Return the maximum logical offset from an authoritative viewport layout.
    #[must_use]
    pub fn max_vertical_offset(layout: &LayoutNode) -> u64 {
        layout.children.first().map_or(0, |child| {
            child.node.size.height.saturating_sub(layout.size.height)
        })
    }

    /// Return the maximum logical horizontal offset from an authoritative viewport layout.
    #[must_use]
    pub fn max_horizontal_offset(layout: &LayoutNode) -> u64 {
        content_width(layout).saturating_sub(layout.size.width)
    }

    /// Admit a contiguous measured range around a stable anchor.
    ///
    /// The anchor is retained even when oversized; painting must clip it.
    /// `chrome` supplies extra main-axis extent for a proposed range (for
    /// example overflow indicators). Product labels and chrome remain caller-owned.
    /// Missing anchors return `None`. Work is bounded by the collection size.
    #[must_use]
    pub fn item_viewport<K: Clone + Ord>(
        index: &bmux_tui::measured_list::MeasuredListIndex<K>,
        anchor: &K,
        policy: ItemViewportPolicy,
        mut chrome: impl FnMut(std::ops::Range<usize>) -> u64,
    ) -> Option<std::ops::Range<usize>> {
        let anchor = index.index_of(anchor)?;
        let mut range = anchor..anchor + 1;
        let mut before = policy.prefer_before;
        while range.len() < policy.maximum_items.max(1) {
            let left = policy
                .extend_before
                .then(|| range.start.checked_sub(1))
                .flatten();
            let right = (range.end < index.len()).then_some(range.end);
            let candidates = if before { [left, right] } else { [right, left] };
            let mut admitted = None;
            for candidate in candidates.into_iter().flatten() {
                let proposed = range.start.min(candidate)..range.end.max(candidate + 1);
                let last = proposed.end - 1;
                let end = index
                    .item_offset(last)?
                    .saturating_add(index.item(last)?.height);
                let extent = end.saturating_sub(index.item_offset(proposed.start)?);
                if extent.saturating_add(chrome(proposed.clone())) <= policy.extent {
                    admitted = Some(proposed);
                    break;
                }
            }
            let Some(next) = admitted else { break };
            range = next;
            before = !before;
        }
        Some(range)
    }

    /// Resolve a one-item viewport step from visible stable-key boundaries.
    ///
    /// The caller supplies the actually visible first/last items after its
    /// admission policy. A forward step stops once the last item is visible;
    /// a backward step stops at the first item. Missing or reversed boundaries
    /// return `None` rather than guessing a target from stale geometry.
    #[must_use]
    pub fn step_item_anchor<K: Clone + Ord>(
        index: &bmux_tui::measured_list::MeasuredListIndex<K>,
        first_visible: &K,
        last_visible: &K,
        forward: bool,
    ) -> Option<K> {
        let first = index.index_of(first_visible)?;
        let last = index.index_of(last_visible)?;
        if first > last {
            return None;
        }
        let next = if forward {
            if last.checked_add(1)? >= index.len() {
                return None;
            }
            first.checked_add(1)?
        } else {
            first.checked_sub(1)?
        };
        index.item(next).map(|item| item.key.clone())
    }

    /// Move vertically by a signed logical-row delta and clamp to layout.
    ///
    /// Scrolling to the final row starts following appends; any other
    /// movement stops following.
    pub fn scroll_vertical_by(
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        delta: i64,
    ) -> ScrollViewOutcome {
        let maximum = Self::max_vertical_offset(layout);
        let old = state.vertical_offset;
        state.vertical_offset = if delta < 0 {
            old.saturating_sub(delta.unsigned_abs())
        } else {
            old.saturating_add(u64::try_from(delta).unwrap_or(u64::MAX))
        }
        .min(maximum);
        state.follow_bottom = state.vertical_offset == maximum && delta > 0;
        outcome(old, state.vertical_offset)
    }

    /// Move horizontally by a signed logical-cell delta and clamp to layout.
    pub fn scroll_horizontal_by(
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        delta: i64,
    ) -> ScrollViewOutcome {
        let maximum = Self::max_horizontal_offset(layout);
        let old = state.horizontal_offset;
        state.horizontal_offset = if delta < 0 {
            old.saturating_sub(delta.unsigned_abs())
        } else {
            old.saturating_add(u64::try_from(delta).unwrap_or(u64::MAX))
        }
        .min(maximum);
        horizontal_outcome(old, state.horizontal_offset)
    }

    /// Ensure one horizontal logical range is visible with minimum movement.
    pub fn ensure_horizontal_visible(
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        start: u64,
        width: u64,
    ) -> ScrollViewOutcome {
        let old = state.horizontal_offset;
        let viewport = layout.size.width;
        state.horizontal_offset = reveal_offset(old, viewport, start, width);
        state.horizontal_offset = state
            .horizontal_offset
            .min(Self::max_horizontal_offset(layout));
        horizontal_outcome(old, state.horizontal_offset)
    }

    /// Reconcile state after content or viewport layout changes.
    pub fn reconcile(&self, layout: &LayoutNode, state: &mut ScrollViewState) {
        let maximum = Self::max_vertical_offset(layout);
        state.vertical_offset = if state.follow_bottom {
            maximum
        } else {
            state.vertical_offset.min(maximum)
        };
        state.horizontal_offset = state
            .horizontal_offset
            .min(Self::max_horizontal_offset(layout));
    }

    /// Apply a selection edge-autoscroll request owned by this viewport.
    pub fn handle_selection_auto_scroll(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        request: &SelectionAutoScrollRequest,
    ) -> ScrollViewOutcome {
        if state.interaction.disabled {
            return ScrollViewOutcome::Ignored;
        }
        let delta = selection_auto_scroll_delta(request);
        match request.axis {
            SelectionScrollAxis::Vertical => Self::scroll_vertical_by(layout, state, delta),
            SelectionScrollAxis::Horizontal => Self::scroll_horizontal_by(layout, state, delta),
        }
    }

    /// Return whether this viewport can consume one vertical scroll direction.
    #[must_use]
    pub fn can_scroll(
        layout: &LayoutNode,
        state: &ScrollViewState,
        direction: SelectionScrollDirection,
    ) -> bool {
        match direction {
            SelectionScrollDirection::Backward => state.vertical_offset > 0,
            SelectionScrollDirection::Forward => {
                state.vertical_offset < Self::max_vertical_offset(layout)
            }
        }
    }

    /// Ensure one logical content row range is visible.
    pub fn ensure_visible(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        start: u64,
        height: u64,
    ) -> ScrollViewOutcome {
        let old = state.vertical_offset;
        let viewport = layout.size.height;
        state.vertical_offset =
            reveal_offset(old, viewport, start, height).min(Self::max_vertical_offset(layout));
        if state.vertical_offset != old {
            state.follow_bottom = false;
        }
        self.reconcile(layout, state);
        outcome(old, state.vertical_offset)
    }

    /// Scroll to the first logical content row.
    pub const fn scroll_to_top(&self, state: &mut ScrollViewState) -> ScrollViewOutcome {
        let old = state.vertical_offset;
        state.vertical_offset = 0;
        state.follow_bottom = false;
        outcome(old, state.vertical_offset)
    }

    /// Scroll to the final logical content row and follow subsequent appends.
    pub fn scroll_to_bottom(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
    ) -> ScrollViewOutcome {
        let old = state.vertical_offset;
        state.vertical_offset = Self::max_vertical_offset(layout);
        state.follow_bottom = true;
        outcome(old, state.vertical_offset)
    }

    /// Place one authoritative descendant's top at the viewport top and stop
    /// following subsequent appends.
    pub fn scroll_to_layout(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        id: &LayoutId,
    ) -> ScrollViewOutcome {
        let Some(rect) = layout.find_logical_rect(id) else {
            return ScrollViewOutcome::Ignored;
        };
        let old = state.vertical_offset;
        state.vertical_offset = rect.y.min(Self::max_vertical_offset(layout));
        state.follow_bottom = false;
        outcome(old, state.vertical_offset)
    }

    /// Ensure one authoritative descendant layout is visible on both axes by
    /// stable identity, using the minimum movement needed on each axis.
    pub fn ensure_layout_visible(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        id: &LayoutId,
    ) -> ScrollViewOutcome {
        let Some(rect) = layout.find_logical_rect(id) else {
            return ScrollViewOutcome::Ignored;
        };
        let horizontal = Self::ensure_horizontal_visible(layout, state, rect.x, rect.width);
        let vertical = self.ensure_visible(layout, state, rect.y, rect.height);
        if vertical == ScrollViewOutcome::Ignored {
            horizontal
        } else {
            vertical
        }
    }

    /// Capture one stable descendant's signed viewport-relative position.
    #[must_use]
    pub fn capture_anchor(
        layout: &LayoutNode,
        state: &ScrollViewState,
        id: &LayoutId,
    ) -> Option<ScrollAnchor> {
        let rect = layout.find_logical_rect(id)?;
        Some(ScrollAnchor {
            id: id.clone(),
            viewport_column: signed_difference(rect.x, state.horizontal_offset),
            viewport_row: signed_difference(rect.y, state.vertical_offset),
        })
    }

    /// Restore a captured stable descendant after relayout without changing the
    /// caller's bottom-follow policy.
    pub fn restore_anchor(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        anchor: &ScrollAnchor,
    ) -> ScrollViewOutcome {
        let Some(rect) = layout.find_logical_rect(&anchor.id) else {
            return ScrollViewOutcome::Ignored;
        };
        let old = state.vertical_offset;
        let old_horizontal = state.horizontal_offset;
        state.horizontal_offset = offset_for_viewport_row(rect.x, anchor.viewport_column)
            .min(Self::max_horizontal_offset(layout));
        state.vertical_offset = offset_for_viewport_row(rect.y, anchor.viewport_row)
            .min(Self::max_vertical_offset(layout));
        let vertical = outcome(old, state.vertical_offset);
        if vertical == ScrollViewOutcome::Ignored && old_horizontal != state.horizontal_offset {
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: state.horizontal_offset,
            }
        } else {
            vertical
        }
    }

    /// Capture the source position shown on `viewport_row` (rows from the
    /// viewport top) as a reflow-stable anchor.
    ///
    /// `rows` maps caller source positions to rows of the scrolled content at
    /// its current layout, in content coordinates (wrap a nested block in
    /// [`bmux_tui::source_map::OffsetSourceRows`] to place it). Returns `None`
    /// when that content row is not mapped.
    #[must_use]
    pub fn capture_source_anchor<S>(
        state: &ScrollViewState,
        rows: &dyn SourceMapped<S>,
        viewport_row: u64,
    ) -> Option<ScrollSourceAnchor<S>> {
        let row = state.vertical_offset.saturating_add(viewport_row);
        let (position, start) = rows.source_for_row(row)?;
        Some(ScrollSourceAnchor {
            position,
            row_delta: row.saturating_sub(start),
            viewport_row,
        })
    }

    /// Scroll so a captured source anchor is back on its viewport row after
    /// relayout, clamped to the new content extent.
    ///
    /// `layout` is the new authoritative viewport layout and `rows` the source
    /// mapping of its content. The horizontal offset and bottom-follow policy
    /// are unchanged. An anchor whose position is no longer mapped is ignored.
    pub fn restore_source_anchor<S>(
        &self,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        anchor: &ScrollSourceAnchor<S>,
        rows: &dyn SourceMapped<S>,
    ) -> ScrollViewOutcome {
        let Some(start) = rows.row_for_source(&anchor.position) else {
            return ScrollViewOutcome::Ignored;
        };
        let old = state.vertical_offset;
        state.vertical_offset = start
            .saturating_add(anchor.row_delta)
            .saturating_sub(anchor.viewport_row)
            .min(Self::max_vertical_offset(layout));
        outcome(old, state.vertical_offset)
    }

    /// Route one event to the innermost viewport first, handing an unconsumed
    /// edge event to the enclosing viewport.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_nested_event(
        inner: &Self,
        inner_area: Rect,
        inner_layout: &LayoutNode,
        inner_state: &mut ScrollViewState,
        outer: &Self,
        outer_area: Rect,
        outer_layout: &LayoutNode,
        outer_state: &mut ScrollViewState,
        event: &Event,
    ) -> NestedScrollOutcome {
        let inner_outcome = inner.handle_event(inner_area, inner_layout, inner_state, event);
        if inner_outcome != ScrollViewOutcome::Ignored {
            return NestedScrollOutcome::Inner(inner_outcome);
        }
        let outer_outcome = outer.handle_event(outer_area, outer_layout, outer_state, event);
        if outer_outcome == ScrollViewOutcome::Ignored {
            NestedScrollOutcome::Ignored
        } else {
            NestedScrollOutcome::Outer(outer_outcome)
        }
    }

    /// Handle one event, returning whether this viewport consumed it.
    ///
    /// A wheel event at a vertical edge is intentionally ignored so an
    /// enclosing scroll view can consume it deterministically.
    pub fn handle_event(
        &self,
        area: Rect,
        layout: &LayoutNode,
        state: &mut ScrollViewState,
        event: &Event,
    ) -> ScrollViewOutcome {
        if state.interaction.disabled {
            return ScrollViewOutcome::Ignored;
        }
        let maximum = Self::max_vertical_offset(layout);
        let old_vertical = state.vertical_offset;
        let old_horizontal = state.horizontal_offset;
        match event {
            Event::Key(stroke) if self.policy.keyboard && state.interaction.focused => {
                if !Self::handle_key(*stroke, layout.size.height, maximum, state) {
                    return ScrollViewOutcome::Ignored;
                }
            }
            Event::Mouse(mouse) if self.policy.mouse_wheel && area.contains(mouse.position) => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        state.vertical_offset =
                            state.vertical_offset.saturating_sub(self.policy.wheel_rows);
                        state.follow_bottom = false;
                    }
                    MouseEventKind::ScrollDown => {
                        state.vertical_offset = state
                            .vertical_offset
                            .saturating_add(self.policy.wheel_rows)
                            .min(maximum);
                        state.follow_bottom = state.vertical_offset == maximum;
                    }
                    MouseEventKind::ScrollLeft => {
                        state.horizontal_offset = state.horizontal_offset.saturating_sub(1);
                    }
                    MouseEventKind::ScrollRight => {
                        state.horizontal_offset = state
                            .horizontal_offset
                            .saturating_add(1)
                            .min(Self::max_horizontal_offset(layout));
                    }
                    _ => return ScrollViewOutcome::Ignored,
                }
            }
            _ => return ScrollViewOutcome::Ignored,
        }
        self.reconcile(layout, state);
        if state.vertical_offset == old_vertical {
            horizontal_outcome(old_horizontal, state.horizontal_offset)
        } else {
            outcome(old_vertical, state.vertical_offset)
        }
    }

    fn handle_key(
        stroke: KeyStroke,
        viewport_height: u64,
        maximum: u64,
        state: &mut ScrollViewState,
    ) -> bool {
        match stroke.key {
            KeyCode::Left => {
                state.horizontal_offset = state.horizontal_offset.saturating_sub(1);
            }
            KeyCode::Right => {
                state.horizontal_offset = state.horizontal_offset.saturating_add(1);
            }
            KeyCode::Up => {
                state.vertical_offset = state.vertical_offset.saturating_sub(1);
                state.follow_bottom = false;
            }
            KeyCode::Down => {
                state.vertical_offset = state.vertical_offset.saturating_add(1).min(maximum);
                state.follow_bottom = state.vertical_offset == maximum;
            }
            KeyCode::PageUp => {
                state.vertical_offset = state.vertical_offset.saturating_sub(viewport_height);
                state.follow_bottom = false;
            }
            KeyCode::PageDown => {
                state.vertical_offset = state
                    .vertical_offset
                    .saturating_add(viewport_height)
                    .min(maximum);
                state.follow_bottom = state.vertical_offset == maximum;
            }
            KeyCode::Home => {
                state.vertical_offset = 0;
                state.follow_bottom = false;
            }
            KeyCode::End => {
                state.vertical_offset = maximum;
                state.follow_bottom = true;
            }
            _ => return false,
        }
        true
    }
}

impl Default for ScrollView {
    fn default() -> Self {
        Self::new()
    }
}

/// Route one event through a vertical scrollbar on `track` (terminal
/// coordinates) whose thumb geometry is `model`, keeping drag capture in
/// `state`. Shared by every integrated vertical scrollbar so capture, track
/// clicks, and thumb dragging behave identically.
pub(crate) fn route_vertical_track(
    policy: ScrollbarPolicy,
    track: Rect,
    mut model: ScrollbarState,
    state: &mut ScrollViewState,
    event: &Event,
) -> ScrollbarOutcome {
    model.dragging = state.dragging == Some(ScrollbarOrientation::Vertical);
    let result = Scrollbar::new()
        .policy(policy)
        .handle_event(track, &mut model, event);
    state.dragging = model.dragging.then_some(ScrollbarOrientation::Vertical);
    result
}

/// Signed rows requested by one selection edge-autoscroll request: its
/// intensity (at least one) toward its direction, on its own axis.
pub(crate) fn selection_auto_scroll_delta(request: &SelectionAutoScrollRequest) -> i64 {
    let amount = i64::from(request.intensity.max(1));
    match request.direction {
        SelectionScrollDirection::Backward => -amount,
        SelectionScrollDirection::Forward => amount,
    }
}

fn content_height(layout: &LayoutNode) -> u64 {
    layout
        .children
        .first()
        .map_or(0, |child| child.node.size.height)
}

fn content_width(layout: &LayoutNode) -> u64 {
    layout
        .children
        .first()
        .map_or(0, |child| child.node.size.width)
}

fn signed_difference(value: u64, base: u64) -> i64 {
    if value >= base {
        i64::try_from(value - base).unwrap_or(i64::MAX)
    } else {
        -i64::try_from(base - value).unwrap_or(i64::MAX)
    }
}

fn offset_for_viewport_row(row: u64, viewport_row: i64) -> u64 {
    if viewport_row >= 0 {
        row.saturating_sub(u64::try_from(viewport_row).unwrap_or(u64::MAX))
    } else {
        row.saturating_add(viewport_row.unsigned_abs())
    }
}

const fn outcome(old: u64, current: u64) -> ScrollViewOutcome {
    if old == current {
        ScrollViewOutcome::Ignored
    } else {
        ScrollViewOutcome::Scrolled {
            vertical_offset: current,
        }
    }
}

const fn horizontal_outcome(old: u64, current: u64) -> ScrollViewOutcome {
    if old == current {
        ScrollViewOutcome::Ignored
    } else {
        ScrollViewOutcome::HorizontalScrolled {
            horizontal_offset: current,
        }
    }
}

/// Resolve row-range visibility before the caller clamps to its content extent.
/// Both subtree and keyed-list scrolling use this exact movement policy.
pub(crate) const fn reveal_offset(offset: u64, viewport: u64, start: u64, height: u64) -> u64 {
    let end = start.saturating_add(height);
    if start < offset {
        start
    } else if end > offset.saturating_add(viewport) {
        end.saturating_sub(viewport)
    } else {
        offset
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn item_viewport_admits_measured_ranges_and_preserves_oversized_anchor() {
        use super::ItemViewportPolicy;
        let mut index = bmux_tui::measured_list::MeasuredListIndex::new(2);
        index.sync([(10, 0), (20, 0), (30, 0)], 1, 0, |_| 70_000);
        let mut policy = ItemViewportPolicy {
            extent: 140_007,
            maximum_items: 3,
            extend_before: true,
            prefer_before: true,
        };
        assert_eq!(
            ScrollView::item_viewport(&index, &20, policy, |_| 5),
            Some(0..2)
        );
        policy.prefer_before = false;
        assert_eq!(
            ScrollView::item_viewport(&index, &20, policy, |_| 5),
            Some(1..3)
        );
        policy.extent = 1;
        assert_eq!(
            ScrollView::item_viewport(&index, &20, policy, |_| 5),
            Some(1..2)
        );
        assert_eq!(ScrollView::item_viewport(&index, &99, policy, |_| 0), None);
        policy.extent = u64::MAX;
        policy.extend_before = false;
        assert_eq!(
            ScrollView::item_viewport(&index, &20, policy, |_| 0),
            Some(1..3)
        );
    }
    #[test]
    fn item_anchor_steps_use_keys_and_actual_visible_edges() {
        let mut index = bmux_tui::measured_list::MeasuredListIndex::new(2);
        index.sync([(10, 0), (20, 0), (30, 0), (40, 0)], 1, 0, |_| 70_000);
        assert_eq!(
            ScrollView::step_item_anchor(&index, &10, &20, true),
            Some(20)
        );
        assert_eq!(
            ScrollView::step_item_anchor(&index, &20, &30, false),
            Some(10)
        );
        assert_eq!(ScrollView::step_item_anchor(&index, &10, &20, false), None);
        assert_eq!(ScrollView::step_item_anchor(&index, &20, &40, true), None);
        assert_eq!(ScrollView::step_item_anchor(&index, &30, &20, true), None);
        assert_eq!(ScrollView::step_item_anchor(&index, &99, &30, true), None);
        index.sync([(30, 0), (10, 0), (40, 0)], 1, 0, |_| 70_000);
        assert_eq!(
            ScrollView::step_item_anchor(&index, &30, &10, true),
            Some(10)
        );
        assert_eq!(ScrollView::step_item_anchor(&index, &20, &40, false), None);
    }
    #[test]
    fn shared_reveal_offset_handles_edges_and_saturation() {
        for (offset, viewport, start, height, expected) in [
            (5, 4, 2, 1, 2),
            (5, 4, 6, 2, 5),
            (5, 4, 9, 2, 7),
            (5, 0, 8, 1, 9),
            (0, 4, 0, 10, 6),
            (u64::MAX - 2, 8, u64::MAX - 1, 10, u64::MAX - 2),
            (0, 1, u64::MAX, 10, u64::MAX - 1),
        ] {
            assert_eq!(
                super::reveal_offset(offset, viewport, start, height),
                expected
            );
        }
    }
    use super::{
        NestedScrollOutcome, ScrollExtent, ScrollSourceAnchor, ScrollView, ScrollViewComponent,
        ScrollViewOutcome, ScrollViewPolicy, ScrollViewState, logical_offset_from_scrollbar,
        scrollbar_state,
    };
    use crate::scrollbar_layout::ScrollbarAxisLayoutMode;
    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{
        ChildLayout, Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
    };
    use bmux_tui::composition::TextBlock;
    use bmux_tui::event::{Event, EventOutcome, MouseEvent, MouseEventKind};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect, Size};
    use bmux_tui::hit::HitRole;
    use bmux_tui::paint::PaintCx;
    use bmux_tui::selection::{
        SelectionAutoScrollRequest, SelectionScopeId, SelectionScrollAxis, SelectionScrollDirection,
    };
    use bmux_tui::source_map::SourceMapped;

    struct EventProbe;

    impl Component for EventProbe {
        fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
            LayoutNode::leaf(
                LayoutId::new("probe"),
                constraints.constrain(LogicalSize::new(6, 3)),
            )
        }

        fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}

        fn event(&self, event: &Event, _layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
            let Event::Mouse(mouse) = event else {
                return EventOutcome::Ignored;
            };
            let visible = cx.find_visible_rect(&LayoutId::new("probe"));
            if visible.is_some_and(|area| area.contains(mouse.position)) {
                EventOutcome::Handled
            } else {
                EventOutcome::Ignored
            }
        }
    }

    #[test]
    fn horizontal_reveal_preserves_vertical_state_and_bottom_follow() {
        let layout = LayoutNode::with_children(
            "viewport".into(),
            LogicalSize::new(5, 2),
            vec![ChildLayout::new(
                0,
                0,
                LayoutNode::leaf("content".into(), LogicalSize::new(20, 100)),
            )],
        );
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(98);
        state.set_follow_bottom(true);
        for (start, width, expected) in [(10, 2, 7), (8, 1, 7), (1, 1, 1), (u64::MAX, 5, 15)] {
            ScrollView::ensure_horizontal_visible(&layout, &mut state, start, width);
            assert_eq!(state.horizontal_offset(), expected);
            assert_eq!(state.vertical_offset(), 98);
            assert!(state.follows_bottom());
        }
    }

    #[test]
    fn horizontal_navigation_and_visibility_share_canonical_offset() {
        let child = LayoutNode::leaf("content".into(), LogicalSize::new(20, 1));
        let layout = LayoutNode::with_children(
            "viewport".into(),
            LogicalSize::new(5, 1),
            vec![ChildLayout::new(0, 0, child)],
        );
        let mut state = ScrollViewState::new();

        assert_eq!(
            ScrollView::scroll_horizontal_by(&layout, &mut state, 3),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 3
            }
        );
        assert_eq!(
            ScrollView::ensure_horizontal_visible(&layout, &mut state, 10, 2),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 7
            }
        );
        assert_eq!(
            ScrollView::ensure_horizontal_visible(&layout, &mut state, 2, 1),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 2
            }
        );
        assert_eq!(
            ScrollView::scroll_horizontal_by(&layout, &mut state, i64::MAX),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 15
            }
        );
        assert_eq!(state.horizontal_offset(), 15);
    }

    #[test]
    fn component_revision_tracks_child_layout_and_paint_independently() {
        let initial = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            ScrollViewState::new(),
            TextBlock::new("abcdef"),
        )
        .content_width(6)
        .revision();
        let styled = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            ScrollViewState::new(),
            TextBlock::new("abcdef")
                .style(bmux_tui::style::Style::new().add_modifier(bmux_tui::style::Modifier::BOLD)),
        )
        .content_width(6)
        .revision();
        assert_eq!(initial.layout, styled.layout);
        assert_ne!(initial.paint, styled.paint);

        let changed_text = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            ScrollViewState::new(),
            TextBlock::new("abcdefgh"),
        )
        .content_width(6)
        .revision();
        assert_ne!(initial.layout, changed_text.layout);
    }

    #[test]
    fn component_revision_partitions_geometry_offsets_and_child_paint() {
        let initial = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            ScrollViewState::new(),
            TextBlock::new("abcdef"),
        )
        .content_width(6)
        .revision();

        let mut scrolled = ScrollViewState::new();
        scrolled.set_horizontal_offset(2);
        let offset = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            scrolled,
            TextBlock::new("abcdef"),
        )
        .content_width(6)
        .revision();
        assert_eq!(initial.layout, offset.layout);
        assert_ne!(initial.paint, offset.paint);

        let wider = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            ScrollViewState::new(),
            TextBlock::new("abcdef"),
        )
        .content_width(8)
        .revision();
        assert_ne!(initial.layout, wider.layout);
    }

    #[test]
    fn arbitrary_component_subtree_scrolls_horizontally() {
        let mut state = ScrollViewState::new();
        state.set_horizontal_offset(2);
        let component = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 1),
            state,
            TextBlock::new("abcdef"),
        )
        .content_width(6);
        let mut layout_cx = LayoutCx::new();
        let layout = component.layout(Constraints::tight(Size::new(4, 1)), &mut layout_cx);
        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);

        component.paint(&layout, &mut PaintCx::new(&mut frame));

        let rendered = (0..4)
            .map(|x| {
                frame
                    .buffer()
                    .get(Point::new(x, 0))
                    .unwrap()
                    .symbol
                    .as_str()
            })
            .collect::<String>();
        assert_eq!(rendered, "cdef");
        assert_eq!(layout.children[0].node.size.width, 6);
    }

    #[test]
    fn nested_scroll_identity_respects_both_offsets_and_outer_clip() {
        struct Target;
        impl Component for Target {
            fn layout(&self, _constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
                LayoutNode::with_children(
                    "content".into(),
                    LogicalSize::new(12, 12),
                    vec![ChildLayout::new(
                        5,
                        5,
                        LayoutNode::leaf("target".into(), LogicalSize::new(3, 3)),
                    )],
                )
            }
            fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}
            fn event(
                &self,
                event: &Event,
                _layout: &LayoutNode,
                cx: &mut EventCx<'_>,
            ) -> EventOutcome {
                let expected = if matches!(event, Event::Mouse(mouse) if mouse.position.x >= 10) {
                    Rect::new(11, 21, 2, 2)
                } else {
                    Rect::new(1, 1, 2, 2)
                };
                assert_eq!(
                    cx.find_visible_rect(&LayoutId::new("target")),
                    Some(expected)
                );
                EventOutcome::Handled
            }
        }
        let mut inner_state = ScrollViewState::new();
        inner_state.set_horizontal_offset(3);
        inner_state.set_vertical_offset(3);
        let inner = ScrollViewComponent::new("inner", LogicalSize::new(6, 6), inner_state, Target)
            .content_width(12);
        let mut outer_state = ScrollViewState::new();
        outer_state.set_horizontal_offset(1);
        outer_state.set_vertical_offset(1);
        let outer = ScrollViewComponent::new("outer", LogicalSize::new(3, 3), outer_state, inner)
            .content_width(6);
        let layout = outer.layout(Constraints::tight(Size::new(3, 3)), &mut LayoutCx::new());
        for (point, expected) in [
            (Point::new(1, 1), EventOutcome::Handled),
            (Point::new(3, 1), EventOutcome::Ignored),
        ] {
            let event = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                point,
            ));
            assert_eq!(
                outer.event(
                    &event,
                    &layout,
                    &mut EventCx::with_clip(&layout, Rect::new(0, 0, 3, 3))
                ),
                expected
            );
        }
        let mut translated_cx = EventCx::with_clip(&layout, Rect::new(10, 20, 4, 4));
        let translated_event = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            Point::new(10, 20),
        ));
        // An off-viewport pointer must be rejected before reaching Target,
        // even when the parent has both a logical origin and a translation.
        let ignored = translated_cx.with_transform(10, 20, 10, 20, Rect::new(10, 20, 4, 4), |cx| {
            let outside = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                Point::new(13, 20),
            ));
            outer.event(&outside, &layout, cx)
        });
        let handled = translated_cx.with_transform(10, 20, 10, 20, Rect::new(10, 20, 4, 4), |cx| {
            outer.event(&translated_event, &layout, cx)
        });
        assert_eq!(handled, EventOutcome::Handled);
        assert_eq!(ignored, EventOutcome::Ignored);
        assert_eq!(translated_cx.clip(), Some(Rect::new(10, 20, 4, 4)));
        assert_eq!(
            outer.event(&translated_event, &layout, &mut translated_cx),
            EventOutcome::Ignored
        );
    }

    #[test]
    fn scrolled_descendant_identity_is_translated_once() {
        struct Target;
        impl Component for Target {
            fn layout(&self, _constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
                LayoutNode::with_children(
                    "content".into(),
                    LogicalSize::new(10, 10),
                    vec![ChildLayout::new(
                        5,
                        5,
                        LayoutNode::leaf("target".into(), LogicalSize::new(2, 2)),
                    )],
                )
            }
            fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}
            fn event(
                &self,
                _event: &Event,
                _layout: &LayoutNode,
                cx: &mut EventCx<'_>,
            ) -> EventOutcome {
                assert_eq!(
                    cx.find_visible_rect(&LayoutId::new("target")),
                    Some(Rect::new(1, 1, 2, 2))
                );
                EventOutcome::Handled
            }
        }
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(4);
        state.set_horizontal_offset(4);
        let component = ScrollViewComponent::new("scroll", LogicalSize::new(4, 4), state, Target)
            .content_width(10);
        let layout = component.layout(Constraints::tight(Size::new(4, 4)), &mut LayoutCx::new());
        let event = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            Point::new(1, 1),
        ));
        assert_eq!(
            component.event(
                &event,
                &layout,
                &mut EventCx::with_clip(&layout, Rect::new(0, 0, 4, 4))
            ),
            EventOutcome::Handled
        );
    }

    #[test]
    fn retained_follow_handles_resize_shrink_and_explicit_navigation() {
        let mut state = ScrollViewState::new();
        state.set_follow_bottom(true);
        let retained = std::cell::Cell::new(state);
        for (text, height, reveal, expected_offset, expected_follow, expected_first) in [
            ("a\nb\nc\nd", 2, false, 2, true, "c"),
            ("a\nb\nc\nd", 3, false, 1, true, "b"),
            ("a", 3, false, 0, true, "a"),
            ("a\nb\nc\nd", 2, false, 2, true, "c"),
            ("a\nb\nc\nd", 2, true, 0, false, "a"),
            ("a\nb\nc\nd\ne", 2, false, 0, false, "a"),
        ] {
            let component = ScrollViewComponent::new(
                "scroll",
                LogicalSize::new(1, u64::from(height)),
                retained.get(),
                TextBlock::new(text),
            )
            .retain_state(&retained);
            let layout = component.layout(
                Constraints::tight(Size::new(1, height)),
                &mut LayoutCx::new(),
            );
            let component = if reveal {
                component.reveal(layout.children[0].node.id.clone())
            } else {
                component
            };
            let mut buffer = Buffer::empty(Rect::new(0, 0, 1, height));
            let mut frame = Frame::new(&mut buffer);
            component.paint(&layout, &mut PaintCx::new(&mut frame));
            assert_eq!(
                frame
                    .buffer()
                    .get(Point::new(0, 0))
                    .unwrap()
                    .symbol
                    .as_str(),
                expected_first
            );
            assert_eq!(retained.get().vertical_offset(), expected_offset);
            assert_eq!(retained.get().follows_bottom(), expected_follow);
        }
    }

    #[test]
    fn missing_declarative_reveal_preserves_bottom_follow() {
        for end in [false, true] {
            let mut state = ScrollViewState::new();
            state.set_follow_bottom(true);
            let retained = std::cell::Cell::new(state);
            let component = ScrollViewComponent::new(
                "scroll",
                LogicalSize::new(1, 2),
                state,
                TextBlock::new("a\nb\nc"),
            )
            .retain_state(&retained);
            let component = if end {
                component.reveal_end("missing")
            } else {
                component.reveal("missing")
            };
            let layout =
                component.layout(Constraints::tight(Size::new(1, 2)), &mut LayoutCx::new());
            let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 2));
            let mut frame = Frame::new(&mut buffer);
            component.paint(&layout, &mut PaintCx::new(&mut frame));
            assert_eq!(
                frame
                    .buffer()
                    .get(Point::new(0, 0))
                    .unwrap()
                    .symbol
                    .as_str(),
                "b"
            );
            assert_eq!(retained.get().vertical_offset(), 1);
            assert!(retained.get().follows_bottom());
        }
    }

    #[test]
    fn component_preserves_bottom_follow_across_appends() {
        for follow in [false, true] {
            let mut state = ScrollViewState::new();
            state.set_follow_bottom(follow);
            let retained = std::cell::Cell::new(state);
            for (text, expected_bottom) in [("a\nb\nc", "b"), ("a\nb\nc\nd", "c")] {
                let component = ScrollViewComponent::new(
                    "scroll",
                    LogicalSize::new(1, 2),
                    state,
                    TextBlock::new(text),
                )
                .retain_state(&retained);
                let layout =
                    component.layout(Constraints::tight(Size::new(1, 2)), &mut LayoutCx::new());
                let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 2));
                let mut frame = Frame::new(&mut buffer);
                component.paint(&layout, &mut PaintCx::new(&mut frame));
                assert_eq!(
                    frame
                        .buffer()
                        .get(Point::new(0, 0))
                        .unwrap()
                        .symbol
                        .as_str(),
                    if follow { expected_bottom } else { "a" }
                );
                assert_eq!(retained.get().follows_bottom(), follow);
            }
        }
        let mut state = ScrollViewState::new();
        let initial = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(1, 2),
            state,
            TextBlock::new("a\nb\nc"),
        )
        .revision();
        state.set_follow_bottom(true);
        let following = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(1, 2),
            state,
            TextBlock::new("a\nb\nc"),
        )
        .revision();
        assert_eq!(initial.layout, following.layout);
        assert_ne!(initial.paint, following.paint);
    }

    #[test]
    fn declarative_reveal_clamps_overflowing_descendants_on_both_axes() {
        let layout = ScrollViewComponent::viewport_layout(
            "viewport".into(),
            LogicalSize::new(4, 4),
            LayoutNode::with_children(
                "content".into(),
                LogicalSize::new(12, 12),
                vec![ChildLayout::new(
                    10,
                    10,
                    LayoutNode::leaf("target".into(), LogicalSize::new(8, 8)),
                )],
            ),
        );
        for end in [false, true] {
            let component = ScrollViewComponent::new(
                "viewport",
                LogicalSize::new(4, 4),
                ScrollViewState::new(),
                TextBlock::new(""),
            );
            let component = if end {
                component.reveal_end("target")
            } else {
                component.reveal("target")
            };
            let resolved = component.effective_state(&layout);
            assert_eq!(resolved.horizontal_offset(), 8);
            assert_eq!(resolved.vertical_offset(), 8);
        }
    }

    #[test]
    fn declarative_reveal_projects_horizontal_paint_and_events() {
        struct Content;
        impl Component for Content {
            fn layout(&self, _constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
                LayoutNode::with_children(
                    "content".into(),
                    LogicalSize::new(12, 1),
                    vec![ChildLayout::new(
                        6,
                        0,
                        LayoutNode::leaf("target".into(), LogicalSize::new(6, 1)),
                    )],
                )
            }
            fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
                let text = TextBlock::new("abcdefghijkl");
                let layout = text.layout(Constraints::for_width(12), &mut LayoutCx::new());
                text.paint(&layout, cx);
            }
            fn event(
                &self,
                _event: &Event,
                _layout: &LayoutNode,
                cx: &mut EventCx<'_>,
            ) -> EventOutcome {
                assert_eq!(cx.clip(), Some(Rect::new(0, 0, 4, 1)));
                EventOutcome::Handled
            }
        }
        for (end, expected, offset) in [(false, "ghij", 6), (true, "ijkl", 8)] {
            let retained = std::cell::Cell::new(ScrollViewState::new());
            let component =
                ScrollViewComponent::new("scroll", LogicalSize::new(4, 1), retained.get(), Content)
                    .content_width(12)
                    .retain_state(&retained);
            let component = if end {
                component.reveal_end("target")
            } else {
                component.reveal("target")
            };
            let layout =
                component.layout(Constraints::tight(Size::new(4, 1)), &mut LayoutCx::new());
            let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
            let mut frame = Frame::new(&mut buffer);
            component.paint(&layout, &mut PaintCx::new(&mut frame));
            let rendered = (0..4)
                .map(|x| {
                    frame
                        .buffer()
                        .get(Point::new(x, 0))
                        .unwrap()
                        .symbol
                        .as_str()
                })
                .collect::<String>();
            assert_eq!(rendered, expected);
            assert_eq!(retained.get().horizontal_offset(), offset);
            let event = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                Point::new(0, 0),
            ));
            assert_eq!(
                component.event(
                    &event,
                    &layout,
                    &mut EventCx::with_clip(&layout, Rect::new(0, 0, 4, 1))
                ),
                EventOutcome::Handled
            );
        }
    }

    #[test]
    fn stale_horizontal_offset_is_clamped_for_paint_and_retention() {
        for (text, width, expected, offset) in [("abcdef", 6, "cdef", 2), ("abc", 3, "abc ", 0)] {
            let mut state = ScrollViewState::new();
            state.set_horizontal_offset(u64::MAX);
            let retained = std::cell::Cell::new(state);
            let component = ScrollViewComponent::new(
                "scroll",
                LogicalSize::new(4, 1),
                state,
                TextBlock::new(text),
            )
            .content_width(width)
            .retain_state(&retained);
            let layout =
                component.layout(Constraints::tight(Size::new(4, 1)), &mut LayoutCx::new());
            let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
            let mut frame = Frame::new(&mut buffer);
            component.paint(&layout, &mut PaintCx::new(&mut frame));
            let rendered = (0..4)
                .map(|x| {
                    frame
                        .buffer()
                        .get(Point::new(x, 0))
                        .unwrap()
                        .symbol
                        .as_str()
                })
                .collect::<String>();
            assert_eq!(rendered, expected);
            assert_eq!(retained.get().horizontal_offset(), offset);
        }
    }

    #[test]
    fn scroll_content_events_are_bounded_by_child_and_parent() {
        struct ClipHandler;
        impl Component for ClipHandler {
            fn layout(&self, _constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
                LayoutNode::leaf("handler".into(), LogicalSize::new(2, 1))
            }
            fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}
            fn event(
                &self,
                _event: &Event,
                _layout: &LayoutNode,
                cx: &mut EventCx<'_>,
            ) -> EventOutcome {
                assert_eq!(cx.clip(), Some(Rect::new(0, 0, 2, 1)));
                EventOutcome::Handled
            }
        }
        let mut state = ScrollViewState::new();
        state.set_horizontal_offset(u64::MAX);
        let component =
            ScrollViewComponent::new("scroll", LogicalSize::new(4, 3), state, ClipHandler)
                .content_width(2);
        let layout = component.layout(Constraints::tight(Size::new(4, 3)), &mut LayoutCx::new());
        let mut cx = EventCx::with_clip(&layout, Rect::new(0, 0, 4, 3));
        for (x, y, expected) in [
            (1, 0, EventOutcome::Handled),
            (2, 0, EventOutcome::Ignored),
            (0, 1, EventOutcome::Ignored),
        ] {
            let event = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                Point::new(x, y),
            ));
            assert_eq!(component.event(&event, &layout, &mut cx), expected);
        }
        let mut cx = EventCx::with_clip(&layout, Rect::new(0, 1, 4, 2));
        assert_eq!(
            component.event(&Event::Paste("input".into()), &layout, &mut cx),
            EventOutcome::Ignored
        );
    }

    #[test]
    fn scroll_content_paint_is_bounded_by_resolved_child_size() {
        struct Fill;
        impl Component for Fill {
            fn layout(&self, _constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
                LayoutNode::leaf("fill".into(), LogicalSize::new(2, 1))
            }
            fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
                cx.fill(cx.area(), "x", bmux_tui::style::Style::default());
            }
        }
        let component = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(4, 3),
            ScrollViewState::new(),
            Fill,
        )
        .content_width(2);
        let layout = component.layout(Constraints::tight(Size::new(4, 3)), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 3));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("xx  "));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("    "));
        assert_eq!(frame.buffer().row_symbols(2).as_deref(), Some("    "));
    }

    #[test]
    fn tall_scroll_view_paints_inside_deep_parent_viewport() {
        let text = bmux_tui::text::Text::from_lines(
            (0..70_003)
                .map(|row| bmux_tui::text::Line::raw(format!("{row:05}")))
                .collect::<Vec<_>>(),
        );
        let component = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(5, 70_003),
            ScrollViewState::new(),
            TextBlock::new(text),
        );
        let layout = component.layout(Constraints::for_width(5), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 3));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(
            0,
            -70_000,
            bmux_tui::paint::LocalRect::new(0, 70_000, 5, 3),
            |cx| component.paint(&layout, cx),
        );
        for row in 0..3 {
            assert_eq!(
                frame.buffer().row_symbols(row),
                Some(format!("{}", 70_000 + u64::from(row)))
            );
        }
    }

    #[test]
    fn translated_scroll_view_events_use_terminal_space_clip() {
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(1);
        let component =
            ScrollViewComponent::new("scroll", LogicalSize::new(6, 2), state, EventProbe);
        let layout = component.layout(Constraints::tight(Size::new(6, 2)), &mut LayoutCx::new());
        let root = LayoutNode::with_children(
            "root".into(),
            LogicalSize::new(20, 20),
            vec![ChildLayout::new(4, 8, layout)],
        );
        let child = &root.children[0];
        let mut cx = EventCx::with_clip(&root, Rect::new(0, 0, 20, 20));
        for (x, y, expected) in [
            (5, 8, EventOutcome::Handled),
            (5, 9, EventOutcome::Handled),
            (5, 10, EventOutcome::Ignored),
            (3, 8, EventOutcome::Ignored),
            (1, 1, EventOutcome::Ignored),
        ] {
            let event = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                Point::new(x, y),
            ));
            assert_eq!(
                cx.with_child(child, |cx| component.event(&event, &child.node, cx)),
                expected
            );
        }
    }

    #[test]
    fn arbitrary_component_subtree_events_share_partial_visibility_clip() {
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(1);
        let component =
            ScrollViewComponent::new("scroll", LogicalSize::new(6, 2), state, EventProbe);
        let mut layout_cx = LayoutCx::new();
        let layout = component.layout(Constraints::tight(Size::new(6, 2)), &mut layout_cx);
        let mut event_cx = EventCx::with_clip(&layout, Rect::new(0, 0, 6, 2));

        let inside = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            Point::new(1, 1),
        ));
        let outside = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            Point::new(1, 2),
        ));

        assert_eq!(
            component.event(&inside, &layout, &mut event_cx),
            EventOutcome::Handled
        );
        assert_eq!(
            component.event(&outside, &layout, &mut event_cx),
            EventOutcome::Ignored
        );
    }

    #[test]
    fn arbitrary_component_subtree_paints_through_translation_and_clip() {
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(1);
        let component = ScrollViewComponent::new(
            "scroll",
            LogicalSize::new(6, 2),
            state,
            TextBlock::new("first\nsecond\nthird"),
        );
        let mut layout_cx = LayoutCx::new();
        let layout = component.layout(Constraints::tight(Size::new(6, 2)), &mut layout_cx);
        let area = Rect::new(0, 0, 6, 2);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);

        component.paint(&layout, &mut PaintCx::new(&mut frame));

        assert_eq!(frame.buffer().get(Point::new(0, 0)).unwrap().symbol, "s");
        assert_eq!(frame.buffer().get(Point::new(0, 1)).unwrap().symbol, "t");
        assert_eq!(layout.children.len(), 1);
        assert_eq!(layout.children[0].node.size.height, 3);
    }

    #[test]
    fn extent_scrolls_within_its_content() {
        let content = LayoutNode::leaf(LayoutId::new("content"), LogicalSize::new(10, 30));
        let viewport = LayoutNode::with_children(
            LayoutId::new("viewport"),
            LogicalSize::new(10, 10),
            vec![ChildLayout::new(0, 0, content)],
        );
        let extent = ScrollExtent::of(&viewport);
        assert_eq!(
            extent,
            ScrollExtent {
                content: 30,
                viewport: 10
            }
        );
        assert!(extent.overflows());
        let mut state = ScrollViewState::new();
        assert_eq!(extent.scroll_by(&mut state, -3), ScrollViewOutcome::Ignored);
        assert_eq!(
            extent.scroll_by(&mut state, 50),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 20
            }
        );
        assert!(state.follows_bottom());
        assert_eq!(
            extent.scroll_by(&mut state, -5),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 15
            }
        );
        assert!(
            !ScrollExtent {
                content: 4,
                viewport: 10
            }
            .overflows()
        );
    }

    #[test]
    fn filling_views_take_the_constraints_and_measure_content_at_their_width() {
        use bmux_tui::component::LayoutCx;
        use bmux_tui::composition::TextBlock;

        let view = ScrollViewComponent::new(
            "fill",
            LogicalSize::new(0, 0),
            ScrollViewState::new(),
            TextBlock::new("aaaa bbbb cccc"),
        )
        .fill();
        // Bounded: the viewport fills the area; the content wraps to its width.
        let layout = view.layout(Constraints::new(4, 4, 2, Some(2)), &mut LayoutCx::new());
        assert_eq!(layout.size, LogicalSize::new(4, 2));
        assert_eq!(layout.children[0].node.size.height, 3);
        assert_eq!(ScrollExtent::of(&layout).max_offset(), 1);
        // Unbounded height: as tall as the content.
        let layout = view.layout(Constraints::for_width(9), &mut LayoutCx::new());
        assert_eq!(layout.size, LogicalSize::new(9, 2));
    }

    #[test]
    fn reconcile_clamps_both_logical_axes_without_terminal_saturation() {
        let content = LayoutNode::leaf(
            LayoutId::new("content"),
            LogicalSize::new(u16::MAX.into(), 100_000),
        );
        let layout = LayoutNode::with_children(
            LayoutId::new("scroll"),
            LogicalSize::new(80, 24),
            vec![ChildLayout::new(0, 0, content)],
        );
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(u64::MAX);
        state.set_horizontal_offset(u64::MAX);

        ScrollView::new().reconcile(&layout, &mut state);

        assert_eq!(state.vertical_offset(), 99_976);
        assert_eq!(state.horizontal_offset(), u64::from(u16::MAX) - 80);
    }

    #[test]
    fn huge_logical_extent_round_trips_through_terminal_scrollbar_scale() {
        let total = u64::MAX / 4;
        let viewport = 37u64;
        let maximum = total - viewport;
        for offset in [0, maximum / 4, maximum / 2, maximum * 3 / 4, maximum] {
            let bar = scrollbar_state(total, viewport, offset);
            assert_eq!(bar.content_len, u16::MAX);
            assert!(bar.viewport_len >= 1);
            assert!(bar.offset <= bar.max_offset());
            let restored = logical_offset_from_scrollbar(
                u64::from(bar.offset),
                u64::from(bar.max_offset()),
                maximum,
            );
            let tolerance = maximum / u64::from(bar.max_offset().max(1)) + 1;
            assert!(restored.abs_diff(offset) <= tolerance);
        }
    }

    fn layout(content_height: u64, viewport_height: u64) -> LayoutNode {
        LayoutNode::with_children(
            LayoutId::new("viewport"),
            LogicalSize::new(10, viewport_height),
            vec![ChildLayout::new(
                0,
                0,
                LayoutNode::leaf(
                    LayoutId::new("content"),
                    LogicalSize::new(10, content_height),
                ),
            )],
        )
    }

    #[test]
    fn nested_keyboard_routing_respects_focus_and_edge_handoff() {
        let inner = ScrollView::new();
        let outer = ScrollView::new();
        let inner_layout = layout(20, 5);
        let outer_layout = layout(40, 10);
        let area = Rect::new(0, 0, 10, 10);
        let event = Event::Key(KeyStroke::simple(KeyCode::PageDown));
        let mut inner_state = ScrollViewState::new();
        let mut outer_state = ScrollViewState::new();
        inner_state.interaction.focused = true;
        outer_state.interaction.focused = true;

        assert_eq!(
            ScrollView::handle_nested_event(
                &inner,
                area,
                &inner_layout,
                &mut inner_state,
                &outer,
                area,
                &outer_layout,
                &mut outer_state,
                &event,
            ),
            NestedScrollOutcome::Inner(ScrollViewOutcome::Scrolled { vertical_offset: 5 })
        );
        assert_eq!(outer_state.vertical_offset(), 0);

        inner_state.set_vertical_offset(ScrollView::max_vertical_offset(&inner_layout));
        assert_eq!(
            ScrollView::handle_nested_event(
                &inner,
                area,
                &inner_layout,
                &mut inner_state,
                &outer,
                area,
                &outer_layout,
                &mut outer_state,
                &event,
            ),
            NestedScrollOutcome::Outer(ScrollViewOutcome::Scrolled {
                vertical_offset: 10
            })
        );

        inner_state.interaction.focused = false;
        outer_state.interaction.focused = false;
        assert_eq!(
            ScrollView::handle_nested_event(
                &inner,
                area,
                &inner_layout,
                &mut inner_state,
                &outer,
                area,
                &outer_layout,
                &mut outer_state,
                &event,
            ),
            NestedScrollOutcome::Ignored
        );
    }

    #[test]
    fn nested_wheel_routing_hands_off_only_at_inner_edges() {
        let inner = ScrollView::new();
        let outer = ScrollView::new();
        let inner_layout = layout(20, 5);
        let outer_layout = layout(40, 10);
        let inner_area = Rect::new(2, 2, 5, 5);
        let outer_area = Rect::new(0, 0, 10, 10);
        let event = Event::Mouse(MouseEvent::new(
            MouseEventKind::ScrollDown,
            Point::new(3, 3),
        ));
        let mut inner_state = ScrollViewState::new();
        let mut outer_state = ScrollViewState::new();

        assert_eq!(
            ScrollView::handle_nested_event(
                &inner,
                inner_area,
                &inner_layout,
                &mut inner_state,
                &outer,
                outer_area,
                &outer_layout,
                &mut outer_state,
                &event,
            ),
            NestedScrollOutcome::Inner(ScrollViewOutcome::Scrolled { vertical_offset: 3 })
        );
        assert_eq!(outer_state.vertical_offset(), 0);

        inner_state.set_vertical_offset(ScrollView::max_vertical_offset(&inner_layout));
        assert_eq!(
            ScrollView::handle_nested_event(
                &inner,
                inner_area,
                &inner_layout,
                &mut inner_state,
                &outer,
                outer_area,
                &outer_layout,
                &mut outer_state,
                &event,
            ),
            NestedScrollOutcome::Outer(ScrollViewOutcome::Scrolled { vertical_offset: 3 })
        );
    }

    #[test]
    fn explicit_top_bottom_and_layout_operations_share_canonical_offset() {
        let target = LayoutNode::leaf(LayoutId::new("target"), LogicalSize::new(10, 2));
        let content = LayoutNode::with_children(
            LayoutId::new("content"),
            LogicalSize::new(10, 80_000),
            vec![ChildLayout::new(0, 70_000, target)],
        );
        let layout = LayoutNode::with_children(
            LayoutId::new("viewport"),
            LogicalSize::new(10, 5),
            vec![ChildLayout::new(0, 0, content)],
        );
        let view = ScrollView::new();
        let mut state = ScrollViewState::new();

        assert_eq!(
            view.scroll_to_layout(&layout, &mut state, &LayoutId::new("target")),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 70_000
            }
        );
        assert!(!state.follows_bottom());
        assert_eq!(
            view.scroll_to_bottom(&layout, &mut state),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 79_995
            }
        );
        assert!(state.follows_bottom());
        assert_eq!(
            view.scroll_to_top(&mut state),
            ScrollViewOutcome::Scrolled { vertical_offset: 0 }
        );
        assert!(!state.follows_bottom());
        assert_eq!(
            view.scroll_to_layout(&layout, &mut state, &LayoutId::new("missing")),
            ScrollViewOutcome::Ignored
        );
    }

    #[test]
    fn restoring_anchor_at_bottom_preserves_follow_policy_for_later_appends() {
        let view = ScrollView::new();
        let before = layout(20, 5);
        let after = layout(10, 5);
        let appended = layout(30, 5);
        let id = before.children[0].node.id.clone();
        for follow in [false, true] {
            let mut state = ScrollViewState::new();
            state.set_vertical_offset(15);
            state.set_follow_bottom(follow);
            let anchor = ScrollView::capture_anchor(&before, &state, &id).unwrap();
            assert_eq!(
                view.restore_anchor(&after, &mut state, &anchor),
                ScrollViewOutcome::Scrolled { vertical_offset: 5 }
            );
            assert_eq!(state.follows_bottom(), follow);
            view.reconcile(&appended, &mut state);
            assert_eq!(state.vertical_offset(), if follow { 25 } else { 5 });
            assert_eq!(state.follows_bottom(), follow);
        }
    }

    #[test]
    fn explicit_descendant_navigation_stops_following_even_at_bottom() {
        fn tree(height: u64) -> LayoutNode {
            ScrollViewComponent::viewport_layout(
                "viewport".into(),
                LogicalSize::new(10, 5),
                LayoutNode::with_children(
                    "content".into(),
                    LogicalSize::new(10, height),
                    vec![ChildLayout::new(
                        0,
                        15,
                        LayoutNode::leaf("target".into(), LogicalSize::new(10, 1)),
                    )],
                ),
            )
        }
        let view = ScrollView::new();
        let initial = tree(20);
        let appended = tree(30);
        for offset in [0, 15] {
            let mut state = ScrollViewState::new();
            state.set_vertical_offset(offset);
            state.set_follow_bottom(true);
            let before = state;
            assert_eq!(
                view.scroll_to_layout(&initial, &mut state, &LayoutId::new("missing")),
                ScrollViewOutcome::Ignored
            );
            assert_eq!(state, before);
            let _ = view.scroll_to_layout(&initial, &mut state, &LayoutId::new("target"));
            assert_eq!(state.vertical_offset(), 15);
            assert!(!state.follows_bottom());
            view.reconcile(&appended, &mut state);
            assert_eq!(state.vertical_offset(), 15);
        }
    }

    #[test]
    fn stable_anchor_restores_horizontal_position_and_clamps() {
        let anchored = |column| {
            let content = LayoutNode::with_children(
                LayoutId::new("content"),
                LogicalSize::new(100, 1),
                vec![ChildLayout::new(
                    column,
                    0,
                    LayoutNode::leaf(LayoutId::new("target"), LogicalSize::new(5, 1)),
                )],
            );
            LayoutNode::with_children(
                LayoutId::new("viewport"),
                LogicalSize::new(10, 1),
                vec![ChildLayout::new(0, 0, content)],
            )
        };
        let view = ScrollView::new();
        for (offset, relative, expected) in [(17, 3, 47), (23, -3, 53)] {
            let mut state = ScrollViewState::new();
            state.set_horizontal_offset(offset);
            state.set_follow_bottom(true);
            let anchor =
                ScrollView::capture_anchor(&anchored(20), &state, &LayoutId::new("target"))
                    .unwrap();
            assert_eq!(anchor.viewport_column(), relative);
            assert_eq!(
                view.restore_anchor(&anchored(50), &mut state, &anchor),
                ScrollViewOutcome::HorizontalScrolled {
                    horizontal_offset: expected
                }
            );
            assert_eq!(state.horizontal_offset(), expected);
            assert!(state.follows_bottom());
            view.restore_anchor(&anchored(99), &mut state, &anchor);
            assert_eq!(state.horizontal_offset(), 90);
            let unchanged = state;
            assert_eq!(
                view.restore_anchor(&layout(1, 1), &mut state, &anchor),
                ScrollViewOutcome::Ignored
            );
            assert_eq!(state, unchanged);
        }
    }

    #[test]
    fn stable_anchor_restores_relative_row_after_relayout() {
        fn anchored_layout(target_row: u64) -> LayoutNode {
            let target = LayoutNode::leaf(LayoutId::new("target"), LogicalSize::new(10, 2));
            let content = LayoutNode::with_children(
                LayoutId::new("content"),
                LogicalSize::new(10, 100_000),
                vec![ChildLayout::new(0, target_row, target)],
            );
            LayoutNode::with_children(
                LayoutId::new("viewport"),
                LogicalSize::new(10, 10),
                vec![ChildLayout::new(0, 0, content)],
            )
        }

        let view = ScrollView::new();
        let before = anchored_layout(70_000);
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(69_997);
        let anchor = ScrollView::capture_anchor(&before, &state, &LayoutId::new("target")).unwrap();
        assert_eq!(anchor.viewport_row(), 3);

        let after = anchored_layout(75_000);
        assert_eq!(
            view.restore_anchor(&after, &mut state, &anchor),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 74_997
            }
        );
        assert_eq!(state.vertical_offset(), 74_997);

        let missing = layout(100_000, 10);
        assert_eq!(
            view.restore_anchor(&missing, &mut state, &anchor),
            ScrollViewOutcome::Ignored
        );
        assert_eq!(state.vertical_offset(), 74_997);
    }

    #[test]
    fn ensure_layout_visible_uses_unsaturated_authoritative_geometry() {
        let target = LayoutNode::leaf(LayoutId::new("target"), LogicalSize::new(10, 2));
        let content = LayoutNode::with_children(
            LayoutId::new("content"),
            LogicalSize::new(10, 80_000),
            vec![ChildLayout::new(0, 70_000, target)],
        );
        let layout = LayoutNode::with_children(
            LayoutId::new("viewport"),
            LogicalSize::new(10, 5),
            vec![ChildLayout::new(0, 0, content)],
        );
        let view = ScrollView::new();
        let mut state = ScrollViewState::new();

        assert_eq!(
            view.ensure_layout_visible(&layout, &mut state, &LayoutId::new("target")),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 69_997
            }
        );
        assert_eq!(state.vertical_offset(), 69_997);
        assert_eq!(
            view.ensure_layout_visible(&layout, &mut state, &LayoutId::new("missing")),
            ScrollViewOutcome::Ignored
        );
    }

    #[test]
    fn stable_identity_reveal_moves_both_axes_minimally() {
        let layout = ScrollViewComponent::viewport_layout(
            "viewport".into(),
            LogicalSize::new(10, 5),
            LayoutNode::with_children(
                "content".into(),
                LogicalSize::new(40, 30),
                vec![ChildLayout::new(
                    20,
                    15,
                    LayoutNode::leaf("target".into(), LogicalSize::new(3, 2)),
                )],
            ),
        );
        let view = ScrollView::new();
        let target = LayoutId::new("target");
        let mut state = ScrollViewState::new();
        assert_eq!(
            view.ensure_layout_visible(&layout, &mut state, &target),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 12
            }
        );
        assert_eq!(state.horizontal_offset(), 13);
        assert_eq!(
            view.ensure_layout_visible(&layout, &mut state, &target),
            ScrollViewOutcome::Ignored
        );

        state.set_horizontal_offset(30);
        assert_eq!(
            view.ensure_layout_visible(&layout, &mut state, &target),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 20
            }
        );
        assert_eq!(state.vertical_offset(), 12);
        let before = state;
        assert_eq!(
            view.ensure_layout_visible(&layout, &mut state, &LayoutId::new("missing")),
            ScrollViewOutcome::Ignored
        );
        assert_eq!(state, before);
    }

    #[test]
    fn keyboard_horizontal_navigation_uses_canonical_offset() {
        let view = ScrollView::new();
        let layout = LayoutNode::with_children(
            LayoutId::new("viewport"),
            LogicalSize::new(5, 1),
            vec![ChildLayout::new(
                0,
                0,
                LayoutNode::leaf(LayoutId::new("content"), LogicalSize::new(8, 1)),
            )],
        );
        let mut state = ScrollViewState::new();
        state.interaction.focused = true;

        assert_eq!(
            view.handle_event(
                Rect::new(0, 0, 5, 1),
                &layout,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Right)),
            ),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 1
            }
        );
        state.set_horizontal_offset(3);
        assert_eq!(
            view.handle_event(
                Rect::new(0, 0, 5, 1),
                &layout,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Right)),
            ),
            ScrollViewOutcome::Ignored
        );
        assert_eq!(state.horizontal_offset(), 3);
        assert_eq!(
            view.handle_event(
                Rect::new(0, 0, 5, 1),
                &layout,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Left)),
            ),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 2
            }
        );
    }

    #[test]
    fn unrelated_keys_leave_scroll_reconciliation_to_the_layout_owner() {
        let view = ScrollView::new();
        let area = Rect::new(0, 0, 10, 5);
        let mut following = ScrollViewState::new();
        following.interaction.focused = true;
        let _ = view.handle_event(
            area,
            &layout(20, 5),
            &mut following,
            &Event::Key(KeyStroke::simple(KeyCode::End)),
        );
        let mut out_of_bounds = ScrollViewState::new();
        out_of_bounds.interaction.focused = true;
        out_of_bounds.set_vertical_offset(100);
        for initial in [following, out_of_bounds] {
            let mut state = initial;
            for key in [
                KeyCode::Char('x'),
                KeyCode::Enter,
                KeyCode::Tab,
                KeyCode::Escape,
            ] {
                assert_eq!(
                    view.handle_event(
                        area,
                        &layout(25, 5),
                        &mut state,
                        &Event::Key(KeyStroke::simple(key)),
                    ),
                    ScrollViewOutcome::Ignored
                );
                assert_eq!(state, initial);
            }
            assert_eq!(
                view.handle_event(
                    area,
                    &layout(25, 5),
                    &mut state,
                    &Event::Key(KeyStroke::simple(KeyCode::End)),
                ),
                ScrollViewOutcome::Scrolled {
                    vertical_offset: 20
                }
            );
            assert!(state.follows_bottom());
        }
    }

    #[test]
    fn keyboard_navigation_clamps_and_tracks_bottom_anchor() {
        let view = ScrollView::new();
        let initial_layout = layout(20, 5);
        let mut state = ScrollViewState::new();
        state.interaction.focused = true;

        assert_eq!(
            view.handle_event(
                Rect::new(0, 0, 10, 5),
                &initial_layout,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::End)),
            ),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 15
            }
        );
        assert!(state.follows_bottom());
        view.reconcile(&layout(25, 5), &mut state);
        assert_eq!(state.vertical_offset(), 20);
    }

    #[test]
    fn selection_auto_scroll_and_edge_handoff_share_scroll_bounds() {
        let view = ScrollView::new();
        let layout = layout(20, 5);
        let mut state = ScrollViewState::new();
        let request = SelectionAutoScrollRequest {
            scope_id: SelectionScopeId::new("content"),
            axis: SelectionScrollAxis::Vertical,
            direction: SelectionScrollDirection::Forward,
            intensity: 2,
        };

        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::Scrolled { vertical_offset: 2 }
        );
        assert!(ScrollView::can_scroll(
            &layout,
            &state,
            SelectionScrollDirection::Forward
        ));
        state.set_vertical_offset(ScrollView::max_vertical_offset(&layout));
        assert!(!ScrollView::can_scroll(
            &layout,
            &state,
            SelectionScrollDirection::Forward
        ));
    }

    #[test]
    fn backward_movement_clamps_stale_offsets_after_content_shrinks() {
        let view = ScrollView::new();
        let layout = ScrollViewComponent::viewport_layout(
            "viewport".into(),
            LogicalSize::new(5, 5),
            LayoutNode::leaf("content".into(), LogicalSize::new(20, 20)),
        );
        for (delta, expected) in [(-1, 15), (0, 15), (1, 15), (i64::MIN, 0), (i64::MAX, 15)] {
            let mut state = ScrollViewState::new();
            state.set_vertical_offset(100);
            state.set_horizontal_offset(100);
            assert_eq!(
                ScrollView::scroll_vertical_by(&layout, &mut state, delta),
                ScrollViewOutcome::Scrolled {
                    vertical_offset: expected
                }
            );
            assert_eq!(
                ScrollView::scroll_horizontal_by(&layout, &mut state, delta),
                ScrollViewOutcome::HorizontalScrolled {
                    horizontal_offset: expected
                }
            );
        }
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(100);
        let request = SelectionAutoScrollRequest {
            scope_id: SelectionScopeId::new("content"),
            axis: SelectionScrollAxis::Vertical,
            direction: SelectionScrollDirection::Backward,
            intensity: 1,
        };
        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::Scrolled {
                vertical_offset: 15
            }
        );
        assert!(!state.follows_bottom());
    }

    #[test]
    fn horizontal_selection_autoscroll_preserves_vertical_follow_and_clamps() {
        let view = ScrollView::new();
        let layout = ScrollViewComponent::viewport_layout(
            "viewport".into(),
            LogicalSize::new(5, 5),
            LayoutNode::leaf("content".into(), LogicalSize::new(20, 20)),
        );
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(15);
        state.set_follow_bottom(true);
        let mut request = SelectionAutoScrollRequest {
            scope_id: SelectionScopeId::new("content"),
            axis: SelectionScrollAxis::Horizontal,
            direction: SelectionScrollDirection::Forward,
            intensity: 0,
        };
        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 1
            }
        );
        request.intensity = u16::MAX;
        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 15
            }
        );
        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::Ignored
        );
        request.direction = SelectionScrollDirection::Backward;
        state.interaction.disabled = true;
        let disabled = state;
        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::Ignored
        );
        assert_eq!(state, disabled);
        state.interaction.disabled = false;
        assert_eq!(
            view.handle_selection_auto_scroll(&layout, &mut state, &request),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 0
            }
        );
        assert_eq!(state.vertical_offset(), 15);
        assert!(state.follows_bottom());
    }

    #[test]
    fn focus_visibility_uses_same_minimum_scroll_projection() {
        let view = ScrollView::new();
        let layout = layout(20, 5);
        let mut state = ScrollViewState::new();

        assert_eq!(
            view.ensure_visible(&layout, &mut state, 9, 1),
            ScrollViewOutcome::Scrolled { vertical_offset: 5 }
        );
    }

    #[test]
    fn scrollbar_drag_routes_to_logical_offset() {
        let view = ScrollView::new();
        let layout = layout(100, 5);
        let mut state = ScrollViewState::new();
        let area = Rect::new(0, 0, 10, 5);
        let event = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            Point::new(9, 4),
        ));

        assert!(matches!(
            view.handle_scrollbar_event(area, &layout, &mut state, &event),
            ScrollViewOutcome::Scrolled { .. }
        ));
        assert!(state.vertical_offset() > 0);
    }

    #[test]
    fn paints_integrated_scrollbar_and_registers_scroll_region() {
        let view = ScrollView::new();
        let layout = layout(20, 5);
        let state = ScrollViewState::new();
        let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 10, 5));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        view.paint_chrome(
            "view",
            Rect::new(0, 0, 10, 5),
            &layout,
            &state,
            &mut PaintCx::new(&mut frame),
        );

        assert_eq!(view.content_area(Rect::new(0, 0, 10, 5)).width, 9);
        assert_eq!(frame.hits().regions()[0].area, Rect::new(0, 0, 9, 5));
        assert_eq!(frame.hits().regions()[0].role, HitRole::Scroll);
        assert_eq!(frame.semantics().regions().len(), 1);
        assert_eq!(frame.semantics().regions()[0].id.as_str(), "view");
        assert_eq!(frame.semantics().regions()[0].role, "scroll");
        assert_eq!(frame.semantics().regions()[0].area, Rect::new(0, 0, 9, 5));
        assert_ne!(
            frame
                .buffer()
                .get(Point::new(9, 0))
                .map(|cell| cell.symbol.as_str()),
            Some(" ")
        );
    }

    #[test]
    fn horizontal_gutter_reserves_row_paints_scrollbar_and_routes_drag() {
        let view = ScrollView::new().policy(
            ScrollViewPolicy::interactive()
                .vertical_scrollbar(ScrollbarAxisLayoutMode::Hidden)
                .horizontal_scrollbar(ScrollbarAxisLayoutMode::Gutter),
        );
        let area = Rect::new(0, 0, 10, 5);
        assert_eq!(view.content_area(area), Rect::new(0, 0, 10, 4));
        assert_eq!(view.scrollbar_area(area), None);
        assert_eq!(
            view.horizontal_scrollbar_area(area),
            Some(Rect::new(0, 4, 10, 1))
        );

        let child = LayoutNode::leaf("content".into(), LogicalSize::new(40, 4));
        let layout = LayoutNode::with_children(
            "viewport".into(),
            LogicalSize::new(10, 4),
            vec![ChildLayout::new(0, 0, child)],
        );
        let mut state = ScrollViewState::new();
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        view.paint_chrome("view", area, &layout, &state, &mut PaintCx::new(&mut frame));
        assert_eq!(frame.hits().regions()[0].area, Rect::new(0, 0, 10, 4));
        assert_eq!(frame.buffer().row_symbols(4).as_deref(), Some("██────────"));

        let press = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
            Point::new(9, 4),
        ));
        assert!(matches!(
            view.handle_scrollbar_event(area, &layout, &mut state, &press),
            ScrollViewOutcome::HorizontalScrolled { .. }
        ));
        assert_eq!(state.horizontal_offset(), 30);
        assert!(state.dragging_scrollbar());
        let release = Event::Mouse(MouseEvent::new(
            MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
            Point::new(9, 4),
        ));
        assert_eq!(
            view.handle_scrollbar_event(area, &layout, &mut state, &release),
            ScrollViewOutcome::Ignored
        );
        assert!(!state.dragging_scrollbar());
    }

    #[test]
    fn unavailable_scrollbar_releases_capture_without_resuming_after_restoration() {
        let view = ScrollView::new().policy(
            ScrollViewPolicy::interactive().horizontal_scrollbar(ScrollbarAxisLayoutMode::Gutter),
        );
        let area = Rect::new(0, 0, 10, 5);
        let layout = ScrollViewComponent::viewport_layout(
            "viewport".into(),
            LogicalSize::new(9, 4),
            LayoutNode::leaf("content".into(), LogicalSize::new(40, 100)),
        );
        for point in [Point::new(0, 4), Point::new(9, 0)] {
            let press = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                point,
            ));
            let drag = Event::Mouse(MouseEvent::new(
                MouseEventKind::Drag(bmux_tui::event::MouseButton::Left),
                Point::new(8, 3),
            ));
            let mut no_drag = view;
            no_drag.vertical_scrollbar_policy.mouse_drag = false;
            no_drag.horizontal_scrollbar_policy.mouse_drag = false;
            let hidden = view.policy(
                ScrollViewPolicy::interactive()
                    .vertical_scrollbar(ScrollbarAxisLayoutMode::Hidden)
                    .horizontal_scrollbar(ScrollbarAxisLayoutMode::Hidden),
            );
            for (unavailable, bounds) in [
                (hidden, area),
                (no_drag, area),
                (view, Rect::new(0, 0, 0, 0)),
            ] {
                let mut state = ScrollViewState::new();
                assert_eq!(
                    view.handle_scrollbar_event(area, &layout, &mut state, &press),
                    ScrollViewOutcome::Ignored
                );
                assert!(state.dragging_scrollbar());
                assert_eq!(
                    unavailable.handle_scrollbar_event(bounds, &layout, &mut state, &drag),
                    ScrollViewOutcome::Ignored
                );
                assert!(!state.dragging_scrollbar());
                let released = state;
                assert_eq!(
                    view.handle_scrollbar_event(area, &layout, &mut state, &drag),
                    ScrollViewOutcome::Ignored
                );
                assert_eq!(state, released);
            }
        }
    }

    #[test]
    fn disabled_scrollbars_reject_input_and_release_capture_on_both_axes() {
        let view = ScrollView::new().policy(
            ScrollViewPolicy::interactive().horizontal_scrollbar(ScrollbarAxisLayoutMode::Gutter),
        );
        let area = Rect::new(2, 3, 10, 5);
        let layout = ScrollViewComponent::viewport_layout(
            "viewport".into(),
            LogicalSize::new(9, 4),
            LayoutNode::leaf("content".into(), LogicalSize::new(40, 100)),
        );
        for point in [Point::new(10, 7), Point::new(11, 6)] {
            let press = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                point,
            ));
            let mut state = ScrollViewState::new();
            state.interaction.disabled = true;
            let disabled = state;
            assert_eq!(
                view.handle_scrollbar_event(area, &layout, &mut state, &press),
                ScrollViewOutcome::Ignored
            );
            assert_eq!(state, disabled);

            state.interaction.disabled = false;
            assert_ne!(
                view.handle_scrollbar_event(area, &layout, &mut state, &press),
                ScrollViewOutcome::Ignored
            );
            assert!(state.dragging_scrollbar());
            state.interaction.disabled = true;
            let offsets = (
                state.vertical_offset(),
                state.horizontal_offset(),
                state.follows_bottom(),
            );
            let drag = Event::Mouse(MouseEvent::new(
                MouseEventKind::Drag(bmux_tui::event::MouseButton::Left),
                Point::new(2, 3),
            ));
            assert_eq!(
                view.handle_scrollbar_event(area, &layout, &mut state, &drag),
                ScrollViewOutcome::Ignored
            );
            assert!(!state.dragging_scrollbar());
            assert_eq!(
                (
                    state.vertical_offset(),
                    state.horizontal_offset(),
                    state.follows_bottom()
                ),
                offsets
            );
            state.interaction.disabled = false;
            assert_eq!(
                view.handle_scrollbar_event(area, &layout, &mut state, &drag),
                ScrollViewOutcome::Ignored
            );
            assert_eq!(
                (
                    state.vertical_offset(),
                    state.horizontal_offset(),
                    state.follows_bottom()
                ),
                offsets
            );
        }
    }

    #[test]
    fn both_gutters_preserve_drag_ownership_until_release() {
        let view = ScrollView::new().policy(
            ScrollViewPolicy::interactive().horizontal_scrollbar(ScrollbarAxisLayoutMode::Gutter),
        );
        let area = Rect::new(2, 3, 10, 5);
        let child = LayoutNode::leaf("content".into(), LogicalSize::new(40, 100));
        let layout =
            ScrollViewComponent::viewport_layout("viewport".into(), LogicalSize::new(9, 4), child);
        for (start, end, horizontal) in [
            (Point::new(2, 7), Point::new(10, 2), true),
            (Point::new(11, 3), Point::new(1, 6), false),
        ] {
            let mut state = ScrollViewState::new();
            let press = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                start,
            ));
            // Pressing the current thumb starts capture even without offset movement.
            assert_eq!(
                view.handle_scrollbar_event(area, &layout, &mut state, &press),
                ScrollViewOutcome::Ignored
            );
            assert!(state.dragging_scrollbar());
            let drag = Event::Mouse(MouseEvent::new(
                MouseEventKind::Drag(bmux_tui::event::MouseButton::Left),
                end,
            ));
            let outcome = view.handle_scrollbar_event(area, &layout, &mut state, &drag);
            if horizontal {
                assert!(matches!(
                    outcome,
                    ScrollViewOutcome::HorizontalScrolled { .. }
                ));
                assert_eq!(state.horizontal_offset(), 31);
                assert_eq!(state.vertical_offset(), 0);
            } else {
                assert!(matches!(outcome, ScrollViewOutcome::Scrolled { .. }));
                assert_eq!(state.vertical_offset(), 96);
                assert_eq!(state.horizontal_offset(), 0);
            }
            assert!(state.dragging_scrollbar());
            let release = Event::Mouse(MouseEvent::new(
                MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
                end,
            ));
            assert_eq!(
                view.handle_scrollbar_event(area, &layout, &mut state, &release),
                ScrollViewOutcome::Ignored
            );
            assert!(!state.dragging_scrollbar());
            let released = state;
            assert_eq!(
                view.handle_scrollbar_event(area, &layout, &mut state, &drag),
                ScrollViewOutcome::Ignored
            );
            assert_eq!(state, released);
        }
    }

    #[test]
    fn both_gutters_reserve_corner_and_wheel_scrolls_horizontally() {
        let view = ScrollView::new().policy(
            ScrollViewPolicy::interactive().horizontal_scrollbar(ScrollbarAxisLayoutMode::Gutter),
        );
        let area = Rect::new(0, 0, 10, 5);
        assert_eq!(view.content_area(area), Rect::new(0, 0, 9, 4));
        assert_eq!(view.scrollbar_area(area), Some(Rect::new(9, 0, 1, 4)));
        assert_eq!(
            view.horizontal_scrollbar_area(area),
            Some(Rect::new(0, 4, 9, 1))
        );

        let child = LayoutNode::leaf("content".into(), LogicalSize::new(20, 4));
        let layout = LayoutNode::with_children(
            "viewport".into(),
            LogicalSize::new(9, 4),
            vec![ChildLayout::new(0, 0, child)],
        );
        let mut state = ScrollViewState::new();
        let right = Event::Mouse(MouseEvent::new(
            MouseEventKind::ScrollRight,
            Point::new(1, 1),
        ));
        assert_eq!(
            view.handle_event(view.content_area(area), &layout, &mut state, &right),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 1
            }
        );
        let left = Event::Mouse(MouseEvent::new(
            MouseEventKind::ScrollLeft,
            Point::new(1, 1),
        ));
        assert_eq!(
            view.handle_event(view.content_area(area), &layout, &mut state, &left),
            ScrollViewOutcome::HorizontalScrolled {
                horizontal_offset: 0
            }
        );
    }

    #[test]
    fn ensure_visible_noop_preserves_bottom_follow() {
        let view = ScrollView::new();
        let layout = layout(20, 5);
        let mut state = ScrollViewState::new();
        state.set_follow_bottom(true);
        view.reconcile(&layout, &mut state);
        assert_eq!(state.vertical_offset(), 15);
        assert_eq!(
            view.ensure_visible(&layout, &mut state, 18, 1),
            ScrollViewOutcome::Ignored
        );
        assert!(state.follows_bottom());
        assert_eq!(
            view.ensure_visible(&layout, &mut state, u64::MAX, 1),
            ScrollViewOutcome::Ignored
        );
        assert_eq!(state.vertical_offset(), 15);
        assert!(state.follows_bottom());
        let grown = self::layout(30, 5);
        view.reconcile(&grown, &mut state);
        assert_eq!(state.vertical_offset(), 25);
        assert!(state.follows_bottom());
        view.ensure_visible(&grown, &mut state, 2, 1);
        assert_eq!(state.vertical_offset(), 2);
        assert!(!state.follows_bottom());
        view.reconcile(&self::layout(40, 5), &mut state);
        assert_eq!(state.vertical_offset(), 2);
        assert!(!state.follows_bottom());
    }

    #[test]
    fn ensure_visible_moves_minimum_distance() {
        let view = ScrollView::new();
        let layout = layout(20, 5);
        let mut state = ScrollViewState::new();

        view.ensure_visible(&layout, &mut state, 7, 2);
        assert_eq!(state.vertical_offset(), 4);
        view.ensure_visible(&layout, &mut state, 2, 1);
        assert_eq!(state.vertical_offset(), 2);
    }

    #[test]
    fn wheel_only_routes_inside_viewport() {
        let view = ScrollView::new();
        let layout = layout(20, 5);
        let mut state = ScrollViewState::new();
        let outside = Event::Mouse(MouseEvent::new(
            MouseEventKind::ScrollDown,
            Point::new(20, 20),
        ));
        assert_eq!(
            view.handle_event(Rect::new(0, 0, 10, 5), &layout, &mut state, &outside),
            ScrollViewOutcome::Ignored
        );
    }

    #[test]
    fn source_anchor_keeps_reading_position_across_width_reflow() {
        use bmux_tui::source_map::OffsetSourceRows;
        let text = TextBlock::new(
            (0..40)
                .map(|index| format!("para {index} 日本語 e\u{301}moji 🎉 words wrap here"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let view = ScrollView::new();
        let viewport = LogicalSize::new(30, 5);
        // A one-row header sits above the text inside the scrolled content.
        let content_layout = |width: u64| {
            let text_layout = text.layout(Constraints::for_width(width), &mut LayoutCx::new());
            let height = text_layout.size.height + 1;
            let content = LayoutNode::with_children(
                "content".into(),
                LogicalSize::new(width, height),
                vec![ChildLayout::new(0, 1, text_layout.clone())],
            );
            (
                ScrollViewComponent::viewport_layout(
                    "scroll".into(),
                    LogicalSize::new(width, viewport.height),
                    content,
                ),
                text_layout,
            )
        };
        let (_, wide_text) = content_layout(30);
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(17);
        let rows = OffsetSourceRows::new(text.source_rows(&wide_text), 1);
        let anchor = ScrollView::capture_source_anchor(&state, &rows, 2).expect("mapped row");
        let offset = *anchor.position();
        assert_eq!(anchor.viewport_row(), 2);
        assert_eq!(rows.row_for_source(&offset), Some(19 - anchor.row_delta()));

        for width in [7, 12, 30, 3] {
            let (layout, text_layout) = content_layout(width);
            let rows = OffsetSourceRows::new(text.source_rows(&text_layout), 1);
            view.restore_source_anchor(&layout, &mut state, &anchor, &rows);
            let anchored = state.vertical_offset() + anchor.viewport_row();
            let range = text
                .source_range_for_row(&text_layout, anchored - 1)
                .expect("anchored row is text");
            assert!(
                range.contains(&offset),
                "width {width}: {range:?} lacks {offset}"
            );
        }
        let (layout, text_layout) = content_layout(30);
        let rows = OffsetSourceRows::new(text.source_rows(&text_layout), 1);
        view.restore_source_anchor(&layout, &mut state, &anchor, &rows);
        assert_eq!(state.vertical_offset(), 17);
    }

    #[test]
    fn source_anchor_clamps_to_extent_and_ignores_unmapped_positions() {
        let text = TextBlock::new("a\nb\nc\nd\ne\nf");
        let layout_text = text.layout(Constraints::for_width(4), &mut LayoutCx::new());
        let layout = ScrollViewComponent::viewport_layout(
            "scroll".into(),
            LogicalSize::new(4, 4),
            layout_text.clone(),
        );
        let rows = text.source_rows(&layout_text);
        let view = ScrollView::new();
        let mut state = ScrollViewState::new();
        state.set_vertical_offset(1);
        let anchor = ScrollView::capture_source_anchor(&state, &rows, 0).unwrap();
        state.set_vertical_offset(0);
        // Row "f" begins at row 5, beyond the largest offset of 2.
        let last = ScrollSourceAnchor {
            position: 10usize,
            row_delta: 0,
            viewport_row: 0,
        };
        view.restore_source_anchor(&layout, &mut state, &last, &rows);
        assert_eq!(state.vertical_offset(), 2);
        assert_eq!(
            view.restore_source_anchor(&layout, &mut state, &anchor, &rows),
            ScrollViewOutcome::Scrolled { vertical_offset: 1 }
        );
        let missing = ScrollSourceAnchor {
            position: 99usize,
            row_delta: 0,
            viewport_row: 0,
        };
        assert_eq!(
            view.restore_source_anchor(&layout, &mut state, &missing, &rows),
            ScrollViewOutcome::Ignored
        );
        assert_eq!(ScrollView::capture_source_anchor(&state, &rows, 20), None);
    }
}

#[cfg(test)]
mod picture_cache_tests {
    use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode, LogicalSize};
    use bmux_tui::composition::TextBlock;
    use bmux_tui::geometry::Rect;
    use bmux_tui::paint::{LocalRect, PaintCx};
    use bmux_tui::picture::cache::{PictureCacheConfig, PictureCacheStats};
    use bmux_tui::terminal::Terminal;
    use bmux_tui::text::Line;

    use super::{ScrollViewComponent, ScrollViewState};

    /// Content that declares no revision and paints the frame it is given.
    struct Undeclared(usize);

    impl Component for Undeclared {
        fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
            LayoutNode::leaf(
                "undeclared".into(),
                LogicalSize::new(constraints.max_width(), 3),
            )
        }

        fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
            cx.write_line(
                LocalRect::new(0, 1, 12, 1),
                &Line::from(format!("frame {}", self.0)),
            );
        }
    }

    /// Frames of `view(frame)` drawn with [`PaintCx::paint_component`] under a ticker row that
    /// changes every frame: the bytes written each frame and the cache counters.
    fn frames<'a>(
        cached: bool,
        view: impl Fn(usize) -> ScrollViewComponent<'a>,
    ) -> (Vec<Vec<u8>>, Option<PictureCacheStats>) {
        let area = Rect::new(0, 0, 12, 5);
        let mut terminal = Terminal::new(Vec::new(), area);
        terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        let mut written = Vec::new();
        for frame in 0..24 {
            let component = view(frame);
            terminal
                .draw(|cx| {
                    cx.write_line(
                        LocalRect::new(0, 0, 12, 1),
                        &Line::from(format!("tick {frame}")),
                    );
                    cx.paint_component(&component, Rect::new(0, 1, 12, 4));
                })
                .expect("drawn");
            written.push(std::mem::take(terminal.writer_mut()));
        }
        (written, terminal.picture_cache_stats())
    }

    /// A viewport over content that declares no revision is painted every frame: drawing it
    /// from a picture of an earlier frame would show that frame's content.
    #[test]
    fn a_viewport_of_undeclared_content_is_never_drawn_from_a_picture() {
        let view = |frame: usize| {
            ScrollViewComponent::new(
                "scroll",
                LogicalSize::new(12, 4),
                ScrollViewState::new(),
                Undeclared(frame),
            )
        };
        let (plain, _) = frames(false, view);
        let (cached, stats) = frames(true, view);
        assert_eq!(plain, cached, "the cache changes no byte written");
        assert!(
            !ScrollViewComponent::new(
                "scroll",
                LogicalSize::new(12, 4),
                ScrollViewState::new(),
                Undeclared(0),
            )
            .revision()
            .is_declared()
        );
        let stats = stats.expect("a cache");
        assert_eq!(stats.hits, 0, "{stats:?}");
    }

    /// A viewport over declared content follows its scroll offset: the same content scrolled
    /// to another row is drawn from that offset's picture, never the previous one.
    #[test]
    fn a_viewport_of_declared_content_follows_its_scroll_offset() {
        let text = bmux_tui::text::Text::from_lines(
            (0..20)
                .map(|row| Line::raw(format!("row {row:02}")))
                .collect::<Vec<_>>(),
        );
        let view = |frame: usize| {
            let mut state = ScrollViewState::new();
            // Each offset is held for six frames, long enough to be recorded and drawn.
            state.set_vertical_offset(u64::try_from(frame / 6 % 3).unwrap_or(0));
            ScrollViewComponent::new(
                "scroll",
                LogicalSize::new(12, 4),
                state,
                TextBlock::new(text.clone()),
            )
        };
        assert!(view(0).revision().is_declared());
        let (plain, _) = frames(false, view);
        let (cached, stats) = frames(true, view);
        assert_eq!(plain, cached, "the cache changes no byte written");
        let stats = stats.expect("a cache");
        assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
        assert!(stats.hits > 0, "{stats:?}");
    }
}
