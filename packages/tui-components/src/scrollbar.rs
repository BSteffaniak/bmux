//! Explicit scrollbar primitive component.

use std::cell::Cell;
use std::hash::{Hash, Hasher};

use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutMetadata,
    LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitRegion as SceneRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span};
use bmux_tui::style::{Color, Style};

use crate::hit_test::HitRegion;

/// Scrollbar orientation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub enum ScrollbarOrientation {
    /// Vertical scrollbar.
    #[default]
    Vertical,
    /// Horizontal scrollbar.
    Horizontal,
}

/// Runtime scrollbar state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScrollbarState {
    /// Current content offset.
    pub offset: u16,
    /// Total content length in cells/items.
    pub content_len: u16,
    /// Visible viewport length in cells/items.
    pub viewport_len: u16,
    pub(crate) dragging: bool,
}

impl ScrollbarState {
    /// Create scrollbar state.
    #[must_use]
    pub const fn new(content_len: u16, viewport_len: u16) -> Self {
        Self {
            offset: 0,
            content_len,
            viewport_len,
            dragging: false,
        }
    }

    /// Set offset.
    #[must_use]
    pub const fn offset(mut self, offset: u16) -> Self {
        self.offset = offset;
        self
    }

    /// Return maximum offset.
    #[must_use]
    pub const fn max_offset(self) -> u16 {
        self.content_len.saturating_sub(self.viewport_len)
    }

    /// Clamp offset to content bounds.
    pub fn normalize(&mut self) {
        self.offset = self.offset.min(self.max_offset());
    }
}

/// Scrollbar behavior policy.
///
/// The default glyphs draw the thumb as a heavy line over a light track line
/// (`┃` on `│`, `━` on `─`), one stroke family at two weights, as the pane
/// border scrollbars do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarPolicy {
    /// Orientation.
    pub orientation: ScrollbarOrientation,
    /// Begin/end cap symbol.
    pub begin: &'static str,
    /// Track symbol.
    pub track: &'static str,
    /// Thumb symbol.
    pub thumb: &'static str,
    /// End cap symbol.
    pub end: &'static str,
    /// Minimum thumb size, clamped to at least one cell on nonempty tracks.
    pub min_thumb: u16,
    /// Mouse dragging enabled.
    pub mouse_drag: bool,
}

impl ScrollbarPolicy {
    /// Vertical scrollbar policy.
    #[must_use]
    pub const fn vertical() -> Self {
        Self {
            orientation: ScrollbarOrientation::Vertical,
            begin: "│",
            track: "│",
            thumb: "┃",
            end: "│",
            min_thumb: 1,
            mouse_drag: true,
        }
    }

    /// Horizontal scrollbar policy.
    #[must_use]
    pub const fn horizontal() -> Self {
        Self {
            orientation: ScrollbarOrientation::Horizontal,
            begin: "─",
            track: "─",
            thumb: "━",
            end: "─",
            min_thumb: 1,
            mouse_drag: true,
        }
    }

    /// Render-only policy.
    #[must_use]
    pub const fn bare() -> Self {
        Self {
            orientation: ScrollbarOrientation::Vertical,
            begin: "│",
            track: "│",
            thumb: "┃",
            end: "│",
            min_thumb: 1,
            mouse_drag: false,
        }
    }
    /// Return policy with symbols changed.
    #[must_use]
    pub const fn symbols(
        mut self,
        begin: &'static str,
        track: &'static str,
        thumb: &'static str,
        end: &'static str,
    ) -> Self {
        self.begin = begin;
        self.track = track;
        self.thumb = thumb;
        self.end = end;
        self
    }
}

impl Default for ScrollbarPolicy {
    fn default() -> Self {
        Self::vertical()
    }
}

/// Scrollbar styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarStyles {
    /// Begin cap style.
    pub begin: Style,
    /// Track style.
    pub track: Style,
    /// Thumb style.
    pub thumb: Style,
    /// End cap style.
    pub end: Style,
}

impl ScrollbarStyles {
    /// Default muted track with a bright thumb.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            begin: Style::new().fg(Color::BrightBlack),
            track: Style::new().fg(Color::BrightBlack),
            thumb: Style::new().fg(Color::BrightCyan),
            end: Style::new().fg(Color::BrightBlack),
        }
    }
}

impl Default for ScrollbarStyles {
    fn default() -> Self {
        Self::new()
    }
}

/// Pure scrollbar geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarLayout {
    /// Track length in cells.
    pub track_len: u16,
    /// Thumb start offset along track.
    pub thumb_start: u16,
    /// Thumb length in cells.
    pub thumb_len: u16,
}

/// Scrollbar input outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbarOutcome {
    /// Event ignored.
    Ignored,
    /// Visual state changed.
    Redraw,
    /// Offset changed.
    Changed { offset: u16 },
}

/// Canonical scrollbar component with stable identity and caller-owned state.
pub struct ScrollbarComponent<'state> {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    id: LayoutId,
    scrollbar: Scrollbar,
    state: &'state Cell<ScrollbarState>,
}

impl<'state> ScrollbarComponent<'state> {
    /// Override pointer presentation without changing input routing or mouse policy.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Create a scrollbar component.
    #[must_use]
    pub fn new(id: impl Into<LayoutId>, state: &'state Cell<ScrollbarState>) -> Self {
        Self {
            id: id.into(),
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            scrollbar: Scrollbar::new(),
            state,
        }
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: ScrollbarPolicy) -> Self {
        self.scrollbar.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: ScrollbarStyles) -> Self {
        self.scrollbar.styles = styles;
        self
    }
}

impl Component for ScrollbarComponent<'_> {
    fn revision(&self) -> ComponentRevision {
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut layout);
        self.scrollbar.policy.orientation.hash(&mut layout);

        let mut paint = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", self.pointer_intent).hash(&mut paint);
        format!("{:?}", self.scrollbar.policy).hash(&mut paint);
        format!("{:?}", self.scrollbar.styles).hash(&mut paint);
        self.state.get().hash(&mut paint);
        ComponentRevision::new(layout.finish(), paint.finish())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let natural = match self.scrollbar.policy.orientation {
            ScrollbarOrientation::Vertical => LogicalSize::new(1, constraints.min_height().max(1)),
            ScrollbarOrientation::Horizontal => LogicalSize::new(constraints.min_width().max(1), 1),
        };
        LayoutNode::leaf(self.id.clone(), constraints.constrain(natural))
            .with_metadata(LayoutMetadata::new().semantic("scrollbar"))
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        let area = Rect::new(
            0,
            0,
            layout.size.width.try_into().unwrap_or(u16::MAX),
            height,
        );
        let state = self.state.get();
        self.scrollbar.paint(area, &state, cx);
        let geometry = self.scrollbar.layout(area, &state);
        if self.scrollbar.policy.mouse_drag && geometry.thumb_len < geometry.track_len {
            cx.push_hit(
                SceneRegion::new(self.id.as_str(), area)
                    .role(HitRole::Scroll)
                    .pointer_intent(self.pointer_intent)
                    .hoverable(false)
                    .focusable(false),
            );
        }
        cx.push_damage(LocalRect::new(
            0,
            0,
            layout.size.width.try_into().unwrap_or(u16::MAX),
            height,
        ));
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let Some(area) = cx.find_rect(&layout.id) else {
            return EventOutcome::Ignored;
        };
        let mut state = self.state.get();
        let outcome = self.scrollbar.handle_event(area, &mut state, event);
        self.state.set(state);
        match outcome {
            ScrollbarOutcome::Ignored => EventOutcome::Ignored,
            ScrollbarOutcome::Redraw | ScrollbarOutcome::Changed { .. } => EventOutcome::Redraw,
        }
    }
}

/// Explicit scrollbar primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollbar {
    policy: ScrollbarPolicy,
    styles: ScrollbarStyles,
}

impl Scrollbar {
    /// Create a scrollbar.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            policy: ScrollbarPolicy {
                orientation: ScrollbarOrientation::Vertical,
                begin: "│",
                track: "│",
                thumb: "█",
                end: "│",
                min_thumb: 1,
                mouse_drag: true,
            },
            styles: ScrollbarStyles {
                begin: Style::new(),
                track: Style::new(),
                thumb: Style::new(),
                end: Style::new(),
            },
        }
    }

    /// Set policy.
    #[must_use]
    pub const fn policy(mut self, policy: ScrollbarPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set styles.
    #[must_use]
    pub const fn styles(mut self, styles: ScrollbarStyles) -> Self {
        self.styles = styles;
        self
    }

    /// Compute layout for area/state.
    #[must_use]
    pub fn layout(&self, area: Rect, state: &ScrollbarState) -> ScrollbarLayout {
        let track_len = match self.policy.orientation {
            ScrollbarOrientation::Vertical => area.height,
            ScrollbarOrientation::Horizontal => area.width,
        };
        if track_len == 0 || state.content_len == 0 || state.viewport_len >= state.content_len {
            return ScrollbarLayout {
                track_len,
                thumb_start: 0,
                thumb_len: track_len,
            };
        }
        let thumb_len = u16::try_from(
            (u32::from(state.viewport_len) * u32::from(track_len)) / u32::from(state.content_len),
        )
        .unwrap_or(track_len)
        .max(self.policy.min_thumb.max(1))
        .min(track_len);
        let travel = track_len.saturating_sub(thumb_len);
        let max_offset = state.max_offset();
        let thumb_start = if max_offset == 0 {
            0
        } else {
            u16::try_from(
                (u32::from(state.offset.min(max_offset)) * u32::from(travel))
                    / u32::from(max_offset),
            )
            .unwrap_or(travel)
        };
        ScrollbarLayout {
            track_len,
            thumb_start,
            thumb_len,
        }
    }

    /// Paint scrollbar visuals through a scoped local-coordinate context.
    pub fn paint(&self, area: Rect, state: &ScrollbarState, cx: &mut PaintCx<'_, '_>) {
        if area.is_empty() {
            return;
        }
        let layout = self.layout(area, state);
        match self.policy.orientation {
            ScrollbarOrientation::Vertical => {
                for y in 0..area.height {
                    let (symbol, style) = self.cell_style(y, area.height, layout);
                    cx.set_cell(
                        i32::from(area.x),
                        i64::from(area.y.saturating_add(y)),
                        symbol,
                        style,
                    );
                }
            }
            ScrollbarOrientation::Horizontal => {
                let spans = (0..area.width)
                    .map(|x| {
                        let (symbol, style) = self.cell_style(x, area.width, layout);
                        Span::styled(symbol, style)
                    })
                    .collect::<Vec<_>>();
                cx.write_line(
                    LocalRect::new(i32::from(area.x), i64::from(area.y), area.width, 1),
                    &Line::from_spans(spans),
                );
            }
        }
    }

    pub(crate) const fn cell_style(
        &self,
        position: u16,
        length: u16,
        layout: ScrollbarLayout,
    ) -> (&'static str, Style) {
        if position >= layout.thumb_start
            && position < layout.thumb_start.saturating_add(layout.thumb_len)
        {
            (self.policy.thumb, self.styles.thumb)
        } else if position == 0 {
            (self.policy.begin, self.styles.begin)
        } else if position == length.saturating_sub(1) {
            (self.policy.end, self.styles.end)
        } else {
            (self.policy.track, self.styles.track)
        }
    }

    /// Handle mouse dragging.
    pub fn handle_event(
        &self,
        area: Rect,
        state: &mut ScrollbarState,
        event: &Event,
    ) -> ScrollbarOutcome {
        if !self.policy.mouse_drag || area.is_empty() || state.max_offset() == 0 {
            state.dragging = false;
            return ScrollbarOutcome::Ignored;
        }
        let layout = self.layout(area, state);
        if layout.thumb_len == layout.track_len {
            state.dragging = false;
            return ScrollbarOutcome::Ignored;
        }
        let Event::Mouse(mouse) = event else {
            return ScrollbarOutcome::Ignored;
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left)
                if HitRegion::new((), area).contains(mouse.position) =>
            {
                state.dragging = true;
                self.set_from_position(area, state, mouse.position)
            }
            MouseEventKind::Drag(MouseButton::Left) if state.dragging => {
                self.set_from_position(area, state, mouse.position)
            }
            MouseEventKind::Up(MouseButton::Left) if state.dragging => {
                state.dragging = false;
                ScrollbarOutcome::Redraw
            }
            MouseEventKind::Down(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::Move
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => ScrollbarOutcome::Ignored,
        }
    }

    fn set_from_position(
        &self,
        area: Rect,
        state: &mut ScrollbarState,
        position: Point,
    ) -> ScrollbarOutcome {
        let layout = self.layout(area, state);
        let track_pos = match self.policy.orientation {
            ScrollbarOrientation::Vertical => position.y.saturating_sub(area.y),
            ScrollbarOrientation::Horizontal => position.x.saturating_sub(area.x),
        }
        .min(layout.track_len.saturating_sub(1));
        let travel = layout.track_len.saturating_sub(layout.thumb_len);
        let next = if travel == 0 {
            0
        } else {
            u16::try_from(
                (u32::from(track_pos) * u32::from(state.max_offset())) / u32::from(travel),
            )
            .unwrap_or_else(|_| state.max_offset())
            .min(state.max_offset())
        };
        if next == state.offset {
            ScrollbarOutcome::Ignored
        } else {
            state.offset = next;
            ScrollbarOutcome::Changed { offset: next }
        }
    }
}

impl Default for Scrollbar {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::theme::ComponentTheme {
    /// Convert this semantic component theme into [`ScrollbarStyles`].
    #[must_use]
    pub fn scrollbar_styles(self) -> ScrollbarStyles {
        ScrollbarStyles::from(self)
    }
}

impl From<crate::theme::ComponentTheme> for ScrollbarStyles {
    fn from(theme: crate::theme::ComponentTheme) -> Self {
        let theme = theme.for_surface(crate::theme::ComponentSurfaceDepth::Normal);
        Self {
            begin: theme.border,
            track: theme.border,
            thumb: theme.accent,
            end: theme.border,
        }
    }
}

/// Scrollbar state for a logical axis of `total` rows, a `viewport` of rows,
/// and a logical `offset`, scaled into the scrollbar's `u16` cell domain.
///
/// This is the single logical-to-cell mapping shared by every scroller
/// (scroll views, virtual lists, and resident-window position estimates), so
/// the same logical geometry always draws the same thumb.
/// [`logical_offset_from_scrollbar`] is its inverse for drags.
#[cfg(any(feature = "scroll-view", feature = "resident-window"))]
pub(crate) fn scrollbar_state(total: u64, viewport: u64, offset: u64) -> ScrollbarState {
    let maximum = total.saturating_sub(viewport);
    let scaled_total = u16::try_from(total).unwrap_or(u16::MAX);
    let scaled_viewport = if maximum == 0 {
        scaled_total
    } else {
        u16::try_from((u128::from(scaled_total) * u128::from(viewport)) / u128::from(total.max(1)))
            .unwrap_or(u16::MAX)
            .max(1)
    };
    let scrollbar_maximum = scaled_total.saturating_sub(scaled_viewport);
    let scaled_offset = if maximum == 0 {
        0
    } else {
        u16::try_from((u128::from(scrollbar_maximum) * u128::from(offset)) / u128::from(maximum))
            .unwrap_or(scrollbar_maximum)
    };
    ScrollbarState::new(scaled_total, scaled_viewport).offset(scaled_offset)
}

/// Logical offset for a scrollbar cell `offset` when the scrollbar maximum is
/// `scrollbar_maximum` cells and the logical maximum is `logical_maximum`
/// rows: the shared inverse of [`scrollbar_state`].
#[cfg(feature = "scroll-view")]
pub(crate) fn logical_offset_from_scrollbar(
    offset: u64,
    scrollbar_maximum: u64,
    logical_maximum: u64,
) -> u64 {
    if logical_maximum == 0 || scrollbar_maximum == 0 {
        return 0;
    }
    u64::try_from(
        (u128::from(offset) * u128::from(logical_maximum)) / u128::from(scrollbar_maximum),
    )
    .unwrap_or(logical_maximum)
    .min(logical_maximum)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
    use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect};
    use bmux_tui::hit::HitRole;
    use bmux_tui::paint::PaintCx;
    use bmux_tui::style::{Color, Style};

    use super::{
        Scrollbar, ScrollbarComponent, ScrollbarOutcome, ScrollbarPolicy, ScrollbarState,
        ScrollbarStyles,
    };

    fn paint_component(component: &ScrollbarComponent<'_>, area: Rect, frame: &mut Frame<'_>) {
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        PaintCx::new(frame).with_child(
            i32::from(area.x),
            i64::from(area.y),
            bmux_tui::paint::LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
    }

    #[test]
    fn pointer_override_invalidates_paint_without_remeasuring_layout() {
        use bmux_tui::pointer::{PointerIntent, PointerShape};

        let state = Cell::new(ScrollbarState::new(100, 20).offset(20));
        let component = ScrollbarComponent::new("messages-scroll", &state);
        let original = component.revision();
        let component = component.pointer_intent(PointerIntent::Hidden);
        assert_eq!(component.pointer_intent, PointerIntent::Hidden);
        let hidden = component.revision();
        assert_eq!(original.layout, hidden.layout);
        assert_ne!(original.paint, hidden.paint);
        let component = component.pointer_intent(PointerIntent::Shape(PointerShape::Crosshair));
        assert_eq!(
            component.pointer_intent,
            PointerIntent::Shape(PointerShape::Crosshair)
        );
        assert_ne!(hidden.paint, component.revision().paint);
    }

    #[test]
    fn component_uses_authoritative_layout_for_paint_and_drag() {
        let state = Cell::new(ScrollbarState::new(100, 20).offset(20));
        let component = ScrollbarComponent::new("messages-scroll", &state);
        let layout = component.layout(Constraints::new(1, 1, 8, Some(8)), &mut LayoutCx::new());
        assert_eq!(layout.size.width, 1);
        assert_eq!(layout.size.height, 8);

        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 8));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        assert_eq!(frame.hits().regions().len(), 1);

        assert_eq!(
            component.event(
                &Event::Mouse(MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    Point::new(0, 7),
                )),
                &layout,
                &mut EventCx::new(&layout),
            ),
            bmux_tui::event::EventOutcome::Redraw
        );
        assert_eq!(state.get().offset, state.get().max_offset());
    }

    #[test]
    fn unavailable_scrollbar_never_captures_or_resumes_a_drag() {
        for policy in [ScrollbarPolicy::vertical(), ScrollbarPolicy::horizontal()] {
            let scrollbar = Scrollbar::new().policy(policy);
            let area = Rect::new(2, 3, 8, 8);
            let press = Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(2, 3),
            ));
            let drag = Event::Mouse(MouseEvent::new(
                MouseEventKind::Drag(MouseButton::Left),
                Point::new(9, 10),
            ));
            let mut disabled = policy;
            disabled.mouse_drag = false;
            for (unavailable, bounds, content, viewport) in [
                (scrollbar, area, 5, 5),
                (scrollbar, area, 0, 5),
                (scrollbar, Rect::new(2, 3, 0, 0), 100, 5),
                (Scrollbar::new().policy(disabled), area, 100, 5),
            ] {
                let mut state = ScrollbarState::new(content, viewport);
                assert_eq!(
                    unavailable.handle_event(bounds, &mut state, &press),
                    ScrollbarOutcome::Ignored
                );
                assert!(!state.dragging);
                state.dragging = true;
                assert_eq!(
                    unavailable.handle_event(bounds, &mut state, &drag),
                    ScrollbarOutcome::Ignored
                );
                assert!(!state.dragging);
                assert_eq!(state.offset, 0);
                state.content_len = 100;
                state.viewport_len = 5;
                assert_eq!(
                    scrollbar.handle_event(area, &mut state, &drag),
                    ScrollbarOutcome::Ignored
                );
                assert_eq!(state.offset, 0);
            }
        }
    }

    #[test]
    fn full_track_thumb_preserves_offset_and_releases_drag() {
        for mut policy in [ScrollbarPolicy::vertical(), ScrollbarPolicy::horizontal()] {
            for (size, minimum) in [(1, 1), (4, 4), (4, 10)] {
                policy.min_thumb = minimum;
                let scrollbar = Scrollbar::new().policy(policy);
                let area = Rect::new(2, 3, size, size);
                let mut state = ScrollbarState::new(100, 20).offset(40);
                for kind in [
                    MouseEventKind::Down(MouseButton::Left),
                    MouseEventKind::Drag(MouseButton::Left),
                    MouseEventKind::Up(MouseButton::Left),
                ] {
                    state.dragging = true;
                    let event = Event::Mouse(MouseEvent::new(kind, Point::new(2, 3)));
                    assert_eq!(
                        scrollbar.handle_event(area, &mut state, &event),
                        ScrollbarOutcome::Ignored
                    );
                    assert_eq!(state.offset, 40);
                    assert!(!state.dragging);
                }
            }
        }
    }

    #[test]
    fn full_track_thumb_has_no_interactive_region() {
        let state = Cell::new(ScrollbarState::new(100, 20).offset(40));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 1));
        let mut frame = Frame::new(&mut buffer);
        paint_component(
            &ScrollbarComponent::new("tiny", &state),
            Rect::new(0, 0, 1, 1),
            &mut frame,
        );
        assert_eq!(frame.hits().regions(), []);
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("█"));
        assert_eq!(state.get().offset, 40);
    }

    #[test]
    fn zero_minimum_keeps_a_visible_thumb_at_both_scroll_endpoints() {
        for mut policy in [ScrollbarPolicy::vertical(), ScrollbarPolicy::horizontal()] {
            policy.min_thumb = 0;
            let scrollbar = Scrollbar::new().policy(policy);
            let area = match policy.orientation {
                super::ScrollbarOrientation::Vertical => Rect::new(0, 0, 1, 4),
                super::ScrollbarOrientation::Horizontal => Rect::new(0, 0, 4, 1),
            };
            for viewport in [0, 1] {
                let mut state = ScrollbarState::new(100, viewport);
                for offset in [0, state.max_offset()] {
                    state.offset = offset;
                    let geometry = scrollbar.layout(area, &state);
                    assert_eq!(geometry.thumb_len, 1);
                    assert_eq!(geometry.thumb_start, if offset == 0 { 0 } else { 3 });
                    let mut buffer = Buffer::empty(area);
                    let mut frame = Frame::new(&mut buffer);
                    scrollbar.paint(area, &state, &mut PaintCx::new(&mut frame));
                    assert_eq!(
                        buffer
                            .cells()
                            .iter()
                            .filter(|cell| cell.symbol == policy.thumb)
                            .count(),
                        1
                    );
                }
            }
        }
    }

    #[test]
    fn computes_thumb_size_and_position() {
        let state = ScrollbarState::new(100, 20).offset(40);
        let layout = Scrollbar::new().layout(Rect::new(0, 0, 1, 10), &state);

        assert_eq!(layout.thumb_len, 2);
        assert_eq!(layout.thumb_start, 4);
    }

    #[test]
    fn renders_vertical_scrollbar() {
        let state = Cell::new(ScrollbarState::new(100, 20).offset(40));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));
        let mut frame = Frame::new(&mut buffer);

        paint_component(
            &ScrollbarComponent::new("vertical", &state),
            Rect::new(0, 0, 1, 5),
            &mut frame,
        );

        assert_eq!(frame.buffer().row_symbols(2).as_deref(), Some("█"));
    }

    #[test]
    fn draggable_render_registers_exact_pointer_region_without_tab_stop() {
        let state = Cell::new(ScrollbarState::new(100, 20).offset(40));
        let mut buffer = Buffer::empty(Rect::new(3, 2, 8, 8));
        let mut frame = Frame::new(&mut buffer);

        paint_component(
            &ScrollbarComponent::new("results.scroll", &state),
            Rect::new(9, 3, 1, 6),
            &mut frame,
        );

        let regions = frame.hits().regions();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].id.as_str(), "results.scroll");
        assert_eq!(regions[0].area, Rect::new(9, 3, 1, 6));
        assert_eq!(regions[0].role, HitRole::Scroll);
        assert!(!regions[0].focusable);
        assert_eq!(
            frame.hits().focus_targets(None),
            [] as [bmux_tui::hit::HitId; 0]
        );
    }

    #[test]
    fn noninteractive_or_empty_scrollbar_registers_no_pointer_region() {
        let state = Cell::new(ScrollbarState::new(100, 20));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 4));
        let mut frame = Frame::new(&mut buffer);

        paint_component(
            &ScrollbarComponent::new("static", &state).policy(ScrollbarPolicy {
                mouse_drag: false,
                ..ScrollbarPolicy::vertical()
            }),
            Rect::new(0, 0, 1, 4),
            &mut frame,
        );
        paint_component(
            &ScrollbarComponent::new("empty", &state),
            Rect::new(0, 0, 0, 0),
            &mut frame,
        );

        assert_eq!(frame.hits().regions(), []);
    }

    #[test]
    fn customizes_begin_end_track_thumb_symbols_and_styles() {
        let state = Cell::new(ScrollbarState::new(100, 20).offset(50));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 1, 5));
        let mut frame = Frame::new(&mut buffer);
        let styles = ScrollbarStyles {
            begin: Style::new().fg(Color::Blue),
            track: Style::new().fg(Color::Green),
            thumb: Style::new().fg(Color::Red),
            end: Style::new().fg(Color::Yellow),
        };

        paint_component(
            &ScrollbarComponent::new("custom", &state)
                .policy(ScrollbarPolicy::vertical().symbols("^", "|", "#", "v"))
                .styles(styles),
            Rect::new(0, 0, 1, 5),
            &mut frame,
        );

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("^"));
        assert_eq!(frame.buffer().row_symbols(4).as_deref(), Some("v"));
        assert_eq!(
            frame
                .buffer()
                .get(Point::new(0, 0))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Blue))
        );
    }

    #[test]
    fn renders_horizontal_scrollbar() {
        let state = Cell::new(ScrollbarState::new(100, 20).offset(0));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
        let mut frame = Frame::new(&mut buffer);

        paint_component(
            &ScrollbarComponent::new("horizontal", &state).policy(ScrollbarPolicy::horizontal()),
            Rect::new(0, 0, 5, 1),
            &mut frame,
        );

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("━────"));
    }

    #[test]
    fn dragging_changes_offset() {
        let mut state = ScrollbarState::new(100, 20);

        assert_eq!(
            Scrollbar::new().handle_event(
                Rect::new(0, 0, 1, 10),
                &mut state,
                &Event::Mouse(MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    Point::new(0, 9)
                )),
            ),
            ScrollbarOutcome::Changed { offset: 80 }
        );
    }

    #[test]
    fn bare_policy_ignores_drag() {
        let mut state = ScrollbarState::new(100, 20);

        assert_eq!(
            Scrollbar::new()
                .policy(ScrollbarPolicy::bare())
                .handle_event(
                    Rect::new(0, 0, 1, 10),
                    &mut state,
                    &Event::Mouse(MouseEvent::new(
                        MouseEventKind::Down(MouseButton::Left),
                        Point::new(0, 9)
                    )),
                ),
            ScrollbarOutcome::Ignored
        );
    }

    #[test]
    fn tiny_area_does_not_panic() {
        let state = Cell::new(ScrollbarState::new(100, 20));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 0, 0));
        let mut frame = Frame::new(&mut buffer);

        paint_component(
            &ScrollbarComponent::new("tiny", &state),
            Rect::new(0, 0, 0, 0),
            &mut frame,
        );
    }
}
