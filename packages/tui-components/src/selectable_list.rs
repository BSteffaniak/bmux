//! Configurable selectable-list component.
//!
//! Item rows are stacked into one measured content node and scrolled through
//! the shared [`ScrollView`] controller: the viewport layout, offset clamping,
//! wheel/page/scrollbar interaction, and gutter geometry are owned by
//! `scroll_view`, so this module contains no independent row-skip engine.

use std::cell::Cell;
use std::hash::{Hash, Hasher};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId,
    LayoutMetadata, LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion as SceneRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style, TrailingPlacement};
use bmux_tui::semantic::SemanticRegion;
use bmux_tui::style::{Color, Modifier};
use bmux_tui::text_width::display_width;

use crate::common::{ComponentMousePolicy, InteractionState, local_area_of, u16_saturating};
use crate::hit_test::{HitRegion, hit_region_at};
use crate::scroll_view::{
    ScrollView, ScrollViewComponent, ScrollViewOutcome, ScrollViewPolicy, ScrollViewState,
};
use crate::scrollbar::ScrollbarStyles;
use crate::scrollbar_layout::ScrollbarAxisLayoutMode;
use crate::type_to_find::{TypeToFind, TypeToFindOutcome};

/// One selectable list item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectableListItem {
    /// Stable item id chosen by the caller.
    pub id: String,
    /// Visible rich item content lines.
    pub lines: Vec<Line>,
    /// Whether this item is disabled independently from the whole list.
    pub disabled: bool,
    /// Segment placed after the first line at the painted width, such as a count.
    pub trailing: Option<(Line, TrailingPlacement)>,
    /// Background for the whole row, replacing the background of its state style.
    pub background: Option<Color>,
}

impl SelectableListItem {
    /// Create an enabled selectable-list item.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        let label = label.into();
        Self {
            id: id.into(),
            lines: vec![Line::from(label)],
            disabled: false,
            trailing: None,
            background: None,
        }
    }

    /// Create an enabled selectable-list item with rich line content.
    #[must_use]
    pub fn rich(id: impl Into<String>, line: impl Into<Line>) -> Self {
        Self {
            id: id.into(),
            lines: vec![line.into()],
            disabled: false,
            trailing: None,
            background: None,
        }
    }

    /// Create an enabled selectable-list item with multiline rich content.
    #[must_use]
    pub fn multiline(id: impl Into<String>, lines: impl Into<Vec<Line>>) -> Self {
        Self {
            id: id.into(),
            lines: lines.into(),
            disabled: false,
            trailing: None,
            background: None,
        }
    }

    /// Return rendered item height in rows.
    #[must_use]
    pub fn height(&self) -> u64 {
        u64::try_from(self.lines.len().max(1)).unwrap_or(u64::MAX)
    }

    /// Return this item with `trailing` placed after its first line.
    ///
    /// The list places it with [`bmux_tui::text::place_trailing`] at the width each row
    /// is painted, after the highlight prefix, so it can follow the content, sit against
    /// the right edge, or stay visible by shortening the content.
    #[must_use]
    pub fn trailing(mut self, trailing: impl Into<Line>, placement: TrailingPlacement) -> Self {
        self.trailing = Some((trailing.into(), placement));
        self
    }

    /// Return this item painted on `background` across its whole row width, in place of the
    /// background its state style (normal, selected, hovered, ...) would give it. Span
    /// backgrounds still apply as they do over state styles, and foregrounds are unchanged.
    #[must_use]
    pub const fn background(mut self, background: Color) -> Self {
        self.background = Some(background);
        self
    }

    /// Natural display width of line `index`, including the trailing segment and its gap.
    fn line_width(&self, index: usize) -> usize {
        let width = self.lines.get(index).map_or(0, Line::width);
        match &self.trailing {
            Some((trailing, placement)) if index == 0 && trailing.width() > 0 => width
                .saturating_add(placement.gap)
                .saturating_add(trailing.width()),
            _ => width,
        }
    }

    /// Return this item with disabled state set.
    #[must_use]
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Visual styles for a selectable list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectableListStyles {
    /// Style filling the complete control area, including unused rows and gutter.
    pub background: Style,
    /// Styles for the integrated scrollbar.
    pub scrollbar: ScrollbarStyles,
    /// Style used for enabled inactive items.
    pub normal: Style,
    /// Style used for the focused item.
    pub focused: Style,
    /// Style used for the selected item.
    pub selected: Style,
    /// Style used for the hovered item.
    pub hovered: Style,
    /// Style used while an item is pressed.
    pub pressed: Style,
    /// Style used for disabled items or lists.
    pub disabled: Style,
}

impl Default for SelectableListStyles {
    fn default() -> Self {
        Self {
            background: Style::new(),
            scrollbar: ScrollbarStyles::default(),
            normal: Style::new(),
            focused: Style::new()
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::UNDERLINE),
            selected: Style::new().add_modifier(Modifier::BOLD),
            hovered: Style::new().add_modifier(Modifier::UNDERLINE),
            pressed: Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
            disabled: Style::new().add_modifier(Modifier::DIM),
        }
    }
}

/// Keyboard behavior for a selectable list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SelectableListKeyboardPolicy {
    /// Whether arrow keys move focus between items.
    pub arrows_move_focus: bool,
    /// Whether Home and End move to the first/last enabled item.
    pub home_end_move_focus: bool,
    /// Whether `PageUp` and `PageDown` move focus by a page, skipping disabled
    /// items. Otherwise they scroll and leave the focus where it is.
    pub page_moves_focus: bool,
    /// Whether focus wraps at list edges.
    pub wrap: bool,
    /// Whether Enter selects the focused item.
    pub enter_selects: bool,
    /// Whether Space selects the focused item.
    pub space_selects: bool,
}

impl SelectableListKeyboardPolicy {
    /// Common interactive keyboard behavior.
    #[must_use]
    pub const fn interactive() -> Self {
        Self {
            arrows_move_focus: true,
            home_end_move_focus: true,
            page_moves_focus: false,
            wrap: false,
            enter_selects: true,
            space_selects: true,
        }
    }
}

impl Default for SelectableListKeyboardPolicy {
    fn default() -> Self {
        Self::interactive()
    }
}

/// Highlight symbol behavior for selected list items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectableListHighlightPolicy {
    /// Symbol rendered before the selected item.
    pub symbol: &'static str,
    /// Whether non-selected rows reserve equivalent spacing.
    pub repeat_spacing: bool,
    /// Style of the symbol, patched over the selected row's style; `None` draws
    /// the symbol in the row style.
    pub style: Option<Style>,
}

impl SelectableListHighlightPolicy {
    /// Create a highlight policy.
    #[must_use]
    pub const fn new(symbol: &'static str, repeat_spacing: bool) -> Self {
        Self {
            symbol,
            repeat_spacing,
            style: None,
        }
    }

    /// Return this policy with the symbol drawn in `style`, patched over the
    /// selected row's style (for example an accent selection bar).
    #[must_use]
    pub const fn styled(mut self, style: Style) -> Self {
        self.style = Some(style);
        self
    }
}

impl Default for SelectableListHighlightPolicy {
    fn default() -> Self {
        Self::new(">", true)
    }
}

/// Configurable selectable-list behavior policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectableListPolicy {
    /// Mouse behavior.
    pub mouse: ComponentMousePolicy,
    /// Keyboard behavior.
    pub keyboard: SelectableListKeyboardPolicy,
    /// Highlight symbol behavior.
    pub highlight: SelectableListHighlightPolicy,
    /// Optional integrated vertical scrollbar mode.
    pub scrollbar: ScrollbarAxisLayoutMode,
}

impl SelectableListPolicy {
    /// Common interactive selectable-list behavior.
    #[must_use]
    pub const fn interactive() -> Self {
        Self {
            mouse: ComponentMousePolicy::button(),
            keyboard: SelectableListKeyboardPolicy::interactive(),
            highlight: SelectableListHighlightPolicy::new(">", true),
            scrollbar: ScrollbarAxisLayoutMode::Hidden,
        }
    }
    /// Return policy with integrated vertical scrollbar mode set.
    #[must_use]
    pub const fn scrollbar(mut self, mode: ScrollbarAxisLayoutMode) -> Self {
        self.scrollbar = mode;
        self
    }

    /// Shared scroll-view policy derived from this list policy.
    ///
    /// Keyboard scrolling is owned by the list's focus navigation and paging
    /// keys, so the shared controller handles wheel and scrollbar input only.
    #[must_use]
    pub const fn scroll_view_policy(self) -> ScrollViewPolicy {
        ScrollViewPolicy {
            keyboard: false,
            mouse_wheel: self.mouse.enabled,
            vertical_scrollbar: self.scrollbar,
            horizontal_scrollbar: ScrollbarAxisLayoutMode::Hidden,
            wheel_rows: 1,
        }
    }
}

impl Default for SelectableListPolicy {
    fn default() -> Self {
        Self::interactive()
    }
}

/// Runtime selectable-list state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectableListState {
    /// Common list interaction flags.
    pub interaction: InteractionState,
    /// Shared logical scroll state.
    pub scroll: ScrollViewState,
    selected: Option<usize>,
    focused: Option<usize>,
    hovered: Option<usize>,
    pressed: Option<usize>,
}

impl SelectableListState {
    /// Capture native caller-owned state for an in-memory control rebuild.
    /// This is not a stable wire or durable storage contract. Reapply canonical
    /// values and current keyboard focus after restoring a snapshot.
    #[must_use]
    pub fn snapshot(&self) -> serde_json::Value {
        crate::common::state_snapshot(self)
    }

    /// Restore a bounded native rebuild snapshot, including private interaction
    /// state. Malformed snapshots return an error without changing this state.
    ///
    /// # Errors
    /// Returns an error for malformed, oversized, or incompatible snapshots.
    pub fn restore_snapshot(&mut self, snapshot: &serde_json::Value) -> Result<(), String> {
        let restored = crate::common::decode_state_snapshot(snapshot)?;
        *self = restored;
        Ok(())
    }

    /// Create enabled selectable-list state.
    #[must_use]
    pub const fn new(selected: Option<usize>) -> Self {
        Self {
            interaction: InteractionState::new(),
            scroll: ScrollViewState::new(),
            selected,
            focused: selected,
            hovered: None,
            pressed: None,
        }
    }

    /// Return selected item index.
    #[must_use]
    pub const fn selected(self) -> Option<usize> {
        self.selected
    }

    /// Set selected item index.
    pub const fn set_selected(&mut self, selected: Option<usize>) {
        self.selected = selected;
    }

    /// Return focused item index.
    #[must_use]
    pub const fn focused(self) -> Option<usize> {
        self.focused
    }

    /// Set focused item index.
    pub const fn set_focused(&mut self, focused: Option<usize>) {
        self.focused = focused;
        self.interaction.focused = focused.is_some();
    }

    /// Clear pointer hover without changing focus, selection, or a pending press.
    pub const fn clear_hover(&mut self) {
        self.hovered = None;
    }

    /// Return vertical scroll offset in logical item rows.
    #[must_use]
    pub const fn vertical_scroll(self) -> u64 {
        self.scroll.vertical_offset()
    }

    /// Set vertical scroll offset in logical item rows before clamping.
    pub const fn set_vertical_scroll(&mut self, vertical_scroll: u64) {
        self.scroll.set_vertical_offset(vertical_scroll);
    }

    /// Set disabled state for the whole list.
    pub const fn set_disabled(&mut self, disabled: bool) {
        self.interaction.disabled = disabled;
        if disabled {
            self.hovered = None;
            self.pressed = None;
        }
    }
}

/// Outcome from selectable-list input handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectableListOutcome {
    /// Event was not handled.
    Ignored,
    /// Visual state changed without changing selected value.
    Redraw,
    /// Focus moved to the contained item index.
    Focused(usize),
    /// Selection changed to the contained item index.
    Selected(usize),
}

/// Configurable vertical selectable-list control.
///
/// The controller measures item rows into one stacked content node, resolves
/// the viewport through [`ScrollViewComponent::viewport_layout`], and routes
/// wheel, paging, scrollbar, and ensure-visible behavior through the shared
/// [`ScrollView`] controller against that authoritative layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectableList<'a> {
    items: &'a [SelectableListItem],
    /// The caller's revision of `items`, when it keeps one.
    items_revision: Option<u64>,
    policy: SelectableListPolicy,
    styles: SelectableListStyles,
}

impl<'a> SelectableList<'a> {
    /// Create a selectable list over caller-owned items.
    #[must_use]
    pub fn new(items: &'a [SelectableListItem]) -> Self {
        Self {
            items,
            items_revision: None,
            policy: SelectableListPolicy::default(),
            styles: SelectableListStyles::default(),
        }
    }

    /// Declare `revision` as the caller's revision of the items: it must change whenever any
    /// item's id, lines, disabled flag, trailing segment or background does. With it the rows
    /// declare a [`ComponentRevision`], so the picture cache draws them from a picture while only
    /// what surrounds them changes; without it they are painted every time the list is.
    #[must_use]
    pub const fn items_revision(mut self, revision: u64) -> Self {
        self.items_revision = Some(revision);
        self
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: SelectableListPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: SelectableListStyles) -> Self {
        self.styles = styles;
        self
    }

    /// Return required render size.
    ///
    /// The width covers the widest item plus the highlight prefix and a
    /// two-cell margin; the height is the exact stacked item height.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let prefix_width = self.prefix_width();
        let width = self
            .items
            .iter()
            .map(|item| {
                (0..item.lines.len().max(1))
                    .map(|index| item.line_width(index))
                    .max()
                    .unwrap_or(0)
                    .saturating_add(prefix_width)
            })
            .max()
            .unwrap_or(0);

        (
            u16::try_from(width).unwrap_or(u16::MAX).saturating_add(2),
            u16_saturating(self.total_height()),
        )
    }

    /// Shared scroll controller configured from this list's policy and styles.
    #[must_use]
    pub const fn scroll_view(&self) -> ScrollView {
        ScrollView::new()
            .policy(self.policy.scroll_view_policy())
            .scrollbar_styles(self.styles.scrollbar)
    }

    /// Content viewport after reserving the integrated scrollbar gutter.
    #[must_use]
    pub const fn content_area(&self, area: Rect) -> Rect {
        self.scroll_view().content_area(area)
    }

    /// Resolve the authoritative list layout for one terminal area.
    ///
    /// The result has the shape produced by [`Component::layout`] for
    /// [`SelectableListComponent`]: the list node contains one scroll viewport
    /// child whose single child is the stacked item content.
    #[must_use]
    pub fn layout(&self, id: &LayoutId, area: Rect) -> LayoutNode {
        self.layout_with(id, Constraints::tight(area.size()))
    }

    /// Return maximum vertical scroll offset for this area.
    #[must_use]
    pub fn max_vertical_scroll(&self, area: Rect) -> u64 {
        resolved_viewport(&self.layout(&LayoutId::new("list"), area))
            .map_or(0, ScrollView::max_vertical_offset)
    }

    /// Clamp caller-owned state to valid scroll bounds for this area.
    pub fn clamp_state(&self, area: Rect, state: &mut SelectableListState) {
        let layout = self.layout(&LayoutId::new("list"), area);
        if let Some(viewport) = resolved_viewport(&layout) {
            self.scroll_view().reconcile(viewport, &mut state.scroll);
        }
    }

    /// Scroll the minimum amount that shows item `index` in `area`.
    pub fn reveal(&self, area: Rect, state: &mut SelectableListState, index: usize) {
        let layout = self.layout(&LayoutId::new("list"), area);
        if let Some(viewport) = resolved_viewport(&layout) {
            self.ensure_visible(viewport, state, index);
        }
    }

    /// Offer one event to a type-to-find query, moving the focus to the item it finds.
    ///
    /// Items are found by their first line. Returns [`SelectableListOutcome::Ignored`] when
    /// the event types nothing: handle it with [`Self::handle_event`] then. A typed character
    /// that finds nothing is [`SelectableListOutcome::Redraw`]. See [`crate::type_to_find`].
    pub fn type_to_find(
        &self,
        area: Rect,
        state: &mut SelectableListState,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
    ) -> SelectableListOutcome {
        let layout = self.layout(&LayoutId::new("list"), area);
        self.type_to_find_with_layout(&layout, state, finder, event, now)
    }

    pub(crate) fn type_to_find_with_layout(
        &self,
        layout: &LayoutNode,
        state: &mut SelectableListState,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
    ) -> SelectableListOutcome {
        if state.interaction.disabled || !self.layout_matches_items(layout) {
            return SelectableListOutcome::Ignored;
        }
        let Some(viewport) = resolved_viewport(layout) else {
            return SelectableListOutcome::Ignored;
        };
        let found = finder.handle_event(
            event,
            now,
            state.focused.or(state.selected),
            self.items.len(),
            |index| {
                let item = &self.items[index];
                (!item.disabled).then(|| {
                    item.lines
                        .first()
                        .map_or_else(String::new, Line::plain_text)
                })
            },
        );
        match found {
            TypeToFindOutcome::Ignored => SelectableListOutcome::Ignored,
            TypeToFindOutcome::Unmatched => SelectableListOutcome::Redraw,
            TypeToFindOutcome::Matched(index) => self.focus_index(viewport, state, index),
        }
    }

    /// Paint visible item rows and the integrated scrollbar through a scoped
    /// local-coordinate context; `area` is expressed in that context's
    /// coordinates.
    ///
    /// Item rows fill their complete width with `fallback` patched by the
    /// item style; content that lies outside the viewport clip is dropped by
    /// the context rather than by this primitive.
    pub fn paint(
        &self,
        area: Rect,
        state: &SelectableListState,
        fallback: Style,
        cx: &mut PaintCx<'_, '_>,
    ) {
        if area.is_empty() {
            return;
        }
        let layout = self.layout(&LayoutId::new("list"), area);
        self.paint_layout(&layout, area, state, fallback, cx);
    }

    pub(crate) fn paint_layout(
        &self,
        layout: &LayoutNode,
        area: Rect,
        state: &SelectableListState,
        fallback: Style,
        cx: &mut PaintCx<'_, '_>,
    ) {
        let Some(viewport) = resolved_viewport(layout) else {
            return;
        };
        let mut state = *state;
        self.scroll_view().reconcile(viewport, &mut state.scroll);
        let local = Rect::new(0, 0, area.width, area.height);
        let content_area = self.content_area(local);
        cx.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::terminal(local),
            |cx| {
                if let Some(surface) = layout.children.get(1) {
                    bmux_tui::composition::Surface::new(bmux_tui::composition::Stack::new())
                        .background(fallback)
                        .paint(&surface.node, cx);
                }
                cx.with_child(
                    i32::from(content_area.x),
                    i64::from(content_area.y),
                    LocalRect::new(0, 0, content_area.width, content_area.height),
                    |cx| {
                        let rows = ScrollViewComponent::new(
                            viewport.id.clone(),
                            viewport.size,
                            state.scroll,
                            ItemRows {
                                list: self,
                                id: content_id_of(viewport),
                                state,
                                fallback,
                                offset: state.scroll.vertical_offset(),
                                viewport_height: viewport.size.height,
                            },
                        );
                        cx.paint_retained_at(&rows, 0, 0, viewport);
                    },
                );
                self.scroll_view()
                    .paint_scrollbars(local, viewport, &state.scroll, cx);
            },
        );
    }

    /// Return visible hit regions keyed by stable item id for tests/semantics.
    ///
    /// `area` is the complete list rectangle; regions are reported inside its
    /// content viewport after the current scroll offset and are clipped to
    /// the viewport bottom.
    #[must_use]
    pub fn visible_semantic_regions(
        &self,
        area: Rect,
        state: &SelectableListState,
    ) -> Vec<HitRegion<&'a str>> {
        let layout = self.layout(&LayoutId::new("list"), area);
        self.visible_semantic_regions_with_layout(&layout, area, state)
    }

    pub(crate) fn visible_semantic_regions_with_layout(
        &self,
        layout: &LayoutNode,
        area: Rect,
        state: &SelectableListState,
    ) -> Vec<HitRegion<&'a str>> {
        let mut state = *state;
        let Some(viewport) = resolved_viewport(layout) else {
            return Vec::new();
        };
        self.scroll_view().reconcile(viewport, &mut state.scroll);
        let Some(content) = viewport.children.first() else {
            return Vec::new();
        };
        self.visible_hit_regions(&content.node, self.content_area(area), &state)
            .into_iter()
            .filter_map(|region| {
                self.items
                    .get(region.key)
                    .map(|item| HitRegion::new(item.id.as_str(), region.rect))
            })
            .collect()
    }

    /// Return stable item id at a point, if any visible item contains it.
    #[must_use]
    pub fn semantic_id_at(
        &self,
        area: Rect,
        state: &SelectableListState,
        point: bmux_tui::geometry::Point,
    ) -> Option<&'a str> {
        let regions = self.visible_semantic_regions(area, state);
        hit_region_at(&regions, point).map(|region| region.key)
    }

    /// Handle one input event against the terminal rectangle the list was
    /// painted into.
    pub fn handle_event(
        &self,
        area: Rect,
        state: &mut SelectableListState,
        event: &Event,
    ) -> SelectableListOutcome {
        let layout = self.layout(&LayoutId::new("list"), area);
        self.handle_event_with_layout(&layout, area, state, event)
    }

    pub(crate) fn handle_event_with_layout(
        &self,
        layout: &LayoutNode,
        area: Rect,
        state: &mut SelectableListState,
        event: &Event,
    ) -> SelectableListOutcome {
        if matches!(
            event,
            Event::Focus(bmux_tui::event::FocusEvent::Lost) | Event::Resize(_)
        ) {
            let changed = state.pressed.take().is_some() | state.hovered.take().is_some();
            return if changed {
                SelectableListOutcome::Redraw
            } else {
                SelectableListOutcome::Ignored
            };
        }
        if !self.layout_matches_items(layout) {
            state.pressed = None;
            state.hovered = None;
            return SelectableListOutcome::Redraw;
        }
        let pointer_state = (state.pressed, state.hovered);
        self.normalize_state(state);
        let pointer_changed = pointer_state != (state.pressed, state.hovered);
        let fallback = if pointer_changed {
            SelectableListOutcome::Redraw
        } else {
            SelectableListOutcome::Ignored
        };
        if state.interaction.disabled {
            return fallback;
        }
        let Some(viewport) = resolved_viewport(layout) else {
            return fallback;
        };
        self.scroll_view().reconcile(viewport, &mut state.scroll);
        let outcome = match event {
            Event::Key(stroke) => self.handle_key(viewport, state, *stroke),
            Event::Mouse(mouse) => self.handle_mouse(viewport, area, state, *mouse),
            Event::Resize(_) | Event::Paste(_) | Event::Focus(_) | Event::Tick | Event::User(_) => {
                SelectableListOutcome::Ignored
            }
        };
        if pointer_changed && outcome == SelectableListOutcome::Ignored {
            SelectableListOutcome::Redraw
        } else {
            outcome
        }
    }

    pub(crate) fn layout_with(&self, id: &LayoutId, constraints: Constraints) -> LayoutNode {
        self.layout_with_cx(id, constraints, &mut LayoutCx::new())
    }

    fn layout_with_cx(
        &self,
        id: &LayoutId,
        constraints: Constraints,
        cx: &mut LayoutCx,
    ) -> LayoutNode {
        let scroll_view = self.scroll_view();
        let (natural_width, _) = self.size();
        let width = constraints
            .constrain(LogicalSize::new(natural_width.into(), 0))
            .width;
        // Gutter reservation depends only on policy and outer width, so resolve
        // it against a tall probe rectangle before the height is known.
        let probe = scroll_view.content_area(Rect::new(
            0,
            0,
            width.try_into().unwrap_or(u16::MAX),
            u16::MAX,
        ));
        let content = self.content_layout(content_id(id), probe.width);
        let size = constraints.constrain(LogicalSize::new(width, content.size.height));
        let content_area = scroll_view.content_area(local_area_of(size));
        let viewport = ScrollViewComponent::viewport_layout(
            viewport_id(id),
            LogicalSize::new(
                content_area.width.into(),
                u64::try_from(usize::from(content_area.height)).unwrap_or(u64::MAX),
            ),
            content,
        );
        LayoutNode::with_children(
            id.clone(),
            size,
            vec![
                ChildLayout::new(
                    u64::try_from(usize::from(content_area.x)).unwrap_or(u64::MAX),
                    u64::try_from(usize::from(content_area.y)).unwrap_or(u64::MAX),
                    viewport,
                ),
                ChildLayout::new(
                    0,
                    0,
                    bmux_tui::composition::Surface::new(bmux_tui::composition::Stack::new())
                        .layout(
                            Constraints::new(
                                size.width,
                                size.width,
                                size.height,
                                Some(size.height),
                            ),
                            cx,
                        ),
                ),
            ],
        )
        .with_metadata(LayoutMetadata::new().semantic("list"))
    }

    /// Exact stacked item content at one content width.
    fn content_layout(&self, id: LayoutId, width: u16) -> LayoutNode {
        let mut y = 0u64;
        let children = self
            .items
            .iter()
            .map(|item| {
                let child = ChildLayout::new(
                    0,
                    y,
                    LayoutNode::leaf(
                        LayoutId::new(format!("{}.{}", id.as_str(), item.id)),
                        LogicalSize::new(width.into(), item.height()),
                    ),
                );
                y = y.saturating_add(item.height());
                child
            })
            .collect();
        LayoutNode::with_children(id, LogicalSize::new(width.into(), y), children)
    }

    fn line(
        &self,
        index: usize,
        item: &SelectableListItem,
        line_index: usize,
        state: SelectableListState,
        width: usize,
    ) -> Line {
        let mut style = self.style_for(index, item, state);
        if let Some(background) = item.background {
            style = style.bg(background);
        }
        let interaction_styled = state.interaction.disabled
            || item.disabled
            || state.pressed == Some(index)
            || (state.interaction.focused && state.focused == Some(index))
            || state.hovered == Some(index)
            || state.selected == Some(index);
        let mut spans = Vec::new();
        let prefix = if line_index == 0 && state.selected == Some(index) {
            self.policy.highlight.symbol.to_string()
        } else if self.policy.highlight.repeat_spacing {
            " ".repeat(display_width(self.policy.highlight.symbol))
        } else {
            String::new()
        };
        if !prefix.is_empty() || self.policy.highlight.repeat_spacing {
            match self.policy.highlight.style {
                Some(symbol_style) if line_index == 0 && state.selected == Some(index) => {
                    spans.push(Span::styled(prefix, style.patch(symbol_style)));
                    spans.push(Span::styled(" ", style));
                }
                _ => spans.push(Span::styled(format!("{prefix} "), style)),
            }
        }
        let content = item.lines.get(line_index).cloned().unwrap_or_default();
        let content = match &item.trailing {
            Some((trailing, placement)) if line_index == 0 => content.with_trailing(
                trailing,
                width.saturating_sub(self.prefix_width()),
                *placement,
            ),
            _ => content,
        };
        // A label too long for the row ends in an ellipsis rather than being cut silently.
        let available = width.saturating_sub(self.prefix_width());
        let content = if content.width() > available && available >= 2 {
            content.truncate(available)
        } else {
            content
        };
        spans.extend(content.spans.iter().map(|span| {
            // Interaction colors must remain visible over rich labels; inactive
            // rows retain their caller-supplied accents. Modifiers compose.
            let style = if interaction_styled {
                span.style.patch(style)
            } else {
                style.patch(span.style)
            };
            Span::styled(span.content.clone(), style)
        }));
        Line::from_spans(spans)
    }

    pub(crate) fn prefix_width(&self) -> usize {
        if self.policy.highlight.repeat_spacing || !self.policy.highlight.symbol.is_empty() {
            display_width(self.policy.highlight.symbol).saturating_add(1)
        } else {
            0
        }
    }

    fn style_for(
        &self,
        index: usize,
        item: &SelectableListItem,
        state: SelectableListState,
    ) -> Style {
        if state.interaction.disabled || item.disabled {
            self.styles.disabled
        } else if state.pressed == Some(index) {
            self.styles.pressed
        } else if state.interaction.focused && state.focused == Some(index) {
            if state.selected == Some(index) {
                // On the selection's own colors, focus adds only its non-color cue: its
                // foreground and surface would hide the selection (or the text on it).
                self.styles
                    .selected
                    .add_modifier(self.styles.focused.modifiers)
            } else {
                self.styles.normal.patch(self.styles.focused)
            }
        } else if state.hovered == Some(index) {
            self.styles.hovered
        } else if state.selected == Some(index) {
            self.styles.selected
        } else {
            self.styles.normal
        }
    }

    fn handle_key(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        stroke: KeyStroke,
    ) -> SelectableListOutcome {
        if !stroke.modifiers.is_empty() {
            return SelectableListOutcome::Ignored;
        }
        let page = i64::try_from(viewport.size.height.max(1)).unwrap_or(i64::MAX);
        match stroke.key {
            KeyCode::Up if self.policy.keyboard.arrows_move_focus => {
                self.move_focus(viewport, state, Direction::Previous)
            }
            KeyCode::Down if self.policy.keyboard.arrows_move_focus => {
                self.move_focus(viewport, state, Direction::Next)
            }
            KeyCode::Home if self.policy.keyboard.home_end_move_focus => {
                self.focus_edge(viewport, state, true)
            }
            KeyCode::End if self.policy.keyboard.home_end_move_focus => {
                self.focus_edge(viewport, state, false)
            }
            KeyCode::Enter if self.policy.keyboard.enter_selects => {
                self.select_focused(viewport, state)
            }
            KeyCode::Space | KeyCode::Char(' ') if self.policy.keyboard.space_selects => {
                self.select_focused(viewport, state)
            }
            KeyCode::PageUp | KeyCode::PageDown if self.policy.keyboard.page_moves_focus => {
                self.page_focus(viewport, state, stroke.key == KeyCode::PageDown)
            }
            KeyCode::PageUp => Self::scroll_by(viewport, state, page.saturating_neg()),
            KeyCode::PageDown => Self::scroll_by(viewport, state, page),
            KeyCode::Char(_)
            | KeyCode::Enter
            | KeyCode::Tab
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Escape
            | KeyCode::Space
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Insert
            | KeyCode::F(_) => SelectableListOutcome::Ignored,
        }
    }

    fn handle_mouse(
        &self,
        viewport: &LayoutNode,
        area: Rect,
        state: &mut SelectableListState,
        mouse: MouseEvent,
    ) -> SelectableListOutcome {
        if !self.policy.mouse.enabled {
            return SelectableListOutcome::Ignored;
        }
        let scroll_view = self.scroll_view();
        let event = Event::Mouse(mouse);
        let scrollbar =
            scroll_view.handle_scrollbar_event(area, viewport, &mut state.scroll, &event);
        if scrollbar != ScrollViewOutcome::Ignored || state.scroll.dragging_scrollbar() {
            return SelectableListOutcome::Redraw;
        }
        let content_area = self.content_area(area);
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            // The whole area, so the wheel also scrolls over the scrollbar's gutter.
            return scroll_outcome(scroll_view.handle_event(
                area,
                viewport,
                &mut state.scroll,
                &event,
            ));
        }
        let hit = viewport
            .children
            .first()
            .and_then(|content| self.hit_index(&content.node, content_area, state, mouse));
        match mouse.kind {
            MouseEventKind::Move if self.policy.mouse.hover => Self::hover(state, hit),
            MouseEventKind::Down(MouseButton::Left) if self.policy.mouse.click => {
                Self::press(state, hit)
            }
            MouseEventKind::Up(MouseButton::Left) => self.release(viewport, state, hit),
            MouseEventKind::Drag(MouseButton::Left) if self.policy.mouse.click => {
                Self::drag(state, hit)
            }
            MouseEventKind::Down(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight
            | MouseEventKind::Move => SelectableListOutcome::Ignored,
        }
    }

    fn hover(state: &mut SelectableListState, hit: Option<usize>) -> SelectableListOutcome {
        if state.hovered == hit {
            SelectableListOutcome::Ignored
        } else {
            state.hovered = hit;
            SelectableListOutcome::Redraw
        }
    }

    const fn press(state: &mut SelectableListState, hit: Option<usize>) -> SelectableListOutcome {
        let Some(index) = hit else {
            return if state.pressed.take().is_some() {
                SelectableListOutcome::Redraw
            } else {
                SelectableListOutcome::Ignored
            };
        };
        state.pressed = Some(index);
        state.hovered = Some(index);
        state.set_focused(Some(index));
        SelectableListOutcome::Redraw
    }

    fn release(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        hit: Option<usize>,
    ) -> SelectableListOutcome {
        let was_pressed = state.pressed;
        state.pressed = None;
        if self.policy.mouse.click
            && let Some(index) = hit.filter(|hit_index| was_pressed == Some(*hit_index))
        {
            return self.select_index(viewport, state, index);
        }
        if was_pressed.is_some() {
            SelectableListOutcome::Redraw
        } else {
            SelectableListOutcome::Ignored
        }
    }

    fn drag(state: &mut SelectableListState, hit: Option<usize>) -> SelectableListOutcome {
        let pressed = if state.pressed.is_some() { hit } else { None };
        if state.hovered == hit && state.pressed == pressed {
            SelectableListOutcome::Ignored
        } else {
            state.hovered = hit;
            state.pressed = pressed;
            SelectableListOutcome::Redraw
        }
    }

    fn scroll_by(
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        delta: i64,
    ) -> SelectableListOutcome {
        scroll_outcome(ScrollView::scroll_vertical_by(
            viewport,
            &mut state.scroll,
            delta,
        ))
    }

    fn move_focus(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        direction: Direction,
    ) -> SelectableListOutcome {
        let current = state
            .focused
            .or(state.selected)
            .or_else(|| self.items.iter().position(|item| !item.disabled));
        let Some(current) = current else {
            return SelectableListOutcome::Ignored;
        };
        let Some(next) = self.next_enabled(current, direction) else {
            return SelectableListOutcome::Ignored;
        };
        if next == current {
            return SelectableListOutcome::Ignored;
        }
        state.set_focused(Some(next));
        self.ensure_visible(viewport, state, next);
        SelectableListOutcome::Focused(next)
    }

    fn page_focus(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        forward: bool,
    ) -> SelectableListOutcome {
        crate::row_navigation::page(
            self.items.len(),
            state.focused.or(state.selected),
            forward,
            viewport.size.height,
            |index| self.items[index].height(),
            |index| self.is_enabled_item(index),
        )
        .map_or(SelectableListOutcome::Ignored, |index| {
            self.focus_index(viewport, state, index)
        })
    }

    fn focus_index(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        index: usize,
    ) -> SelectableListOutcome {
        state.set_focused(Some(index));
        self.ensure_visible(viewport, state, index);
        SelectableListOutcome::Focused(index)
    }

    fn focus_edge(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        first: bool,
    ) -> SelectableListOutcome {
        let next = if first {
            crate::row_navigation::first(self.items.len(), |index| !self.items[index].disabled)
        } else {
            crate::row_navigation::last(self.items.len(), |index| !self.items[index].disabled)
        };
        let Some(index) = next else {
            return SelectableListOutcome::Ignored;
        };
        if state.focused == Some(index) {
            SelectableListOutcome::Ignored
        } else {
            state.set_focused(Some(index));
            self.ensure_visible(viewport, state, index);
            SelectableListOutcome::Focused(index)
        }
    }

    fn select_focused(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
    ) -> SelectableListOutcome {
        let index = state
            .focused
            .or(state.selected)
            .or_else(|| self.items.iter().position(|item| !item.disabled));
        let Some(index) = index else {
            return SelectableListOutcome::Ignored;
        };
        self.select_index(viewport, state, index)
    }

    fn select_index(
        &self,
        viewport: &LayoutNode,
        state: &mut SelectableListState,
        index: usize,
    ) -> SelectableListOutcome {
        if !self.is_enabled_item(index) || state.selected == Some(index) {
            return SelectableListOutcome::Ignored;
        }
        state.selected = Some(index);
        state.set_focused(Some(index));
        self.ensure_visible(viewport, state, index);
        SelectableListOutcome::Selected(index)
    }

    fn ensure_visible(&self, viewport: &LayoutNode, state: &mut SelectableListState, index: usize) {
        if viewport.size.height == 0 {
            return;
        }
        let start = self.item_start(index);
        let height = self.items.get(index).map_or(0, SelectableListItem::height);
        self.scroll_view()
            .ensure_visible(viewport, &mut state.scroll, start, height);
    }

    fn item_start(&self, index: usize) -> u64 {
        self.items
            .iter()
            .take(index)
            .map(SelectableListItem::height)
            .sum()
    }

    fn next_enabled(&self, current: usize, direction: Direction) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        let mut index = current;
        for _ in 0..self.items.len() {
            index = match direction {
                Direction::Previous if index == 0 && self.policy.keyboard.wrap => {
                    self.items.len().saturating_sub(1)
                }
                Direction::Previous if index == 0 => return Some(current),
                Direction::Previous => index.saturating_sub(1),
                Direction::Next if index.saturating_add(1) >= self.items.len() => {
                    if self.policy.keyboard.wrap {
                        0
                    } else {
                        return Some(current);
                    }
                }
                Direction::Next => index.saturating_add(1),
            };
            if self.is_enabled_item(index) {
                return Some(index);
            }
        }
        Some(current)
    }

    fn hit_index(
        &self,
        content: &LayoutNode,
        area: Rect,
        state: &SelectableListState,
        mouse: MouseEvent,
    ) -> Option<usize> {
        let regions = self.visible_hit_regions(content, area, state);
        let index = hit_region_at(&regions, mouse.position)?.key;
        if self.is_enabled_item(index) {
            Some(index)
        } else {
            None
        }
    }

    /// Visible item rectangles inside the content viewport `area` after
    /// applying the logical scroll offset. Rows above the offset are skipped
    /// exactly and the final visible item is clipped to the viewport bottom.
    pub(crate) fn layout_matches_items(&self, layout: &LayoutNode) -> bool {
        resolved_viewport(layout)
            .and_then(|viewport| viewport.children.first())
            .is_some_and(|content| self.content_matches_items(&content.node))
    }

    fn content_matches_items(&self, content: &LayoutNode) -> bool {
        content.children.len() == self.items.len()
            && content
                .children
                .iter()
                .zip(self.items)
                .all(|(child, item)| {
                    child.node.id.as_str() == format!("{}.{}", content.id.as_str(), item.id)
                        && child.node.size.height == item.height()
                })
    }

    fn visible_hit_regions(
        &self,
        content: &LayoutNode,
        area: Rect,
        state: &SelectableListState,
    ) -> Vec<HitRegion<usize>> {
        if !self.content_matches_items(content) {
            return Vec::new();
        }
        let offset = state.scroll.vertical_offset();
        let viewport_end = offset.saturating_add(u64::from(area.height));
        let mut regions = Vec::new();
        for (index, child) in content.children.iter().enumerate() {
            let start = child.y;
            let end = start.saturating_add(child.node.size.height);
            if end <= offset {
                continue;
            }
            if start >= viewport_end {
                break;
            }
            let visible_start = start.max(offset);
            let visible_end = end.min(viewport_end);
            let height = visible_end.saturating_sub(visible_start);
            if height > 0 {
                regions.push(HitRegion::new(
                    index,
                    Rect::new(
                        area.x,
                        area.y
                            .saturating_add(u16_saturating(visible_start.saturating_sub(offset))),
                        area.width,
                        u16_saturating(height),
                    ),
                ));
            }
        }
        regions
    }

    fn total_height(&self) -> u64 {
        self.items.iter().map(SelectableListItem::height).sum()
    }

    fn normalize_state(&self, state: &mut SelectableListState) {
        if state.interaction.disabled || !self.policy.mouse.enabled {
            state.pressed = None;
            state.hovered = None;
        }
        if state
            .selected
            .is_some_and(|index| index >= self.items.len())
        {
            state.selected = None;
        }
        if state.focused.is_some_and(|index| index >= self.items.len()) {
            state.set_focused(None);
        }
        if state
            .hovered
            .is_some_and(|index| !self.is_enabled_item(index))
        {
            state.hovered = None;
        }
        if state
            .pressed
            .is_some_and(|index| !self.is_enabled_item(index))
        {
            state.pressed = None;
        }
    }

    fn is_enabled_item(&self, index: usize) -> bool {
        self.items.get(index).is_some_and(|item| !item.disabled)
    }
}

/// Measured stacked item rows painted in content-local coordinates.
///
/// The rows are the single child of the shared scroll viewport, so the
/// viewport translation and clip decide which rows reach the buffer. Painting
/// is bounded to the rows that intersect the viewport.
struct ItemRows<'a, 'list> {
    list: &'list SelectableList<'a>,
    id: LayoutId,
    state: SelectableListState,
    fallback: Style,
    offset: u64,
    viewport_height: u64,
}

impl Component for ItemRows<'_, '_> {
    /// Declared only from the caller's [`SelectableList::items_revision`]: the rows paint the
    /// items, which the list cannot afford to hash every frame.
    fn revision(&self) -> ComponentRevision {
        let Some(items) = self.list.items_revision else {
            return ComponentRevision::default();
        };
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut layout);
        items.hash(&mut layout);
        self.list.policy.highlight.symbol.hash(&mut layout);
        self.list.policy.highlight.repeat_spacing.hash(&mut layout);
        let mut paint = std::collections::hash_map::DefaultHasher::new();
        items.hash(&mut paint);
        crate::common::hash_text(
            format_args!(
                "{:?}{:?}{:?}{:?}",
                self.list.policy, self.list.styles, self.state, self.fallback
            ),
            &mut paint,
        );
        self.offset.hash(&mut paint);
        self.viewport_height.hash(&mut paint);
        ComponentRevision::new(layout.finish(), paint.finish())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        self.list.content_layout(
            self.id.clone(),
            constraints.max_width().try_into().unwrap_or(u16::MAX),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        // A retained layout from another item revision must not reinterpret
        // positional indexes as different stable rows. The caller must relayout.
        if !self.list.content_matches_items(layout) {
            return;
        }
        let width = layout.size.width;
        let end = self.offset.saturating_add(self.viewport_height);
        for (index, child) in layout.children.iter().enumerate() {
            let Some(item) = self.list.items.get(index) else {
                continue;
            };
            if child.y >= end {
                break;
            }
            let first_line = self
                .offset
                .saturating_sub(child.y)
                .min(child.node.size.height);
            let last_line = end.saturating_sub(child.y).min(child.node.size.height);
            let fallback = item
                .background
                .map_or(self.fallback, |background| self.fallback.bg(background));
            // A selected, focused, hovered or pressed row's highlight (its background, or
            // reverse video without colors) spans the row, not just its text.
            let row_style = self.list.style_for(index, item, self.state);
            let fallback = if item.background.is_none() && row_style != self.list.styles.normal {
                let mut highlight = Style::new();
                highlight.bg = row_style.bg;
                fallback.patch(
                    highlight.add_modifier(row_style.modifiers.intersection(Modifier::REVERSED)),
                )
            } else {
                fallback
            };
            for line_index in first_line..last_line {
                let row = child.y.saturating_add(line_index);
                cx.write_line_with_fallback_style(
                    LocalRect::new(
                        0,
                        i64::try_from(row).unwrap_or(i64::MAX),
                        width.try_into().unwrap_or(u16::MAX),
                        1,
                    ),
                    &self.list.line(
                        index,
                        item,
                        usize::try_from(line_index).unwrap_or(usize::MAX),
                        self.state,
                        usize::try_from(width).unwrap_or(usize::MAX),
                    ),
                    fallback,
                );
            }
        }
    }
}

/// Canonical component-lifecycle selectable list.
///
/// The component measures the exact stacked item height at the constrained
/// width, paints complete item rows and the integrated scrollbar through the
/// scoped paint context, and registers one composite roving-focus region plus
/// one visible item region per stable item id. Interaction state remains
/// caller-owned through an interior-mutable `Cell`.
pub struct SelectableListComponent<'a, 'state> {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    id: LayoutId,
    list: SelectableList<'a>,
    state: &'state Cell<SelectableListState>,
    fallback: Option<Style>,
}

impl<'a, 'state> SelectableListComponent<'a, 'state> {
    /// Override pointer presentation without changing input routing or mouse policy.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Reveal the current focus using the measured list viewport and shared
    /// scroll controller. Call after semantic navigation, before painting the
    /// same layout. No content measurement is performed here.
    pub fn reveal_focus(&self, layout: &LayoutNode) {
        if !self.list.layout_matches_items(layout) {
            return;
        }
        let Some(viewport) = resolved_viewport(layout) else {
            return;
        };
        let mut state = self.state.get();
        if let Some(index) = state.focused() {
            self.list.ensure_visible(viewport, &mut state, index);
        }
        self.state.set(state);
    }

    /// Dispatch through resolved component geometry while retaining selection details.
    pub fn handle_event(
        &self,
        event: &Event,
        layout: &LayoutNode,
        cx: &mut EventCx<'_>,
    ) -> SelectableListOutcome {
        let Some(event) = crate::common::local_control_event(
            event,
            cx,
            layout,
            self.state.get().scroll.dragging_scrollbar(),
        ) else {
            return SelectableListOutcome::Ignored;
        };
        let area = local_area_of(layout.size);
        let mut state = self.state.get();
        let outcome = self
            .list
            .handle_event_with_layout(layout, area, &mut state, &event);
        self.state.set(state);
        outcome
    }

    /// Offer one event to a type-to-find query through resolved component geometry. See
    /// [`SelectableList::type_to_find`].
    pub fn type_to_find(
        &self,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
        layout: &LayoutNode,
    ) -> SelectableListOutcome {
        let mut state = self.state.get();
        let outcome = self
            .list
            .type_to_find_with_layout(layout, &mut state, finder, event, now);
        self.state.set(state);
        outcome
    }

    /// Create a selectable list with stable identity and caller-owned state.
    #[must_use]
    pub fn new(
        id: impl Into<LayoutId>,
        items: &'a [SelectableListItem],
        state: &'state Cell<SelectableListState>,
    ) -> Self {
        Self {
            id: id.into(),
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            list: SelectableList::new(items),
            state,
            fallback: None,
        }
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: SelectableListPolicy) -> Self {
        self.list.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: SelectableListStyles) -> Self {
        self.list.styles = styles;
        self
    }

    /// Declare the caller's revision of the items ([`SelectableList::items_revision`]): the
    /// list's own revision then uses it instead of hashing every item's text, and its rows are
    /// drawn from a picture while only what surrounds them changes.
    #[must_use]
    pub const fn items_revision(mut self, revision: u64) -> Self {
        self.list = self.list.items_revision(revision);
        self
    }

    /// Override the row fill style; defaults to the configured background style.
    #[must_use]
    pub const fn fallback_style(mut self, fallback: Style) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Stable identity of the shared scroll viewport.
    #[must_use]
    pub fn viewport_id(&self) -> LayoutId {
        viewport_id(&self.id)
    }

    /// Stable identity of the measured item content.
    #[must_use]
    pub fn content_id(&self) -> LayoutId {
        content_id(&self.id)
    }

    /// Stable semantic identifier for one contained item.
    fn item_id(&self, item: &SelectableListItem) -> String {
        format!("{}.{}", self.id.as_str(), item.id)
    }
}

impl Component for SelectableListComponent<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut layout);
        if let Some(items) = self.list.items_revision {
            items.hash(&mut layout);
        } else {
            for item in self.list.items {
                item.id.hash(&mut layout);
                item.lines.len().hash(&mut layout);
                for line in &item.lines {
                    format!("{line:?}").hash(&mut layout);
                }
                format!("{:?}", item.trailing).hash(&mut layout);
            }
        }
        self.list.policy.highlight.symbol.hash(&mut layout);
        self.list.policy.highlight.repeat_spacing.hash(&mut layout);
        self.list.policy.scrollbar.hash(&mut layout);

        let mut paint = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", self.pointer_intent).hash(&mut paint);
        format!("{:?}", self.list.policy.mouse).hash(&mut paint);
        if let Some(items) = self.list.items_revision {
            items.hash(&mut paint);
        } else {
            for item in self.list.items {
                item.disabled.hash(&mut paint);
                item.background.hash(&mut paint);
            }
        }
        format!("{:?}", self.list.styles).hash(&mut paint);
        self.list.policy.highlight.style.hash(&mut paint);
        format!("{:?}", self.fallback).hash(&mut paint);
        format!("{:?}", self.state.get()).hash(&mut paint);
        ComponentRevision::new(layout.finish(), paint.finish())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        self.list.layout_with_cx(&self.id, constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let area = local_area_of(layout.size);
        if area.is_empty() {
            return;
        }
        let state = self.state.get();
        cx.push_hit(
            SceneRegion::new(self.id.as_str(), area)
                .role(HitRole::ListItem)
                .pointer_intent(self.pointer_intent)
                .pointer_events(self.list.policy.mouse.enabled)
                .hoverable(self.list.policy.mouse.enabled && self.list.policy.mouse.hover)
                .focusable(true)
                .enabled(!state.interaction.disabled),
        );
        let content_area = self.list.content_area(area);
        let Some(viewport) = resolved_viewport(layout) else {
            return;
        };
        let Some(content) = viewport.children.first() else {
            return;
        };
        let mut state = state;
        self.list
            .scroll_view()
            .reconcile(viewport, &mut state.scroll);
        for region in self
            .list
            .visible_hit_regions(&content.node, content_area, &state)
        {
            let Some(item) = self.list.items.get(region.key) else {
                continue;
            };
            let item_id = self.item_id(item);
            cx.push_hit(
                SceneRegion::new(item_id.clone(), region.rect)
                    .role(HitRole::ListItem)
                    .pointer_intent(self.pointer_intent)
                    .pointer_events(self.list.policy.mouse.enabled)
                    .hoverable(self.list.policy.mouse.enabled && self.list.policy.mouse.hover)
                    .enabled(!state.interaction.disabled && !item.disabled),
            );
            cx.push_semantic(SemanticRegion::new(item_id, region.rect, "list-item"));
        }
        self.list.paint_layout(
            layout,
            area,
            &state,
            self.fallback.unwrap_or(self.list.styles.background),
            cx,
        );
        cx.push_semantic(SemanticRegion::new(self.id.as_str(), area, "list"));
        cx.push_damage(LocalRect::new(0, 0, area.width, area.height));
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        match self.handle_event(event, layout, cx) {
            SelectableListOutcome::Ignored => EventOutcome::Ignored,
            SelectableListOutcome::Redraw
            | SelectableListOutcome::Focused(_)
            | SelectableListOutcome::Selected(_) => EventOutcome::Redraw,
        }
    }
}

impl crate::scroll_view::ScrollSource for Cell<SelectableListState> {
    fn scroll_state(&self) -> ScrollViewState {
        self.get().scroll
    }

    fn set_scroll_state(&self, scroll: ScrollViewState) {
        let mut state = self.get();
        state.scroll = scroll;
        self.set(state);
    }
}

/// Layout identity of the scroll viewport inside the list laid out as `id`, for chrome
/// that scrolls the list from outside it (see
/// [`crate::pane::PaneComponent::border_scrollbar`]).
#[must_use]
pub fn list_viewport_id(id: &LayoutId) -> LayoutId {
    viewport_id(id)
}

/// Resolve the shared scroll viewport node inside a list layout.
fn resolved_viewport(layout: &LayoutNode) -> Option<&LayoutNode> {
    layout.children.first().map(|child| &child.node)
}

/// Identity of the measured content already resolved inside a viewport node.
fn content_id_of(viewport: &LayoutNode) -> LayoutId {
    viewport.children.first().map_or_else(
        || LayoutId::new("list.content"),
        |child| child.node.id.clone(),
    )
}

fn viewport_id(id: &LayoutId) -> LayoutId {
    LayoutId::new(format!("{}.viewport", id.as_str()))
}

fn content_id(id: &LayoutId) -> LayoutId {
    LayoutId::new(format!("{}.content", id.as_str()))
}

const fn scroll_outcome(outcome: ScrollViewOutcome) -> SelectableListOutcome {
    match outcome {
        ScrollViewOutcome::Ignored => SelectableListOutcome::Ignored,
        ScrollViewOutcome::Scrolled { .. } | ScrollViewOutcome::HorizontalScrolled { .. } => {
            SelectableListOutcome::Redraw
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Previous,
    Next,
}

impl crate::theme::ComponentTheme {
    /// Convert this semantic component theme into [`SelectableListStyles`].
    #[must_use]
    pub fn selectable_list_styles(self) -> SelectableListStyles {
        SelectableListStyles::from(self)
    }
}

impl From<crate::theme::ComponentTheme> for SelectableListStyles {
    fn from(theme: crate::theme::ComponentTheme) -> Self {
        let theme = theme.for_surface(crate::theme::ComponentSurfaceDepth::Normal);
        Self {
            background: theme.surfaces.normal,
            scrollbar: theme.scrollbar_styles(),
            normal: theme.text,
            focused: theme.focused,
            selected: theme.selected,
            hovered: theme.hover,
            pressed: theme.selected.add_modifier(bmux_tui::style::Modifier::BOLD),
            disabled: theme.disabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
    use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect};
    use bmux_tui::hit::HitRole;
    use bmux_tui::paint::{LocalRect, PaintCx};
    use bmux_tui::prelude::{Line, Span, Style};
    use bmux_tui::style::Color;

    use crate::scrollbar_layout::ScrollbarAxisLayoutMode;

    use super::{
        SelectableList, SelectableListComponent, SelectableListHighlightPolicy, SelectableListItem,
        SelectableListOutcome, SelectableListPolicy, SelectableListState, SelectableListStyles,
    };

    #[test]
    fn pointer_override_invalidates_paint_without_remeasuring_layout() {
        use bmux_tui::pointer::{PointerIntent, PointerShape};

        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::multiline("two", [Line::from("Two A"), Line::from("Two B")]),
            SelectableListItem::new("three", "Three").disabled(true),
        ];
        let state = Cell::new(SelectableListState::new(Some(0)));
        let component = SelectableListComponent::new("nav.list", &items, &state);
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
    fn mouse_policy_invalidates_list_paint_without_invalidating_layout() {
        let items = [SelectableListItem::new("one", "One")];
        let state = Cell::new(SelectableListState::new(Some(0)));
        let mut policy = SelectableListPolicy::default();
        policy.mouse.enabled = true;
        policy.mouse.hover = false;
        let before = SelectableListComponent::new("policy.list", &items, &state)
            .policy(policy)
            .revision();
        policy.mouse.hover = true;
        let hovered = SelectableListComponent::new("policy.list", &items, &state)
            .policy(policy)
            .revision();
        assert_eq!(before.layout, hovered.layout);
        assert_ne!(before.paint, hovered.paint);
        policy.mouse.enabled = false;
        let disabled = SelectableListComponent::new("policy.list", &items, &state)
            .policy(policy)
            .revision();
        assert_eq!(hovered.layout, disabled.layout);
        assert_ne!(hovered.paint, disabled.paint);
    }

    trait SelectableListTestRender {
        fn render(&self, area: Rect, state: &SelectableListState, frame: &mut Frame<'_>);
        fn render_with_fallback(
            &self,
            area: Rect,
            state: &SelectableListState,
            fallback: Style,
            frame: &mut Frame<'_>,
        );
    }

    impl SelectableListTestRender for SelectableList<'_> {
        fn render(&self, area: Rect, state: &SelectableListState, frame: &mut Frame<'_>) {
            render_list(self, area, state, None, frame);
        }

        fn render_with_fallback(
            &self,
            area: Rect,
            state: &SelectableListState,
            fallback: Style,
            frame: &mut Frame<'_>,
        ) {
            render_list(self, area, state, Some(fallback), frame);
        }
    }

    fn render_list(
        list: &SelectableList<'_>,
        area: Rect,
        state: &SelectableListState,
        fallback: Option<Style>,
        frame: &mut Frame<'_>,
    ) {
        {
            let state = Cell::new(*state);
            let component = SelectableListComponent {
                pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
                id: "test.list".into(),
                list: *list,
                state: &state,
                fallback,
            };
            let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
            PaintCx::new(frame).with_child(
                i32::from(area.x),
                i64::from(area.y),
                LocalRect::new(0, 0, area.width, area.height),
                |cx| component.paint(&layout, cx),
            );
        }
    }

    #[test]
    fn component_measures_exact_stacked_height_and_registers_geometry() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::multiline("two", [Line::from("Two A"), Line::from("Two B")]),
            SelectableListItem::new("three", "Three").disabled(true),
        ];
        let state = Cell::new(SelectableListState::new(Some(0)));
        let component = SelectableListComponent::new("nav.list", &items, &state);

        let mut cx = LayoutCx::new();
        let layout = component.layout(Constraints::for_width(12), &mut cx);
        assert_eq!(layout.size.width, 12);
        assert_eq!(layout.size.height, 4);
        assert_eq!(cx.measured_nodes(), 3);

        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 6));
        let mut frame = Frame::new(&mut buffer);
        let layout = component.layout(Constraints::tight(Rect::new(0, 0, 12, 3).size()), &mut cx);
        PaintCx::new(&mut frame).with_child(3, 1, LocalRect::new(0, 0, 12, 3), |cx| {
            component.paint(&layout, cx);
        });

        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("   > One            ")
        );
        let regions = frame.hits().regions();
        assert_eq!(regions[0].id.as_str(), "nav.list");
        assert_eq!(regions[0].area, Rect::new(3, 1, 12, 3));
        assert_eq!(regions[0].role, HitRole::ListItem);
        assert!(regions[0].focusable);
        assert_eq!(regions[1].id.as_str(), "nav.list.one");
        assert_eq!(regions[1].area, Rect::new(3, 1, 12, 1));
        assert!(!regions[1].focusable);
        assert_eq!(regions[2].id.as_str(), "nav.list.two");
        assert_eq!(regions[2].area, Rect::new(3, 2, 12, 2));
        assert_eq!(regions.len(), 3, "the clipped third item must not register");
        assert_eq!(frame.hits().focus_targets(None).len(), 1);
        let semantics = frame.semantics().regions();
        assert!(
            semantics
                .iter()
                .any(|region| region.id == "nav.list.two" && region.role == "list-item")
        );
        assert!(
            semantics
                .iter()
                .any(|region| region.id == "nav.list" && region.role == "list")
        );
    }

    #[test]
    fn component_routes_events_through_resolved_layout_and_updates_caller_state() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
        ];
        let state = Cell::new(SelectableListState::new(Some(0)));
        let component = SelectableListComponent::new("nav.list", &items, &state);
        let layout = component.layout(
            Constraints::tight(Rect::new(0, 0, 12, 2).size()),
            &mut LayoutCx::new(),
        );

        let outcome = component.event(
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(1, 1),
            )),
            &layout,
            &mut EventCx::new(&layout),
        );
        assert_eq!(outcome, EventOutcome::Redraw);
        let outcome = component.event(
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Up(MouseButton::Left),
                Point::new(1, 1),
            )),
            &layout,
            &mut EventCx::new(&layout),
        );
        assert_eq!(outcome, EventOutcome::Redraw);
        assert_eq!(state.get().selected(), Some(1));

        let ignored = component.event(&Event::Tick, &layout, &mut EventCx::new(&layout));
        assert_eq!(ignored, EventOutcome::Ignored);
    }

    #[test]
    fn component_revision_separates_layout_and_paint_changes() {
        let items = [SelectableListItem::new("one", "One")];
        let state = Cell::new(SelectableListState::new(None));
        let component = SelectableListComponent::new("nav.list", &items, &state);
        let before = component.revision();

        state.set(SelectableListState::new(Some(0)));
        let paint_only = component.revision();
        assert_eq!(before.layout, paint_only.layout);
        assert_ne!(before.paint, paint_only.paint);

        let taller = [SelectableListItem::multiline(
            "one",
            [Line::from("One"), Line::from("More")],
        )];
        let relayout = SelectableListComponent::new("nav.list", &taller, &state).revision();
        assert_ne!(before.layout, relayout.layout);
    }

    #[test]
    fn component_paint_is_clipped_by_parent_scope() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let state = Cell::new(SelectableListState::new(None));
        let component = SelectableListComponent::new("nav.list", &items, &state);
        let layout = component.layout(Constraints::for_width(8), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 2));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(0, -1, LocalRect::new(0, 1, 8, 2), |cx| {
            component.paint(&layout, cx);
        });

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("  Two   "));
        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("  Three "));
        let regions = frame.hits().regions();
        assert!(regions.iter().all(|region| region.area.y < 2));
        assert!(
            regions
                .iter()
                .all(|region| region.id.as_str() != "nav.list.one")
        );
    }

    #[test]
    fn opaque_theme_fills_complete_list_surface_and_scrollbar_gutter() {
        let items = [SelectableListItem::new("one", "One")];
        let theme = crate::theme::ComponentTheme::opaque_dark();
        let list = SelectableList::new(&items)
            .policy(SelectableListPolicy::interactive().scrollbar(ScrollbarAxisLayoutMode::Gutter))
            .styles(theme.selectable_list_styles());
        let area = Rect::new(0, 0, 12, 4);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        list.render(area, &SelectableListState::new(Some(0)), &mut frame);

        for cell in frame.buffer().cells() {
            assert!(
                cell.style
                    .bg
                    .is_some_and(|background| background != bmux_tui::style::Color::Default),
                "selectable-list left an unpainted cell: {:?}",
                cell.symbol
            );
        }
    }

    #[test]
    fn renders_rich_line_items_preserving_span_style() {
        let item_style = Style::new().fg(bmux_tui::style::Color::Yellow);
        let items = [SelectableListItem::rich(
            "rich",
            Line::from_spans([Span::raw("plain "), Span::styled("rich", item_style)]),
        )];
        let state = SelectableListState::new(None);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 1));
        let mut frame = Frame::new(&mut buffer);

        SelectableList::new(&items).render(Rect::new(0, 0, 14, 1), &state, &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("  plain rich  ")
        );
        assert_eq!(
            frame.buffer().get(Point::new(8, 0)).map(|cell| cell.style),
            Some(SelectableListStyles::default().normal.patch(item_style))
        );
    }

    #[test]
    fn tiny_area_does_not_panic() {
        let items = [SelectableListItem::multiline(
            "tiny",
            [Line::from("first"), Line::from("second")],
        )];
        let list = SelectableList::new(&items);
        let state = SelectableListState::new(Some(0));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 0, 0));
        let mut frame = Frame::new(&mut buffer);

        list.render(Rect::new(0, 0, 0, 0), &state, &mut frame);

        assert_eq!(list.size(), (10, 2));
    }

    #[test]
    fn viewport_scrolls_rendered_rows_and_hit_tests_visible_rows() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::multiline("two", [Line::from("Two A"), Line::from("Two B")]),
            SelectableListItem::new("three", "Three"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(None);
        state.set_vertical_scroll(1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        let mut frame = Frame::new(&mut buffer);

        list.render(Rect::new(0, 0, 12, 2), &state, &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("  Two A     ")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("  Two B     ")
        );
        assert_eq!(list.max_vertical_scroll(Rect::new(0, 0, 12, 2)), 2);

        let outcome = list.handle_event(
            Rect::new(0, 0, 12, 2),
            &mut state,
            &Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(1, 1))),
        );
        assert_eq!(outcome, SelectableListOutcome::Redraw);
        assert_eq!(state.hovered, Some(1));
    }

    #[test]
    fn interaction_colors_override_rich_labels_but_inactive_accents_survive() {
        use bmux_tui::style::Color;

        let accent = Style::new().fg(Color::Yellow).bg(Color::Blue);
        let interaction = Style::new().fg(Color::White).bg(Color::Red);
        let items = [SelectableListItem::multiline(
            "one",
            [Line::from_spans([Span::styled("Rich", accent)])],
        )];
        let list = SelectableList::new(&items).styles(SelectableListStyles {
            focused: interaction,
            selected: interaction,
            hovered: interaction,
            pressed: interaction,
            disabled: interaction,
            ..SelectableListStyles::default()
        });
        let inactive = SelectableListState::new(None);
        assert_eq!(
            list.line(0, &items[0], 0, inactive, 80)
                .spans
                .last()
                .unwrap()
                .style,
            accent
        );
        for kind in 0..5 {
            let mut state = inactive;
            match kind {
                0 => {
                    state.focused = Some(0);
                    state.interaction.focused = true;
                }
                1 => state.selected = Some(0),
                2 => state.hovered = Some(0),
                3 => state.pressed = Some(0),
                _ => state.interaction.disabled = true,
            }
            assert_eq!(
                list.line(0, &items[0], 0, state, 80)
                    .spans
                    .last()
                    .unwrap()
                    .style,
                interaction
            );
        }
    }

    #[test]
    fn page_keys_update_vertical_scroll() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));

        assert_eq!(
            list.handle_event(
                Rect::new(0, 0, 12, 1),
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::PageDown)),
            ),
            SelectableListOutcome::Redraw
        );
        assert_eq!(state.vertical_scroll(), 1);
    }

    #[test]
    fn exposes_visible_semantic_regions_by_stable_item_id() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::multiline("two", [Line::from("Two"), Line::from("Details")]),
        ];
        let list = SelectableList::new(&items);
        let state = SelectableListState::new(Some(0));

        let regions = list.visible_semantic_regions(Rect::new(2, 3, 10, 3), &state);

        assert_eq!(regions[0].key, "one");
        assert_eq!(regions[0].rect, Rect::new(2, 3, 10, 1));
        assert_eq!(regions[1].key, "two");
        assert_eq!(regions[1].rect, Rect::new(2, 4, 10, 2));
        assert_eq!(
            list.semantic_id_at(Rect::new(2, 3, 10, 3), &state, Point::new(3, 5)),
            Some("two")
        );
    }

    #[test]
    fn retained_rows_do_not_reinterpret_reordered_items() {
        use bmux_tui::component::LayoutId;
        let items = [
            SelectableListItem::new("a", "A"),
            SelectableListItem::new("b", "B"),
        ];
        let list = SelectableList::new(&items);
        let area = Rect::new(0, 0, 6, 2);
        let layout = list.layout(&LayoutId::new("list"), area);
        let reordered = [items[1].clone(), items[0].clone()];
        let next = SelectableList::new(&reordered);
        let state = SelectableListState::new(None);
        assert_eq!(
            next.visible_semantic_regions_with_layout(&layout, area, &state),
            [] as [crate::hit_test::HitRegion<&str>; 0]
        );
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        next.paint_layout(
            &layout,
            area,
            &state,
            Style::new(),
            &mut PaintCx::new(&mut frame),
        );
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("      "));
        let mut input_state = SelectableListState::new(Some(0));
        assert_eq!(
            next.handle_event_with_layout(
                &layout,
                area,
                &mut input_state,
                &Event::Key(KeyStroke::simple(KeyCode::Enter)),
            ),
            SelectableListOutcome::Redraw
        );
        assert_eq!(input_state.selected(), Some(0));
        let fresh = next.layout(&LayoutId::new("list"), area);
        let regions = next.visible_semantic_regions_with_layout(&fresh, area, &state);
        assert_eq!(regions[0].key, "b");
        assert_eq!(regions[1].key, "a");
    }

    #[test]
    fn stale_offset_uses_same_rows_for_paint_and_semantic_hits() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(None);
        state.set_vertical_scroll(100);
        let area = Rect::new(0, 0, 6, 1);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        list.render(area, &state, &mut frame);
        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("  Two "));
        assert_eq!(
            list.semantic_id_at(area, &state, Point::new(2, 0)),
            Some("two")
        );
        // Resolving derived geometry must not mutate caller-owned state.
        assert_eq!(state.vertical_scroll(), 100);
        let _ = list.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(2, 0),
            )),
        );
        let _ = list.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Up(MouseButton::Left),
                Point::new(2, 0),
            )),
        );
        assert_eq!(state.selected(), Some(1));
    }

    #[test]
    fn renders_integrated_scrollbar() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let list = SelectableList::new(&items)
            .policy(SelectableListPolicy::interactive().scrollbar(ScrollbarAxisLayoutMode::Gutter));
        let mut state = SelectableListState::new(Some(0));
        state.set_vertical_scroll(1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 2));
        let mut frame = Frame::new(&mut buffer);

        list.render(Rect::new(0, 0, 6, 2), &state, &mut frame);

        assert_eq!(frame.buffer().row_symbols(1).as_deref(), Some("  Th…┃"));
    }

    #[test]
    fn trailing_segments_are_placed_at_the_painted_row_width() {
        use bmux_tui::prelude::{TrailingAlign, TrailingPlacement};

        let rows = |placement: TrailingPlacement, width: u16, scrollbar| {
            let items = [
                SelectableListItem::new("short", "app.rs").trailing("+1", placement),
                SelectableListItem::new("long", "very/long/path.rs").trailing("+12", placement),
                SelectableListItem::new("plain", "x"),
            ];
            let list = SelectableList::new(&items)
                .policy(SelectableListPolicy::interactive().scrollbar(scrollbar));
            let state = SelectableListState::new(Some(0));
            let mut buffer = Buffer::empty(Rect::new(0, 0, width, 3));
            let mut frame = Frame::new(&mut buffer);
            list.render(Rect::new(0, 0, width, 3), &state, &mut frame);
            (0..3)
                .filter_map(|y| frame.buffer().row_symbols(y))
                .collect::<Vec<_>>()
        };
        let none = ScrollbarAxisLayoutMode::Hidden;
        let after = TrailingPlacement::new(TrailingAlign::AfterContent);
        let right = TrailingPlacement::new(TrailingAlign::Right);
        // The highlight prefix (`> `) comes first; the segment is placed in the rest.
        assert_eq!(
            rows(after, 14, none),
            ["> app.rs +1   ", "  very/long/p…", "  x           "]
        );
        assert_eq!(
            rows(right, 14, none),
            ["> app.rs    +1", "  very/long/p…", "  x           "]
        );
        assert_eq!(
            rows(after.keep_visible(true), 14, none),
            ["> app.rs +1   ", "  very/lo… +12", "  x           "]
        );
        assert_eq!(
            rows(right.keep_visible(true), 14, none),
            ["> app.rs    +1", "  very/lo… +12", "  x           "]
        );
        // A scrollbar gutter narrows the rows, and the placement follows.
        assert_eq!(
            rows(
                right.keep_visible(true),
                15,
                ScrollbarAxisLayoutMode::Gutter
            ),
            ["> app.rs    +1┃", "  very/lo… +12┃", "  x           ┃"]
        );
        // Too narrow for anything but the segment.
        assert_eq!(
            rows(right.keep_visible(true), 5, none),
            [">  +1", "  +12", "  x  "]
        );
    }

    #[test]
    fn trailing_segments_count_toward_natural_width_and_take_row_styles() {
        use bmux_tui::prelude::{TrailingAlign, TrailingPlacement};

        let items = [SelectableListItem::new("one", "ab")
            .trailing("+1", TrailingPlacement::new(TrailingAlign::Right).gap(2))];
        let list = SelectableList::new(&items).styles(SelectableListStyles {
            selected: Style::new().bg(bmux_tui::style::Color::Blue),
            ..SelectableListStyles::default()
        });
        // Prefix (2) + content (2) + gap (2) + segment (2) + margin (2).
        assert_eq!(list.size().0, 10);
        let row = list.line(0, &items[0], 0, SelectableListState::new(Some(0)), 10);
        assert_eq!(row.plain_text(), "> ab    +1");
        // The padding between content and segment carries the selected row's background.
        assert!(
            row.spans
                .iter()
                .all(|span| span.style.bg == Some(bmux_tui::style::Color::Blue))
        );
    }

    #[test]
    fn row_backgrounds_fill_the_whole_row_over_state_styles() {
        use bmux_tui::style::Color;

        let flash = Color::Rgb(30, 100, 58);
        let items = (0..4)
            .map(|index| {
                let item = SelectableListItem::rich(
                    format!("item-{index}"),
                    Line::from_spans(vec![
                        Span::raw("a"),
                        Span::styled("b", Style::new().bg(Color::Red)),
                    ]),
                );
                if index < 2 {
                    item.background(flash)
                } else {
                    item
                }
            })
            .collect::<Vec<_>>();
        let list = SelectableList::new(&items)
            .policy(SelectableListPolicy::interactive().scrollbar(ScrollbarAxisLayoutMode::Gutter))
            .styles(SelectableListStyles {
                selected: Style::new().fg(Color::White).bg(Color::Blue),
                ..SelectableListStyles::default()
            });
        let fallback = Style::new().bg(Color::Black);
        let state = SelectableListState::new(Some(0));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 3));
        let mut frame = Frame::new(&mut buffer);
        list.render_with_fallback(Rect::new(0, 0, 6, 3), &state, fallback, &mut frame);
        let buffer = frame.buffer();
        let row = |y: u16| {
            (0..6)
                .map(|x| buffer.get(bmux_tui::geometry::Point::new(x, y)).unwrap())
                .map(|cell| (cell.symbol, cell.style.bg, cell.style.fg))
                .collect::<Vec<_>>()
        };
        // The selected row keeps its foreground on its text but takes the row background everywhere
        // except the scrollbar column, including over its highlighted span.
        let selected = row(0);
        assert_eq!(selected[0].0, ">");
        for cell in &selected[..5] {
            assert_eq!(cell.1, Some(flash), "{selected:?}");
        }
        for cell in &selected[..4] {
            assert_eq!(cell.2, Some(Color::White), "{selected:?}");
        }
        assert_ne!(selected[5].1, Some(flash), "{selected:?}");
        // An unselected row keeps its span background and fills the rest, padding included.
        let plain = row(1);
        assert_eq!(plain[3].1, Some(Color::Red), "{plain:?}");
        for x in [0, 1, 2, 4] {
            assert_eq!(plain[x].1, Some(flash), "{plain:?}");
        }
        // Rows without one keep the list's own background.
        assert_eq!(row(2)[4].1, Some(Color::Black));
    }

    #[test]
    fn overflow_only_scrollbar_overlays_content_only_while_it_overflows() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let list = SelectableList::new(&items).policy(
            SelectableListPolicy::interactive()
                .scrollbar(ScrollbarAxisLayoutMode::OverlayOnOverflow),
        );
        let state = SelectableListState::new(None);
        let render = |height| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 7, height));
            let mut frame = Frame::new(&mut buffer);
            list.render(Rect::new(0, 0, 7, height), &state, &mut frame);
            (0..height)
                .filter_map(|y| frame.buffer().row_symbols(y))
                .collect::<Vec<_>>()
        };
        // Everything fits: the full width is content and no track is drawn.
        assert_eq!(render(3), ["  One  ", "  Two  ", "  Three"]);
        // Overflowing: the scrollbar overlays the last column without narrowing the rows.
        assert_eq!(render(2), ["  One ┃", "  Two │"]);
    }

    #[test]
    fn translated_scrollbar_capture_drags_outside_and_releases() {
        let items = (0..10)
            .map(|i| SelectableListItem::new(i.to_string(), i.to_string()))
            .collect::<Vec<_>>();
        let state = Cell::new(SelectableListState::new(None));
        let component = SelectableListComponent::new("list", &items, &state)
            .policy(SelectableListPolicy::interactive().scrollbar(ScrollbarAxisLayoutMode::Gutter));
        let layout = component.layout(
            Constraints::tight(Rect::new(0, 0, 6, 4).size()),
            &mut LayoutCx::new(),
        );
        let clip = Rect::new(3, 2, 6, 4);
        let mut root = EventCx::with_clip(&layout, clip);
        root.with_transform(0, 0, 3, 2, clip, |cx| {
            let mut send = |kind, point| {
                component.handle_event(&Event::Mouse(MouseEvent::new(kind, point)), &layout, cx)
            };
            let _ = send(MouseEventKind::Down(MouseButton::Left), Point::new(8, 2));
            assert!(state.get().scroll.dragging_scrollbar());
            let _ = send(MouseEventKind::Drag(MouseButton::Left), Point::new(8, 12));
            assert_eq!(state.get().vertical_scroll(), 6);
            let _ = send(MouseEventKind::Drag(MouseButton::Left), Point::new(8, 0));
            assert_eq!(state.get().vertical_scroll(), 0);
            let _ = send(MouseEventKind::Up(MouseButton::Left), Point::new(8, 0));
            assert!(!state.get().scroll.dragging_scrollbar());
            assert_eq!(state.get().selected(), None);
        });
    }

    #[test]
    fn scrollbar_mouse_updates_vertical_scroll() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let list = SelectableList::new(&items)
            .policy(SelectableListPolicy::interactive().scrollbar(ScrollbarAxisLayoutMode::Gutter));
        let mut state = SelectableListState::new(Some(0));

        let outcome = list.handle_event(
            Rect::new(0, 0, 6, 2),
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(5, 1),
            )),
        );

        assert_eq!(outcome, SelectableListOutcome::Redraw);
        assert!(state.vertical_scroll() > 0);
    }

    #[test]
    fn renders_multiline_items_and_hit_tests_full_item_height() {
        let items = [
            SelectableListItem::multiline("rich", [Line::from("first"), Line::from("second")]),
            SelectableListItem::new("next", "Next"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(None);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 3));
        let mut frame = Frame::new(&mut buffer);

        list.render(Rect::new(0, 0, 12, 3), &state, &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("  first     ")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("  second    ")
        );
        assert_eq!(
            frame.buffer().row_symbols(2).as_deref(),
            Some("  Next      ")
        );

        let outcome = list.handle_event(
            Rect::new(0, 0, 12, 3),
            &mut state,
            &Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(1, 1))),
        );
        assert_eq!(outcome, SelectableListOutcome::Redraw);
        assert_eq!(state.hovered, Some(0));
    }

    #[test]
    fn custom_highlight_symbol_and_spacing_policy_are_rendered() {
        let items = vec![
            SelectableListItem::new("draft", "Draft"),
            SelectableListItem::new("published", "Published"),
        ];
        let list = SelectableList::new(&items).policy(SelectableListPolicy {
            highlight: SelectableListHighlightPolicy::new("»", false),
            ..SelectableListPolicy::default()
        });
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 2));
        let mut frame = Frame::new(&mut buffer);

        list.render(
            Rect::new(0, 0, 14, 2),
            &SelectableListState::new(Some(1)),
            &mut frame,
        );

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("Draft         ")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("» Published   ")
        );
    }

    #[test]
    fn styled_highlight_symbol_patches_only_the_symbol() {
        let items = vec![
            SelectableListItem::new("draft", "Draft"),
            SelectableListItem::new("published", "Published"),
        ];
        let list = SelectableList::new(&items)
            .policy(SelectableListPolicy {
                highlight: SelectableListHighlightPolicy::new("▌", true)
                    .styled(Style::new().fg(Color::Magenta)),
                ..SelectableListPolicy::default()
            })
            .styles(SelectableListStyles {
                selected: Style::new().fg(Color::White).bg(Color::Blue),
                ..SelectableListStyles::default()
            });
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 2));
        let mut frame = Frame::new(&mut buffer);

        list.render(
            Rect::new(0, 0, 14, 2),
            &SelectableListState::new(Some(1)),
            &mut frame,
        );

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("  Draft       ")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("▌ Published   ")
        );
        let cell = |x| frame.buffer().get(Point::new(x, 1)).expect("cell").style;
        assert_eq!(cell(0).fg, Some(Color::Magenta));
        assert_eq!(cell(0).bg, Some(Color::Blue));
        assert_eq!(cell(1).fg, Some(Color::White));
        assert_eq!(cell(2).fg, Some(Color::White));
    }

    #[test]
    fn keyboard_navigation_keeps_focused_item_visible() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));

        assert_eq!(
            list.handle_event(
                Rect::new(0, 0, 12, 1),
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Down)),
            ),
            SelectableListOutcome::Focused(1)
        );
        assert_eq!(state.vertical_scroll(), 1);

        assert_eq!(
            list.handle_event(
                Rect::new(0, 0, 12, 1),
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Up)),
            ),
            SelectableListOutcome::Focused(0)
        );
        assert_eq!(state.vertical_scroll(), 0);
    }

    #[test]
    fn selection_visibility_respects_multiline_item_heights() {
        let items = [
            SelectableListItem::multiline("one", [Line::from("one-a"), Line::from("one-b")]),
            SelectableListItem::multiline("two", [Line::from("two-a"), Line::from("two-b")]),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));

        assert_eq!(
            list.handle_event(
                Rect::new(0, 0, 12, 2),
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Down)),
            ),
            SelectableListOutcome::Focused(1)
        );
        assert_eq!(state.vertical_scroll(), 2);
    }

    #[test]
    fn scroll_clamps_when_item_count_shrinks() {
        let many = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
            SelectableListItem::new("three", "Three"),
        ];
        let few = [SelectableListItem::new("one", "One")];
        let mut state = SelectableListState::new(Some(0));
        state.set_vertical_scroll(2);

        SelectableList::new(&many).clamp_state(Rect::new(0, 0, 12, 1), &mut state);
        assert_eq!(state.vertical_scroll(), 2);
        SelectableList::new(&few).clamp_state(Rect::new(0, 0, 12, 1), &mut state);

        assert_eq!(state.vertical_scroll(), 0);
    }

    #[test]
    fn renders_selected_item() {
        let items = vec![
            SelectableListItem::new("draft", "Draft"),
            SelectableListItem::new("published", "Published"),
        ];
        let list = SelectableList::new(&items);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 2));
        let mut frame = Frame::new(&mut buffer);

        list.render(
            Rect::new(0, 0, 14, 2),
            &SelectableListState::new(Some(1)),
            &mut frame,
        );

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("  Draft       ")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("> Published   ")
        );
    }

    #[test]
    fn arrow_key_moves_focus_to_next_enabled_item() {
        let items = vec![
            SelectableListItem::new("draft", "Draft"),
            SelectableListItem::new("review", "Review").disabled(true),
            SelectableListItem::new("published", "Published"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));
        state.set_focused(Some(0));

        let outcome = list.handle_event(
            Rect::new(0, 0, 14, 3),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Down)),
        );

        assert_eq!(outcome, SelectableListOutcome::Focused(2));
        assert_eq!(state.focused(), Some(2));
    }

    #[test]
    fn focused_enter_selects_item() {
        let items = vec![
            SelectableListItem::new("draft", "Draft"),
            SelectableListItem::new("published", "Published"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));
        state.set_focused(Some(1));

        let outcome = list.handle_event(
            Rect::new(0, 0, 14, 2),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(outcome, SelectableListOutcome::Selected(1));
        assert_eq!(state.selected(), Some(1));
    }

    #[test]
    fn mouse_click_focuses_and_selects_item() {
        let items = vec![
            SelectableListItem::new("draft", "Draft"),
            SelectableListItem::new("published", "Published"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));
        let area = Rect::new(0, 0, 14, 2);

        let down = list.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(1, 1),
            )),
        );
        let up = list.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Up(MouseButton::Left),
                Point::new(1, 1),
            )),
        );

        assert_eq!(down, SelectableListOutcome::Redraw);
        assert_eq!(up, SelectableListOutcome::Selected(1));
        assert_eq!(state.focused(), Some(1));
        assert_eq!(state.selected(), Some(1));
    }

    #[test]
    fn disabling_click_before_release_cancels_list_selection() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
        ];
        let mut list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));
        let area = Rect::new(0, 0, 14, 2);
        let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 1)));
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left))
            ),
            SelectableListOutcome::Redraw
        );
        assert_eq!(state.pressed, Some(1));
        list.policy.mouse.click = false;
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectableListOutcome::Redraw
        );
        assert_eq!(state.pressed, None);
        assert_eq!(state.selected(), Some(0));
        list.policy.mouse.click = true;
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectableListOutcome::Ignored
        );
        assert_eq!(state.selected(), Some(0));
    }

    #[test]
    fn focus_loss_cancels_list_pointer_selection() {
        let items = [
            SelectableListItem::new("one", "One"),
            SelectableListItem::new("two", "Two"),
        ];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));
        let area = Rect::new(0, 0, 14, 2);
        let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 1)));
        list.handle_event(
            area,
            &mut state,
            &mouse(MouseEventKind::Down(MouseButton::Left)),
        );
        assert_eq!(state.pressed, Some(1));
        let focus_event = Event::Focus(bmux_tui::event::FocusEvent::Lost);
        assert_eq!(
            list.handle_event(area, &mut state, &focus_event),
            SelectableListOutcome::Redraw
        );
        assert_eq!(state.pressed, None);
        assert_eq!(state.hovered, None);
        assert_eq!(
            list.handle_event(area, &mut state, &focus_event),
            SelectableListOutcome::Ignored
        );
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectableListOutcome::Ignored
        );
        assert_eq!(state.selected(), Some(0));
    }

    #[test]
    fn blank_press_cancels_previous_list_press() {
        let items = [SelectableListItem::new("one", "One")];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(None);
        let area = Rect::new(0, 0, 14, 3);
        let mouse = |kind, row| Event::Mouse(MouseEvent::new(kind, Point::new(1, row)));
        list.handle_event(
            area,
            &mut state,
            &mouse(MouseEventKind::Down(MouseButton::Left), 0),
        );
        assert_eq!(state.pressed, Some(0));
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left), 2)
            ),
            SelectableListOutcome::Redraw
        );
        assert_eq!(state.pressed, None);
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left), 0)
            ),
            SelectableListOutcome::Ignored
        );
        assert_eq!(state.selected(), None);
    }

    #[test]
    fn resize_cancels_pending_list_press() {
        let items = [SelectableListItem::new("one", "One")];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(None);
        let area = Rect::new(0, 0, 14, 3);
        let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 0)));
        list.handle_event(
            area,
            &mut state,
            &mouse(MouseEventKind::Down(MouseButton::Left)),
        );
        assert_eq!(state.pressed, Some(0));
        let resize = Event::Resize(area.size());
        assert_eq!(
            list.handle_event(area, &mut state, &resize),
            SelectableListOutcome::Redraw
        );
        assert_eq!(state.pressed, None);
        assert_eq!(state.hovered, None);
        assert_eq!(
            list.handle_event(area, &mut state, &resize),
            SelectableListOutcome::Ignored
        );
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectableListOutcome::Ignored
        );
        assert_eq!(state.selected(), None);
    }

    #[test]
    fn disabling_item_cancels_pending_pointer_state() {
        let mut items = [SelectableListItem::new("one", "One")];
        let mut state = SelectableListState::new(None);
        let area = Rect::new(0, 0, 14, 3);
        let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 0)));
        SelectableList::new(&items).handle_event(
            area,
            &mut state,
            &mouse(MouseEventKind::Down(MouseButton::Left)),
        );
        assert_eq!(state.pressed, Some(0));
        items[0].disabled = true;
        assert_eq!(
            SelectableList::new(&items).handle_event(area, &mut state, &Event::Tick),
            SelectableListOutcome::Redraw
        );
        assert_eq!(
            SelectableList::new(&items).handle_event(area, &mut state, &Event::Tick),
            SelectableListOutcome::Ignored
        );
        assert_eq!(state.pressed, None);
        assert_eq!(state.hovered, None);
        items[0].disabled = false;
        assert_eq!(
            SelectableList::new(&items).handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectableListOutcome::Ignored
        );
        assert_eq!(state.selected(), None);
    }

    #[test]
    fn mouse_disabled_component_retains_keyboard_target() {
        let items = [SelectableListItem::new("one", "One")];
        let state = Cell::new(SelectableListState::new(None));
        let mut policy = SelectableListPolicy::default();
        policy.mouse.enabled = false;
        let component = SelectableListComponent::new("list", &items, &state).policy(policy);
        let layout = component.layout(Constraints::for_width(12), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut frame = Frame::new(&mut buffer);
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        let regions = frame.hits().regions();
        assert_eq!(regions.len(), 2);
        assert!(regions[0].focusable);
        for region in regions {
            assert!(region.enabled);
            assert!(!region.pointer_events);
            assert!(!region.hoverable);
        }
    }

    #[test]
    fn disabling_pointer_input_cancels_pending_list_press() {
        let items = [SelectableListItem::new("one", "One")];
        let area = Rect::new(0, 0, 14, 3);
        for disable_control in [false, true] {
            let mut list = SelectableList::new(&items);
            let mut state = SelectableListState::new(None);
            let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 0)));
            list.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left)),
            );
            assert_eq!(state.pressed, Some(0));
            if disable_control {
                state.interaction.disabled = true;
            } else {
                list.policy.mouse.enabled = false;
            }
            assert_eq!(
                list.handle_event(area, &mut state, &Event::Tick),
                SelectableListOutcome::Redraw
            );
            assert_eq!(state.pressed, None);
            assert_eq!(state.hovered, None);
            assert_eq!(
                list.handle_event(area, &mut state, &Event::Tick),
                SelectableListOutcome::Ignored
            );
            state.interaction.disabled = false;
            list.policy.mouse.enabled = true;
            assert_eq!(
                list.handle_event(
                    area,
                    &mut state,
                    &mouse(MouseEventKind::Up(MouseButton::Left))
                ),
                SelectableListOutcome::Ignored
            );
            assert_eq!(state.selected(), None);
        }
    }

    #[test]
    fn disabled_list_ignores_events() {
        let items = vec![SelectableListItem::new("draft", "Draft")];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(Some(0));
        state.set_disabled(true);
        state.set_focused(Some(0));

        let outcome = list.handle_event(
            Rect::new(0, 0, 14, 1),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(outcome, SelectableListOutcome::Ignored);
        assert_eq!(state.selected(), Some(0));
    }

    /// Frames of a list painted with [`SelectableList::paint`] under a ticker row that changes
    /// every frame (so nothing around the rows is drawn from a picture): the bytes written each
    /// frame and the cache counters.
    fn ticked_list(
        items_revision: Option<u64>,
        cached: bool,
    ) -> (
        Vec<Vec<u8>>,
        Option<bmux_tui::picture::cache::PictureCacheStats>,
    ) {
        ticked_list_with(items_revision, cached, 12, |_, _| {})
    }

    /// [`ticked_list`] over `frames` frames, `step` setting the caller's state before each frame
    /// from its phase (the frame's index over six, so each state is held long enough to be
    /// recorded and drawn). The items and their declared revision stay the same.
    fn ticked_list_with(
        items_revision: Option<u64>,
        cached: bool,
        frames: usize,
        step: impl Fn(usize, &mut SelectableListState),
    ) -> (
        Vec<Vec<u8>>,
        Option<bmux_tui::picture::cache::PictureCacheStats>,
    ) {
        use bmux_tui::picture::cache::PictureCacheConfig;
        use bmux_tui::terminal::Terminal;

        let items: Vec<SelectableListItem> = (0..20)
            .map(|index| SelectableListItem::new(format!("i{index}"), format!("item {index}")))
            .collect();
        let mut state = SelectableListState::new(Some(2));
        let area = Rect::new(0, 0, 20, 9);
        let mut terminal = Terminal::new(Vec::new(), area);
        terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
            verify: false,
            ..PictureCacheConfig::DEFAULT
        }));
        let mut written = Vec::new();
        for frame in 0..frames {
            step(frame / 6, &mut state);
            let list = items_revision.map_or_else(
                || SelectableList::new(&items),
                |revision| SelectableList::new(&items).items_revision(revision),
            );
            terminal
                .draw(|cx| {
                    cx.write_line(
                        LocalRect::new(0, 0, 20, 1),
                        &Line::from(format!("tick {frame}")),
                    );
                    list.paint(Rect::new(0, 1, 20, 8), &state, Style::new(), cx);
                })
                .expect("drawn");
            written.push(std::mem::take(terminal.writer_mut()));
        }
        (written, terminal.picture_cache_stats())
    }

    #[test]
    fn item_rows_with_a_declared_items_revision_are_drawn_from_the_picture_cache() {
        let (plain, _) = ticked_list(Some(1), false);
        let (cached, stats) = ticked_list(Some(1), true);
        assert_eq!(plain, cached, "the cache changes no byte written");
        let stats = stats.expect("a cache");
        assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
        // Without the caller's revision the rows declare none and are painted every frame;
        // with it they are drawn on each of the frames after the warm-up.
        let (undeclared, without) = ticked_list(None, true);
        assert_eq!(plain, undeclared);
        let without = without.expect("a cache");
        assert!(
            stats.hits >= without.hits + 8,
            "{stats:?} against {without:?}"
        );
    }

    /// Selection, hover, focus and scroll change what the rows paint but not the items, so
    /// under one declared items revision every one of them must reach the rows' revision: a
    /// picture of the previous state drawn instead would change the bytes written.
    #[test]
    fn item_rows_under_one_items_revision_follow_selection_hover_focus_and_scroll() {
        type Step = fn(usize, &mut SelectableListState);
        let steps: [(&str, Step); 5] = [
            ("selection", |phase, state| {
                state.set_selected(Some(phase % 3));
            }),
            ("hover", |phase, state| state.hovered = Some(phase % 3)),
            ("focused item", |phase, state| {
                state.interaction.focused = true;
                state.set_focused(Some(phase % 3));
            }),
            ("control focus", |phase, state| {
                state.interaction.focused = phase % 2 == 0;
                state.set_focused(Some(2));
            }),
            ("scroll", |phase, state| {
                state.set_selected(None);
                state.set_vertical_scroll(u64::try_from(phase % 4).unwrap_or(0));
            }),
        ];
        let (still, _) = ticked_list_with(Some(1), false, 24, |_, _| {});
        for (name, step) in steps {
            let (plain, _) = ticked_list_with(Some(1), false, 24, step);
            assert_ne!(plain, still, "{name}: the state change shows");
            let (cached, stats) = ticked_list_with(Some(1), true, 24, step);
            assert_eq!(plain, cached, "{name}: the cache changes no byte written");
            let stats = stats.expect("a cache");
            assert_eq!(stats.revision_mismatches, 0, "{name}: {stats:?}");
            assert!(stats.hits > 0, "{name}: some frame is drawn: {stats:?}");
        }
    }
}

#[cfg(test)]
mod focus_visual_tests {
    use std::cell::Cell;

    use bmux_tui::component::Component;
    use bmux_tui::style::{Color, Modifier, Style};
    use bmux_tui::text::{Line, Span};

    use super::*;

    #[test]
    fn remembered_cursor_does_not_paint_focus_or_replace_selection() {
        let items = [SelectableListItem::new("one", "One")];
        let styles = SelectableListStyles {
            selected: Style::new().bg(Color::Blue),
            focused: crate::common::DEFAULT_FOCUS_STYLE,
            ..SelectableListStyles::default()
        };
        let list = SelectableList::new(&items).styles(styles);
        let mut state = SelectableListState::new(Some(0));
        assert_eq!(list.style_for(0, &items[0], state), styles.selected);
        state.interaction.focused = true;
        let focused = list.style_for(0, &items[0], state);
        assert_eq!(focused.bg, styles.selected.bg);
        assert!(focused.modifiers.contains(Modifier::UNDERLINE));
        assert_eq!(state.selected(), Some(0));
        assert_eq!(state.focused(), Some(0));
        state.interaction.disabled = true;
        assert_eq!(list.style_for(0, &items[0], state), styles.disabled);
    }

    #[test]
    fn inactive_cursor_preserves_rich_label_accents() {
        let accent = Style::new().fg(Color::Yellow);
        let items = [SelectableListItem::multiline(
            "one",
            [Line::from_spans([Span::styled("One", accent)])],
        )];
        let list = SelectableList::new(&items);
        let mut state = SelectableListState::new(None);
        state.focused = Some(0);
        assert_eq!(
            list.line(0, &items[0], 0, state, 80)
                .spans
                .last()
                .unwrap()
                .style,
            accent
        );
    }

    #[test]
    fn keyboard_focus_is_paint_only() {
        let items = [SelectableListItem::new("one", "One")];
        let state = Cell::new(SelectableListState::new(Some(0)));
        let component = SelectableListComponent::new("focus.list", &items, &state);
        let before = component.revision();
        let mut focused = state.get();
        focused.interaction.focused = true;
        state.set(focused);
        let after = component.revision();
        assert_eq!(before.layout, after.layout);
        assert_ne!(before.paint, after.paint);
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::SelectableListState;

    #[test]
    fn native_snapshot_preserves_private_state_and_rejects_bad_input_atomically() {
        let mut state = SelectableListState::new(Some(1));
        state.focused = Some(2);
        state.hovered = Some(2);
        state.pressed = Some(2);
        state.set_vertical_scroll(7);
        let snapshot = state.snapshot();
        let mut rebuilt = SelectableListState::new(Some(1));
        rebuilt.restore_snapshot(&snapshot).unwrap();
        assert_eq!(rebuilt, state);
        let mut malformed = snapshot.clone();
        malformed["unknown_field"] = serde_json::json!(true);
        assert!(rebuilt.restore_snapshot(&malformed).is_err());
        assert_eq!(rebuilt, state);
        assert!(rebuilt.restore_snapshot(&serde_json::Value::Null).is_err());
        assert_eq!(rebuilt, state);
    }
}
