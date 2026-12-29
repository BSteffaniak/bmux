//! The tab bar as a plugin UI: the strip, its menu and its toasts drawn from
//! the companion's state, and every gesture on them turned into a message.
//!
//! The runtime (`bmux_plugin_ui`) owns what this file used to hand-roll:
//! surface identities and revisions, publishing only what changed, region
//! keys and the hit tables that resolved them, pointer capture during drags,
//! double-click timing (the host counts clicks) and copyable text.

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::{
    AttachInputModifiers, AttachPointerButton, AttachPointerPhase, ExtensionRect, RenderOp,
};
use bmux_plugin_ui::{Effects, Element, PluginUi, Pointer, ViewCx};
use bmux_presentation_state::visibility::VisibilityCommand;
use switchy_uuid::Uuid;

use super::{
    BarStyles, CompanionState, Placement, command_invocation, companion_layout_request, external,
    hover_states, label_invocation, layout_request, menu, personal_drop_before, personal_tabs,
    projection, question_card, rename_input, rename_tab_invocation, start_tab_editor,
    tabs_commands, tabs_personal_actions, toasts, workspace_rename,
};

/// Everything that changes the tab bar from input.
#[derive(Debug, Clone)]
pub enum Msg {
    /// A press, drag or release on a tab (left: switch, select or reorder;
    /// middle: rename).
    Tab(Uuid, Pointer),
    /// A right click on a tab or the workspace label.
    Menu {
        target: Uuid,
        workspace: bool,
    },
    /// A press on the workspace label.
    Workspace(Uuid, Pointer),
    /// A press, drag or release inside the inline editor.
    Editor(Pointer),
    /// A wheel step over the strip.
    Scroll(i16),
    MenuItem(usize),
    DismissMenu,
    Key {
        key: String,
        modifiers: AttachInputModifiers,
        shortcut: bool,
    },
    Paste(String),
    FocusLost,
    /// The workspaces a selection can move to, answered by the server.
    Destinations(Vec<(Uuid, String)>),
    Visibility(VisibilityCommand),
    /// The answer to a question; none dismisses it.
    Answer(Uuid, Option<String>),
    /// The `answer` command: the keyboard goes to the question.
    FocusQuestion,
}

impl CompanionState {
    /// The bar as it is drawn at `cx`: as many rows as it needs (wrapping
    /// tabs), at most what the host allocated.
    pub fn project(&self, cx: ViewCx) -> projection::ProjectedBar {
        let items = self.shown_status_items();
        let mut interaction = super::projection_interaction(self, &items);
        // The menu is its own surface; keep the tabs and their identities.
        interaction.menu_tab_id = None;
        let mut local = self.local_presentation.clone();
        if cx.width > 0 {
            local.viewport_cols = cx.width;
        }
        let desired = projection::project_bar(
            &self.settings,
            &self.snapshot.tabs,
            &local,
            None,
            &interaction,
        );
        // Before the host allocates the bar, draw it at the terminal's size
        // (the host clips it to the allocation either way).
        if cx.height == 0 || desired.height <= cx.height {
            return desired;
        }
        // Another owner's allocation squeezed the bar: project into what is left.
        let mut settings = self.settings.clone();
        settings.height = desired.height.min(cx.height);
        local.viewport_rows = cx.height.saturating_add(1);
        projection::project_bar(&settings, &self.snapshot.tabs, &local, None, &interaction)
    }

    /// Rows the bar asks for: its projected height, or none while hidden.
    fn wanted_rows(&self, cx: ViewCx) -> u16 {
        let items = self.shown_status_items();
        let mut interaction = super::projection_interaction(self, &items);
        interaction.menu_tab_id = None;
        let mut local = self.local_presentation.clone();
        if cx.width > 0 {
            local.viewport_cols = cx.width;
        }
        projection::project_bar(
            &self.settings,
            &self.snapshot.tabs,
            &local,
            None,
            &interaction,
        )
        .height
    }

    /// Whether the strip drawn at `cx` shows the tab (or, with `workspace`,
    /// the workspace label) `target` in at least one cell.
    pub fn shows(&self, target: Uuid, workspace: bool, cx: ViewCx) -> bool {
        self.project(cx)
            .positioned_rows()
            .any(|(segment, _, _, width)| {
                width > 0
                    && if workspace {
                        segment.kind == projection::SegmentKind::Workspace
                            && self.workspace_id == Some(target)
                    } else {
                        segment.tab_id == Some(target)
                            && segment.kind != projection::SegmentKind::EditingTab
                    }
            })
    }

    /// The tab where a drag over the strip at (`col`, `row`) would drop.
    fn drop_target(&self, cx: ViewCx, col: u16, row: u16) -> Option<projection::ResolvedInsertion> {
        self.project(cx).drop_target_at(col, row)
    }

    fn tab_pointer(&mut self, tab: Uuid, pointer: &Pointer, fx: &mut Effects) {
        match (pointer.phase, pointer.button) {
            (AttachPointerPhase::Down, Some(AttachPointerButton::Middle)) => {
                if start_tab_editor(self, tab, false) {
                    fx.capture_keyboard();
                } else {
                    fx.unchanged();
                }
            }
            (AttachPointerPhase::Down, Some(AttachPointerButton::Left) | None) => {
                self.tab_press(tab, pointer, fx);
            }
            (AttachPointerPhase::Drag, _) if self.pointer_source == Some(tab) => {
                let target = self.drop_target(fx.cx, pointer.col, pointer.row);
                let moved = self.pointer_moved
                    || pointer
                        .col
                        .abs_diff(self.pointer_started_col)
                        .max(pointer.row.abs_diff(self.pointer_started_row))
                        > 1
                    || target.is_some_and(|target| target.tab_id != tab);
                self.pointer_moved = moved;
                self.drag_target = moved.then_some(target).flatten();
            }
            (AttachPointerPhase::Up, _) if self.pointer_source == Some(tab) => {
                self.tab_release(tab, fx);
            }
            // Moves, leaves and stray releases are not the bar's.
            _ => {
                fx.unchanged();
                fx.pass_through();
            }
        }
    }

    fn tab_press(&mut self, tab: Uuid, pointer: &Pointer, fx: &mut Effects) {
        if pointer.modifiers.alt || pointer.modifiers.control {
            let Some(clicked) = self.snapshot.tabs.iter().position(|shown| shown.id == tab) else {
                return;
            };
            if pointer.modifiers.alt {
                if let Some(active) = self.snapshot.tabs.iter().position(|shown| shown.active) {
                    self.multi_selection.extend(
                        self.snapshot.tabs[active.min(clicked)..=active.max(clicked)]
                            .iter()
                            .map(|shown| shown.id),
                    );
                }
            } else if !self.multi_selection.remove(&tab) {
                self.multi_selection.insert(tab);
            }
            self.pointer_source = None;
            fx.preserve_focus();
            fx.release_capture();
            return;
        }
        self.multi_selection.clear();
        self.editing_workspace_id = None;
        if pointer.clicks >= 2 {
            // The host counted a double click: rename the tab.
            self.pointer_source = None;
            self.pointer_moved = false;
            self.drag_target = None;
            start_tab_editor(self, tab, false);
            fx.release_capture();
            fx.capture_keyboard();
            return;
        }
        self.pointer_source = Some(tab);
        self.pointer_started_col = pointer.col;
        self.pointer_started_row = pointer.row;
        self.pointer_moved = false;
        self.drag_target = None;
    }

    /// The press on `source` ended: a click switches to it, a drag moves it.
    fn tab_release(&mut self, source: Uuid, fx: &mut Effects) {
        let moved = self.pointer_moved;
        let target = self.drag_target;
        self.pointer_source = None;
        self.pointer_moved = false;
        self.drag_target = None;
        fx.release_capture();
        if !moved {
            fx.invoke(
                command_invocation::<tabs_commands::client::SwitchTabEndpoint>(
                    &tabs_commands::client::SwitchTabRequest {
                        target: source.to_string(),
                    },
                ),
            );
            return;
        }
        let Some(insertion) = target.filter(|target| target.tab_id != source) else {
            return;
        };
        let target = insertion.tab_id;
        // The strip shows this attachment's personal view: reorder that view,
        // never the shared order.
        fx.invoke(if self.personal.is_some() {
            command_invocation::<tabs_personal_actions::client::MoveTabEndpoint>(
                &tabs_personal_actions::client::MoveTabRequest {
                    context_id: source,
                    before: personal_drop_before(
                        &self.snapshot.tabs,
                        source,
                        target,
                        insertion.side,
                    ),
                },
            )
        } else {
            command_invocation::<tabs_commands::client::MoveTabEndpoint>(
                &tabs_commands::client::MoveTabRequest {
                    source,
                    target,
                    placement: match insertion.side {
                        projection::DropSide::Before => tabs_commands::TabMovePlacement::Before,
                        projection::DropSide::After => tabs_commands::TabMovePlacement::After,
                    },
                },
            )
        });
    }

    fn scroll(&mut self, delta: i16, fx: &mut Effects) {
        if delta == 0 {
            fx.unchanged();
            fx.pass_through();
            return;
        }
        let next = self.project(fx.cx).scroll_target(delta < 0);
        // The target is an identity, not a position in a newer snapshot.
        match next.filter(|next| self.snapshot.tabs.iter().any(|tab| tab.id == *next)) {
            Some(next) => self.scroll_anchor = Some(next),
            None => fx.unchanged(),
        }
    }

    fn key(
        &mut self,
        key: &str,
        modifiers: AttachInputModifiers,
        shortcut: bool,
        fx: &mut Effects,
    ) {
        if self.question.has_keyboard() && !shortcut {
            question_card::key(self, key, modifiers, fx);
            return;
        }
        if (shortcut || key == "esc")
            && self.menu_tab_id.is_none()
            && self.editing_tab_id.is_none()
            && self.editing_workspace_id.is_none()
            && !self.multi_selection.is_empty()
        {
            self.multi_selection.clear();
            return;
        }
        if shortcut {
            fx.unchanged();
            fx.pass_through();
            return;
        }
        if self.menu_tab_id.is_some() {
            menu::key(self, key, modifiers, fx);
            return;
        }
        if self.editing_tab_id.is_some() || self.editing_workspace_id.is_some() {
            self.editor_key(key, modifiers, fx);
            return;
        }
        fx.unchanged();
        fx.pass_through();
    }

    fn editor_key(&mut self, key: &str, modifiers: AttachInputModifiers, fx: &mut Effects) {
        let Some(editing) = self.editing_tab_id.or(self.editing_workspace_id) else {
            return;
        };
        let workspace = self.editing_workspace_id.is_some();
        match key {
            "esc" => {
                super::cancel_rename(self);
                fx.release_capture();
            }
            "enter" => {
                let name = self.edit_buffer.text().trim().to_string();
                // An empty label clears it; a name is never empty.
                let label = self.editing_label && !workspace;
                if name.is_empty() && !label {
                    fx.status(format!(
                        "{} name must not be empty",
                        if workspace { "workspace" } else { "tab" }
                    ));
                    fx.unchanged();
                    return;
                }
                fx.invoke(if workspace {
                    workspace_rename::invocation(editing, name)
                } else if label {
                    label_invocation(editing, (!name.is_empty()).then_some(name))
                } else {
                    rename_tab_invocation(editing, name)
                });
                self.editing_label = false;
                self.editing_tab_id = None;
                self.editing_workspace_id = None;
                self.edit_buffer.clear();
                fx.release_capture();
            }
            value => {
                let viewport = self.editor_viewport(fx.cx);
                rename_input::key(&mut self.edit_buffer, viewport.as_ref(), value, modifiers);
                fx.capture_keyboard();
            }
        }
    }

    /// Where the inline editor is drawn, for the edits that depend on it.
    pub fn editor_viewport(
        &self,
        cx: ViewCx,
    ) -> Option<bmux_plugin::component_viewport::ComponentViewport> {
        let styles = BarStyles::resolve(&self.settings, &self.local_presentation);
        editor_paint(self, &self.project(cx), &styles).viewport
    }

    fn editor_pointer(&mut self, pointer: &Pointer, fx: &mut Effects) {
        let viewport = self.editor_viewport(fx.cx);
        if pointer.phase == AttachPointerPhase::Down
            && viewport.as_ref().is_some_and(|viewport| {
                !viewport
                    .visible_rect()
                    .contains(bmux_tui::geometry::Point::new(pointer.col, pointer.row))
            })
        {
            super::cancel_rename(self);
            fx.release_capture();
            return;
        }
        if !rename_input::pointer(&mut self.edit_buffer, viewport.as_ref(), pointer) {
            fx.unchanged();
        }
        fx.capture_keyboard();
    }

    fn paste(&mut self, text: &str, fx: &mut Effects) {
        if self.editing_tab_id.is_none() && self.editing_workspace_id.is_none() {
            fx.unchanged();
            fx.pass_through();
            return;
        }
        if text.len() > 4096 || text.contains(['\n', '\r']) {
            fx.status("rename requires a single line of at most 4096 bytes");
            fx.unchanged();
            return;
        }
        let viewport = self.editor_viewport(fx.cx);
        rename_input::paste(&mut self.edit_buffer, viewport.as_ref(), text);
    }

    fn focus_lost(&mut self, fx: &mut Effects) {
        let menu_open = self.menu_tab_id.take().is_some();
        let editing = super::cancel_rename(self);
        if menu_open {
            self.menu = menu::MenuInput::default();
        }
        let answering = question_card::focus_lost(self);
        if !menu_open && !editing && !answering {
            fx.unchanged();
        }
    }

    fn visibility(&mut self, command: VisibilityCommand, fx: &mut Effects) {
        let changed = match self.visibility.apply(command) {
            Ok(changed) => changed,
            // The new state still applies to this client; say it was not kept.
            Err(error) => {
                fx.status(error);
                true
            }
        };
        if !changed {
            fx.unchanged();
            return;
        }
        if !self.visible() {
            // Nothing of the bar remains to interact with.
            self.menu_tab_id = None;
            self.menu = menu::MenuInput::default();
            super::cancel_rename(self);
            self.pointer_source = None;
            self.pointer_moved = false;
            self.drag_target = None;
        }
    }
}

impl PluginUi for CompanionState {
    type Msg = Msg;

    fn view(&self, cx: &ViewCx) -> Element<Msg> {
        let mut parts = Vec::new();
        if self.visible() {
            let projected = self.project(*cx);
            let styles = BarStyles::resolve(&self.settings, &self.local_presentation);
            // Before the host allocates the bar, draw it across the terminal.
            let width = if cx.width > 0 {
                cx.width
            } else {
                self.local_presentation.viewport_cols
            };
            parts.push(strip(self, &projected, &styles, width));
            parts.extend(menu::layers(self));
        }
        let question = question_card::layer(self);
        // Toasts start below the question.
        let above = question.as_ref().map_or(0, |(_, rows)| *rows);
        parts.extend(question.map(|(card, _)| card));
        parts.extend(toasts::layer(self, *cx, above, external::now_unix_ms()));
        Element::stack(parts)
    }

    fn update(&mut self, msg: Msg, fx: &mut Effects) {
        match msg {
            Msg::Tab(tab, pointer) => self.tab_pointer(tab, &pointer, fx),
            Msg::Menu { target, workspace } => menu::open(self, target, workspace, fx),
            Msg::Workspace(id, pointer) => {
                if self.workspace_id != Some(id)
                    || pointer.phase != AttachPointerPhase::Down
                    || pointer.button != Some(AttachPointerButton::Left)
                {
                    fx.unchanged();
                    fx.pass_through();
                    return;
                }
                if pointer.clicks >= 2 {
                    workspace_rename::start_editor(self, id);
                    fx.release_capture();
                    fx.capture_keyboard();
                } else {
                    fx.unchanged();
                }
            }
            Msg::Editor(pointer) => self.editor_pointer(&pointer, fx),
            Msg::Scroll(delta) => self.scroll(delta, fx),
            Msg::MenuItem(index) => menu::activate(self, index, fx),
            Msg::DismissMenu => {
                self.menu_tab_id = None;
                fx.release_capture();
            }
            Msg::Key {
                key,
                modifiers,
                shortcut,
            } => self.key(&key, modifiers, shortcut, fx),
            Msg::Paste(text) => self.paste(&text, fx),
            Msg::FocusLost => self.focus_lost(fx),
            Msg::Destinations(destinations) => {
                if self.menu_tab_id.is_none() || self.menu.group.is_empty() {
                    fx.unchanged();
                    return;
                }
                self.menu.destinations = Some(destinations);
            }
            Msg::Visibility(command) => self.visibility(command, fx),
            Msg::Answer(question, choice) => question_card::answer(self, question, choice, fx),
            Msg::FocusQuestion => question_card::focus(self, fx),
        }
    }

    fn key(&self, key: &str, modifiers: AttachInputModifiers, shortcut: bool) -> Option<Msg> {
        Some(Msg::Key {
            key: key.to_owned(),
            modifiers,
            shortcut,
        })
    }

    fn paste(&self, text: &str) -> Option<Msg> {
        Some(Msg::Paste(text.to_owned()))
    }

    fn focus_lost(&self) -> Option<Msg> {
        Some(Msg::FocusLost)
    }

    fn visible(&self) -> bool {
        self.visibility.visible()
    }

    fn layout(&self, cx: &ViewCx) -> Option<PluginLayoutRequest> {
        if !self.visible() {
            return Some(companion_layout_request(&self.settings, false));
        }
        let mut settings = self.settings.clone();
        settings.height = self.wanted_rows(*cx);
        Some(layout_request(&settings))
    }
}

/// What the inline editor paints, where its caret is, and where it is drawn.
struct EditorPaint {
    ops: Vec<RenderOp>,
    caret: Option<(u16, u16)>,
    viewport: Option<bmux_plugin::component_viewport::ComponentViewport>,
}

/// The inline editor, painted over the segment being renamed.
fn editor_paint(
    state: &CompanionState,
    projected: &projection::ProjectedBar,
    styles: &BarStyles,
) -> EditorPaint {
    let mut paint = EditorPaint {
        ops: Vec::new(),
        caret: None,
        viewport: None,
    };
    for (segment, x, row, width) in projected.positioned_rows() {
        let mut ranges = Vec::new();
        if segment.kind == projection::SegmentKind::EditingWorkspace {
            ranges.push((x, width));
        } else if segment.kind == projection::SegmentKind::EditingTab
            && let Some((index, tab)) = state
                .snapshot
                .tabs
                .iter()
                .enumerate()
                .find(|(_, tab)| Some(tab.id) == segment.tab_id)
        {
            let draft = projection::editing_entry(tab, Some(state.edit_buffer.text()));
            for (start, length) in
                projection::name_ranges(&state.settings, &draft, index, &state.local_presentation)
            {
                let start = u16::try_from(start).unwrap_or(u16::MAX);
                let length = u16::try_from(length)
                    .unwrap_or(u16::MAX)
                    .min(width.saturating_sub(start));
                ranges.push((x.saturating_add(start), length));
            }
        }
        for (x, width) in ranges {
            let painted = rename_input::paint(&state.edit_buffer, width, x, row, styles.editing);
            paint.ops.extend(painted.ops);
            if paint.viewport.is_none() {
                paint.viewport = painted.viewport;
                paint.caret = painted.caret.map(|caret| (caret, row));
            }
        }
    }
    paint
}

/// The strip: its fill, each projected segment as copyable text, the regions
/// that take input on tabs and the workspace label, the inline editor and the
/// drag marker.
fn strip(
    state: &CompanionState,
    projected: &projection::ProjectedBar,
    styles: &BarStyles,
    width: u16,
) -> Element<Msg> {
    let height = projected.height;
    let full = ExtensionRect::new(0, 0, width, height);
    let mut placed = vec![(
        full,
        Element::canvas(vec![RenderOp::fill_rect(full, ' ', styles.base)]),
    )];
    let region_height = if state.settings.wrap {
        1
    } else {
        state.settings.height
    };
    let hover = hover_states(&state.settings, styles);
    let mut regions = Vec::new();
    for (index, (segment, x, row, segment_width)) in projected.positioned_rows().enumerate() {
        let selected = segment
            .tab_id
            .is_some_and(|id| state.multi_selection.contains(&id));
        let editing = matches!(
            segment.kind,
            projection::SegmentKind::EditingTab | projection::SegmentKind::EditingWorkspace
        );
        if !segment.text.is_empty() {
            let style = if selected {
                styles.for_kind(segment.kind).underline().bold()
            } else {
                styles.for_kind(segment.kind)
            };
            let mut text = Element::text(segment.text.clone(), style).key(format!("s{index}"));
            if !editing {
                if segment.tab_id.is_some() {
                    text = text.role("tab");
                } else if segment.kind == projection::SegmentKind::Workspace {
                    text = text.role("workspace-label");
                }
            }
            placed.push((ExtensionRect::new(x, row, segment_width, 1), text));
            if selected && segment_width >= 2 {
                let edge = styles.editing.bold();
                placed.push((
                    ExtensionRect::new(x, row, 1, 1),
                    Element::text("▏", edge).key(format!("s{index}l")),
                ));
                placed.push((
                    ExtensionRect::new(x.saturating_add(segment_width - 1), row, 1, 1),
                    Element::text("▕", edge).key(format!("s{index}r")),
                ));
            }
        }
        if segment_width > 0 {
            regions.extend(segment_region(
                state,
                segment,
                index,
                ExtensionRect::new(x, row, segment_width, region_height),
                &hover,
            ));
        }
    }
    let editor = editor_paint(state, projected, styles);
    if !editor.ops.is_empty() {
        placed.push((full, Element::canvas(editor.ops).key("editor")));
    }
    if let Some(target) = state.drag_target {
        placed.push((
            full,
            Element::canvas(vec![RenderOp::text_run(
                target.marker_col.min(width.saturating_sub(1)),
                target.marker_row,
                "│",
                styles.mode,
            )])
            .key("marker"),
        ));
    }
    placed.extend(regions);
    let mut strip = Element::place(placed).on_scroll(Msg::Scroll).id("strip");
    if let Some((x, y)) = editor.caret {
        strip = strip.caret(x, y);
    }
    strip
}

/// The region that takes input on a tab or the workspace label.
fn segment_region(
    state: &CompanionState,
    segment: &projection::ProjectedSegment,
    index: usize,
    area: ExtensionRect,
    hover: &bmux_plugin::surface::PluginSurfaceRegionStates,
) -> Option<(ExtensionRect, Element<Msg>)> {
    if segment.kind == projection::SegmentKind::EditingWorkspace
        && let Some(id) = state.workspace_id
    {
        // The editor takes the pointer: selecting with it, or ending the edit.
        return Some((
            area,
            Element::empty()
                .key(format!("r{index}"))
                .id(format!("workspace:{id}"))
                .focusable()
                .on_pointer(|pointer| {
                    (pointer.button != Some(AttachPointerButton::Right))
                        .then(|| Msg::Editor(pointer.clone()))
                }),
        ));
    }
    if segment.kind == projection::SegmentKind::Workspace
        && let Some(id) = state.workspace_id
    {
        return Some((
            area,
            Element::empty()
                .key(format!("r{index}"))
                .id(format!("workspace:{id}"))
                .focusable()
                .on_pointer(move |pointer| {
                    (pointer.phase == AttachPointerPhase::Down
                        && pointer.button != Some(AttachPointerButton::Right))
                    .then(|| Msg::Workspace(id, pointer.clone()))
                })
                .on_right_click(Msg::Menu {
                    target: id,
                    workspace: true,
                }),
        ));
    }
    let tab = segment.tab_id?;
    // Focusable, so the keys of an editor or menu opened on it come here.
    let region = Element::empty()
        .key(format!("r{index}"))
        .id(format!("tab:{tab}"))
        .focusable();
    let region = if segment.kind == projection::SegmentKind::EditingTab {
        region.on_pointer(|pointer| {
            (pointer.button != Some(AttachPointerButton::Right))
                .then(|| Msg::Editor(pointer.clone()))
        })
    } else {
        hover
            .hover
            .iter()
            .fold(region, |region, rule| region.hover(*rule))
            .on_pointer(move |pointer| {
                (pointer.button != Some(AttachPointerButton::Right)
                    && pointer.phase != AttachPointerPhase::Wheel)
                    .then(|| Msg::Tab(tab, pointer.clone()))
            })
            .on_right_click(Msg::Menu {
                target: tab,
                workspace: false,
            })
            .on_scroll(Msg::Scroll)
    };
    Some((area, region))
}

/// The side of its anchor a popup opens on: away from the screen edge the
/// bar sits on.
pub const fn popup_side(placement: Placement) -> bmux_presentation_scene::scene::Side {
    match placement {
        Placement::Top => bmux_presentation_scene::scene::Side::Below,
        Placement::Bottom => bmux_presentation_scene::scene::Side::Above,
    }
}

/// The hints of this attachment's personal view, then the contributed
/// status items.
impl CompanionState {
    pub fn shown_status_items(&self) -> Vec<super::status_items_list::StatusItem> {
        personal_tabs::view_hints(
            self.personal.as_ref(),
            self.snapshot.tabs.is_empty(),
            external::now_unix_ms(),
        )
        .into_iter()
        .chain(self.status_items.iter().cloned())
        .collect()
    }
}
