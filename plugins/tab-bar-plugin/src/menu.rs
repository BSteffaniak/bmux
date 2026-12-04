//! Client-local tab context menu. Only completed actions cross the service boundary.

use super::{
    CompanionHandle, CompanionState, LAYOUT_ID, OWNER, Placement, command_invocation,
    input_endpoint, republish_companion, tabs_commands,
};
use bmux_plugin::component_viewport::{CommittedComponentViewport, ComponentViewport};
use bmux_plugin::layout::PluginLayoutId;
use bmux_plugin::surface::{
    PluginSurface, PluginSurfaceId, PluginSurfaceRegion, PluginSurfaceTarget,
};
use bmux_plugin::{AttachInputEvent, AttachInputResult, ExtensionRect};
use bmux_presentation_scene::scene::{
    Align, Anchor, Insets as SceneInsets, Length, OverlayArea, OverlayPlacement, Side,
    Size as SceneSize,
};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::{Insets, Point, Rect, Size};
use std::cell::Cell;

use bmux_tui::prelude::Style;
use bmux_tui_components::menu::{MenuComponent, MenuItem, MenuOutcome, MenuPolicy, MenuState};
use bmux_tui_components::modal_frame::{ModalFrame, ModalFrameComponent, ModalSizing, ModalTheme};
use switchy_uuid::Uuid;

/// One entry of a tab's context menu. The personal entries are offered only
/// while the strip shows this attachment's personal view: "Rename for me…"
/// sets a label only this view shows (unlike "Rename for everyone…", which
/// renames the tab itself), "Clear my label" (when the tab has one) shows the
/// shared name again, and "Remove from view" leaves the tab running, unlike
/// "Close for everyone…", which asks for confirmation first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabAction {
    Switch,
    RenameForEveryone,
    RenameForMe,
    ClearLabel,
    RemoveFromView,
    CloseForEveryone,
}

impl TabAction {
    const fn label(self) -> &'static str {
        match self {
            Self::Switch => "Switch",
            Self::RenameForEveryone => "Rename for everyone…",
            Self::RenameForMe => "Rename for me…",
            Self::ClearLabel => "Clear my label",
            Self::RemoveFromView => "Remove from view",
            Self::CloseForEveryone => "Close for everyone…",
        }
    }
}

fn tab_actions(companion: &CompanionState, target: Option<Uuid>) -> Vec<TabAction> {
    let mut actions = vec![TabAction::Switch, TabAction::RenameForEveryone];
    if companion.personal.is_some() {
        actions.push(TabAction::RenameForMe);
        if target.is_some_and(|tab| {
            super::personal_tabs::label_of(companion.personal.as_ref(), tab).is_some()
        }) {
            actions.push(TabAction::ClearLabel);
        }
        actions.push(TabAction::RemoveFromView);
    }
    actions.push(TabAction::CloseForEveryone);
    actions
}

/// One entry of the menu for a multi-tab selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupAction {
    MoveToWorkspace,
    MoveLeft,
    MoveRight,
    RemoveFromView,
    Close,
    ClearSelection,
}

impl GroupAction {
    const fn label(self) -> &'static str {
        match self {
            Self::MoveToWorkspace => "Move to workspace…",
            Self::MoveLeft => "Move left",
            Self::MoveRight => "Move right",
            Self::RemoveFromView => "Remove selected from view",
            Self::Close => "Close selected tabs…",
            Self::ClearSelection => "Clear selection",
        }
    }
}

fn group_actions(companion: &CompanionState) -> Vec<GroupAction> {
    let mut actions = vec![
        GroupAction::MoveToWorkspace,
        GroupAction::MoveLeft,
        GroupAction::MoveRight,
    ];
    if companion.personal.is_some() {
        actions.push(GroupAction::RemoveFromView);
    }
    actions.extend([GroupAction::Close, GroupAction::ClearSelection]);
    actions
}

/// The popup's size and the strip region it is attached to. The host places
/// it next to that region (flipping when the preferred side has no room).
struct PopupGeometry {
    width: u16,
    height: u16,
    region: String,
}

fn popup_geometry(companion: &CompanionState) -> Option<PopupGeometry> {
    let cols = companion.local_presentation.viewport_cols;
    let rows = companion.local_presentation.viewport_rows;
    if cols == 0 || rows == 0 {
        return None;
    }
    let target = companion.menu_tab_id?;
    let region = format!(
        "{}:{target}",
        if companion.menu.workspace {
            "workspace"
        } else {
            "tab"
        }
    );
    super::build_surface(companion, companion.revision)
        .interactive_regions
        .iter()
        .any(|candidate| candidate.local_id == region)
        .then_some(())?;
    let width = (if !companion.menu.group.is_empty() || companion.menu.confirming {
        48
    } else {
        26
    })
    .min(cols);
    let height = u16::try_from(items(companion).len().saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(rows);
    Some(PopupGeometry {
        width,
        height,
        region,
    })
}

fn popup_placement(companion: &CompanionState, geometry: &PopupGeometry) -> OverlayPlacement {
    OverlayPlacement::Attached {
        surface: super::SURFACE_ID.to_string(),
        region: geometry.region.clone(),
        side: match companion.settings.placement {
            Placement::Top => Side::Below,
            Placement::Bottom => Side::Above,
        },
        align: Align::Start,
        size: SceneSize::cells(geometry.width, geometry.height),
        flip: true,
    }
}

#[derive(Debug, Clone)]
pub struct MenuInput {
    pub group: Vec<Uuid>,
    pub destinations: Option<Vec<(Uuid, String)>>,
    pub workspace: bool,
    pub confirming: bool,
    pub state: MenuState,
    pub geometry: CommittedComponentViewport,
}
impl Default for MenuInput {
    fn default() -> Self {
        Self {
            group: Vec::new(),
            destinations: None,
            workspace: false,
            confirming: false,
            state: MenuState::new(Some(0)),
            geometry: CommittedComponentViewport::default(),
        }
    }
}

pub use super::contract::presentation_actions::client::MoveSelectionRequest;

fn items(companion: &CompanionState) -> Vec<MenuItem> {
    if let Some(destinations) = &companion.menu.destinations {
        return [
            MenuItem::new("cancel", "Cancel"),
            MenuItem::new("new", "New workspace"),
        ]
        .into_iter()
        .chain(
            destinations
                .iter()
                .map(|(id, name)| MenuItem::new(id.to_string(), name)),
        )
        .collect();
    }
    let labels: Vec<&str> = if !companion.menu.group.is_empty() {
        if companion.menu.confirming {
            vec!["Cancel", "Close selected tabs (terminate processes)"]
        } else {
            group_actions(companion)
                .into_iter()
                .map(GroupAction::label)
                .collect()
        }
    } else if companion.menu.workspace {
        if companion.menu.confirming {
            vec!["Cancel", "Close workspace (move tabs to fallback)"]
        } else {
            vec!["Rename", "Close workspace…"]
        }
    } else if companion.menu.confirming {
        vec!["Cancel", "Close for everyone (terminate processes)"]
    } else {
        tab_actions(companion, companion.menu_tab_id)
            .into_iter()
            .map(TabAction::label)
            .collect()
    };
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| MenuItem::new(index.to_string(), *label))
        .collect()
}

const fn policy() -> MenuPolicy {
    MenuPolicy::context_menu()
}

fn component<'a>(
    companion: &CompanionState,
    rect: ExtensionRect,
    items: &'a [MenuItem],
    state: &'a Cell<MenuState>,
    outcome: &'a Cell<MenuOutcome>,
) -> impl Component + 'a {
    let color = |value: &str, fallback| {
        let (r, g, b) = super::parse_hex_color(value).unwrap_or(fallback);
        bmux_tui::style::Color::Rgb(r, g, b)
    };
    let local = &companion.local_presentation;
    let fg = color(&local.foreground, (220, 220, 220));
    let bg = color(&local.background, (20, 20, 20));
    let accent = color(&local.status_active, (110, 170, 240));
    let base = Style::new().fg(fg).bg(bg);
    let highlight = Style::new().fg(bg).bg(accent);
    let theme = ModalTheme::new(base, base.fg(accent), base, base, base, highlight);
    let styles = bmux_tui_components::menu::MenuStyles {
        background: base,
        normal: base,
        hovered: highlight,
        pressed: highlight,
        focused: highlight,
        selected: base,
        ..Default::default()
    };
    let menu = MenuComponent::new("item", items, state)
        .policy(policy())
        .styles(styles)
        .fallback_style(base)
        .outcome(outcome);
    let modal = ModalFrame::new(
        ModalSizing::fixed(Size::new(rect.w, rect.h), Insets::new(0, 0, 0, 0)),
        theme,
    )
    .padding(Insets::new(0, 0, 0, 0));
    ModalFrameComponent::new("menu", modal, menu)
}

pub fn viewport(companion: &CompanionState) -> Option<ComponentViewport> {
    let geometry = popup_geometry(companion)?;
    // Component-local: the host decides where the popup is shown.
    let rect = ExtensionRect::new(0, 0, geometry.width, geometry.height);
    let items = items(companion);
    let state = Cell::new(companion.menu.state);
    let outcome = Cell::new(MenuOutcome::Ignored);
    let component = component(companion, rect, &items, &state, &outcome);
    let layout = component.layout(
        Constraints::tight(Size::new(rect.w, rect.h)),
        &mut LayoutCx::new(),
    );
    ComponentViewport::new(
        layout,
        Rect::new(rect.x, rect.y, rect.w, rect.h),
        Point::new(0, 0),
    )
}

pub fn surfaces(companion: &CompanionState, revision: u64) -> Vec<PluginSurface> {
    let Some(viewport) = viewport(companion) else {
        return Vec::new();
    };
    let rect = viewport.visible_rect();
    let items = items(companion);
    let state = Cell::new(companion.menu.state);
    let outcome = Cell::new(MenuOutcome::Ignored);
    let rect = ExtensionRect::new(rect.x, rect.y, rect.width, rect.height);
    let painted = viewport.paint(&component(companion, rect, &items, &state, &outcome));
    let Some(geometry) = popup_geometry(companion) else {
        return Vec::new();
    };
    let full = ExtensionRect::new(
        0,
        0,
        companion.local_presentation.viewport_cols,
        companion.local_presentation.viewport_rows,
    );
    let mut backdrop = PluginSurface::layout(
        PluginSurfaceId::new(
            OWNER,
            "menu-dismiss",
            Uuid::from_u128(0x626d_7578_5f74_6162_5f73_7472_6970_0002),
        ),
        revision,
        PluginLayoutId::new(OWNER, LAYOUT_ID),
        Vec::new(),
    )
    .order(100, 0)
    .modal(true)
    .interactive_region(PluginSurfaceRegion::new("dismiss", full).endpoint(input_endpoint()));
    backdrop.target = PluginSurfaceTarget::Overlay(OverlayPlacement::Anchored {
        area: OverlayArea::Viewport,
        anchor: Anchor::Center,
        size: SceneSize {
            width: Length::Fill,
            height: Length::Fill,
        },
        margin: SceneInsets::default(),
    });
    let mut popup = PluginSurface::layout(
        PluginSurfaceId::new(
            OWNER,
            "menu",
            Uuid::from_u128(0x626d_7578_5f74_6162_5f73_7472_6970_0003),
        ),
        revision,
        PluginLayoutId::new(OWNER, LAYOUT_ID),
        bmux_plugin::component_render::buffer_render_ops(&painted.buffer),
    )
    .order(100, 1)
    .opaque(true)
    .modal(true);
    popup.target = PluginSurfaceTarget::Overlay(popup_placement(companion, &geometry));
    for mut hit in painted.hits {
        hit.rect.x = hit.rect.x.saturating_sub(rect.x);
        hit.rect.y = hit.rect.y.saturating_sub(rect.y);
        // The originating tab retains keyboard ownership through Rename.
        hit.focusable = false;
        popup = popup.interactive_region(hit.endpoint(input_endpoint()));
    }
    vec![backdrop, popup]
}

#[allow(clippy::significant_drop_tightening)] // Publish the surface under the same lock as its interaction state.
pub fn handle_input(
    owner: &CompanionHandle,
    event: &AttachInputEvent,
) -> Option<AttachInputResult> {
    let mut guard = owner.lock().ok()?;
    let companion = guard.as_mut()?;
    let mut result = transition(companion, event)?;
    if result.dirty {
        result.dirty = republish_companion(companion);
    }
    Some(result)
}

fn transition(
    companion: &mut CompanionState,
    event: &AttachInputEvent,
) -> Option<AttachInputResult> {
    let pointer = event.event_kind == "pointer";
    let down = pointer && event.phase == "down";
    if companion.menu_tab_id.is_none() {
        if !down || event.button.as_deref() != Some("right") {
            return None;
        }
        let (workspace, target) = match super::hit(companion, event)? {
            super::TabBarHit::Workspace(id) => (true, id),
            super::TabBarHit::Tab(id) => (false, id),
        };
        if if workspace {
            companion.workspace_id != Some(target)
        } else {
            !companion.snapshot.tabs.iter().any(|tab| tab.id == target)
        } {
            return None;
        }
        companion.menu = MenuInput {
            workspace,
            ..Default::default()
        };
        if !workspace && companion.multi_selection.contains(&target) {
            companion.menu.group = companion
                .snapshot
                .tabs
                .iter()
                .filter(|tab| companion.multi_selection.contains(&tab.id))
                .map(|tab| tab.id)
                .collect();
        }
        companion.menu_tab_id = Some(target);
        if popup_geometry(companion).is_none() {
            companion.menu_tab_id = None;
            return Some(AttachInputResult::default());
        }
        companion.editing_tab_id = None;
        companion.pointer_source = None;
        companion.drag_target = None;
        return Some(AttachInputResult {
            consumed: true,
            dirty: true,
            capture_keyboard: vec!["*".to_string()],
            ..AttachInputResult::default()
        });
    }
    let mut result = AttachInputResult {
        consumed: true,
        ..AttachInputResult::default()
    };
    if down && event.hook_id == "bmux.tab_bar:menu-dismiss:dismiss" {
        companion.menu_tab_id = None;
        result.release_capture = true;
        result.dirty = true;
        return Some(result);
    }
    // Leave describes the previous hit, not a new pointer position. The paired
    // enter/move carries authoritative coordinates and updates shared hover state.
    if event.phase == "leave" {
        return Some(result);
    }
    let Some(mut input) = bmux_plugin::component_input::component_event(event) else {
        return Some(result);
    };
    if event.hook_id == "bmux.tab_bar:menu-dismiss:dismiss" {
        input = bmux_tui::event::Event::Focus(bmux_tui::event::FocusEvent::Lost);
    }
    let Some(viewport) = companion.menu.geometry.get() else {
        return Some(result);
    };
    let rect = viewport.visible_rect();
    let rect = ExtensionRect::new(rect.x, rect.y, rect.width, rect.height);
    let items = items(companion);
    let state = Cell::new(companion.menu.state);
    let outcome = Cell::new(MenuOutcome::Ignored);
    viewport.event_local(
        &component(companion, rect, &items, &state, &outcome),
        &input,
    );
    result.dirty = state.get() != companion.menu.state;
    companion.menu.state = state.get();
    match outcome.into_inner() {
        MenuOutcome::Cancelled => {
            companion.menu_tab_id = None;
            result.release_capture = true;
            result.dirty = true;
        }
        MenuOutcome::Activated { index, .. } => activate_selection(companion, &mut result, index),
        _ => {}
    }
    Some(result)
}

/// Ask the tab bar's server-side group workflow to apply `action` to the
/// selection.
/// Ask for the action's answer, so a refusal is shown rather than lost.
fn reporting_outcome(
    mut invocation: bmux_plugin::AttachInputServiceInvocation,
    action: &str,
) -> bmux_plugin::AttachInputServiceInvocation {
    invocation.response_endpoint = Some(Box::new(super::outcome_endpoint(action)));
    invocation
}

fn move_selection(
    companion: &CompanionState,
    action: &str,
) -> Option<bmux_plugin::AttachInputServiceInvocation> {
    command_invocation::<super::contract::presentation_actions::client::MoveSelectionEndpoint>(
        &MoveSelectionRequest {
            action: action.into(),
            tabs: companion.menu.group.clone(),
            workspace: companion.workspace_id.unwrap_or_default(),
        },
    )
}

fn activate_group(
    companion: &mut CompanionState,
    result: &mut AttachInputResult,
    index: usize,
    target: Uuid,
) {
    if let Some(destinations) = &companion.menu.destinations {
        if index == 1 {
            result.service_invocation = command_invocation::<
                super::contract::presentation_actions::client::MoveSelectionEndpoint,
            >(&MoveSelectionRequest {
                action: "new".into(),
                tabs: companion.menu.group.clone(),
                workspace: Uuid::nil(),
            });
            return;
        }
        if let Some((workspace, _)) = index
            .checked_sub(2)
            .and_then(|index| destinations.get(index))
        {
            result.service_invocation = command_invocation::<
                super::contract::presentation_actions::client::MoveSelectionEndpoint,
            >(&MoveSelectionRequest {
                action: "move".into(),
                tabs: companion.menu.group.clone(),
                workspace: *workspace,
            });
        }
        return;
    }
    if companion.menu.confirming {
        if index == 1 {
            result.service_invocation = move_selection(companion, "close");
        }
        return;
    }
    // Reordering edits the order the strip shows: the personal view's when
    // it shows one, otherwise the shared order.
    let personal = companion.personal.is_some();
    match group_actions(companion).get(index).copied() {
        Some(GroupAction::MoveToWorkspace) => {
            result.service_invocation = command_invocation::<
                super::contract::presentation_actions::client::ListDestinationsEndpoint,
            >(&());
            if let Some(invocation) = &mut result.service_invocation {
                invocation.response_endpoint = Some(Box::new(input_endpoint()));
            }
            companion.menu.destinations = Some(
                companion
                    .workspace_choices
                    .iter()
                    .filter(|workspace| Some(workspace.id) != companion.workspace_id)
                    .map(|workspace| (workspace.id, workspace.name.clone()))
                    .collect(),
            );
            companion.menu.state = MenuState::new(Some(0));
            companion.menu_tab_id = Some(target);
            result.release_capture = false;
        }
        Some(GroupAction::MoveLeft) => {
            result.service_invocation =
                move_selection(companion, if personal { "view-left" } else { "left" });
        }
        Some(GroupAction::MoveRight) => {
            result.service_invocation =
                move_selection(companion, if personal { "view-right" } else { "right" });
        }
        Some(GroupAction::RemoveFromView) => {
            result.service_invocation = move_selection(companion, "remove");
        }
        Some(GroupAction::Close) => {
            companion.menu.confirming = true;
            companion.menu.state = MenuState::new(Some(0));
            companion.menu_tab_id = Some(target);
            result.release_capture = false;
        }
        Some(GroupAction::ClearSelection) => companion.multi_selection.clear(),
        None => {}
    }
}

fn activate_selection(
    companion: &mut CompanionState,
    result: &mut AttachInputResult,
    index: usize,
) {
    let Some(target) = companion.menu_tab_id.take() else {
        return;
    };
    result.dirty = true;
    result.release_capture = true;
    if !companion.menu.group.is_empty() {
        activate_group(companion, result, index, target);
        return;
    }
    if companion.menu.workspace {
        if companion.workspace_id != Some(target) {
            return;
        }
        if companion.menu.confirming {
            if index == 1 {
                result.service_invocation = command_invocation::<
                    super::workspaces_commands::client::KillWorkspaceEndpoint,
                >(
                    &super::workspaces_commands::client::KillWorkspaceRequest {
                        selector: super::workspaces_state::WorkspaceSelector {
                            id: Some(target),
                            name: None,
                        },
                    },
                );
            }
        } else if index == 0 {
            super::workspace_rename::start_editor(companion, target);
            result.release_capture = false;
            result.capture_keyboard = vec!["*".into()];
        } else {
            companion.menu_tab_id = Some(target);
            companion.menu.confirming = true;
            companion.menu.state = MenuState::new(Some(0));
            result.release_capture = false;
            result.capture_keyboard = vec!["*".into()];
        }
        return;
    }
    if companion.menu.confirming {
        // "Cancel" is first so a hurried Enter never terminates anything.
        if index == 1 {
            result.service_invocation =
                command_invocation::<tabs_commands::client::KillTabEndpoint>(
                    &tabs_commands::client::KillTabRequest {
                        target: target.to_string(),
                        force_local: false,
                    },
                )
                .map(|invocation| reporting_outcome(invocation, "close"));
        }
        return;
    }
    result.service_invocation = match tab_actions(companion, Some(target)).get(index).copied() {
        Some(TabAction::Switch) => command_invocation::<tabs_commands::client::SwitchTabEndpoint>(
            &tabs_commands::client::SwitchTabRequest {
                target: target.to_string(),
            },
        ),
        Some(action @ (TabAction::RenameForEveryone | TabAction::RenameForMe)) => {
            let personal = action == TabAction::RenameForMe;
            if super::start_tab_editor(companion, target, personal) {
                result.release_capture = false;
                result.capture_keyboard = vec!["*".to_string()];
            }
            None
        }
        Some(TabAction::ClearLabel) => super::label_invocation(target, None),
        Some(TabAction::RemoveFromView) => {
            command_invocation::<super::tabs_personal_actions::client::RemoveTabEndpoint>(
                &super::tabs_personal_actions::client::RemoveTabRequest { context_id: target },
            )
            .map(|invocation| reporting_outcome(invocation, "remove"))
        }
        Some(TabAction::CloseForEveryone) => {
            companion.menu_tab_id = Some(target);
            companion.menu.confirming = true;
            companion.menu.state = MenuState::new(Some(0));
            result.release_capture = false;
            result.capture_keyboard = vec!["*".into()];
            None
        }
        None => None,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Settings, companion_surfaces, tabs_list};
    use bmux_plugin::RenderOp;

    fn companion() -> CompanionState {
        let mut companion = CompanionState::new(Settings::default());
        companion.local_presentation.viewport_cols = 80;
        companion.local_presentation.viewport_rows = 24;
        companion.replace_tabs(tabs_list::TabListSnapshot {
            revision: 1,
            tabs: vec![tabs_list::TabListEntry {
                id: Uuid::from_u128(7),
                name: "test".to_string(),
                active: true,
                workspace: "default".to_string(),
                workspace_id: Uuid::nil(),
            }],
        });
        companion
    }

    fn event(
        kind: &str,
        phase: &str,
        key: Option<&str>,
        button: Option<&str>,
        hook: String,
    ) -> AttachInputEvent {
        let item = hook
            .strip_prefix("bmux.tab_bar:menu:item:")
            .and_then(|v| v.parse::<u16>().ok());
        AttachInputEvent {
            click_count: 0,
            target: crate::tests::hook_target(&hook),
            event_kind: kind.to_string(),
            phase: phase.to_string(),
            key: key.map(str::to_string),
            button: button.map(str::to_string),
            hook_id: hook,
            col: Some(3),
            row: Some(item.map_or(0, |index| index + 2)),
            wheel_delta: 0,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: None,
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
        }
    }

    fn open(companion: &mut CompanionState) -> AttachInputResult {
        let result = transition(
            companion,
            &event(
                "pointer",
                "down",
                None,
                Some("right"),
                format!("bmux.tab_bar:strip:tab:{}", Uuid::from_u128(7)),
            ),
        )
        .unwrap();
        let viewport = viewport(companion);
        companion.menu.geometry.stage(1, viewport);
        companion.menu.geometry.acknowledge(1);
        result
    }

    fn pointer_event(companion: &CompanionState, phase: &str, item: &str) -> AttachInputEvent {
        let popup = surfaces(companion, 1).pop().unwrap();
        let hit = popup
            .interactive_regions
            .iter()
            .find(|hit| hit.local_id == format!("item.{item}"))
            .unwrap();
        let mut event = event(
            "pointer",
            phase,
            None,
            Some("left"),
            format!("bmux.tab_bar:menu:{}", hit.local_id),
        );
        event.col = Some(hit.rect.x);
        event.row = Some(hit.rect.y);
        event
    }

    fn key(companion: &mut CompanionState, key: &str) -> Option<AttachInputResult> {
        transition(
            companion,
            &event("key", "press", Some(key), None, String::new()),
        )
    }

    #[test]
    fn popup_is_attached_to_its_tab_region_and_placed_by_the_host() {
        let mut companion = companion();
        companion.menu_tab_id = Some(Uuid::from_u128(7));
        let popup = surfaces(&companion, 1).pop().unwrap();
        let PluginSurfaceTarget::Overlay(OverlayPlacement::Attached {
            surface,
            region,
            side,
            flip,
            ..
        }) = &popup.target
        else {
            panic!("the popup should be attached: {:?}", popup.target);
        };
        assert_eq!(surface, super::super::SURFACE_ID);
        assert_eq!(region, &format!("tab:{}", Uuid::from_u128(7)));
        assert!(*flip);
        assert_eq!(
            *side,
            match companion.settings.placement {
                Placement::Top => Side::Below,
                Placement::Bottom => Side::Above,
            }
        );
        // A tab that is not on the strip has nowhere to attach.
        companion.menu_tab_id = Some(Uuid::from_u128(999));
        assert_eq!(surfaces(&companion, 1).len(), 0);
    }

    #[test]
    fn opening_retains_tab_focus_and_publishes_popup_then_escape_releases_input() {
        let mut companion = companion();
        let before = crate::build_surface(&companion, 1).interactive_regions;
        let opened = open(&mut companion);
        assert!(opened.consumed && opened.dirty);
        assert!(opened.service_invocation.is_none());
        let surfaces = companion_surfaces(&companion, 2);
        assert_eq!(surfaces.len(), 3);
        assert_eq!(surfaces[0].interactive_regions, before);
        assert!(
            surfaces[2]
                .ops
                .iter()
                .any(|op| matches!(op, RenderOp::TextRun { text, .. } if text.contains("Rename")))
        );
        key(&mut companion, "down").unwrap();
        assert_eq!(companion.menu.state.focused(), Some(1));
        assert_eq!(
            companion_surfaces(&companion, 3)[0].interactive_regions,
            before
        );
        assert!(key(&mut companion, "esc").unwrap().release_capture);
        assert_eq!(companion_surfaces(&companion, 4).len(), 1);
        assert!(key(&mut companion, "ctrl-a").is_none());
        assert!(key(&mut companion, "x").is_none());
    }

    #[test]
    fn actions_use_generated_requests_and_rename_keeps_keyboard_focus() {
        for selection in [0, 1, 2] {
            let mut companion = companion();
            open(&mut companion);
            companion.menu.state.set_focused(Some(selection));
            let mut result = key(&mut companion, "enter").unwrap();
            if selection == 2 {
                // Close for everyone asks first, defaulting to Cancel.
                assert!(companion.menu.confirming);
                assert!(result.service_invocation.is_none());
                assert_eq!(companion.menu.state.selected(), Some(0));
                result = AttachInputResult::default();
                activate_selection(&mut companion, &mut result, 1);
            }
            assert!(companion.menu_tab_id.is_none());
            if selection == 1 {
                assert!(!result.release_capture);
                assert!(result.service_invocation.is_none());
                assert_eq!(companion.editing_tab_id, Some(Uuid::from_u128(7)));
                assert_eq!(companion.edit_buffer.text(), "test");
            } else {
                assert!(result.release_capture);
                let invocation = result.service_invocation.unwrap();
                if selection == 0 {
                    let request: tabs_commands::client::SwitchTabRequest =
                        crate::decode_action_payload(&invocation).unwrap();
                    assert_eq!(request.target, Uuid::from_u128(7).to_string());
                } else {
                    let request: tabs_commands::client::KillTabRequest =
                        crate::decode_action_payload(&invocation).unwrap();
                    assert_eq!(request.target, Uuid::from_u128(7).to_string());
                    assert!(!request.force_local);
                    // Its answer comes back, so a refusal is shown.
                    assert_eq!(
                        invocation.response_endpoint.as_deref(),
                        Some(&crate::outcome_endpoint("close"))
                    );
                }
            }
        }
    }

    #[test]
    fn pointer_activation_and_outside_dismissal_are_local() {
        let mut companion = companion();
        open(&mut companion);
        let down = pointer_event(&companion, "down", "0");
        let up = pointer_event(&companion, "up", "0");
        assert!(
            transition(&mut companion, &down)
                .unwrap()
                .service_invocation
                .is_none()
        );
        let result = transition(&mut companion, &up).unwrap();
        assert!(result.release_capture && result.service_invocation.is_some());
        open(&mut companion);
        let result = transition(
            &mut companion,
            &event(
                "pointer",
                "down",
                None,
                Some("left"),
                "bmux.tab_bar:menu-dismiss:dismiss".to_string(),
            ),
        )
        .unwrap();
        assert!(result.release_capture && result.service_invocation.is_none());
        assert!(companion.menu_tab_id.is_none());
    }

    #[test]
    fn keyboard_wraps_and_supports_reverse_tab_and_home_end() {
        let mut companion = companion();
        open(&mut companion);
        for (key, shift, expected) in [
            ("up", false, 2),
            ("down", false, 0),
            ("tab", true, 2),
            ("home", false, 0),
            ("end", false, 2),
        ] {
            let mut input = event("key", "press", Some(key), None, String::new());
            input.modifiers.shift = shift;
            assert!(transition(&mut companion, &input).unwrap().consumed);
            assert_eq!(companion.menu.state.focused(), Some(expected));
        }
    }

    #[test]
    fn release_over_another_item_does_not_activate() {
        let mut companion = companion();
        open(&mut companion);
        let down = pointer_event(&companion, "down", "0");
        let up = pointer_event(&companion, "up", "2");
        transition(&mut companion, &down);
        let result = transition(&mut companion, &up).unwrap();
        assert!(result.service_invocation.is_none());
        assert!(companion.menu_tab_id.is_some());
    }

    #[test]
    fn hover_survives_committed_revisions_without_republishing_stationary_pointer() {
        let mut companion = companion();
        open(&mut companion);
        for index in ["1", "2", "1", "0"] {
            let input = pointer_event(&companion, "move", index);
            let before = surfaces(&companion, 1).pop().unwrap().ops;
            assert!(transition(&mut companion, &input).unwrap().dirty);
            let after = surfaces(&companion, 2).pop().unwrap().ops;
            assert_ne!(before, after);
            let selected = index.parse::<usize>().unwrap();
            assert_eq!(companion.menu.state.focused(), Some(selected));
            assert_eq!(companion.menu.state.selected(), Some(selected));
            for (row, label) in ["Switch", "Rename for everyone", "Close for everyone"]
                .iter()
                .enumerate()
            {
                let op = after
                    .iter()
                    .find(|op| matches!(op, RenderOp::TextRun { text, .. } if text.contains(label)))
                    .unwrap();
                let RenderOp::TextRun { text, style, .. } = op else {
                    unreachable!()
                };
                assert_eq!(text.contains('>'), row == selected, "caret on {label}");
                assert_eq!(
                    style.bg,
                    Some(if row == selected {
                        bmux_plugin::RenderColor::Rgb { r: 0, g: 255, b: 0 }
                    } else {
                        bmux_plugin::RenderColor::Rgb { r: 0, g: 0, b: 0 }
                    }),
                    "highlight on {label}"
                );
            }
            let viewport = viewport(&companion);
            companion.menu.geometry.stage(2, viewport);
            companion.menu.geometry.acknowledge(2);
            assert!(!transition(&mut companion, &input).unwrap().dirty);
        }
    }

    #[test]
    fn unpublished_geometry_cannot_receive_input() {
        let mut companion = companion();
        open(&mut companion);
        companion.menu.geometry = CommittedComponentViewport::default();
        let input = pointer_event(&companion, "move", "1");
        assert!(!transition(&mut companion, &input).unwrap().dirty);
        let viewport = viewport(&companion);
        companion.menu.geometry.stage(2, viewport);
        assert!(!transition(&mut companion, &input).unwrap().dirty);
        companion.menu.geometry.acknowledge(2);
        assert!(transition(&mut companion, &input).unwrap().dirty);
    }

    #[test]
    fn hover_remains_live_while_new_publication_is_pending() {
        let mut companion = companion();
        open(&mut companion);
        let first = pointer_event(&companion, "move", "1");
        assert!(transition(&mut companion, &first).unwrap().dirty);
        let viewport = viewport(&companion);
        companion.menu.geometry.stage(2, viewport);
        companion.menu.geometry.acknowledge(1);
        let next = pointer_event(&companion, "move", "2");
        assert!(transition(&mut companion, &next).unwrap().dirty);
        companion.menu.geometry.acknowledge(2);
        assert!(!transition(&mut companion, &next).unwrap().dirty);
    }

    #[test]
    fn focus_loss_removes_menu_and_republishes_without_an_editor() {
        let mut companion = companion();
        open(&mut companion);
        let owner = std::sync::Arc::new(std::sync::Mutex::new(Some(companion)));
        assert!(crate::handle_focus_lost(&owner, "origin"));
        let companion = owner.lock().unwrap().take().unwrap();
        assert!(companion.menu_tab_id.is_none());
        assert!(companion.menu.geometry.get().is_none());
        let published = companion.surfaces.owner_snapshot(OWNER).unwrap();
        assert!(published.surfaces.iter().all(|surface| !surface.modal));
    }

    #[test]
    fn ctrl_click_toggles_without_switching_and_group_move_captures_ids() {
        let mut companion = companion();
        let id = Uuid::from_u128(7);
        let owner = std::sync::Arc::new(std::sync::Mutex::new(Some(companion.clone())));
        let mut input = event(
            "pointer",
            "down",
            None,
            Some("left"),
            format!("bmux.tab_bar:strip:tab:{id}"),
        );
        input.modifiers.control = true;
        let result = crate::handle_local_input(&owner, &input).unwrap();
        assert!(result.consumed && result.preserve_focus);
        assert!(result.service_invocation.is_none());
        companion = owner.lock().unwrap().as_ref().unwrap().clone();
        assert!(companion.multi_selection.contains(&id));
        assert!(companion.pointer_source.is_none());
        companion
            .workspace_choices
            .push(crate::workspaces_state::WorkspaceSummary {
                id: Uuid::from_u128(99),
                name: "destination".into(),
                tab_ids: Vec::new(),
                active: false,
            });
        input.modifiers.control = false;
        input.button = Some("right".into());
        transition(&mut companion, &input);
        assert_eq!(companion.menu.group, vec![id]);
        let mut result = AttachInputResult::default();
        activate_selection(&mut companion, &mut result, 0);
        assert_eq!(
            result
                .service_invocation
                .as_ref()
                .unwrap()
                .endpoint
                .operation,
            "list-destinations"
        );
        companion.multi_selection.clear();
        activate_selection(&mut companion, &mut result, 2);
        let invocation = result.service_invocation.unwrap();
        let request: MoveSelectionRequest = crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.tabs, vec![id]);
        assert_eq!(request.workspace, Uuid::from_u128(99));
    }

    #[test]
    fn escape_clears_selection_without_sending_an_action() {
        let mut companion = companion();
        companion.multi_selection.insert(Uuid::from_u128(7));
        let owner = std::sync::Arc::new(std::sync::Mutex::new(Some(companion)));
        let input = event("shortcut", "press", Some("esc"), None, String::new());
        let result = crate::handle_local_input(&owner, &input).unwrap();
        assert!(result.consumed && result.dirty);
        assert!(result.service_invocation.is_none());
        assert!(
            owner
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .multi_selection
                .is_empty()
        );
        assert!(crate::handle_local_input(&owner, &input).is_none());
    }

    #[test]
    fn group_close_defaults_to_cancel_and_new_destination_is_explicit() {
        let mut companion = companion();
        open(&mut companion);
        companion.menu.group = vec![Uuid::from_u128(7)];
        let mut result = AttachInputResult::default();
        activate_selection(&mut companion, &mut result, 3);
        assert!(companion.menu.confirming);
        assert_eq!(companion.menu.state.selected(), Some(0));
        activate_selection(&mut companion, &mut result, 0);
        assert!(result.service_invocation.is_none());
        open(&mut companion);
        companion.menu.group = vec![Uuid::from_u128(7)];
        companion.menu.destinations = Some(Vec::new());
        assert_eq!(items(&companion).len(), 2);
        activate_selection(&mut companion, &mut result, 1);
        let request: MoveSelectionRequest =
            crate::decode_action_payload(&result.service_invocation.unwrap()).unwrap();
        assert_eq!(request.action, "new");
    }

    fn label(item: &MenuItem) -> String {
        item.lines
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_str())
            .collect()
    }

    fn with_personal_view(mut companion: CompanionState) -> CompanionState {
        let members = companion
            .snapshot
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| crate::personal_view::PersonalViewMember {
                member_id: Uuid::from_u128(0xE0 + index as u128),
                context_id: tab.id,
                name: tab.name.clone(),
                label: None,
                active: tab.active,
            })
            .collect();
        companion.replace_personal(crate::personal_view::PersonalViewProjection {
            last_removed: None,
            following: None,
            is_default: true,
            view_id: Uuid::from_u128(0xF1),
            name: "default".into(),
            view_revision: 1,
            binding_revision: 1,
            active_workspace_id: Uuid::nil(),
            workspaces: vec![crate::personal_view::PersonalViewWorkspace {
                workspace_id: Uuid::nil(),
                members,
            }],
        });
        companion
    }

    #[test]
    fn personal_strip_menus_remove_from_the_view_apart_from_closing_for_everyone() {
        let mut companion = with_personal_view(companion());
        open(&mut companion);
        let labels: Vec<String> = items(&companion).iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "Switch",
                "Rename for everyone…",
                "Rename for me…",
                "Remove from view",
                "Close for everyone…"
            ]
        );
        let mut result = AttachInputResult::default();
        activate_selection(&mut companion, &mut result, 3);
        let invocation = result.service_invocation.take().unwrap();
        assert_eq!(
            invocation.endpoint.interface_id,
            crate::tabs_personal_actions::INTERFACE_ID.as_str()
        );
        let request: crate::tabs_personal_actions::client::RemoveTabRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.context_id, Uuid::from_u128(7));

        // Closing for everyone is destructive: confirm, Cancel first.
        open(&mut companion);
        activate_selection(&mut companion, &mut result, 4);
        assert!(companion.menu.confirming && result.service_invocation.is_none());
        assert_eq!(label(&items(&companion)[0]), "Cancel");
        activate_selection(&mut companion, &mut result, 1);
        let request: tabs_commands::client::KillTabRequest =
            crate::decode_action_payload(&result.service_invocation.take().unwrap()).unwrap();
        assert_eq!(request.target, Uuid::from_u128(7).to_string());

        // The group menu removes from the view and reorders the view.
        let group = |companion: &mut CompanionState, index| {
            open(companion);
            companion.menu.group = vec![Uuid::from_u128(7)];
            let mut result = AttachInputResult::default();
            activate_selection(companion, &mut result, index);
            result.service_invocation.map(|invocation| {
                crate::decode_action_payload::<MoveSelectionRequest>(&invocation)
                    .unwrap()
                    .action
            })
        };
        open(&mut companion);
        companion.menu.group = vec![Uuid::from_u128(7)];
        assert_eq!(label(&items(&companion)[3]), "Remove selected from view");
        assert_eq!(group(&mut companion, 1).as_deref(), Some("view-left"));
        assert_eq!(group(&mut companion, 2).as_deref(), Some("view-right"));
        assert_eq!(group(&mut companion, 3).as_deref(), Some("remove"));
        assert_eq!(group(&mut companion, 4), None, "close asks first");
        assert!(companion.menu.confirming);

        // Without a personal view there is nothing to remove from.
        let mut shared = self::companion();
        open(&mut shared);
        assert!(
            !items(&shared)
                .iter()
                .any(|item| label(item).contains("view"))
        );
        assert_eq!(group(&mut shared, 1).as_deref(), Some("left"));
    }

    #[test]
    fn renaming_for_me_sets_a_label_apart_from_renaming_for_everyone() {
        let mut companion = with_personal_view(companion());
        // The shared name is what a rename for everyone edits.
        companion.catalog.tabs[0].name = "shared".into();
        let mut result = AttachInputResult::default();

        // "Rename for everyone…" edits the shared name and renames the tab.
        open(&mut companion);
        activate_selection(&mut companion, &mut result, 1);
        assert_eq!(companion.edit_buffer.text(), "shared");
        assert!(!companion.editing_label);
        crate::cancel_rename(&mut companion);

        // "Rename for me…" edits the shown name and sets this view's label.
        open(&mut companion);
        activate_selection(&mut companion, &mut result, 2);
        assert!(companion.editing_label);
        assert_eq!(companion.editing_tab_id, Some(Uuid::from_u128(7)));
        let owner = std::sync::Arc::new(std::sync::Mutex::new(Some(companion)));
        let typed = |owner: &CompanionHandle, key: &str| {
            let mut input = event("key", "press", Some(key), None, String::new());
            input.hook_id = "bmux.tab_bar:strip".into();
            crate::update_editor_local(owner, &input).unwrap()
        };
        // The editor starts from the shown name.
        let invocation = typed(&owner, "enter").service_invocation.unwrap();
        assert_eq!(
            invocation.endpoint.interface_id,
            crate::tabs_personal_labels::INTERFACE_ID.as_str()
        );
        let request: crate::tabs_personal_labels::client::SetLabelRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.context_id, Uuid::from_u128(7));
        assert_eq!(request.label.as_deref(), Some("test"));
        let mut companion = owner.lock().unwrap().take().unwrap();
        assert!(!companion.editing_label && companion.editing_tab_id.is_none());

        // An emptied label clears it (an emptied shared name is refused).
        open(&mut companion);
        activate_selection(&mut companion, &mut result, 2);
        companion.edit_buffer = bmux_text_edit::TextEditBuffer::from_text(String::new()).into();
        let owner = std::sync::Arc::new(std::sync::Mutex::new(Some(companion)));
        let invocation = typed(&owner, "enter").service_invocation.unwrap();
        let request: crate::tabs_personal_labels::client::SetLabelRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.label, None);
        let mut companion = owner.lock().unwrap().take().unwrap();

        // With a label, the menu offers to clear it.
        let mut labelled = companion.personal.clone().unwrap();
        labelled.workspaces[0].members[0].label = Some("m".into());
        companion.replace_personal(labelled);
        open(&mut companion);
        let labels: Vec<String> = items(&companion).iter().map(label).collect();
        assert_eq!(labels[3], "Clear my label");
        activate_selection(&mut companion, &mut result, 3);
        let request: crate::tabs_personal_labels::client::SetLabelRequest =
            crate::decode_action_payload(&result.service_invocation.take().unwrap()).unwrap();
        assert_eq!(request.label, None);
    }

    #[test]
    fn alt_click_adds_inclusive_active_range_without_switching() {
        let mut companion = companion();
        let mut snapshot = companion.snapshot.clone();
        snapshot.tabs = (1..=6)
            .map(|id| {
                let mut tab = snapshot.tabs[0].clone();
                tab.id = Uuid::from_u128(id);
                tab.active = id == 3;
                tab
            })
            .collect();
        companion.replace_tabs(snapshot);
        companion.multi_selection.insert(Uuid::from_u128(6));
        let owner = std::sync::Arc::new(std::sync::Mutex::new(Some(companion)));
        for (clicked, expected) in [
            (5, vec![3, 4, 5, 6]),
            (1, vec![1, 2, 3, 4, 5, 6]),
            (3, vec![1, 2, 3, 4, 5, 6]),
        ] {
            let mut input = event(
                "pointer",
                "down",
                None,
                Some("left"),
                format!("bmux.tab_bar:strip:tab:{}", Uuid::from_u128(clicked)),
            );
            input.modifiers.alt = true;
            let result = crate::handle_local_input(&owner, &input).unwrap();
            assert!(result.consumed && result.preserve_focus);
            assert!(result.service_invocation.is_none());
            let state = owner.lock().unwrap().as_ref().unwrap().clone();
            assert_eq!(
                state
                    .multi_selection
                    .iter()
                    .map(Uuid::as_u128)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                state
                    .snapshot
                    .tabs
                    .iter()
                    .find(|tab| tab.active)
                    .unwrap()
                    .id,
                Uuid::from_u128(3)
            );
            assert!(state.pointer_source.is_none());
        }
    }

    #[test]
    fn workspace_menu_renames_and_requires_confirmation_to_close() {
        let mut companion = companion();
        let id = companion.workspace_id.unwrap();
        let input = event(
            "pointer",
            "down",
            None,
            Some("right"),
            format!("bmux.tab_bar:strip:workspace:{id}"),
        );
        assert!(transition(&mut companion, &input).unwrap().consumed);
        assert_eq!(items(&companion).len(), 2);
        let mut result = AttachInputResult::default();
        activate_selection(&mut companion, &mut result, 0);
        assert_eq!(companion.editing_workspace_id, Some(id));
        assert!(companion.menu_tab_id.is_none());
        assert!(transition(&mut companion, &input).unwrap().consumed);
        activate_selection(&mut companion, &mut result, 1);
        assert!(companion.menu.confirming);
        assert!(result.service_invocation.is_none());
        assert_eq!(companion.menu.state.selected(), Some(0));
        activate_selection(&mut companion, &mut result, 0);
        assert!(companion.menu_tab_id.is_none());
        assert!(result.service_invocation.is_none());
        transition(&mut companion, &input);
        activate_selection(&mut companion, &mut result, 1);
        activate_selection(&mut companion, &mut result, 1);
        let invocation = result.service_invocation.unwrap();
        assert_eq!(invocation.endpoint.operation, "kill-workspace");
        let request: crate::workspaces_commands::client::KillWorkspaceRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.selector.id, Some(id));
        assert!(request.selector.name.is_none());
    }

    #[test]
    fn workspace_menu_does_not_retarget_when_workspace_changes() {
        let mut companion = companion();
        let id = companion.workspace_id.unwrap();
        transition(
            &mut companion,
            &event(
                "pointer",
                "down",
                None,
                Some("right"),
                format!("bmux.tab_bar:strip:workspace:{id}"),
            ),
        );
        companion.workspace_id = Some(Uuid::from_u128(99));
        let mut result = AttachInputResult::default();
        activate_selection(&mut companion, &mut result, 1);
        assert!(result.service_invocation.is_none());
        assert!(companion.menu_tab_id.is_none());
    }

    #[test]
    fn geometry_is_bounded_and_missing_viewport_never_captures() {
        for placement in [Placement::Top, Placement::Bottom] {
            for (cols, rows) in [(80, 24), (4, 2), (1, 1)] {
                let mut companion = companion();
                companion.settings.placement = placement;
                companion.local_presentation.viewport_cols = cols;
                companion.local_presentation.viewport_rows = rows;
                let opened = open(&mut companion);
                // The host keeps the popup on screen; its size never exceeds it.
                if let Some(geometry) = popup_geometry(&companion) {
                    assert!(geometry.width <= cols && geometry.height <= rows);
                } else {
                    // Extremely narrow strips have no hittable tab to anchor to.
                    assert!(!opened.consumed);
                    assert!(companion.menu_tab_id.is_none());
                }
            }
        }
        let mut companion = companion();
        companion.local_presentation.viewport_rows = 0;
        assert!(!open(&mut companion).consumed);
        assert!(companion.menu_tab_id.is_none());
    }

    #[test]
    fn removing_target_dismisses_and_companions_do_not_share_state() {
        let mut first = companion();
        let second = companion();
        open(&mut first);
        assert!(second.menu_tab_id.is_none());
        first.replace_tabs(tabs_list::TabListSnapshot {
            revision: 2,
            tabs: Vec::new(),
        });
        assert!(first.menu_tab_id.is_none());
        assert!(key(&mut first, "x").is_none());
    }
}
