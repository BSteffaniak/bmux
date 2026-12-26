//! Configurable selectable-menu component.

use std::cell::Cell;
use std::hash::{Hash, Hasher};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutMetadata,
    LayoutNode,
};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion as SceneRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style};
use bmux_tui::semantic::SemanticRegion;
use bmux_tui::style::Modifier;
use bmux_tui::text::{TrailingAlign, TrailingPlacement};

use crate::selectable_list::{
    SelectableList, SelectableListItem, SelectableListOutcome, SelectableListPolicy,
    SelectableListState, SelectableListStyles,
};
use crate::type_to_find::TypeToFind;

/// One selectable menu item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    /// Stable item id chosen by the caller.
    pub id: String,
    /// Visible rich item content lines.
    pub lines: Vec<Line>,
    /// Whether this menu item has a submenu affordance.
    pub submenu: bool,
    /// Whether this menu item is a non-activating section/header row.
    pub section: bool,
    /// Whether this menu item is disabled independently from the whole menu.
    pub disabled: bool,
    /// Keyboard shortcut (accelerator) label shown right-aligned and dimmed,
    /// such as `Ctrl+T`.
    pub shortcut: Option<String>,
}

impl MenuItem {
    /// Create an enabled menu item.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            lines: vec![Line::from(label.into())],
            submenu: false,
            section: false,
            disabled: false,
            shortcut: None,
        }
    }

    /// Create an enabled menu item with rich line content.
    #[must_use]
    pub fn rich(id: impl Into<String>, line: impl Into<Line>) -> Self {
        Self {
            id: id.into(),
            lines: vec![line.into()],
            submenu: false,
            section: false,
            disabled: false,
            shortcut: None,
        }
    }

    /// Return this menu item with submenu affordance state set.
    #[must_use]
    pub const fn submenu(mut self, submenu: bool) -> Self {
        self.submenu = submenu;
        self
    }

    /// Return this menu item with non-activating section/header state set.
    #[must_use]
    pub const fn section(mut self, section: bool) -> Self {
        self.section = section;
        self
    }

    /// Return this menu item with disabled state set.
    #[must_use]
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Return this menu item with a keyboard shortcut label, shown against
    /// the row's right edge in the menu's shortcut style (dimmed by default;
    /// see [`Menu::shortcut_style`]). The menu widens to fit it. In a narrow
    /// menu the label is shortened with an ellipsis to keep the shortcut
    /// visible, until too little of the label would remain; then the shortcut
    /// is dropped instead. An empty label clears it.
    #[must_use]
    pub fn shortcut(mut self, shortcut: impl Into<String>) -> Self {
        let shortcut = shortcut.into();
        self.shortcut = (!shortcut.is_empty()).then_some(shortcut);
        self
    }
}

/// Cells between an item's label and its right-aligned shortcut.
const SHORTCUT_GAP: usize = 2;

/// Label cells a narrow menu keeps before it drops an item's shortcut.
const SHORTCUT_MIN_LABEL: usize = 6;

/// Visual styles for a selectable menu.
pub type MenuStyles = SelectableListStyles;

/// How input devices choose a menu action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuNavigation {
    /// Selection, keyboard focus, and hover remain independent.
    Independent,
    /// Pointer and keyboard share one active action and selection marker.
    ActiveItem,
}

/// Configurable selectable-menu behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuPolicy {
    /// Underlying selectable-list behavior.
    pub list: SelectableListPolicy,
    /// Whether Escape cancels/dismisses the menu.
    pub escape_cancels: bool,
    /// Whether printable character keys are reported as typeahead requests.
    /// [`Menu::type_to_find`] moves the focus by itself and does not need this.
    pub typeahead: bool,
    /// Navigation semantics for pointer, focus, and selection.
    pub navigation: MenuNavigation,
    /// Whether Tab and Shift-Tab move within the menu rather than escaping it.
    pub tab_navigation: bool,
    /// Submenu affordance suffix.
    pub submenu_indicator: &'static str,
}

impl MenuPolicy {
    /// Context-menu navigation has one active action, regardless of input device.
    #[must_use]
    pub const fn context_menu() -> Self {
        let mut policy = Self::interactive();
        policy.navigation = MenuNavigation::ActiveItem;
        policy.tab_navigation = true;
        policy.list.keyboard.wrap = true;
        policy
    }

    /// Common interactive menu behavior.
    #[must_use]
    pub const fn interactive() -> Self {
        Self {
            list: SelectableListPolicy::interactive(),
            escape_cancels: true,
            typeahead: false,
            navigation: MenuNavigation::Independent,
            tab_navigation: false,
            submenu_indicator: "›",
        }
    }
}

impl Default for MenuPolicy {
    fn default() -> Self {
        Self::interactive()
    }
}

/// Runtime selectable-menu state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuState {
    /// Underlying selectable-list state.
    pub list: SelectableListState,
}

impl MenuState {
    /// Create enabled menu state.
    #[must_use]
    pub const fn new(selected: Option<usize>) -> Self {
        Self {
            list: SelectableListState::new(selected),
        }
    }

    /// Return selected item index.
    #[must_use]
    pub const fn selected(self) -> Option<usize> {
        self.list.selected()
    }

    /// Return focused item index.
    #[must_use]
    pub const fn focused(self) -> Option<usize> {
        self.list.focused()
    }

    /// Set focused item index, or clear keyboard focus.
    pub const fn set_focused(&mut self, focused: Option<usize>) {
        self.list.set_focused(focused);
    }

    /// Set disabled state for the whole menu.
    pub const fn set_disabled(&mut self, disabled: bool) {
        self.list.set_disabled(disabled);
    }
}

impl Default for MenuState {
    fn default() -> Self {
        Self::new(None)
    }
}

/// Outcome from selectable-menu input handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuOutcome {
    /// Event was not handled.
    Ignored,
    /// Visual state changed without semantic action.
    Redraw,
    /// Focus moved to the contained item index.
    Focused(usize),
    /// Menu item was activated.
    Activated { index: usize, id: String },
    /// Character was requested for caller-owned typeahead/search handling.
    Typeahead(char),
    /// Menu was cancelled/dismissed.
    Cancelled,
}

/// Configurable vertical selectable menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu<'a> {
    items: &'a [MenuItem],
    policy: MenuPolicy,
    styles: MenuStyles,
    shortcut_style: Style,
}

impl<'a> Menu<'a> {
    /// Create a selectable menu over caller-owned items.
    #[must_use]
    pub fn new(items: &'a [MenuItem]) -> Self {
        Self {
            items,
            policy: MenuPolicy::default(),
            styles: MenuStyles::default(),
            shortcut_style: Style::new().add_modifier(Modifier::DIM),
        }
    }

    /// Set the style of item [shortcut](MenuItem::shortcut) labels, patched
    /// over the row's style (default: dimmed).
    #[must_use]
    pub const fn shortcut_style(mut self, style: Style) -> Self {
        self.shortcut_style = style;
        self
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: MenuPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: MenuStyles) -> Self {
        self.styles = styles;
        self
    }

    /// Return required render size.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let items = self.list_items();
        SelectableList::new(&items).policy(self.policy.list).size()
    }

    /// Paint visible menu rows through a scoped local-coordinate context whose
    /// origin is this menu's top-left corner.
    pub fn paint(&self, area: Rect, state: &MenuState, fallback: Style, cx: &mut PaintCx<'_, '_>) {
        let items = self.list_items_for_width(Some(self.label_room(area.width)));
        // Rows past their text keep the menu's background beneath the caller's fill.
        let fallback = self.styles.background.patch(fallback);
        SelectableList::new(&items)
            .policy(self.policy.list)
            .styles(self.styles)
            .paint(area, &state.list, fallback, cx);
    }

    /// Return the menu item index at a terminal point using the same
    /// component layout used for rendering and event handling.
    #[must_use]
    pub fn item_index_at(
        &self,
        area: Rect,
        state: &MenuState,
        point: bmux_tui::geometry::Point,
    ) -> Option<usize> {
        let items = self.list_items();
        let id = SelectableList::new(&items)
            .policy(self.policy.list)
            .semantic_id_at(area, &state.list, point)?;
        self.items.iter().position(|item| item.id == id)
    }

    /// Handle one input event.
    pub fn handle_event(&self, area: Rect, state: &mut MenuState, event: &Event) -> MenuOutcome {
        self.handle_event_with_layout(area, state, event, None)
    }

    /// Offer one event to a type-to-find query, moving the focus to the item it finds.
    ///
    /// Section headers and disabled items are skipped. Returns [`MenuOutcome::Ignored`] when
    /// the event types nothing: handle it with [`Self::handle_event`] then. A typed character
    /// that finds nothing is [`MenuOutcome::Redraw`]. See [`crate::type_to_find`].
    pub fn type_to_find(
        &self,
        area: Rect,
        state: &mut MenuState,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
    ) -> MenuOutcome {
        self.type_to_find_with_layout(area, None, state, finder, event, now)
    }

    fn type_to_find_with_layout(
        &self,
        area: Rect,
        layout: Option<&LayoutNode>,
        state: &mut MenuState,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
    ) -> MenuOutcome {
        let items = self.list_items();
        let list = SelectableList::new(&items).policy(self.policy.list);
        let outcome = if let Some(layout) = layout {
            list.type_to_find_with_layout(layout, &mut state.list, finder, event, now)
        } else {
            list.type_to_find(area, &mut state.list, finder, event, now)
        };
        match outcome {
            SelectableListOutcome::Focused(index) => {
                self.synchronize_active_item(area, state, event);
                MenuOutcome::Focused(index)
            }
            SelectableListOutcome::Redraw | SelectableListOutcome::Selected(_) => {
                MenuOutcome::Redraw
            }
            SelectableListOutcome::Ignored => MenuOutcome::Ignored,
        }
    }

    fn handle_event_with_layout(
        &self,
        area: Rect,
        state: &mut MenuState,
        event: &Event,
        layout: Option<&LayoutNode>,
    ) -> MenuOutcome {
        if state.list.interaction.disabled {
            return MenuOutcome::Ignored;
        }
        if let Some(layout) = layout
            && !SelectableList::new(&self.list_items()).layout_matches_items(layout)
        {
            // Use list rejection to cancel any press against the old rows,
            // including when a menu-specific key bypasses normal list input.
            let _ = SelectableList::new(&self.list_items()).handle_event_with_layout(
                layout,
                area,
                &mut state.list,
                event,
            );
            return MenuOutcome::Redraw;
        }
        if self.policy.tab_navigation
            && let Event::Key(stroke) = event
            && stroke.key == KeyCode::Tab
            && !stroke.modifiers.ctrl
            && !stroke.modifiers.alt
            && !stroke.modifiers.super_key
            && !stroke.modifiers.hyper
            && !stroke.modifiers.meta
        {
            let key = if stroke.modifiers.shift {
                KeyCode::Up
            } else {
                KeyCode::Down
            };
            return self.handle_event_with_layout(
                area,
                state,
                &Event::Key(KeyStroke::simple(key)),
                layout,
            );
        }
        let keyboard_event = matches!(event, Event::Key(_));
        if keyboard_event && matches!(event, Event::Key(stroke) if self.is_cancel_key(*stroke)) {
            return MenuOutcome::Cancelled;
        }
        if keyboard_event && matches!(event, Event::Key(stroke) if self.is_activation_key(*stroke))
        {
            return state
                .focused()
                .filter(|index| {
                    self.items
                        .get(*index)
                        .is_some_and(Self::is_activatable_item)
                })
                .map_or(MenuOutcome::Ignored, |index| self.activate(index));
        }
        if keyboard_event
            && let Event::Key(stroke) = event
            && self.policy.typeahead
            && stroke.modifiers.is_empty()
            && let KeyCode::Char(ch) = stroke.key
        {
            return MenuOutcome::Typeahead(ch);
        }
        let items = self.list_items();
        let list = SelectableList::new(&items)
            .policy(self.policy.list)
            .styles(self.styles);
        let previous = *state;
        // Lists report selection changes, whereas context menus activate an
        // already-active action too. Clear only selection before dispatch;
        // preserve the shared list's press/release validation.
        if self.policy.navigation == MenuNavigation::ActiveItem {
            state.list.set_selected(None);
        }
        let outcome = if let Some(layout) = layout {
            list.handle_event_with_layout(layout, area, &mut state.list, event)
        } else {
            list.handle_event(area, &mut state.list, event)
        };
        self.synchronize_active_item(area, state, event);
        if self.policy.navigation == MenuNavigation::ActiveItem
            && *state == previous
            && matches!(
                outcome,
                SelectableListOutcome::Redraw | SelectableListOutcome::Ignored
            )
        {
            return MenuOutcome::Ignored;
        }
        if outcome == SelectableListOutcome::Ignored && *state != previous {
            return MenuOutcome::Redraw;
        }
        match outcome {
            SelectableListOutcome::Ignored => MenuOutcome::Ignored,
            SelectableListOutcome::Redraw => MenuOutcome::Redraw,
            SelectableListOutcome::Focused(index) => MenuOutcome::Focused(index),
            SelectableListOutcome::Selected(index) => self.activate(index),
        }
    }

    fn synchronize_active_item(&self, area: Rect, state: &mut MenuState, event: &Event) {
        if self.policy.navigation == MenuNavigation::ActiveItem {
            if let Event::Mouse(mouse) = event
                && matches!(mouse.kind, bmux_tui::event::MouseEventKind::Move)
                && self.policy.list.mouse.enabled
                && self.policy.list.mouse.hover
                && let Some(index) = self.item_index_at(area, state, mouse.position)
                && self.items.get(index).is_some_and(Self::is_activatable_item)
            {
                state.list.set_focused(Some(index));
            }
            state.list.set_selected(state.focused());
            // The active item supplies all emphasis; stale hover must not leave
            // a second highlighted row after keyboard navigation.
            state.list.clear_hover();
        }
    }

    fn activate(&self, index: usize) -> MenuOutcome {
        self.items
            .get(index)
            .filter(|item| Self::is_activatable_item(item))
            .map_or(MenuOutcome::Ignored, |item| MenuOutcome::Activated {
                index,
                id: item.id.clone(),
            })
    }

    const fn is_activatable_item(item: &MenuItem) -> bool {
        !item.disabled && !item.section
    }

    fn is_cancel_key(&self, stroke: KeyStroke) -> bool {
        self.policy.escape_cancels && stroke.modifiers.is_empty() && stroke.key == KeyCode::Escape
    }

    const fn is_activation_key(&self, stroke: KeyStroke) -> bool {
        stroke.modifiers.is_empty()
            && match stroke.key {
                KeyCode::Enter => self.policy.list.keyboard.enter_selects,
                KeyCode::Space | KeyCode::Char(' ') => self.policy.list.keyboard.space_selects,
                _ => false,
            }
    }

    fn list_items(&self) -> Vec<SelectableListItem> {
        self.list_items_for_width(None)
    }

    /// Cells a row of a menu `width` cells wide has for its label and
    /// shortcut: the list's content width less the selection marker.
    fn label_room(&self, width: u16) -> usize {
        let list = SelectableList::new(&[]).policy(self.policy.list);
        usize::from(list.content_area(Rect::new(0, 0, width, u16::MAX)).width)
            .saturating_sub(list.prefix_width())
    }

    /// The list rows; with `room`, the label cells of a painted row, a
    /// shortcut is left off rows too narrow for it beside enough label.
    fn list_items_for_width(&self, room: Option<usize>) -> Vec<SelectableListItem> {
        self.items
            .iter()
            .map(|item| {
                let mut lines = item.lines.clone();
                if item.section {
                    // A section header reads as a heading, not as a disabled item: bold, in
                    // the normal item colors over the inactive styling it takes.
                    let heading = self.styles.normal.add_modifier(Modifier::BOLD);
                    lines = lines
                        .iter()
                        .map(|line| line.with_fallback_style(heading))
                        .collect();
                }
                if item.submenu
                    && let Some(line) = lines.first_mut()
                {
                    line.push_span(Span::raw(format!(" {}", self.policy.submenu_indicator)));
                }
                let trailing = item.shortcut.as_ref().and_then(|shortcut| {
                    let shortcut =
                        Line::from_spans([Span::styled(shortcut.clone(), self.shortcut_style)]);
                    let label = lines.first().map_or(0, Line::width);
                    let needed = label
                        .min(SHORTCUT_MIN_LABEL)
                        .saturating_add(SHORTCUT_GAP)
                        .saturating_add(shortcut.width());
                    room.is_none_or(|room| room >= needed).then(|| {
                        (
                            shortcut,
                            TrailingPlacement::new(TrailingAlign::Right)
                                .keep_visible(true)
                                .gap(SHORTCUT_GAP),
                        )
                    })
                });
                SelectableListItem {
                    id: item.id.clone(),
                    lines,
                    disabled: item.disabled || item.section,
                    trailing,
                    background: None,
                }
            })
            .collect()
    }
}

/// Canonical component-lifecycle selectable menu.
///
/// The menu measures its exact stacked item height, paints complete rows
/// through the scoped paint context, registers one composite roving-focus
/// region plus one visible region per stable item id, and routes events
/// through the same resolved layout. Menu state remains caller-owned through
/// an interior-mutable `Cell`; semantic outcomes such as activation and
/// cancellation are returned by [`MenuComponent::handle_event`].
pub struct MenuComponent<'a, 'state> {
    pointer_intent: bmux_tui::pointer::PointerIntent,
    id: LayoutId,
    menu: Menu<'a>,
    state: &'state Cell<MenuState>,
    fallback: Style,
    outcome: Option<&'state Cell<MenuOutcome>>,
}

impl<'a, 'state> MenuComponent<'a, 'state> {
    /// Override pointer presentation without changing input routing or mouse policy.
    #[must_use]
    pub const fn pointer_intent(mut self, intent: bmux_tui::pointer::PointerIntent) -> Self {
        self.pointer_intent = intent;
        self
    }

    /// Dispatch through component geometry while retaining menu action details.
    pub fn handle_event(
        &self,
        event: &Event,
        layout: &LayoutNode,
        cx: &mut EventCx<'_>,
    ) -> MenuOutcome {
        let Some(event) = crate::common::local_control_event(
            event,
            cx,
            layout,
            self.state.get().list.scroll.dragging_scrollbar(),
        ) else {
            return MenuOutcome::Ignored;
        };
        let area = crate::common::local_area_of(layout.size);
        let mut state = self.state.get();
        let outcome = self
            .menu
            .handle_event_with_layout(area, &mut state, &event, Some(layout));
        self.state.set(state);
        outcome
    }

    /// Offer one event to a type-to-find query through resolved component geometry. See
    /// [`Menu::type_to_find`].
    pub fn type_to_find(
        &self,
        finder: &mut TypeToFind,
        event: &Event,
        now: Instant,
        layout: &LayoutNode,
    ) -> MenuOutcome {
        let mut state = self.state.get();
        let outcome = self.menu.type_to_find_with_layout(
            crate::common::local_area_of(layout.size),
            Some(layout),
            &mut state,
            finder,
            event,
            now,
        );
        self.state.set(state);
        outcome
    }

    /// Create a menu with stable identity and caller-owned state.
    #[must_use]
    pub fn new(
        id: impl Into<LayoutId>,
        items: &'a [MenuItem],
        state: &'state Cell<MenuState>,
    ) -> Self {
        Self {
            id: id.into(),
            pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
            menu: Menu::new(items),
            state,
            fallback: Style::new(),
            outcome: None,
        }
    }

    /// Set behavior policy.
    #[must_use]
    pub const fn policy(mut self, policy: MenuPolicy) -> Self {
        self.menu.policy = policy;
        self
    }

    /// Set visual styles.
    #[must_use]
    pub const fn styles(mut self, styles: MenuStyles) -> Self {
        self.menu.styles = styles;
        self
    }

    /// Set the style of item [shortcut](MenuItem::shortcut) labels, patched
    /// over the row's style (default: dimmed).
    #[must_use]
    pub const fn shortcut_style(mut self, style: Style) -> Self {
        self.menu.shortcut_style = style;
        self
    }

    /// Record semantic results when this menu is nested in a component tree.
    #[must_use]
    pub const fn outcome(mut self, outcome: &'state Cell<MenuOutcome>) -> Self {
        self.outcome = Some(outcome);
        self
    }

    /// Set the row fill style applied beneath every item row.
    #[must_use]
    pub const fn fallback_style(mut self, fallback: Style) -> Self {
        self.fallback = fallback;
        self
    }
}

impl Component for MenuComponent<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut layout);
        for item in self.menu.items {
            item.id.hash(&mut layout);
            item.submenu.hash(&mut layout);
            item.shortcut.hash(&mut layout);
            item.lines.len().hash(&mut layout);
            for line in &item.lines {
                format!("{line:?}").hash(&mut layout);
            }
        }
        self.menu.policy.submenu_indicator.hash(&mut layout);
        self.menu.policy.list.highlight.symbol.hash(&mut layout);
        self.menu
            .policy
            .list
            .highlight
            .repeat_spacing
            .hash(&mut layout);
        format!("{:?}", self.menu.policy.list.scrollbar).hash(&mut layout);

        let mut paint = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", self.pointer_intent).hash(&mut paint);
        format!("{:?}", self.menu.policy.list.mouse).hash(&mut paint);
        for item in self.menu.items {
            item.disabled.hash(&mut paint);
            item.section.hash(&mut paint);
        }
        format!("{:?}", self.menu.styles).hash(&mut paint);
        self.menu.shortcut_style.hash(&mut paint);
        format!("{:?}", self.fallback).hash(&mut paint);
        format!("{:?}", self.state.get()).hash(&mut paint);
        ComponentRevision::new(layout.finish(), paint.finish())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let items = self.menu.list_items();
        SelectableList::new(&items)
            .policy(self.menu.policy.list)
            .styles(self.menu.styles)
            .layout_with(&self.id, constraints)
            .with_metadata(LayoutMetadata::new().semantic("menu"))
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        let area = Rect::new(
            0,
            0,
            layout.size.width.try_into().unwrap_or(u16::MAX),
            height,
        );
        if area.is_empty() {
            return;
        }
        let state = self.state.get();
        cx.push_hit(
            SceneRegion::new(self.id.as_str(), area)
                .role(HitRole::ListItem)
                .pointer_intent(self.pointer_intent)
                .pointer_events(self.menu.policy.list.mouse.enabled)
                .hoverable(self.menu.policy.list.mouse.enabled && self.menu.policy.list.mouse.hover)
                .focusable(true)
                .enabled(!state.list.interaction.disabled),
        );
        let items = self
            .menu
            .list_items_for_width(Some(self.menu.label_room(area.width)));
        let list = SelectableList::new(&items)
            .policy(self.menu.policy.list)
            .styles(self.menu.styles);
        for region in list.visible_semantic_regions_with_layout(layout, area, &state.list) {
            let item_id = format!("{}.{}", self.id.as_str(), region.key);
            let disabled = self
                .menu
                .items
                .iter()
                .find(|item| item.id == region.key)
                .is_none_or(|item| !Menu::is_activatable_item(item));
            cx.push_hit(
                SceneRegion::new(item_id.clone(), region.rect)
                    .role(HitRole::ListItem)
                    .pointer_intent(self.pointer_intent)
                    .pointer_events(self.menu.policy.list.mouse.enabled)
                    .hoverable(
                        self.menu.policy.list.mouse.enabled && self.menu.policy.list.mouse.hover,
                    )
                    .enabled(!state.list.interaction.disabled && !disabled),
            );
            cx.push_semantic(SemanticRegion::new(item_id, region.rect, "menu-item"));
        }
        // Rows past their text keep the menu's background beneath the caller's fill.
        let fallback = self.menu.styles.background.patch(self.fallback);
        list.paint_layout(layout, area, &state.list, fallback, cx);
        cx.push_semantic(SemanticRegion::new(self.id.as_str(), area, "menu"));
        cx.push_damage(LocalRect::new(0, 0, area.width, area.height));
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        let outcome = self.handle_event(event, layout, cx);
        if let Some(target) = self.outcome {
            target.set(outcome.clone());
        }
        match outcome {
            MenuOutcome::Ignored => EventOutcome::Ignored,
            MenuOutcome::Typeahead(_) | MenuOutcome::Cancelled => EventOutcome::Handled,
            MenuOutcome::Redraw | MenuOutcome::Focused(_) | MenuOutcome::Activated { .. } => {
                EventOutcome::Redraw
            }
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
    use bmux_tui::prelude::{Line, Span};
    use bmux_tui::style::{Color, Modifier, Style};

    use super::{
        Menu, MenuComponent, MenuItem, MenuOutcome, MenuPolicy, MenuState, SelectableListStyles,
    };

    fn render_component(component: &MenuComponent<'_, '_>, area: Rect, frame: &mut Frame<'_>) {
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        PaintCx::new(frame).with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
    }

    trait MenuTestRender {
        fn render(&self, area: Rect, state: &MenuState, frame: &mut Frame<'_>);
    }

    impl MenuTestRender for Menu<'_> {
        fn render(&self, area: Rect, state: &MenuState, frame: &mut Frame<'_>) {
            let state = Cell::new(*state);
            let component = MenuComponent {
                pointer_intent: bmux_tui::pointer::PointerIntent::Auto,
                id: "test.menu".into(),
                menu: self.clone(),
                state: &state,
                fallback: Style::new(),
                outcome: None,
            };
            render_component(&component, area, frame);
        }
    }

    #[test]
    fn pointer_override_invalidates_paint_without_remeasuring_layout() {
        use bmux_tui::pointer::{PointerIntent, PointerShape};

        let items = [
            MenuItem::new("open", "Open"),
            MenuItem::new("recent", "Recent").section(true),
            MenuItem::new("close", "Close"),
        ];
        let enabled = Cell::new(MenuState::new(Some(0)));

        let component = MenuComponent::new("file-menu", &items, &enabled);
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
    fn context_menu_hover_keyboard_and_activation_share_one_active_item() {
        let items = items();
        let menu = Menu::new(&items).policy(MenuPolicy::context_menu());
        let area = Rect::new(0, 0, 20, 3);
        let mut state = MenuState::new(Some(0));
        let moved = Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(2, 1)));
        assert_eq!(
            menu.handle_event(area, &mut state, &moved),
            MenuOutcome::Redraw
        );
        assert_eq!(state.focused(), Some(1));
        assert_eq!(state.selected(), Some(1));
        assert_eq!(
            menu.handle_event(area, &mut state, &moved),
            MenuOutcome::Ignored
        );
        menu.handle_event(
            area,
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Up)),
        );
        assert_eq!(state.focused(), Some(0));
        assert_eq!(state.selected(), Some(0));
        assert!(matches!(
            menu.handle_event(
                area,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Enter))
            ),
            MenuOutcome::Activated { index: 0, .. }
        ));
    }

    #[test]
    fn renders_menu_items() {
        let items = items();
        let menu = Menu::new(&items);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        let mut frame = Frame::new(&mut buffer);

        menu.render(Rect::new(0, 0, 12, 2), &MenuState::new(Some(0)), &mut frame);

        assert_eq!(
            frame.buffer().row_symbols(0).as_deref(),
            Some("> Open      ")
        );
        assert_eq!(
            frame.buffer().row_symbols(1).as_deref(),
            Some("  Close     ")
        );
    }

    #[test]
    fn component_measures_exact_height_and_registers_composite_and_item_geometry() {
        let items = [
            MenuItem::new("open", "Open"),
            MenuItem::new("recent", "Recent").section(true),
            MenuItem::new("close", "Close"),
        ];
        let enabled = Cell::new(MenuState::new(Some(0)));
        let mut disabled_state = MenuState::new(Some(0));
        disabled_state.set_disabled(true);
        let disabled = Cell::new(disabled_state);
        let mut buffer = Buffer::empty(Rect::new(3, 2, 20, 8));
        let mut frame = Frame::new(&mut buffer);

        let component = MenuComponent::new("file-menu", &items, &enabled);
        let mut cx = LayoutCx::new();
        let layout = component.layout(Constraints::for_width(12), &mut cx);
        assert_eq!(layout.size.height, 3);
        assert_eq!(cx.measured_nodes(), 1);
        render_component(&component, Rect::new(6, 3, 12, 3), &mut frame);
        render_component(
            &MenuComponent::new("disabled-menu", &items, &disabled),
            Rect::new(6, 6, 12, 3),
            &mut frame,
        );

        let regions = frame.hits().regions();
        assert_eq!(regions[0].id.as_str(), "file-menu");
        assert_eq!(regions[0].area, Rect::new(6, 3, 12, 3));
        assert_eq!(regions[0].role, HitRole::ListItem);
        assert!(regions[0].focusable);
        assert!(regions[0].enabled);
        assert_eq!(regions[1].id.as_str(), "file-menu.open");
        assert_eq!(regions[1].area, Rect::new(6, 3, 12, 1));
        assert!(regions[1].enabled);
        assert!(!regions[1].focusable);
        assert_eq!(regions[2].id.as_str(), "file-menu.recent");
        assert!(!regions[2].enabled, "section rows are not activatable");
        assert_eq!(regions[3].id.as_str(), "file-menu.close");
        assert_eq!(regions[4].id.as_str(), "disabled-menu");
        assert_eq!(regions[4].area, Rect::new(6, 6, 12, 3));
        assert!(!regions[4].enabled);
        assert!(regions[5..].iter().all(|region| !region.enabled));
        assert_eq!(frame.hits().focus_targets(None).len(), 1);
        let semantics = frame.semantics().regions();
        assert!(
            semantics
                .iter()
                .any(|region| region.id == "file-menu.close" && region.role == "menu-item")
        );
        assert!(
            semantics
                .iter()
                .any(|region| region.id == "file-menu" && region.role == "menu")
        );
    }

    #[test]
    fn component_routes_events_through_resolved_layout_and_updates_caller_state() {
        let items = items();
        let state = Cell::new(MenuState::new(Some(0)));
        let component = MenuComponent::new("file-menu", &items, &state);
        let layout = component.layout(
            Constraints::tight(Rect::new(0, 0, 12, 2).size()),
            &mut LayoutCx::new(),
        );

        assert_eq!(
            component.event(
                &Event::Key(KeyStroke::simple(KeyCode::Down)),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Redraw
        );
        assert_eq!(state.get().focused(), Some(1));
        assert_eq!(
            component.event(
                &Event::Key(KeyStroke::simple(KeyCode::Escape)),
                &layout,
                &mut EventCx::new(&layout),
            ),
            EventOutcome::Handled
        );
        assert_eq!(
            component.event(&Event::Tick, &layout, &mut EventCx::new(&layout)),
            EventOutcome::Ignored
        );
    }

    #[test]
    fn component_revision_separates_layout_and_paint_changes() {
        let items = items();
        let state = Cell::new(MenuState::new(None));
        let component = MenuComponent::new("file-menu", &items, &state);
        let before = component.revision();

        state.set(MenuState::new(Some(1)));
        let paint_only = component.revision();
        assert_eq!(before.layout, paint_only.layout);
        assert_ne!(before.paint, paint_only.paint);

        let more = [
            MenuItem::new("open", "Open"),
            MenuItem::new("close", "Close"),
            MenuItem::new("quit", "Quit"),
        ];
        let relayout = MenuComponent::new("file-menu", &more, &state).revision();
        assert_ne!(before.layout, relayout.layout);
    }

    #[test]
    fn enter_activates_focused_item() {
        let items = items();
        let menu = Menu::new(&items);
        let mut state = MenuState::new(Some(0));
        state.set_focused(state.selected());

        let outcome = menu.handle_event(
            Rect::new(0, 0, 12, 2),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(
            outcome,
            MenuOutcome::Activated {
                index: 0,
                id: "open".to_string()
            }
        );
    }

    #[test]
    fn directly_dispatched_menu_activation_uses_selected_item() {
        let items = items();
        let menu = Menu::new(&items);
        let mut state = MenuState::new(Some(0));

        let outcome = menu.handle_event(
            Rect::new(0, 0, 12, 2),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(
            outcome,
            MenuOutcome::Activated {
                index: 0,
                id: "open".to_string(),
            }
        );
    }

    #[test]
    fn disabled_component_ignores_keyboard_actions_without_mutating_state() {
        let items = items();
        let mut initial = MenuState::new(Some(0));
        initial.set_focused(Some(0));
        initial.set_disabled(true);
        let state = Cell::new(initial);
        let menu = MenuComponent::new("disabled.menu", &items, &state).policy(MenuPolicy {
            typeahead: true,
            ..MenuPolicy::default()
        });
        let layout = menu.layout(
            Constraints::tight(Rect::new(0, 0, 12, 2).size()),
            &mut LayoutCx::new(),
        );
        for key in [
            KeyCode::Enter,
            KeyCode::Escape,
            KeyCode::Char('a'),
            KeyCode::Down,
        ] {
            let event = Event::Key(KeyStroke::simple(key));
            assert_eq!(
                menu.handle_event(&event, &layout, &mut EventCx::new(&layout)),
                MenuOutcome::Ignored,
            );
            assert_eq!(
                menu.event(&event, &layout, &mut EventCx::new(&layout)),
                EventOutcome::Ignored,
            );
            assert_eq!(state.get(), initial);
        }

        let mut enabled = state.get();
        enabled.set_disabled(false);
        state.set(enabled);
        for (key, expected) in [
            (KeyCode::Char('a'), MenuOutcome::Typeahead('a')),
            (KeyCode::Escape, MenuOutcome::Cancelled),
            (
                KeyCode::Enter,
                MenuOutcome::Activated {
                    index: 0,
                    id: "open".to_string(),
                },
            ),
        ] {
            assert_eq!(
                menu.handle_event(
                    &Event::Key(KeyStroke::simple(key)),
                    &layout,
                    &mut EventCx::new(&layout),
                ),
                expected,
            );
        }
    }

    #[test]
    fn component_respects_independent_activation_key_policies() {
        let items = items();
        for enter_selects in [false, true] {
            for space_selects in [false, true] {
                let mut policy = MenuPolicy::default();
                policy.list.keyboard.enter_selects = enter_selects;
                policy.list.keyboard.space_selects = space_selects;
                let mut initial = MenuState::new(Some(0));
                initial.set_focused(Some(0));
                let state = Cell::new(initial);
                let menu = MenuComponent::new("policy.menu", &items, &state).policy(policy);
                let layout = menu.layout(
                    Constraints::tight(Rect::new(0, 0, 12, 2).size()),
                    &mut LayoutCx::new(),
                );
                for (key, enabled) in [
                    (KeyCode::Enter, enter_selects),
                    (KeyCode::Space, space_selects),
                    (KeyCode::Char(' '), space_selects),
                ] {
                    let expected = if enabled {
                        MenuOutcome::Activated {
                            index: 0,
                            id: "open".to_string(),
                        }
                    } else {
                        MenuOutcome::Ignored
                    };
                    assert_eq!(
                        menu.handle_event(
                            &Event::Key(KeyStroke::simple(key)),
                            &layout,
                            &mut EventCx::new(&layout),
                        ),
                        expected,
                    );
                    assert_eq!(state.get(), initial);
                }
            }
        }
    }

    #[test]
    fn menu_size_includes_configured_highlight_prefix() {
        let items = [MenuItem::new("open", "Open")];
        let mut policy = MenuPolicy::default();
        policy.list.highlight.symbol = ">>>>";
        let menu = Menu::new(&items).policy(policy);
        assert_eq!(menu.size(), (11, 1));
        let state = Cell::new(MenuState::new(Some(0)));
        let component = MenuComponent::new("sized.menu", &items, &state).policy(policy);
        let layout = component.layout(
            Constraints::loose(Rect::new(0, 0, 40, 10).size()),
            &mut LayoutCx::new(),
        );
        assert_eq!((layout.size.width, layout.size.height), (11, 1));
        let constrained = component.layout(
            Constraints::tight(Rect::new(0, 0, 5, 2).size()),
            &mut LayoutCx::new(),
        );
        assert_eq!((constrained.size.width, constrained.size.height), (5, 2));

        policy.list.highlight.symbol = "";
        policy.list.highlight.repeat_spacing = false;
        assert_eq!(Menu::new(&items).policy(policy).size(), (6, 1));
    }

    #[test]
    fn clipped_top_does_not_shift_menu_pointer_row() {
        let items = [MenuItem::new("a", "A"), MenuItem::new("b", "B")];
        let state = Cell::new(MenuState::new(None));
        let menu = MenuComponent::new("menu", &items, &state);
        let layout = menu.layout(
            Constraints::tight(Rect::new(0, 0, 8, 2).size()),
            &mut LayoutCx::new(),
        );
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 6));
        let mut frame = Frame::new(&mut buffer);
        PaintCx::new(&mut frame).with_child(3, 2, LocalRect::new(0, 1, 8, 1), |cx| {
            menu.paint(&layout, cx);
        });
        let hit = frame
            .hits()
            .regions()
            .iter()
            .find(|hit| hit.id.as_str() == "menu.b")
            .unwrap();
        assert_eq!(hit.area, Rect::new(3, 3, 8, 1));
        assert!(
            !frame
                .hits()
                .regions()
                .iter()
                .any(|hit| hit.id.as_str() == "menu.a")
        );
        assert!(frame.buffer().row_symbols(3).unwrap().contains('B'));
        let clip = Rect::new(3, 3, 8, 1);
        let mut root = EventCx::with_clip(&layout, clip);
        root.with_transform(0, 0, 3, 2, clip, |cx| {
            let point = Point::new(5, 3);
            let _ = menu.handle_event(
                &Event::Mouse(MouseEvent::new(
                    MouseEventKind::Down(MouseButton::Left),
                    point,
                )),
                &layout,
                cx,
            );
            assert_eq!(
                menu.handle_event(
                    &Event::Mouse(MouseEvent::new(
                        MouseEventKind::Up(MouseButton::Left),
                        point
                    )),
                    &layout,
                    cx
                ),
                MenuOutcome::Activated {
                    index: 1,
                    id: "b".into()
                }
            );
        });
    }

    #[test]
    fn stale_menu_activation_cancels_press_before_relayout() {
        let items = [MenuItem::new("a", "A"), MenuItem::new("b", "B")];
        let area = Rect::new(0, 0, 8, 2);
        let cell = Cell::new(MenuState::new(Some(0)));
        let layout = MenuComponent::new("menu", &items, &cell)
            .layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        let mut state = cell.get();
        let down = Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            Point::new(2, 0),
        ));
        let _ = Menu::new(&items).handle_event_with_layout(area, &mut state, &down, Some(&layout));
        let reordered = [items[1].clone(), items[0].clone()];
        let menu = Menu::new(&reordered);
        assert_eq!(
            menu.handle_event_with_layout(
                area,
                &mut state,
                &Event::Key(KeyStroke::simple(KeyCode::Enter)),
                Some(&layout)
            ),
            MenuOutcome::Redraw
        );
        let fresh = MenuComponent::new("menu", &reordered, &cell)
            .layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        let up = Event::Mouse(MouseEvent::new(
            MouseEventKind::Up(MouseButton::Left),
            Point::new(2, 0),
        ));
        assert!(!matches!(
            menu.handle_event_with_layout(area, &mut state, &up, Some(&fresh)),
            MenuOutcome::Activated { .. }
        ));
    }

    #[test]
    fn tab_navigation_rejects_stale_layout_before_changing_focus() {
        let items = [MenuItem::new("a", "A"), MenuItem::new("b", "B")];
        let area = Rect::new(0, 0, 8, 2);
        let cell = Cell::new(MenuState::new(Some(0)));
        let layout = MenuComponent::new("menu", &items, &cell)
            .layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        let policy = MenuPolicy {
            tab_navigation: true,
            ..MenuPolicy::default()
        };
        let mut state = cell.get();
        let tab = Event::Key(KeyStroke::simple(KeyCode::Tab));
        assert_eq!(
            Menu::new(&items).policy(policy).handle_event_with_layout(
                area,
                &mut state,
                &tab,
                Some(&layout)
            ),
            MenuOutcome::Focused(1)
        );
        let reordered = [items[1].clone(), items[0].clone()];
        assert_eq!(
            Menu::new(&reordered)
                .policy(policy)
                .handle_event_with_layout(area, &mut state, &tab, Some(&layout)),
            MenuOutcome::Redraw
        );
        assert_eq!(state.focused(), Some(1));
    }

    #[test]
    fn menu_retains_viewport_for_scrolled_paint_and_hits() {
        let items = [MenuItem::new("one", "One"), MenuItem::new("two", "Two")];
        let mut initial = MenuState::new(None);
        initial.list.set_vertical_scroll(100);
        let state = Cell::new(initial);
        let menu = MenuComponent::new("menu", &items, &state);
        let area = Rect::new(0, 0, 8, 1);
        let layout = menu.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        assert_eq!(layout.children[0].node.size.height, 1);
        assert_eq!(layout.children[0].node.children[0].node.size.height, 2);
        let mut buffer = Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        menu.paint(&layout, &mut PaintCx::new(&mut frame));
        assert!(frame.buffer().row_symbols(0).unwrap().contains("Two"));
        assert!(
            frame
                .hits()
                .regions()
                .iter()
                .any(|hit| hit.id.as_str() == "menu.two")
        );
        assert!(
            !frame
                .hits()
                .regions()
                .iter()
                .any(|hit| hit.id.as_str() == "menu.one")
        );
    }

    #[test]
    fn menu_hit_lookup_excludes_configured_scrollbar_gutter() {
        let items = items();
        let mut policy = MenuPolicy::default();
        policy.list.scrollbar = crate::scrollbar_layout::ScrollbarAxisLayoutMode::Gutter;
        let menu = Menu::new(&items).policy(policy);
        let state = MenuState::new(Some(0));
        let area = Rect::new(4, 3, 12, 2);
        assert_eq!(menu.item_index_at(area, &state, Point::new(4, 3)), Some(0));
        assert_eq!(menu.item_index_at(area, &state, Point::new(14, 4)), Some(1));
        assert_eq!(menu.item_index_at(area, &state, Point::new(15, 3)), None);
        assert_eq!(menu.item_index_at(area, &state, Point::new(15, 4)), None);
        assert_eq!(menu.item_index_at(area, &state, Point::new(3, 3)), None);

        policy.list.scrollbar = crate::scrollbar_layout::ScrollbarAxisLayoutMode::Hidden;
        assert_eq!(
            Menu::new(&items)
                .policy(policy)
                .item_index_at(area, &state, Point::new(15, 3)),
            Some(0),
        );
    }

    #[test]
    fn hover_policy_invalidates_paint_without_invalidating_layout() {
        let items = items();
        let state = Cell::new(MenuState::new(Some(0)));
        let mut policy = MenuPolicy::default();
        policy.list.mouse.hover = false;
        let before = MenuComponent::new("policy.menu", &items, &state)
            .policy(policy)
            .revision();
        policy.list.mouse.hover = true;
        let after = MenuComponent::new("policy.menu", &items, &state)
            .policy(policy)
            .revision();
        assert_eq!(before.layout, after.layout);
        assert_ne!(before.paint, after.paint);
    }

    #[test]
    fn mouse_disabled_menu_retains_keyboard_activation() {
        let items = [MenuItem::new("open", "Open")];
        let mut initial = MenuState::new(Some(0));
        initial.set_focused(Some(0));
        let state = Cell::new(initial);
        let mut policy = MenuPolicy::default();
        policy.list.mouse.enabled = false;
        policy.list.mouse.hover = true;
        let component = MenuComponent::new("menu", &items, &state).policy(policy);
        let area = Rect::new(0, 0, 12, 2);
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(area);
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
        assert_eq!(
            component.handle_event(
                &Event::Key(KeyStroke::simple(KeyCode::Enter)),
                &layout,
                &mut EventCx::new(&layout),
            ),
            MenuOutcome::Activated {
                index: 0,
                id: "open".to_string()
            },
        );
    }

    #[test]
    fn escape_cancels_menu() {
        let items = items();
        let menu = Menu::new(&items);
        let mut state = MenuState::new(Some(0));
        state.set_focused(state.selected());

        let outcome = menu.handle_event(
            Rect::new(0, 0, 12, 2),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Escape)),
        );

        assert_eq!(outcome, MenuOutcome::Cancelled);
    }

    #[test]
    fn mouse_click_activates_item() {
        let items = items();
        let menu = Menu::new(&items);
        let mut state = MenuState::new(Some(0));
        let area = Rect::new(0, 0, 12, 2);

        let _ = menu.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Down(MouseButton::Left),
                Point::new(1, 1),
            )),
        );
        let outcome = menu.handle_event(
            area,
            &mut state,
            &Event::Mouse(MouseEvent::new(
                MouseEventKind::Up(MouseButton::Left),
                Point::new(1, 1),
            )),
        );

        assert_eq!(
            outcome,
            MenuOutcome::Activated {
                index: 1,
                id: "close".to_string()
            }
        );
    }

    fn shortcut_items() -> [MenuItem; 3] {
        [
            MenuItem::new("new", "New tab").shortcut("Ctrl+T"),
            MenuItem::new("find", "Find in page").shortcut("/"),
            MenuItem::new("about", "About"),
        ]
    }

    fn rows(menu: &Menu<'_>, width: u16) -> (Buffer, Vec<String>) {
        let height = u16::try_from(menu.items.len()).unwrap_or(u16::MAX);
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let mut frame = Frame::new(&mut buffer);
        menu.render(
            Rect::new(0, 0, width, height),
            &MenuState::new(Some(0)),
            &mut frame,
        );
        drop(frame);
        let rows = (0..height)
            .map(|row| buffer.row_symbols(row).unwrap_or_default())
            .collect();
        (buffer, rows)
    }

    #[test]
    fn shortcuts_are_right_aligned_dimmed_and_widen_the_menu() {
        let items = shortcut_items();
        let menu = Menu::new(&items);
        // "Find in page" (12) + gap (2) + "/" (1) + marker (2) + margin (2).
        assert_eq!(menu.size(), (19, 3));
        let (buffer, rows) = rows(&menu, 20);
        assert_eq!(
            rows,
            [
                "> New tab     Ctrl+T",
                "  Find in page     /",
                "  About             ",
            ]
        );
        let dim = |x: u16, y: u16| {
            buffer
                .get(Point::new(x, y))
                .is_some_and(|cell| cell.style.modifiers.contains(Modifier::DIM))
        };
        assert!(dim(14, 0) && dim(19, 0) && dim(19, 1));
        assert!(!dim(13, 0) && !dim(18, 1));
        assert!(!dim(2, 0) && !dim(2, 1));
    }

    #[test]
    fn shortcut_style_overrides_the_dim_default() {
        let items = shortcut_items();
        let accent = Style::new().fg(Color::Cyan);
        let menu = Menu::new(&items).shortcut_style(accent);
        let (buffer, _) = rows(&menu, 20);
        let cell = buffer.get(Point::new(19, 1)).expect("shortcut cell");
        assert_eq!(cell.style.fg, Some(Color::Cyan));
        assert!(!cell.style.modifiers.contains(Modifier::DIM));
    }

    #[test]
    fn narrow_menus_shorten_labels_then_drop_shortcuts() {
        let items = shortcut_items();
        let menu = Menu::new(&items);
        // Labels give way, with an ellipsis, to keep shortcuts in view.
        let (_, narrow) = rows(&menu, 16);
        assert_eq!(
            narrow,
            ["> New t…  Ctrl+T", "  Find in pa…  /", "  About         "]
        );
        // With under six label cells left beside it, a shortcut goes instead.
        let (_, narrower) = rows(&menu, 12);
        assert_eq!(narrower, ["> New tab   ", "  Find i…  /", "  About     "]);
    }

    #[test]
    fn shortcut_labels_change_the_layout_revision() {
        let state = Cell::new(MenuState::new(None));
        let plain = [MenuItem::new("new", "New tab")];
        let with_shortcut = [MenuItem::new("new", "New tab").shortcut("Ctrl+T")];
        let empty = [MenuItem::new("new", "New tab").shortcut("")];
        let plain_revision = MenuComponent::new("menu", &plain, &state).revision();
        assert_ne!(
            plain_revision.layout,
            MenuComponent::new("menu", &with_shortcut, &state)
                .revision()
                .layout
        );
        assert_eq!(empty[0].shortcut, None);
        assert_eq!(
            plain_revision,
            MenuComponent::new("menu", &empty, &state).revision()
        );
    }

    #[test]
    fn rich_labels_preserve_styles_and_submenu_affordance_renders() {
        let accent = Style::new().fg(Color::Yellow);
        let items = [
            MenuItem::rich("new", Line::from_spans([Span::styled("New", accent)])).submenu(true),
        ];
        let menu = Menu::new(&items).policy(MenuPolicy {
            submenu_indicator: ">",
            ..MenuPolicy::default()
        });
        let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
        let mut frame = Frame::new(&mut buffer);

        menu.render(Rect::new(0, 0, 10, 1), &MenuState::new(Some(0)), &mut frame);

        assert_eq!(frame.buffer().row_symbols(0).as_deref(), Some("> New >   "));
        assert_eq!(
            frame
                .buffer()
                .get(Point::new(2, 0))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Yellow))
        );
    }

    #[test]
    fn section_items_are_not_activated() {
        let items = [MenuItem::new("section", "File").section(true)];
        let menu = Menu::new(&items);
        let mut state = MenuState::new(Some(0));
        state.set_focused(state.selected());

        let outcome = menu.handle_event(
            Rect::new(0, 0, 12, 1),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Enter)),
        );

        assert_eq!(outcome, MenuOutcome::Ignored);
    }

    #[test]
    fn typeahead_reports_printable_character_without_owning_search_state() {
        let items = items();
        let menu = Menu::new(&items).policy(MenuPolicy {
            typeahead: true,
            ..MenuPolicy::default()
        });
        let mut state = MenuState::new(Some(0));
        state.set_focused(state.selected());

        let outcome = menu.handle_event(
            Rect::new(0, 0, 12, 2),
            &mut state,
            &Event::Key(KeyStroke::simple(KeyCode::Char('o'))),
        );

        assert_eq!(outcome, MenuOutcome::Typeahead('o'));
    }

    #[test]
    fn disabled_focused_and_hovered_style_precedence_comes_from_selectable_list() {
        let items = [MenuItem::new("disabled", "Disabled").disabled(true)];
        let styles = SelectableListStyles {
            disabled: Style::new().fg(Color::Red),
            focused: Style::new().fg(Color::Green),
            hovered: Style::new().fg(Color::Blue),
            ..SelectableListStyles::default()
        };
        let menu = Menu::new(&items).styles(styles);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut frame = Frame::new(&mut buffer);

        menu.render(Rect::new(0, 0, 12, 1), &MenuState::new(Some(0)), &mut frame);

        assert_eq!(
            frame
                .buffer()
                .get(Point::new(2, 0))
                .map(|cell| cell.style.fg),
            Some(Some(Color::Red))
        );
    }

    fn items() -> Vec<MenuItem> {
        vec![
            MenuItem::new("open", "Open"),
            MenuItem::new("close", "Close"),
        ]
    }
}

#[cfg(test)]
mod type_to_find_tests {
    use std::time::Instant;

    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_tui::event::Event;
    use bmux_tui::geometry::Rect;

    use super::{Menu, MenuItem, MenuOutcome, MenuPolicy, MenuState};
    use crate::type_to_find::TypeToFind;

    #[test]
    fn typing_moves_the_active_item_past_sections_and_scrolls_to_it() {
        let items = [
            MenuItem::new("copy", "Copy"),
            MenuItem::new("panes", "Panes").section(true),
            MenuItem::new("paste", "Paste").disabled(true),
            MenuItem::new("pin", "Pin pane"),
            MenuItem::new("quit", "Quit"),
        ];
        let menu = Menu::new(&items).policy(MenuPolicy::context_menu());
        let area = Rect::new(0, 0, 14, 2);
        let mut state = MenuState::new(Some(0));
        let mut finder = TypeToFind::new();
        let now = Instant::now();
        let mut send = |state: &mut MenuState, key| {
            let event = Event::Key(KeyStroke::simple(key));
            menu.type_to_find(area, state, &mut finder, &event, now)
        };
        assert_eq!(
            send(&mut state, KeyCode::Char('p')),
            MenuOutcome::Focused(3)
        );
        assert_eq!(
            state.selected(),
            Some(3),
            "a context menu has one active item"
        );
        assert_eq!(state.list.vertical_scroll(), 2);
        assert_eq!(send(&mut state, KeyCode::Enter), MenuOutcome::Ignored);
        assert_eq!(send(&mut state, KeyCode::Char('z')), MenuOutcome::Redraw);
        assert_eq!(state.focused(), Some(3));
    }
}
