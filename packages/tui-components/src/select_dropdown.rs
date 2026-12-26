//! Configurable select/dropdown field control.

use std::cell::Cell;
use std::hash::{Hash, Hasher};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutMetadata,
    LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::{HitRegion as SceneRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::semantic::SemanticRegion;
use bmux_tui::style::Modifier;
use bmux_tui::text_width::display_width;

use crate::common::{ComponentMousePolicy, InteractionState};
use crate::scrollbar_layout::ScrollbarAxisLayoutMode;
use crate::selectable_list::{
    SelectableList, SelectableListItem, SelectableListKeyboardPolicy, SelectableListOutcome,
    SelectableListPolicy, SelectableListState,
};
use crate::type_to_find::TypeToFind;

/// One select/dropdown option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectOption {
    /// Stable option id chosen by the caller.
    pub id: String,
    /// Visible option label.
    pub label: String,
    /// Whether this option is disabled independently from the whole control.
    pub disabled: bool,
}

impl SelectOption {
    /// Create an enabled select option.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            disabled: false,
        }
    }

    /// Return this option with disabled state set.
    #[must_use]
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// Visual styles for a select/dropdown control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectDropdownStyles {
    /// Style used when the closed control is enabled and inactive.
    pub normal: Style,
    /// Style used when the control has keyboard focus.
    pub focused: Style,
    /// Style used when the pointer is hovering the closed control.
    pub hovered: Style,
    /// Style used while the primary pointer/button is pressed.
    pub pressed: Style,
    /// Style used when the control is disabled.
    pub disabled: Style,
}

impl Default for SelectDropdownStyles {
    fn default() -> Self {
        Self {
            normal: Style::new(),
            focused: Style::new()
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::UNDERLINE),
            hovered: Style::new().add_modifier(Modifier::UNDERLINE),
            pressed: Style::new().add_modifier(Modifier::BOLD),
            disabled: Style::new().add_modifier(Modifier::DIM),
        }
    }
}

/// Configurable select/dropdown behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent switches, one per key.
pub struct SelectDropdownPolicy {
    /// Mouse behavior for the closed control and open list.
    pub mouse: ComponentMousePolicy,
    /// Whether Enter toggles the dropdown when focused.
    pub enter_toggles: bool,
    /// Whether Space toggles the dropdown when focused.
    pub space_toggles: bool,
    /// Whether Escape closes the dropdown.
    pub escape_closes: bool,
    /// Whether Up and Down open the closed dropdown, without moving the choice yet.
    pub arrows_open: bool,
}

impl SelectDropdownPolicy {
    /// Common interactive select/dropdown behavior.
    #[must_use]
    pub const fn interactive() -> Self {
        Self {
            mouse: ComponentMousePolicy::button(),
            enter_toggles: true,
            space_toggles: true,
            escape_closes: true,
            arrows_open: true,
        }
    }
}

impl Default for SelectDropdownPolicy {
    fn default() -> Self {
        Self::interactive()
    }
}

/// Runtime select/dropdown state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectDropdownState {
    /// Common select/dropdown interaction flags.
    pub interaction: InteractionState,
    selected: Option<usize>,
    open: bool,
    list: SelectableListState,
    /// The list height the scroll offset was last resolved for, or `None` since the list
    /// opened, which scrolls to the focused option.
    #[serde(default)]
    list_rows: Option<u16>,
}

impl SelectDropdownState {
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

    /// Create enabled select/dropdown state.
    #[must_use]
    pub const fn new(selected: Option<usize>) -> Self {
        Self {
            interaction: InteractionState::new(),
            selected,
            open: false,
            list: SelectableListState::new(selected),
            list_rows: None,
        }
    }

    /// Return selected option index.
    #[must_use]
    pub const fn selected(self) -> Option<usize> {
        self.selected
    }

    /// Set selected option index.
    pub const fn set_selected(&mut self, selected: Option<usize>) {
        self.selected = selected;
        self.list.set_selected(selected);
    }

    /// Return the pending keyboard option, independently of committed selection.
    #[must_use]
    pub const fn focused(self) -> Option<usize> {
        self.list.focused()
    }

    /// Return whether the dropdown list is open.
    #[must_use]
    pub const fn is_open(self) -> bool {
        self.open
    }

    /// Open or close the dropdown list.
    pub const fn set_open(&mut self, open: bool) {
        self.open = open;
        self.list.set_focused(self.selected);
        self.list_rows = None;
    }

    /// Set disabled state for the whole control.
    pub const fn set_disabled(&mut self, disabled: bool) {
        self.interaction.disabled = disabled;
        self.list.set_disabled(disabled);
        if disabled {
            self.open = false;
        }
    }
}

/// Outcome from select/dropdown input handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectDropdownOutcome {
    /// Event was not handled.
    Ignored,
    /// Visual state changed without changing selected value.
    Redraw,
    /// The dropdown was opened.
    Opened,
    /// The dropdown was closed.
    Closed,
    /// Focus moved to the contained option index while open.
    Focused(usize),
    /// Selection changed to the contained option index.
    Selected(usize),
}

/// Configurable select/dropdown control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectDropdown<'a> {
    options: &'a [SelectOption],
    placeholder: &'a str,
    policy: SelectDropdownPolicy,
    styles: SelectDropdownStyles,
}

impl<'a> SelectDropdown<'a> {
    /// Create a select/dropdown over caller-owned options.
    #[must_use]
    pub const fn new(options: &'a [SelectOption]) -> Self {
        Self {
            options,
            placeholder: "Select...",
            policy: SelectDropdownPolicy {
                mouse: ComponentMousePolicy {
                    enabled: true,
                    hover: true,
                    click: true,
                },
                enter_toggles: true,
                space_toggles: true,
                escape_closes: true,
                arrows_open: true,
            },
            styles: SelectDropdownStyles {
                normal: Style::new(),
                focused: Style::new()
                    .add_modifier(Modifier::REVERSED)
                    .add_modifier(Modifier::UNDERLINE),
                hovered: Style::new().add_modifier(Modifier::UNDERLINE),
                pressed: Style::new().add_modifier(Modifier::BOLD),
                disabled: Style::new().add_modifier(Modifier::DIM),
            },
        }
    }

    /// Set placeholder text used when no option is selected.
    #[must_use]
    pub const fn placeholder(mut self, placeholder: &'a str) -> Self {
        self.placeholder = placeholder;
        self
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: SelectDropdownPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: SelectDropdownStyles) -> Self {
        self.styles = styles;
        self
    }

    /// Return the area used by the dropdown list when open: the rows of `area` below the
    /// closed row, at most one per option. With fewer rows than options the list scrolls.
    #[must_use]
    pub fn list_area(&self, area: Rect) -> Rect {
        Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            self.list_height().min(area.height.saturating_sub(1)),
        )
    }

    /// The option list as it is painted, hit and driven in `list_area`.
    fn list<'items>(
        &self,
        items: &'items [SelectableListItem],
        list_area: Rect,
    ) -> SelectableList<'items> {
        // The gutter takes a column only while the options overflow, and never the last ones.
        let overflows = self.options.len() > usize::from(list_area.height);
        let scrollbar = if overflows && list_area.width > 3 {
            ScrollbarAxisLayoutMode::Gutter
        } else {
            ScrollbarAxisLayoutMode::Hidden
        };
        SelectableList::new(items).policy(SelectableListPolicy {
            mouse: self.policy.mouse,
            keyboard: SelectableListKeyboardPolicy {
                page_moves_focus: true,
                ..SelectableListKeyboardPolicy::interactive()
            },
            scrollbar,
            ..SelectableListPolicy::interactive()
        })
    }

    /// Scroll to the focused option when the list has just opened, or when a new height would
    /// hide the option that was in view. A list scrolled away from it stays where it is.
    fn reveal_focus(
        list: &SelectableList<'_>,
        list_area: Rect,
        list_rows: &mut Option<u16>,
        state: &mut SelectableListState,
    ) {
        // Without rows nothing is in view: what was before counts once there are some again.
        if list_area.height == 0 || *list_rows == Some(list_area.height) {
            return;
        }
        let previous = list_rows.replace(list_area.height);
        state.scroll.set_follow_bottom(false);
        let focused = state.focused().or_else(|| state.selected());
        // Each option is one row.
        let in_view = focused.filter(|&index| {
            previous.is_none_or(|rows| {
                u64::try_from(index)
                    .ok()
                    .and_then(|row| row.checked_sub(state.scroll.vertical_offset()))
                    .is_some_and(|row| row < u64::from(rows))
            })
        });
        list.clamp_state(list_area, state);
        if let Some(index) = in_view {
            list.reveal(list_area, state, index);
        }
    }

    /// The list state to paint in `list_area`.
    fn painted_list(
        list: &SelectableList<'_>,
        list_area: Rect,
        state: &SelectDropdownState,
    ) -> SelectableListState {
        let mut painted = *state;
        Self::reveal_focus(list, list_area, &mut painted.list_rows, &mut painted.list);
        painted.list
    }

    /// Return the natural size: a width that fits every closed label and the
    /// option list, and one closed row plus every option row when open.
    #[must_use]
    pub fn size(&self, state: SelectDropdownState) -> (u16, u16) {
        let items = self.list_items();
        let (list_width, _) = SelectableList::new(&items).size();
        let marker_width = 2;
        let closed_width = self
            .options
            .iter()
            .map(|option| display_width(&option.label))
            .chain(std::iter::once(display_width(self.placeholder)))
            .max()
            .unwrap_or(0)
            .saturating_add(marker_width);
        let width = closed_width.max(usize::from(list_width));
        let height = if state.open {
            self.list_height().saturating_add(1)
        } else {
            1
        };
        (u16::try_from(width).unwrap_or(u16::MAX), height)
    }

    /// Paint the closed control row and, when open, the option list through a
    /// scoped local-coordinate context whose origin is this control's
    /// top-left corner.
    pub fn paint(
        &self,
        area: Rect,
        state: &SelectDropdownState,
        fallback: Style,
        cx: &mut PaintCx<'_, '_>,
    ) {
        if area.is_empty() {
            return;
        }
        let fallback = crate::common::surface_fallback(self.styles.normal, fallback);
        let closed_area = Rect::new(area.x, area.y, area.width, 1);
        cx.write_line_with_fallback_style(
            LocalRect::terminal(closed_area),
            &self.closed_line(*state),
            fallback,
        );
        if state.open {
            let items = self.list_items();
            let list_area = self.list_area(area);
            let list = self.list(&items, list_area);
            let list_state = Self::painted_list(&list, list_area, state);
            list.items_revision(self.items_revision())
                .paint(list_area, &list_state, fallback, cx);
        }
    }

    /// Handle one input event.
    pub fn handle_event(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
        event: &Event,
    ) -> SelectDropdownOutcome {
        if matches!(
            event,
            Event::Focus(bmux_tui::event::FocusEvent::Lost) | Event::Resize(_)
        ) {
            return self.cancel_pointer_input(area, state);
        }
        let pointer_outcome = if state.interaction.disabled || !self.policy.mouse.enabled {
            self.cancel_pointer_input(area, state)
        } else {
            SelectDropdownOutcome::Ignored
        };
        self.normalize_state(state);
        if state.interaction.disabled {
            return pointer_outcome;
        }
        let outcome = match event {
            Event::Key(stroke) => self.handle_key(area, state, *stroke),
            Event::Mouse(mouse) => self.handle_mouse(area, state, *mouse),
            Event::Resize(_) | Event::Paste(_) | Event::Focus(_) | Event::Tick | Event::User(_) => {
                SelectDropdownOutcome::Ignored
            }
        };
        if outcome == SelectDropdownOutcome::Ignored {
            pointer_outcome
        } else {
            outcome
        }
    }

    fn cancel_pointer_input(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
    ) -> SelectDropdownOutcome {
        let changed = state.interaction.pressed || state.interaction.hovered;
        state.interaction.pressed = false;
        state.interaction.hovered = false;
        let items = self.list_items();
        let list_area = self.list_area(area);
        let list_outcome = self.list(&items, list_area).handle_event(
            list_area,
            &mut state.list,
            &Event::Focus(bmux_tui::event::FocusEvent::Lost),
        );
        if changed || list_outcome != SelectableListOutcome::Ignored {
            SelectDropdownOutcome::Redraw
        } else {
            SelectDropdownOutcome::Ignored
        }
    }

    fn closed_line(&self, state: SelectDropdownState) -> Line {
        let label = state
            .selected
            .and_then(|index| self.options.get(index))
            .map_or(self.placeholder, |option| option.label.as_str());
        let marker = if state.open { '▴' } else { '▾' };
        Line::from_spans(vec![Span::styled(
            format!("{label} {marker}"),
            self.style_for(state),
        )])
    }

    const fn style_for(&self, state: SelectDropdownState) -> Style {
        if state.interaction.disabled {
            self.styles.disabled
        } else if state.interaction.pressed {
            self.styles.pressed
        } else if state.interaction.focused {
            self.styles.focused
        } else if state.interaction.hovered {
            self.styles.hovered
        } else {
            self.styles.normal
        }
    }

    fn handle_key(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
        stroke: KeyStroke,
    ) -> SelectDropdownOutcome {
        if !stroke.modifiers.is_empty() {
            return SelectDropdownOutcome::Ignored;
        }
        if state.open {
            match stroke.key {
                KeyCode::Escape if self.policy.escape_closes => return Self::close(state),
                KeyCode::Enter | KeyCode::Space | KeyCode::Char(' ') => {
                    return self.toggle_or_delegate_key(area, state, stroke);
                }
                _ => return self.delegate_to_list(area, state, &Event::Key(stroke)),
            }
        }
        match stroke.key {
            KeyCode::Enter if self.policy.enter_toggles => self.open(state),
            KeyCode::Space | KeyCode::Char(' ') if self.policy.space_toggles => self.open(state),
            KeyCode::Up | KeyCode::Down if self.policy.arrows_open => self.open(state),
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
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Insert
            | KeyCode::F(_) => SelectDropdownOutcome::Ignored,
        }
    }

    fn handle_mouse(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
        mouse: MouseEvent,
    ) -> SelectDropdownOutcome {
        if !self.policy.mouse.enabled {
            return SelectDropdownOutcome::Ignored;
        }
        // A dragged scrollbar thumb keeps the pointer until it is released.
        if state.open
            && !state.interaction.pressed
            && (state.list.scroll.dragging_scrollbar()
                || self.list_area(area).contains(mouse.position))
        {
            return self.delegate_to_list(area, state, &Event::Mouse(mouse));
        }
        let closed_area = Rect::new(area.x, area.y, area.width, 1);
        let hit = closed_area.contains(mouse.position);
        match mouse.kind {
            MouseEventKind::Move if self.policy.mouse.hover => {
                if state.interaction.hovered == hit {
                    SelectDropdownOutcome::Ignored
                } else {
                    state.interaction.hovered = hit;
                    SelectDropdownOutcome::Redraw
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.policy.mouse.click && hit => {
                state.interaction.pressed = true;
                state.interaction.focused = true;
                SelectDropdownOutcome::Redraw
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let was_pressed = state.interaction.pressed;
                state.interaction.pressed = false;
                if self.policy.mouse.click && was_pressed && hit {
                    self.toggle(state)
                } else if was_pressed {
                    SelectDropdownOutcome::Redraw
                } else {
                    SelectDropdownOutcome::Ignored
                }
            }
            MouseEventKind::Down(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight
            | MouseEventKind::Move => SelectDropdownOutcome::Ignored,
        }
    }

    fn toggle_or_delegate_key(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
        stroke: KeyStroke,
    ) -> SelectDropdownOutcome {
        if state.list.focused().is_some() {
            self.delegate_to_list(area, state, &Event::Key(stroke))
        } else {
            Self::close(state)
        }
    }

    fn delegate_to_list(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
        event: &Event,
    ) -> SelectDropdownOutcome {
        let items = self.list_items();
        let list_area = self.list_area(area);
        let list = self.list(&items, list_area);
        Self::reveal_focus(&list, list_area, &mut state.list_rows, &mut state.list);
        match list.handle_event(list_area, &mut state.list, event) {
            SelectableListOutcome::Ignored => SelectDropdownOutcome::Ignored,
            SelectableListOutcome::Redraw => SelectDropdownOutcome::Redraw,
            SelectableListOutcome::Focused(index) => SelectDropdownOutcome::Focused(index),
            SelectableListOutcome::Selected(index) => {
                state.selected = Some(index);
                state.open = false;
                SelectDropdownOutcome::Selected(index)
            }
        }
    }

    /// Offer one event to a type-to-find query, moving the focus to the option it finds.
    ///
    /// Typing on a closed select opens it on that option and returns
    /// [`SelectDropdownOutcome::Opened`]; the choice is made with Enter or a click, as always.
    /// Returns [`SelectDropdownOutcome::Ignored`] when the event types nothing: handle it with
    /// [`Self::handle_event`] then. A typed character that finds nothing is
    /// [`SelectDropdownOutcome::Redraw`]. See [`crate::type_to_find`].
    pub fn type_to_find(
        &self,
        area: Rect,
        state: &mut SelectDropdownState,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
    ) -> SelectDropdownOutcome {
        self.normalize_state(state);
        if state.interaction.disabled {
            return SelectDropdownOutcome::Ignored;
        }
        let items = self.list_items();
        let list_area = self.list_area(area);
        let list = self.list(&items, list_area);
        // A closed list searches from the choice, not from where it was left.
        let mut found = *state;
        if !state.open {
            found.set_open(true);
        }
        Self::reveal_focus(&list, list_area, &mut found.list_rows, &mut found.list);
        match list.type_to_find(list_area, &mut found.list, finder, event, now) {
            SelectableListOutcome::Focused(index) => {
                let opened = !state.open;
                *state = found;
                if opened {
                    // The layout is still the closed one: scroll again once it is open.
                    state.list_rows = None;
                    SelectDropdownOutcome::Opened
                } else {
                    SelectDropdownOutcome::Focused(index)
                }
            }
            SelectableListOutcome::Redraw | SelectableListOutcome::Selected(_) => {
                SelectDropdownOutcome::Redraw
            }
            SelectableListOutcome::Ignored => SelectDropdownOutcome::Ignored,
        }
    }

    fn open(&self, state: &mut SelectDropdownState) -> SelectDropdownOutcome {
        if state.open {
            SelectDropdownOutcome::Ignored
        } else {
            state.open = true;
            state.list_rows = None;
            state
                .list
                .set_focused(state.selected.or_else(|| self.first_enabled_index()));
            SelectDropdownOutcome::Opened
        }
    }

    const fn close(state: &mut SelectDropdownState) -> SelectDropdownOutcome {
        if state.open {
            state.open = false;
            SelectDropdownOutcome::Closed
        } else {
            SelectDropdownOutcome::Ignored
        }
    }

    fn toggle(&self, state: &mut SelectDropdownState) -> SelectDropdownOutcome {
        if state.open {
            Self::close(state)
        } else {
            self.open(state)
        }
    }

    fn normalize_state(&self, state: &mut SelectDropdownState) {
        if state
            .selected
            .is_some_and(|index| index >= self.options.len())
        {
            state.set_selected(None);
        }
    }

    fn list_items(&self) -> Vec<SelectableListItem> {
        self.options
            .iter()
            .map(|option| SelectableListItem {
                id: option.id.clone(),
                lines: vec![Line::from(option.label.clone())],
                disabled: option.disabled,
                trailing: None,
                background: None,
            })
            .collect()
    }

    /// The revision of the option rows: everything [`Self::list_items`] reads from the
    /// options, so the open list's rows can be drawn from a picture while it holds.
    fn items_revision(&self) -> u64 {
        let mut revision = std::collections::hash_map::DefaultHasher::new();
        for option in self.options {
            option.id.hash(&mut revision);
            option.label.hash(&mut revision);
            option.disabled.hash(&mut revision);
        }
        revision.finish()
    }

    fn list_height(&self) -> u16 {
        u16::try_from(self.options.len()).unwrap_or(u16::MAX)
    }

    fn first_enabled_index(&self) -> Option<usize> {
        self.options.iter().position(|option| !option.disabled)
    }
}

/// Canonical component-lifecycle select/dropdown control.
///
/// The component measures one closed row plus the option list while open,
/// paints through the scoped paint context, scrolls the list within the rows
/// it is given (fewer than its options when the parent constrains or clips
/// it), registers the closed row as the
/// focusable composite region and each visible option as an item region, and
/// routes events through the same resolved layout. Control state remains
/// caller-owned through an interior-mutable `Cell`.
pub struct SelectDropdownComponent<'a, 'state> {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    id: LayoutId,
    select: SelectDropdown<'a>,
    state: &'state Cell<SelectDropdownState>,
    fallback: Style,
}

impl<'a, 'state> SelectDropdownComponent<'a, 'state> {
    /// Dispatch through resolved component geometry while retaining selection details.
    #[must_use = "the outcome says whether an option was chosen"]
    pub fn handle_event(
        &self,
        event: &Event,
        layout: &LayoutNode,
        cx: &EventCx<'_>,
    ) -> SelectDropdownOutcome {
        let mut state = self.state.get();
        let captured = state.list.scroll.dragging_scrollbar();
        let Some(event) = crate::common::local_control_event(event, cx, layout, captured) else {
            return SelectDropdownOutcome::Ignored;
        };
        let outcome = self
            .select
            .handle_event(event_area(layout, cx), &mut state, &event);
        self.state.set(state);
        outcome
    }

    /// Offer one event to a type-to-find query through resolved component geometry. See
    /// [`SelectDropdown::type_to_find`].
    pub fn type_to_find(
        &self,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
        layout: &LayoutNode,
        cx: &EventCx<'_>,
    ) -> SelectDropdownOutcome {
        let mut state = self.state.get();
        let area = event_area(layout, cx);
        let outcome = self
            .select
            .type_to_find(area, &mut state, finder, event, now);
        self.state.set(state);
        outcome
    }

    /// Override pointer presentation without changing input routing or mouse policy.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Create a select/dropdown with stable identity and caller-owned state.
    #[must_use]
    pub fn new(
        id: impl Into<LayoutId>,
        options: &'a [SelectOption],
        state: &'state Cell<SelectDropdownState>,
    ) -> Self {
        Self {
            id: id.into(),
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            select: SelectDropdown::new(options),
            state,
            fallback: Style::new(),
        }
    }

    /// Set placeholder text used when no option is selected.
    #[must_use]
    pub const fn placeholder(mut self, placeholder: &'a str) -> Self {
        self.select.placeholder = placeholder;
        self
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: SelectDropdownPolicy) -> Self {
        self.select.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: SelectDropdownStyles) -> Self {
        self.select.styles = styles;
        self
    }

    /// Set the row fill style applied beneath the control and option rows.
    #[must_use]
    pub const fn fallback_style(mut self, fallback: Style) -> Self {
        self.fallback = fallback;
        self
    }
}

/// The control's local area without the rows cut off below the clip, whose bottom edge is at
/// local row `clip_bottom`. The list scrolls within the rows that are left.
fn shown_area(layout: &LayoutNode, clip_bottom: i64) -> Rect {
    let mut area = crate::common::local_area_of(layout.size);
    area.height = area
        .height
        .min(u16::try_from(clip_bottom.max(0)).unwrap_or(u16::MAX));
    area
}

/// [`shown_area`] for input, from the same clip as painting.
fn event_area(layout: &LayoutNode, cx: &EventCx<'_>) -> Rect {
    let shown = cx.find_visible_rect(&layout.id).unwrap_or_default();
    let (_, bottom) = cx.local_point(Point::new(shown.x, shown.bottom()));
    shown_area(layout, bottom)
}

impl Component for SelectDropdownComponent<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        let state = self.state.get();
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut layout);
        self.select.placeholder.hash(&mut layout);
        for option in self.select.options {
            option.id.hash(&mut layout);
            option.label.hash(&mut layout);
        }
        state.open.hash(&mut layout);

        let mut paint = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", self.pointer_intent).hash(&mut paint);
        for option in self.select.options {
            option.disabled.hash(&mut paint);
        }
        format!("{:?}", self.select.styles).hash(&mut paint);
        format!("{:?}", self.fallback).hash(&mut paint);
        format!("{state:?}").hash(&mut paint);
        ComponentRevision::new(layout.finish(), paint.finish())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let (width, height) = self.select.size(self.state.get());
        LayoutNode::leaf(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(
                width.into(),
                u64::try_from(usize::from(height)).unwrap_or(u64::MAX),
            )),
        )
        .with_metadata(LayoutMetadata::new().semantic("select"))
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let clip = cx.area();
        let area = shown_area(layout, clip.y.saturating_add(clip.height.into()));
        if area.is_empty() {
            return;
        }
        let state = self.state.get();
        let closed_area = Rect::new(0, 0, area.width, 1);
        cx.push_hit(
            SceneRegion::new(self.id.as_str(), closed_area)
                .role(HitRole::ListItem)
                .pointer_intent(self.pointer_intent)
                .pointer_events(self.select.policy.mouse.enabled)
                .hoverable(self.select.policy.mouse.enabled && self.select.policy.mouse.hover)
                .focusable(true)
                .enabled(!state.interaction.disabled),
        );
        if state.open {
            let list_area = self.select.list_area(area);
            if !list_area.is_empty() {
                cx.push_hit(
                    SceneRegion::new(format!("{}.options", self.id.as_str()), list_area)
                        .role(HitRole::ListItem)
                        .pointer_intent(self.pointer_intent)
                        .pointer_events(self.select.policy.mouse.enabled)
                        .hoverable(
                            self.select.policy.mouse.enabled && self.select.policy.mouse.hover,
                        )
                        .focusable(false)
                        .enabled(!state.interaction.disabled),
                );
                let items = self.select.list_items();
                let list = self.select.list(&items, list_area);
                let list_state = SelectDropdown::painted_list(&list, list_area, &state);
                for region in list.visible_semantic_regions(list_area, &list_state) {
                    let option_id = format!("{}.{}", self.id.as_str(), region.key);
                    let disabled = self
                        .select
                        .options
                        .iter()
                        .find(|option| option.id == region.key)
                        .is_none_or(|option| option.disabled);
                    cx.push_hit(
                        SceneRegion::new(option_id.clone(), region.rect)
                            .role(HitRole::ListItem)
                            .pointer_intent(self.pointer_intent)
                            .pointer_events(self.select.policy.mouse.enabled)
                            .hoverable(
                                self.select.policy.mouse.enabled && self.select.policy.mouse.hover,
                            )
                            .enabled(!state.interaction.disabled && !disabled),
                    );
                    cx.push_semantic(SemanticRegion::new(option_id, region.rect, "option"));
                }
            }
        }
        self.select.paint(area, &state, self.fallback, cx);
        cx.push_semantic(SemanticRegion::new(self.id.as_str(), area, "select"));
        cx.push_damage(LocalRect::new(0, 0, area.width, area.height));
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        match self.handle_event(event, layout, cx) {
            SelectDropdownOutcome::Ignored => EventOutcome::Ignored,
            SelectDropdownOutcome::Redraw
            | SelectDropdownOutcome::Opened
            | SelectDropdownOutcome::Closed
            | SelectDropdownOutcome::Focused(_)
            | SelectDropdownOutcome::Selected(_) => EventOutcome::Redraw,
        }
    }
}

impl crate::theme::ComponentTheme {
    /// Convert this semantic component theme into [`SelectDropdownStyles`].
    #[must_use]
    pub fn select_dropdown_styles(self) -> SelectDropdownStyles {
        SelectDropdownStyles::from(self)
    }
}

impl From<crate::theme::ComponentTheme> for SelectDropdownStyles {
    fn from(theme: crate::theme::ComponentTheme) -> Self {
        let theme = theme.for_surface(crate::theme::ComponentSurfaceDepth::Normal);
        Self {
            normal: theme.text,
            focused: theme.focused,
            hovered: theme.hover,
            pressed: theme.selected,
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

    use super::{
        SelectDropdown, SelectDropdownComponent, SelectDropdownOutcome, SelectDropdownPolicy,
        SelectDropdownState, SelectOption,
    };

    fn render_component(
        component: &SelectDropdownComponent<'_, '_>,
        area: Rect,
        frame: &mut Frame<'_>,
    ) {
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        PaintCx::new(frame).with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
    }

    #[test]
    fn pointer_override_invalidates_paint_without_remeasuring_layout() {
        use bmux_tui::pointer::{PointerIntent, PointerShape};

        let options = options();
        let state = Cell::new(SelectDropdownState::new(Some(1)));
        let component = SelectDropdownComponent::new("status", &options, &state);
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
    fn renders_closed_selected_option() {
        let options = options();
        let state = Cell::new(SelectDropdownState::new(Some(1)));
        let component = SelectDropdownComponent::new("status", &options, &state);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 1));
        let mut frame = Frame::new(&mut buffer);

        render_component(&component, Rect::new(0, 0, 14, 1), &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("Published ▾   ")
        );
    }

    #[test]
    fn component_measures_closed_and_open_heights() {
        let options = options();
        let state = Cell::new(SelectDropdownState::new(Some(0)));
        let component = SelectDropdownComponent::new("status", &options, &state);
        let mut cx = LayoutCx::new();

        let closed = component.layout(Constraints::for_width(14), &mut cx);
        assert_eq!(closed.size.height, 1);
        assert_eq!(closed.size.width, 14);
        let closed_revision = component.revision();

        let mut opened = state.get();
        opened.set_open(true);
        state.set(opened);
        let open = component.layout(Constraints::for_width(14), &mut cx);
        assert_eq!(open.size.height, 3);
        assert_eq!(cx.measured_nodes(), 2);
        assert_ne!(
            closed_revision.layout,
            component.revision().layout,
            "opening the list changes measured height and must relayout"
        );
    }

    #[test]
    fn render_registers_closed_and_open_composite_geometry() {
        let options = options();
        let mut initial = SelectDropdownState::new(Some(0));
        initial.interaction.focused = true;
        initial.set_open(true);
        let state = Cell::new(initial);
        let component = SelectDropdownComponent::new("status", &options, &state);
        let mut buffer = Buffer::empty(Rect::new(4, 3, 20, 6));
        let mut frame = Frame::new(&mut buffer);

        render_component(&component, Rect::new(7, 4, 14, 3), &mut frame);

        let regions = frame.hits().regions();
        assert_eq!(regions.len(), 4);
        assert_eq!(regions[0].id.as_str(), "status");
        assert_eq!(regions[0].area, Rect::new(7, 4, 14, 1));
        assert_eq!(regions[0].role, HitRole::ListItem);
        assert!(regions[0].focusable);
        assert_eq!(regions[1].id.as_str(), "status.options");
        assert_eq!(regions[1].area, Rect::new(7, 5, 14, 2));
        assert!(!regions[1].focusable);
        assert_eq!(regions[2].id.as_str(), "status.draft");
        assert_eq!(regions[2].area, Rect::new(7, 5, 14, 1));
        assert_eq!(regions[3].id.as_str(), "status.published");
        assert_eq!(regions[3].area, Rect::new(7, 6, 14, 1));
        assert_eq!(frame.hits().focus_targets(None).len(), 1);
        assert_eq!(
            frame.buffer().row_symbols(5).as_deref(),
            Some("   > Draft          ")
        );
        assert!(
            frame
                .semantics()
                .regions()
                .iter()
                .any(|region| region.id == "status.published" && region.role == "option")
        );
    }

    #[test]
    fn open_list_is_clipped_to_the_assigned_area() {
        let options = options();
        let mut initial = SelectDropdownState::new(Some(0));
        initial.set_open(true);
        let state = Cell::new(initial);
        let component = SelectDropdownComponent::new("status", &options, &state);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 2));
        let mut frame = Frame::new(&mut buffer);

        render_component(&component, Rect::new(0, 0, 14, 2), &mut frame);

        let regions = frame.hits().regions();
        assert_eq!(regions[1].area, Rect::new(0, 1, 14, 1));
        assert!(
            regions
                .iter()
                .all(|region| region.id.as_str() != "status.published")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("> Draft      ┃")
        );
    }

    #[test]
    fn disabled_dropdown_is_excluded_from_traversal() {
        let options = options();
        let mut initial = SelectDropdownState::new(Some(0));
        initial.set_disabled(true);
        let state = Cell::new(initial);
        let component = SelectDropdownComponent::new("status", &options, &state);
        let mut buffer = Buffer::empty(Rect::new(2, 2, 16, 2));
        let mut frame = Frame::new(&mut buffer);

        render_component(&component, Rect::new(3, 2, 14, 1), &mut frame);

        assert_eq!(frame.hits().regions().len(), 1);
        assert!(!frame.hits().regions()[0].enabled);
        assert_eq!(
            frame.hits().focus_targets(None),
            [] as [bmux_tui::hit::HitId; 0]
        );
    }

    #[test]
    fn component_routes_events_through_resolved_layout_and_updates_caller_state() {
        let options = options();
        let mut initial = SelectDropdownState::new(Some(0));
        initial.interaction.focused = true;
        let state = Cell::new(initial);
        let component = SelectDropdownComponent::new("status", &options, &state);
        let layout = component.layout(
            Constraints::tight(Rect::new(0, 0, 14, 3).size()),
            &mut LayoutCx::new(),
        );

        assert_eq!(
            component.event(
                &Event::Key(KeyStroke::simple(KeyCode::Enter)),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Redraw
        );
        assert!(state.get().is_open());

        let layout = component.layout(
            Constraints::tight(Rect::new(0, 0, 14, 3).size()),
            &mut LayoutCx::new(),
        );
        assert_eq!(
            component.event(
                &Event::Mouse(MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    Point::new(2, 2),
                )),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Redraw
        );
        assert_eq!(
            component.event(
                &Event::Mouse(MouseEvent::new(
                    MouseEventKind::Up(MouseButton::Left),
                    Point::new(2, 2),
                )),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Redraw
        );
        assert_eq!(state.get().selected(), Some(1));
        assert!(!state.get().is_open());
        assert_eq!(
            component.event(&Event::Tick, &layout, &mut EventCx::new(&layout)),
            EventOutcome::Ignored
        );
    }

    #[test]
    fn mouse_disable_cancels_press_without_blocking_keyboard_selection() {
        let options = options();
        let mut select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        state.interaction.focused = true;
        select.open(&mut state);
        let area = Rect::new(0, 0, 14, 4);
        select.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(1, 0),
            )),
        );
        assert!(state.interaction.pressed);
        select.policy.mouse.enabled = false;
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Down))
            ),
            SelectDropdownOutcome::Focused(1)
        );
        assert!(!state.interaction.pressed);
        assert!(state.interaction.focused);
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Enter))
            ),
            SelectDropdownOutcome::Selected(1)
        );
        assert_eq!(state.selected(), Some(1));
        assert!(!state.is_open());
    }

    #[test]
    fn enter_opens_focused_dropdown() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        state.interaction.focused = true;

        let outcome = select.handle_event(
            Rect::new(0, 0, 14, 3),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(outcome, SelectDropdownOutcome::Opened);
        assert!(state.is_open());
    }

    #[test]
    fn open_dropdown_delegates_selection_to_list() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        state.interaction.focused = true;
        state.set_open(true);

        let moved = select.handle_event(
            Rect::new(0, 0, 14, 3),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Down)),
        );
        let selected = select.handle_event(
            Rect::new(0, 0, 14, 3),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(moved, SelectDropdownOutcome::Focused(1));
        assert_eq!(selected, SelectDropdownOutcome::Selected(1));
        assert_eq!(state.selected(), Some(1));
        assert!(!state.is_open());
    }

    #[test]
    fn mouse_click_toggles_closed_control() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        let area = Rect::new(0, 0, 14, 3);

        let down = select.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(1, 0),
            )),
        );
        let up = select.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Up(MouseButton::Left),
                Point::new(1, 0),
            )),
        );

        assert_eq!(down, SelectDropdownOutcome::Redraw);
        assert_eq!(up, SelectDropdownOutcome::Opened);
        assert!(state.is_open());
    }

    #[test]
    fn disabling_click_before_release_cancels_dropdown_toggle() {
        let options = options();
        let mut select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        let area = Rect::new(0, 0, 14, 3);
        let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 0)));
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left))
            ),
            SelectDropdownOutcome::Redraw
        );
        assert!(state.interaction.pressed);
        select.policy.mouse.click = false;
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectDropdownOutcome::Redraw
        );
        assert!(!state.interaction.pressed);
        assert!(!state.is_open());
        select.policy.mouse.click = true;
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectDropdownOutcome::Ignored
        );
        assert!(!state.is_open());
    }

    #[test]
    fn open_list_respects_click_policy_changes() {
        let options = options();
        let mut select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        select.open(&mut state);
        let area = Rect::new(0, 0, 14, 4);
        let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, 2)));
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left))
            ),
            SelectDropdownOutcome::Redraw
        );
        select.policy.mouse.click = false;
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectDropdownOutcome::Redraw
        );
        assert!(state.is_open());
        assert_eq!(state.selected, Some(0));
        select.policy.mouse.click = true;
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left))
            ),
            SelectDropdownOutcome::Ignored
        );
        assert!(state.is_open());
        assert_eq!(state.selected, Some(0));
    }

    #[test]
    fn trigger_release_over_open_list_cancels_trigger_press() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        select.open(&mut state);
        let area = Rect::new(0, 0, 14, 4);
        let mouse = |kind, y| Event::Mouse(MouseEvent::new(kind, Point::new(1, y)));
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left), 0)
            ),
            SelectDropdownOutcome::Redraw
        );
        assert!(state.interaction.pressed);
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left), 2)
            ),
            SelectDropdownOutcome::Redraw
        );
        assert!(!state.interaction.pressed);
        assert!(state.is_open());
        assert_eq!(state.selected, Some(0));
        assert_eq!(
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left), 0)
            ),
            SelectDropdownOutcome::Ignored
        );
        assert!(state.is_open());
    }

    #[test]
    fn focus_loss_cancels_trigger_and_list_presses() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let area = Rect::new(0, 0, 14, 4);
        for row in [0, 2] {
            let mut state = SelectDropdownState::new(Some(0));
            select.open(&mut state);
            let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, row)));
            assert_eq!(
                select.handle_event(
                    area,
                    &mut state,
                    &mouse(MouseEventKind::Down(MouseButton::Left))
                ),
                SelectDropdownOutcome::Redraw
            );
            let focus_event = Event::Focus(bmux_tui::event::FocusEvent::Lost);
            assert_eq!(
                select.handle_event(area, &mut state, &focus_event),
                SelectDropdownOutcome::Redraw
            );
            assert!(!state.interaction.pressed);
            assert!(!state.interaction.hovered);
            assert_eq!(
                select.handle_event(area, &mut state, &focus_event),
                SelectDropdownOutcome::Ignored
            );
            assert_eq!(
                select.handle_event(
                    area,
                    &mut state,
                    &mouse(MouseEventKind::Up(MouseButton::Left))
                ),
                SelectDropdownOutcome::Ignored
            );
            assert!(state.is_open());
            assert_eq!(state.selected, Some(0));
        }
    }

    #[test]
    fn resize_cancels_trigger_and_list_presses() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let area = Rect::new(0, 0, 14, 4);
        for row in [0, 2] {
            let mut state = SelectDropdownState::new(Some(0));
            select.open(&mut state);
            let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, row)));
            select.handle_event(
                area,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left)),
            );
            let resize = Event::Resize(area.size());
            assert_eq!(
                select.handle_event(area, &mut state, &resize),
                SelectDropdownOutcome::Redraw
            );
            assert!(!state.interaction.pressed);
            assert_eq!(
                select.handle_event(area, &mut state, &resize),
                SelectDropdownOutcome::Ignored
            );
            assert_eq!(
                select.handle_event(
                    area,
                    &mut state,
                    &mouse(MouseEventKind::Up(MouseButton::Left))
                ),
                SelectDropdownOutcome::Ignored
            );
            assert!(state.is_open());
            assert_eq!(state.selected, Some(0));
        }
    }

    #[test]
    fn mouse_disabled_component_retains_only_keyboard_target() {
        let options = options();
        for open in [false, true] {
            let mut initial = SelectDropdownState::new(Some(0));
            if open {
                SelectDropdown::new(&options).open(&mut initial);
            }
            let state = Cell::new(initial);
            let mut policy = SelectDropdownPolicy::default();
            policy.mouse.enabled = false;
            let component = SelectDropdownComponent::new("select", &options, &state).policy(policy);
            let layout = component.layout(Constraints::for_width(14), &mut LayoutCx::new());
            let mut buffer = Buffer::empty(Rect::new(0, 0, 14, 10));
            let mut frame = Frame::new(&mut buffer);
            component.paint(&layout, &mut PaintCx::new(&mut frame));
            let regions = frame.hits().regions();
            assert_eq!(regions.len(), if open { options.len() + 2 } else { 1 });
            assert!(regions[0].enabled);
            assert!(regions[0].focusable);
            for region in regions {
                assert!(!region.pointer_events);
                assert!(!region.hoverable);
            }
        }
    }

    #[test]
    fn disabling_pointer_input_cancels_trigger_and_list_presses() {
        let options = options();
        let area = Rect::new(0, 0, 14, 4);
        for disable_control in [false, true] {
            for row in [0, 2] {
                let mut select = SelectDropdown::new(&options);
                let mut state = SelectDropdownState::new(Some(0));
                select.open(&mut state);
                let mouse = |kind| Event::Mouse(MouseEvent::new(kind, Point::new(1, row)));
                select.handle_event(
                    area,
                    &mut state,
                    &mouse(MouseEventKind::Down(MouseButton::Left)),
                );
                if disable_control {
                    state.interaction.disabled = true;
                } else {
                    select.policy.mouse.enabled = false;
                }
                assert_eq!(
                    select.handle_event(area, &mut state, &Event::Tick),
                    SelectDropdownOutcome::Redraw
                );
                assert_eq!(
                    select.handle_event(area, &mut state, &Event::Tick),
                    SelectDropdownOutcome::Ignored
                );
                state.interaction.disabled = false;
                select.policy.mouse.enabled = true;
                assert_eq!(
                    select.handle_event(
                        area,
                        &mut state,
                        &mouse(MouseEventKind::Up(MouseButton::Left))
                    ),
                    SelectDropdownOutcome::Ignored
                );
                assert!(state.is_open());
                assert_eq!(state.selected(), Some(0));
            }
        }
    }

    #[test]
    fn disabled_dropdown_ignores_events() {
        let options = options();
        let select = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        state.interaction.focused = true;
        state.set_disabled(true);

        let outcome = select.handle_event(
            Rect::new(0, 0, 14, 3),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(outcome, SelectDropdownOutcome::Ignored);
        assert!(!state.is_open());
    }

    fn options() -> Vec<SelectOption> {
        vec![
            SelectOption::new("draft", "Draft"),
            SelectOption::new("published", "Published"),
        ]
    }
}

#[cfg(test)]
mod focus_visual_tests {
    use bmux_tui::style::{Modifier, Style};

    use super::*;

    #[test]
    fn selected_value_survives_focus_and_style_opt_out() {
        let options = [SelectOption::new("one", "One")];
        let dropdown = SelectDropdown::new(&options);
        let mut state = SelectDropdownState::new(Some(0));
        let before = dropdown.closed_line(state);
        state.interaction.focused = true;
        let after = dropdown.closed_line(state);
        assert_eq!(before.width(), after.width());
        assert_eq!(before.spans[0].content, after.spans[0].content);
        assert!(after.spans[0].style.modifiers.contains(Modifier::UNDERLINE));
        assert_eq!(state.selected(), Some(0));
        state.interaction.disabled = true;
        assert_eq!(dropdown.style_for(state), dropdown.styles.disabled);
        state.interaction.disabled = false;
        let styles = SelectDropdownStyles {
            focused: Style::new(),
            ..dropdown.styles
        };
        assert_eq!(dropdown.styles(styles).style_for(state), Style::new());
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::SelectDropdownState;

    #[test]
    fn native_snapshot_preserves_private_state_and_rejects_bad_input_atomically() {
        let mut state = SelectDropdownState::new(Some(1));
        state.set_open(true);
        state.list.set_focused(Some(2));
        state.list.interaction.pressed = true;
        let snapshot = state.snapshot();
        let mut rebuilt = SelectDropdownState::new(Some(1));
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

#[cfg(test)]
mod pending_snapshot_tests {
    use super::SelectDropdownState;

    #[test]
    fn restoring_pending_choice_does_not_commit_it() {
        let mut state = SelectDropdownState::new(Some(0));
        state.set_open(true);
        state.list.set_focused(Some(2));
        let mut rebuilt = SelectDropdownState::new(None);
        rebuilt.restore_snapshot(&state.snapshot()).unwrap();
        assert!(rebuilt.is_open());
        assert_eq!(rebuilt.focused(), Some(2));
        assert_eq!(rebuilt.selected(), Some(0));
        rebuilt.set_selected(Some(1));
        rebuilt.interaction.focused = false;
        assert!(rebuilt.is_open());
        assert_eq!(rebuilt.focused(), Some(2));
        assert_eq!(rebuilt.selected(), Some(1));
    }
}

#[cfg(test)]
mod snapshot_event_tests {
    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::geometry::{Point, Rect};

    use super::{SelectDropdown, SelectDropdownOutcome, SelectDropdownState, SelectOption};

    #[test]
    fn pending_pointer_press_survives_rebuild_until_release() {
        let options = [
            SelectOption::new("one", "One"),
            SelectOption::new("two", "Two"),
        ];
        let control = SelectDropdown::new(&options);
        let area = Rect::new(0, 0, 12, 3);
        let mut state = SelectDropdownState::new(Some(0));
        state.set_open(true);
        let down = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            Point::new(1, 2),
        ));
        control.handle_event(area, &mut state, &down);
        assert_eq!(state.selected(), Some(0));
        let mut rebuilt = SelectDropdownState::new(None);
        rebuilt.restore_snapshot(&state.snapshot()).unwrap();
        let up = Event::Mouse(MouseEvent::new(
            MouseEventKind::Up(MouseButton::Left),
            Point::new(1, 2),
        ));
        assert_eq!(
            control.handle_event(area, &mut rebuilt, &up),
            SelectDropdownOutcome::Selected(1)
        );
        assert_eq!(rebuilt.selected(), Some(1));
        assert!(!rebuilt.is_open());
    }

    #[test]
    fn pending_keyboard_choice_can_be_cancelled_after_rebuild() {
        let options = [
            SelectOption::new("one", "One"),
            SelectOption::new("two", "Two"),
        ];
        let control = SelectDropdown::new(&options);
        let area = Rect::new(0, 0, 12, 3);
        let mut state = SelectDropdownState::new(Some(0));
        state.set_open(true);
        control.handle_event(
            area,
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Down)),
        );
        assert_eq!(state.focused(), Some(1));
        assert_eq!(state.selected(), Some(0));
        let mut rebuilt = SelectDropdownState::new(None);
        rebuilt.restore_snapshot(&state.snapshot()).unwrap();
        assert_eq!(
            control.handle_event(
                area,
                &mut rebuilt,
                &Event::Key(KeyStroke::simple(KeyCode::Escape))
            ),
            SelectDropdownOutcome::Closed
        );
        assert_eq!(rebuilt.selected(), Some(0));
        assert!(!rebuilt.is_open());
    }

    /// The open list's rows declare the options' revision: drawn from a picture while the
    /// options hold, and painted again when a label or a disabled flag changes.
    #[test]
    fn open_option_rows_follow_their_options_through_the_picture_cache() {
        use bmux_tui::picture::cache::{PictureCacheConfig, PictureCacheStats};
        use bmux_tui::terminal::Terminal;
        use bmux_tui::text::Line;

        fn frames(cached: bool) -> (Vec<Vec<u8>>, Option<PictureCacheStats>) {
            let area = Rect::new(0, 0, 16, 6);
            let mut terminal = Terminal::new(Vec::new(), area);
            terminal.set_picture_cache(cached.then_some(PictureCacheConfig {
                verify: false,
                ..PictureCacheConfig::DEFAULT
            }));
            let mut state = SelectDropdownState::new(Some(0));
            state.open = true;
            let mut written = Vec::new();
            for frame in 0..24 {
                // Each set of options is held for six frames, long enough to be drawn.
                let phase = frame / 6;
                let options = [
                    SelectOption::new("one", format!("One {}", phase % 2)),
                    SelectOption {
                        disabled: phase == 2,
                        ..SelectOption::new("two", "Two")
                    },
                ];
                let select = SelectDropdown::new(&options);
                terminal
                    .draw(|cx| {
                        cx.write_line(
                            bmux_tui::paint::LocalRect::new(0, 0, 16, 1),
                            &Line::from(format!("tick {frame}")),
                        );
                        select.paint(
                            Rect::new(0, 1, 16, 3),
                            &state,
                            bmux_tui::style::Style::new(),
                            cx,
                        );
                    })
                    .expect("drawn");
                written.push(std::mem::take(terminal.writer_mut()));
            }
            (written, terminal.picture_cache_stats())
        }

        let (plain, _) = frames(false);
        let (cached, stats) = frames(true);
        assert_eq!(plain, cached, "the cache changes no byte written");
        let stats = stats.expect("a cache");
        assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
        assert!(stats.hits > 0, "{stats:?}");
    }
}

#[cfg(test)]
mod scrolling_tests {
    use std::cell::Cell;
    use std::time::Instant;

    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::buffer::Buffer;
    use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx};
    use bmux_tui::composition::{Column, TextBlock};
    use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
    use bmux_tui::frame::Frame;
    use bmux_tui::geometry::{Point, Rect, Size};
    use bmux_tui::paint::PaintCx;

    use super::{
        SelectDropdown, SelectDropdownComponent, SelectDropdownOutcome, SelectDropdownPolicy,
        SelectDropdownState, SelectOption,
    };
    use crate::type_to_find::TypeToFind;

    /// The closed row and six rows of options.
    const AREA: Rect = Rect::new(0, 0, 16, 7);

    fn options(count: usize) -> Vec<SelectOption> {
        (0..count)
            .map(|index| SelectOption::new(format!("o{index}"), format!("Option {index}")))
            .collect()
    }

    fn opened(selected: Option<usize>) -> SelectDropdownState {
        let mut state = SelectDropdownState::new(selected);
        state.set_open(true);
        state
    }

    fn key(key: KeyCode) -> Event {
        Event::Key(KeyStroke::simple(key))
    }

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
        Event::Mouse(MouseEvent::new(kind, Point::new(x, y)))
    }

    /// Paint in a buffer one row taller than `area` and return the option ids that are hit
    /// regions, after checking that each is painted on its own row.
    fn shown(options: &[SelectOption], state: SelectDropdownState, area: Rect) -> Vec<String> {
        let cell = Cell::new(state);
        let component = SelectDropdownComponent::new("s", options, &cell);
        let mut buffer = Buffer::empty(Rect::new(0, 0, area.width, area.height + 1));
        let mut frame = Frame::new(&mut buffer);
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        component.paint(&layout, &mut PaintCx::new(&mut frame));
        let ids = options
            .iter()
            .filter_map(|option| {
                let region = frame
                    .hits()
                    .regions()
                    .iter()
                    .find(|region| region.id.as_str() == format!("s.{}", option.id))?;
                let row = frame.buffer().row_symbols(region.area.y).unwrap();
                assert!(
                    area.width < 14 || row.contains(&option.label),
                    "{row:?} for {option:?}"
                );
                assert!(region.area.bottom() <= area.bottom());
                Some(option.id.clone())
            })
            .collect();
        assert_eq!(cell.get(), state, "painting changes no state");
        assert_eq!(
            frame.buffer().row_symbols(area.height).unwrap().trim(),
            "",
            "nothing is painted below the area"
        );
        ids
    }

    fn ids(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|index| format!("o{index}")).collect()
    }

    #[test]
    fn keys_scroll_thirty_options_in_six_rows() {
        let options = options(30);
        let select = SelectDropdown::new(&options);
        let mut state = opened(Some(0));
        assert_eq!(shown(&options, state, AREA), ids(0..6));
        for index in 1..=6 {
            assert_eq!(
                select.handle_event(AREA, &mut state, &key(KeyCode::Down)),
                SelectDropdownOutcome::Focused(index)
            );
        }
        assert_eq!(shown(&options, state, AREA), ids(1..7));
        select.handle_event(AREA, &mut state, &key(KeyCode::End));
        assert_eq!(state.focused(), Some(29));
        assert_eq!(shown(&options, state, AREA), ids(24..30));
        select.handle_event(AREA, &mut state, &key(KeyCode::PageUp));
        assert_eq!(state.focused(), Some(24));
        select.handle_event(AREA, &mut state, &key(KeyCode::PageUp));
        assert_eq!(state.focused(), Some(19));
        assert_eq!(shown(&options, state, AREA), ids(19..25));
        select.handle_event(AREA, &mut state, &key(KeyCode::Home));
        assert_eq!(shown(&options, state, AREA), ids(0..6));
    }

    #[test]
    fn a_click_after_the_wheel_chooses_the_option_under_the_pointer() {
        let options = options(30);
        let select = SelectDropdown::new(&options);
        let mut state = opened(Some(0));
        for _ in 0..4 {
            assert_eq!(
                select.handle_event(AREA, &mut state, &mouse(MouseEventKind::ScrollDown, 2, 3)),
                SelectDropdownOutcome::Redraw
            );
        }
        assert_eq!(shown(&options, state, AREA), ids(4..10));
        assert_eq!(state.focused(), Some(0), "the wheel moves no option");
        select.handle_event(
            AREA,
            &mut state,
            &mouse(MouseEventKind::Down(MouseButton::Left), 2, 3),
        );
        assert_eq!(
            select.handle_event(
                AREA,
                &mut state,
                &mouse(MouseEventKind::Up(MouseButton::Left), 2, 3),
            ),
            SelectDropdownOutcome::Selected(6)
        );
        // Below the painted list there is nothing to hit.
        let mut state = opened(Some(0));
        assert_eq!(
            select.handle_event(
                AREA,
                &mut state,
                &mouse(MouseEventKind::Down(MouseButton::Left), 2, 7),
            ),
            SelectDropdownOutcome::Ignored
        );
    }

    #[test]
    fn opening_shows_the_selected_option_however_it_is_opened() {
        let options = options(30);
        let select = SelectDropdown::new(&options);
        let mut by_key = SelectDropdownState::new(Some(25));
        select.handle_event(AREA, &mut by_key, &key(KeyCode::Enter));
        for state in [opened(Some(25)), by_key] {
            assert_eq!(shown(&options, state, AREA), ids(20..26));
            let mut state = state;
            select.handle_event(AREA, &mut state, &mouse(MouseEventKind::ScrollUp, 2, 3));
            assert_eq!(
                shown(&options, state, AREA),
                ids(19..25),
                "the wheel starts from what is shown and is not undone"
            );
            state.set_open(false);
            state.set_open(true);
            assert_eq!(shown(&options, state, AREA), ids(20..26));
        }
    }

    #[test]
    fn a_resize_keeps_the_focused_option_in_view() {
        let options = options(30);
        let select = SelectDropdown::new(&options);
        let mut state = opened(Some(25));
        select.handle_event(AREA, &mut state, &key(KeyCode::Down));
        for height in [4, 2, 12, 31, 3] {
            let area = Rect::new(0, 0, 16, height);
            select.handle_event(area, &mut state, &Event::Resize(Size::new(16, height)));
            assert!(
                shown(&options, state, area).contains(&"o26".to_owned()),
                "{height} rows"
            );
        }
    }

    #[test]
    fn a_resize_keeps_the_place_scrolled_to_away_from_the_focus() {
        let options = options(30);
        let select = SelectDropdown::new(&options);
        let mut state = opened(Some(25));
        for _ in 0..10 {
            select.handle_event(AREA, &mut state, &mouse(MouseEventKind::ScrollUp, 2, 3));
        }
        assert_eq!(shown(&options, state, AREA), ids(10..16));
        for (height, visible) in [(4, 10..13), (1, 0..0), (9, 10..18), (7, 10..16)] {
            let area = Rect::new(0, 0, 16, height);
            assert_eq!(shown(&options, state, area), ids(visible.clone()));
            // An event at the new height resolves the same place.
            select.handle_event(area, &mut state, &key(KeyCode::Left));
            assert_eq!(shown(&options, state, area), ids(visible));
        }
        // Scrolled to the end, a taller list only fills its rows, and a smaller one stays.
        let mut state = opened(Some(3));
        for _ in 0..40 {
            select.handle_event(AREA, &mut state, &mouse(MouseEventKind::ScrollDown, 2, 3));
        }
        assert_eq!(shown(&options, state, Rect::new(0, 0, 16, 11)), ids(20..30));
        assert_eq!(shown(&options, state, Rect::new(0, 0, 16, 4)), ids(24..27));
    }

    #[test]
    fn the_scrollbar_shows_only_while_options_overflow_and_drags_past_the_list() {
        let last_column = |count: usize| {
            let options = options(count);
            let mut buffer = Buffer::empty(AREA);
            let mut frame = Frame::new(&mut buffer);
            SelectDropdown::new(&options).paint(
                AREA,
                &opened(Some(0)),
                bmux_tui::style::Style::new(),
                &mut PaintCx::new(&mut frame),
            );
            (1..7)
                .map(|row| {
                    let row = buffer.row_symbols(row).unwrap();
                    row.chars().last().unwrap()
                })
                .collect::<String>()
        };
        assert_eq!(last_column(6).trim(), "");
        assert_ne!(last_column(7).trim(), "");

        let options = options(30);
        let select = SelectDropdown::new(&options);
        let mut state = opened(Some(0));
        for (kind, y) in [
            (MouseEventKind::Down(MouseButton::Left), 1),
            (MouseEventKind::Drag(MouseButton::Left), 40),
        ] {
            select.handle_event(AREA, &mut state, &mouse(kind, 15, y));
        }
        assert_eq!(shown(&options, state, AREA), ids(24..30));
        select.handle_event(
            AREA,
            &mut state,
            &mouse(MouseEventKind::Up(MouseButton::Left), 15, 40),
        );
        assert!(!state.list.scroll.dragging_scrollbar());
        assert!(state.is_open());
    }

    #[test]
    fn wide_labels_scroll_and_are_found_by_typing() {
        let options = ["東京", "大阪", "京都", "東北", "札幌", "福岡", "東大阪"]
            .iter()
            .enumerate()
            .map(|(index, label)| SelectOption::new(format!("o{index}"), *label))
            .collect::<Vec<_>>();
        let select = SelectDropdown::new(&options);
        let area = Rect::new(0, 0, 16, 4);
        let now = Instant::now();
        let mut finder = TypeToFind::new();
        let mut state = SelectDropdownState::new(Some(1));
        let mut type_char = |state: &mut SelectDropdownState, ch| {
            let event = key(KeyCode::Char(ch));
            select.type_to_find(area, state, &mut finder, &event, now)
        };
        assert_eq!(
            type_char(&mut state, '東'),
            SelectDropdownOutcome::Opened,
            "typing opens a closed select on what it finds"
        );
        assert_eq!(state.focused(), Some(3));
        assert_eq!(
            type_char(&mut state, '大'),
            SelectDropdownOutcome::Focused(6)
        );
        assert_eq!(state.selected(), Some(1), "nothing is chosen yet");
        assert_eq!(
            type_char(&mut state, 'x'),
            SelectDropdownOutcome::Redraw,
            "used, though it finds nothing"
        );
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        select.paint(
            area,
            &state,
            bmux_tui::style::Style::new(),
            &mut PaintCx::new(&mut frame),
        );
        assert!(buffer.row_symbols(3).unwrap().contains("東大阪"));
    }

    #[test]
    fn disabled_options_are_skipped() {
        let mut options = options(30);
        for index in [1, 5, 29] {
            options[index].disabled = true;
        }
        let select = SelectDropdown::new(&options);
        let mut state = opened(Some(0));
        for (event, focused) in [
            (KeyCode::PageDown, 4),
            (KeyCode::Down, 6),
            (KeyCode::End, 28),
            (KeyCode::Home, 0),
            (KeyCode::Down, 2),
        ] {
            select.handle_event(AREA, &mut state, &key(event));
            assert_eq!(state.focused(), Some(focused), "{event:?}");
        }
    }

    #[test]
    fn arrows_open_a_closed_select_unless_turned_off() {
        let options = options(3);
        let mut state = SelectDropdownState::new(Some(1));
        assert_eq!(
            SelectDropdown::new(&options).handle_event(AREA, &mut state, &key(KeyCode::Down)),
            SelectDropdownOutcome::Opened
        );
        assert_eq!(state.focused(), Some(1));
        let mut state = SelectDropdownState::new(Some(1));
        let policy = SelectDropdownPolicy {
            arrows_open: false,
            ..SelectDropdownPolicy::interactive()
        };
        assert_eq!(
            SelectDropdown::new(&options).policy(policy).handle_event(
                AREA,
                &mut state,
                &key(KeyCode::Down)
            ),
            SelectDropdownOutcome::Ignored
        );
    }

    #[test]
    fn tiny_areas_are_safe() {
        let options = options(30);
        for width in 0..5 {
            for height in 0..4 {
                let area = Rect::new(0, 0, width, height);
                let mut state = opened(Some(25));
                for event in [
                    key(KeyCode::Down),
                    key(KeyCode::PageDown),
                    mouse(MouseEventKind::ScrollDown, 0, 1),
                    mouse(MouseEventKind::Down(MouseButton::Left), 0, 1),
                    mouse(MouseEventKind::Up(MouseButton::Left), 0, 1),
                ] {
                    SelectDropdown::new(&options).handle_event(area, &mut state, &event);
                    if state.is_open() {
                        let rows = usize::from(height.saturating_sub(1));
                        assert!(shown(&options, state, area).len() <= rows);
                    }
                }
            }
        }
    }

    /// A select given its natural height on a screen that cuts it off scrolls within the rows
    /// that are left, for painting and for input alike.
    #[test]
    fn a_list_cut_off_by_the_screen_scrolls_in_the_rows_left() {
        let options = options(30);
        let cell = Cell::new(opened(Some(25)));
        let component = SelectDropdownComponent::new("s", &options, &cell);
        let layout = component.layout(Constraints::for_width(16), &mut LayoutCx::new());
        assert_eq!(layout.size.height, 31);
        let screen = Rect::new(0, 0, 16, 7);
        let painted = || {
            let mut buffer = Buffer::empty(screen);
            component.paint(&layout, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
            (1..7)
                .map(|row| buffer.row_symbols(row).unwrap())
                .collect::<Vec<_>>()
        };
        assert!(painted()[5].contains("Option 25"));
        let mut root = EventCx::new(&layout);
        let send = |cx: &mut EventCx<'_>, event: &Event| {
            cx.with_transform(0, 0, 0, 0, screen, |cx| component.event(event, &layout, cx))
        };
        assert_eq!(send(&mut root, &key(KeyCode::Down)), EventOutcome::Redraw);
        assert!(painted()[5].contains("Option 26"));
        send(
            &mut root,
            &mouse(MouseEventKind::Down(MouseButton::Left), 2, 1),
        );
        send(
            &mut root,
            &mouse(MouseEventKind::Up(MouseButton::Left), 2, 1),
        );
        assert_eq!(cell.get().selected(), Some(21));
    }

    /// The columns give input their own bounds, though the event context has no clip.
    #[test]
    fn a_list_cut_off_by_its_column_takes_input_where_it_is_painted() {
        let options = options(30);
        let cell = Cell::new(opened(Some(25)));
        let root = Column::new()
            .child(TextBlock::new("Title"))
            .child(SelectDropdownComponent::new("s", &options, &cell));
        // On a screen taller than the column too, nothing is shown below the column.
        for screen_rows in [24, 40] {
            cell.set(opened(Some(25)));
            let layout = root.layout(Constraints::tight(Size::new(16, 24)), &mut LayoutCx::new());
            let first_option = || {
                let mut buffer = Buffer::empty(Rect::new(0, 0, 16, screen_rows));
                root.paint(&layout, &mut PaintCx::new(&mut Frame::new(&mut buffer)));
                if screen_rows > 24 {
                    assert_eq!(buffer.row_symbols(24).unwrap().trim(), "");
                }
                let row = buffer.row_symbols(2).unwrap();
                row.split_whitespace()
                    .find_map(|word| word.parse::<usize>().ok())
                    .unwrap()
            };
            let send = |event: &Event| root.event(event, &layout, &mut EventCx::new(&layout));
            assert_eq!(first_option(), 4);
            send(&mouse(MouseEventKind::ScrollUp, 2, 5));
            assert_eq!(first_option(), 3, "painting keeps what the wheel scrolled");
            send(&mouse(MouseEventKind::ScrollDown, 2, 5));
            send(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 2));
            send(&mouse(MouseEventKind::Up(MouseButton::Left), 2, 2));
            assert_eq!(cell.get().selected(), Some(4));
        }
    }
}
