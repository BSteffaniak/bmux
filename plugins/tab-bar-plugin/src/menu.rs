//! Client-local tab context menu. Only completed actions cross the service boundary.

use super::ui::{Msg, popup_side};
use super::{CompanionState, command_invocation, input_endpoint, tabs_commands};
use bmux_plugin::RenderStyle;
use bmux_plugin_ui::widgets::{MenuKey, MenuStyle, menu};
use bmux_plugin_ui::{Effects, Element, Layer};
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

#[derive(Debug, Clone, Default)]
pub struct MenuInput {
    pub group: Vec<Uuid>,
    pub destinations: Option<Vec<(Uuid, String)>>,
    pub workspace: bool,
    pub confirming: bool,
    /// The focused item.
    pub focused: usize,
}

pub use super::contract::presentation_actions::client::MoveSelectionRequest;

/// The open menu's labels, in order.
fn items(companion: &CompanionState) -> Vec<String> {
    if let Some(destinations) = &companion.menu.destinations {
        return ["Cancel".to_owned(), "New workspace".to_owned()]
            .into_iter()
            .chain(destinations.iter().map(|(_, name)| name.clone()))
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
    labels.into_iter().map(str::to_owned).collect()
}

fn style(companion: &CompanionState) -> MenuStyle {
    let color = |value: &str, fallback| {
        let (r, g, b) = super::parse_hex_color(value).unwrap_or(fallback);
        (r, g, b)
    };
    let local = &companion.local_presentation;
    let fg = color(&local.foreground, (220, 220, 220));
    let bg = color(&local.background, (20, 20, 20));
    let accent = color(&local.status_active, (110, 170, 240));
    let base = RenderStyle::new()
        .rgb_foreground(fg.0, fg.1, fg.2)
        .rgb_background(bg.0, bg.1, bg.2);
    MenuStyle {
        frame: base.rgb_foreground(accent.0, accent.1, accent.2),
        item: base,
        focused: RenderStyle::new()
            .rgb_foreground(bg.0, bg.1, bg.2)
            .rgb_background(accent.0, accent.1, accent.2),
    }
}

/// The strip region the menu is attached to.
fn anchor(companion: &CompanionState) -> Option<String> {
    let target = companion.menu_tab_id?;
    Some(format!(
        "{}:{target}",
        if companion.menu.workspace {
            "workspace"
        } else {
            "tab"
        }
    ))
}

/// The open menu, next to what it was opened on, over a backdrop that takes
/// clicks outside it.
pub fn layers(companion: &CompanionState) -> Vec<Element<Msg>> {
    let local = &companion.local_presentation;
    let (cols, rows) = (local.viewport_cols, local.viewport_rows);
    let Some(region) = anchor(companion).filter(|_| cols > 0 && rows > 0) else {
        return Vec::new();
    };
    let labels = items(companion);
    let width = (if !companion.menu.group.is_empty() || companion.menu.confirming {
        48
    } else {
        26
    })
    .min(cols);
    let height = u16::try_from(labels.len().saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(rows);
    vec![
        Element::layer(
            Layer::cover("menu-dismiss", cols, rows)
                .layer(100)
                .z(0)
                .modal(true)
                .opaque(false),
            Element::empty()
                .id("dismiss")
                .on_pointer(|pointer| {
                    (pointer.phase == bmux_plugin::AttachPointerPhase::Down)
                        .then_some(Msg::DismissMenu)
                })
                .cursor(bmux_plugin::surface::PluginSurfaceCursor::Default),
        ),
        Element::layer(
            Layer::attached("menu", region, popup_side(companion.settings.placement))
                .layer(100)
                .z(1)
                .modal(true)
                .size(width, height),
            menu(
                "item",
                &labels,
                companion.menu.focused,
                width,
                style(companion),
                Msg::MenuItem,
            ),
        ),
    ]
}

/// Open the menu of a tab, or of the workspace label: a tab in a
/// multi-selection opens the selection's menu.
pub fn open(companion: &mut CompanionState, target: Uuid, workspace: bool, fx: &mut Effects) {
    let shown = if workspace {
        companion.workspace_id == Some(target)
    } else {
        companion.snapshot.tabs.iter().any(|tab| tab.id == target)
    };
    let local = &companion.local_presentation;
    // A menu needs a terminal to open in and a region of the strip to attach
    // to: a tab the strip has no room to show has none.
    if !shown
        || local.viewport_cols == 0
        || local.viewport_rows == 0
        || !companion.shows(target, workspace, fx.cx)
    {
        fx.unchanged();
        fx.pass_through();
        return;
    }
    companion.menu = MenuInput {
        workspace,
        ..MenuInput::default()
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
    companion.editing_tab_id = None;
    companion.pointer_source = None;
    companion.drag_target = None;
    fx.capture_keyboard();
}

/// A key while the menu is open.
pub fn key(
    companion: &mut CompanionState,
    key: &str,
    modifiers: bmux_plugin::AttachInputModifiers,
    fx: &mut Effects,
) {
    let menu_key = if key == "tab" && modifiers.shift {
        Some(MenuKey::Up)
    } else {
        MenuKey::from_key(key)
    };
    let Some(menu_key) = menu_key else {
        // The menu holds the keyboard: other keys do nothing.
        fx.unchanged();
        return;
    };
    match menu_key {
        MenuKey::Cancel => {
            companion.menu_tab_id = None;
            fx.release_capture();
        }
        MenuKey::Activate => activate(companion, companion.menu.focused, fx),
        step => {
            let focused = step.step(companion.menu.focused, items(companion).len());
            if focused == companion.menu.focused {
                fx.unchanged();
            }
            companion.menu.focused = focused;
        }
    }
}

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

fn activate_group(companion: &mut CompanionState, fx: &mut Effects, index: usize, target: Uuid) {
    if let Some(destinations) = &companion.menu.destinations {
        if index == 1 {
            fx.invoke(command_invocation::<
                super::contract::presentation_actions::client::MoveSelectionEndpoint,
            >(&MoveSelectionRequest {
                action: "new".into(),
                tabs: companion.menu.group.clone(),
                workspace: Uuid::nil(),
            }));
            return;
        }
        if let Some((workspace, _)) = index
            .checked_sub(2)
            .and_then(|index| destinations.get(index))
        {
            fx.invoke(command_invocation::<
                super::contract::presentation_actions::client::MoveSelectionEndpoint,
            >(&MoveSelectionRequest {
                action: "move".into(),
                tabs: companion.menu.group.clone(),
                workspace: *workspace,
            }));
        }
        return;
    }
    if companion.menu.confirming {
        if index == 1 {
            fx.invoke(move_selection(companion, "close"));
        }
        return;
    }
    // Reordering edits the order the strip shows: the personal view's when
    // it shows one, otherwise the shared order.
    let personal = companion.personal.is_some();
    match group_actions(companion).get(index).copied() {
        Some(GroupAction::MoveToWorkspace) => {
            fx.invoke(
                command_invocation::<
                    super::contract::presentation_actions::client::ListDestinationsEndpoint,
                >(&())
                .map(|mut invocation| {
                    invocation.response_endpoint = Some(Box::new(input_endpoint()));
                    invocation
                }),
            );
            companion.menu.destinations = Some(
                companion
                    .workspace_choices
                    .iter()
                    .filter(|workspace| Some(workspace.id) != companion.workspace_id)
                    .map(|workspace| (workspace.id, workspace.name.clone()))
                    .collect(),
            );
            companion.menu.focused = 0;
            companion.menu_tab_id = Some(target);
            fx.capture = None;
        }
        Some(GroupAction::MoveLeft) => {
            fx.invoke(move_selection(
                companion,
                if personal { "view-left" } else { "left" },
            ));
        }
        Some(GroupAction::MoveRight) => {
            fx.invoke(move_selection(
                companion,
                if personal { "view-right" } else { "right" },
            ));
        }
        Some(GroupAction::RemoveFromView) => {
            fx.invoke(move_selection(companion, "remove"));
        }
        Some(GroupAction::Close) => {
            companion.menu.confirming = true;
            companion.menu.focused = 0;
            companion.menu_tab_id = Some(target);
            fx.capture = None;
        }
        Some(GroupAction::ClearSelection) => companion.multi_selection.clear(),
        None => {}
    }
}

/// Activate item `index` of the open menu.
pub fn activate(companion: &mut CompanionState, index: usize, fx: &mut Effects) {
    let Some(target) = companion.menu_tab_id.take() else {
        return;
    };
    fx.release_capture();
    if !companion.menu.group.is_empty() {
        activate_group(companion, fx, index, target);
        return;
    }
    if companion.menu.workspace {
        if companion.workspace_id != Some(target) {
            return;
        }
        if companion.menu.confirming {
            if index == 1 {
                fx.invoke(command_invocation::<
                    super::workspaces_commands::client::KillWorkspaceEndpoint,
                >(
                    &super::workspaces_commands::client::KillWorkspaceRequest {
                        selector: super::workspaces_state::WorkspaceSelector {
                            id: Some(target),
                            name: None,
                        },
                    },
                ));
            }
        } else if index == 0 {
            super::workspace_rename::start_editor(companion, target);
            fx.capture_keyboard();
        } else {
            companion.menu_tab_id = Some(target);
            companion.menu.confirming = true;
            companion.menu.focused = 0;
            fx.capture_keyboard();
        }
        return;
    }
    if companion.menu.confirming {
        // "Cancel" is first so a hurried Enter never terminates anything.
        if index == 1 {
            fx.invoke(
                command_invocation::<tabs_commands::client::KillTabEndpoint>(
                    &tabs_commands::client::KillTabRequest {
                        target: target.to_string(),
                        force_local: false,
                    },
                )
                .map(|invocation| reporting_outcome(invocation, "close")),
            );
        }
        return;
    }
    let invocation = match tab_actions(companion, Some(target)).get(index).copied() {
        Some(TabAction::Switch) => command_invocation::<tabs_commands::client::SwitchTabEndpoint>(
            &tabs_commands::client::SwitchTabRequest {
                target: target.to_string(),
            },
        ),
        Some(action @ (TabAction::RenameForEveryone | TabAction::RenameForMe)) => {
            let personal = action == TabAction::RenameForMe;
            if super::start_tab_editor(companion, target, personal) {
                fx.capture_keyboard();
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
            companion.menu.focused = 0;
            fx.capture_keyboard();
            None
        }
        None => None,
    };
    fx.invoke(invocation);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::surface_ops;
    use crate::{OWNER, Placement, Settings, tabs_list};
    use bmux_plugin::surface::{PluginSurface, PluginSurfaceRegistry, PluginSurfaceTarget};
    use bmux_plugin::{AttachInputEvent, AttachInputResult, RenderOp};
    use bmux_plugin_ui::{Capture, PluginUi, UiRuntime, ViewCx};
    use bmux_presentation_scene::scene::{OverlayPlacement, Side};

    const TAB: Uuid = Uuid::from_u128(7);

    fn companion() -> CompanionState {
        let mut companion = CompanionState::new(Settings::default());
        companion.local_presentation.viewport_cols = 80;
        companion.local_presentation.viewport_rows = 24;
        companion.replace_tabs(tabs_list::TabListSnapshot {
            revision: 1,
            tabs: vec![tabs_list::TabListEntry {
                id: TAB,
                name: "test".to_string(),
                active: true,
                workspace: "default".to_string(),
                workspace_id: Uuid::nil(),
            }],
        });
        companion
    }

    const CX: ViewCx = ViewCx {
        width: 80,
        height: 1,
    };

    fn effects() -> Effects {
        Effects {
            cx: CX,
            ..Effects::default()
        }
    }

    fn open(companion: &mut CompanionState) -> Effects {
        let mut fx = effects();
        super::open(companion, TAB, false, &mut fx);
        fx
    }

    fn key(companion: &mut CompanionState, key: &str) -> Effects {
        let mut fx = effects();
        super::key(
            companion,
            key,
            bmux_plugin::AttachInputModifiers::default(),
            &mut fx,
        );
        fx
    }

    fn activate(companion: &mut CompanionState, index: usize) -> Effects {
        let mut fx = effects();
        super::activate(companion, index, &mut fx);
        fx
    }

    /// Run `msg` through the bar as its runtime would.
    fn send(companion: &mut CompanionState, msg: Msg) -> Effects {
        let mut fx = effects();
        PluginUi::update(companion, msg, &mut fx);
        fx
    }

    fn released(fx: &Effects) -> bool {
        fx.capture == Some(Capture::Release)
    }

    /// The bar mounted at 80 columns, and the registry it publishes into.
    struct Mounted {
        ui: UiRuntime<CompanionState>,
        registry: PluginSurfaceRegistry,
    }

    impl Mounted {
        fn new(companion: CompanionState) -> Self {
            let mut ui = UiRuntime::new(companion, crate::ui_mount());
            let registry = PluginSurfaceRegistry::new(16);
            registry.apply(OWNER, ui.resize(80, 1)).unwrap();
            Self { ui, registry }
        }

        fn input(&mut self, event: &AttachInputEvent) -> AttachInputResult {
            let (result, publication) = self.ui.input(event);
            self.registry.apply(OWNER, publication).unwrap();
            result
        }

        fn surface(&self, local_id: &str) -> Option<PluginSurface> {
            self.registry
                .surface_arcs()
                .into_iter()
                .find(|surface| surface.id.local_id == local_id)
                .map(|surface| surface.as_ref().clone())
        }

        fn surface_ids(&self) -> Vec<String> {
            self.registry
                .surface_arcs()
                .into_iter()
                .filter(|surface| surface.visible)
                .map(|surface| surface.id.local_id.clone())
                .collect()
        }

        fn app(&self) -> &CompanionState {
            self.ui.app()
        }
    }

    fn pointer(phase: &str, button: &str, surface: &str, region: &str) -> AttachInputEvent {
        AttachInputEvent {
            event_kind: "pointer".to_string(),
            phase: phase.to_string(),
            button: Some(button.to_string()),
            target: Some(bmux_plugin::AttachInputTarget {
                surface: surface.to_string(),
                region: region.to_string(),
                revision: 0,
                key: None,
            }),
            col: Some(3),
            row: Some(0),
            ..AttachInputEvent::default()
        }
    }

    fn right_click(region: &str) -> AttachInputEvent {
        pointer("down", "right", "strip", region)
    }

    /// A press or release on menu item `item`, at its first cell.
    fn on_item(phase: &str, item: u16) -> AttachInputEvent {
        AttachInputEvent {
            col: Some(1),
            row: Some(item + 1),
            ..pointer(phase, "left", "menu", &format!("item.{item}"))
        }
    }

    fn key_event(key: &str) -> AttachInputEvent {
        AttachInputEvent {
            event_kind: "key".to_string(),
            phase: "press".to_string(),
            key: Some(key.to_string()),
            ..AttachInputEvent::default()
        }
    }

    #[test]
    fn popup_is_attached_to_its_tab_region_and_placed_by_the_host() {
        let mut companion = companion();
        companion.menu_tab_id = Some(TAB);
        let mounted = Mounted::new(companion.clone());
        let popup = mounted
            .surface("menu")
            .expect("the menu is its own surface");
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
        assert_eq!(surface, crate::SURFACE_ID);
        assert_eq!(region, &format!("tab:{TAB}"));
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
        assert!(Mounted::new(companion).surface("menu").is_none());
    }

    #[test]
    fn opening_retains_tab_focus_and_publishes_popup_then_escape_releases_input() {
        let mut mounted = Mounted::new(companion());
        let before = mounted.surface("strip").unwrap().interactive_regions;
        let opened = mounted.input(&right_click(&format!("tab:{TAB}")));
        assert!(opened.consumed && opened.dirty);
        assert_eq!(opened.capture_keyboard, ["*"]);
        assert!(opened.service_invocation.is_none());
        let mut shown = mounted.surface_ids();
        shown.sort();
        assert_eq!(shown, ["menu", "menu-dismiss", "strip"]);
        assert_eq!(
            mounted.surface("strip").unwrap().interactive_regions,
            before
        );
        assert!(
            surface_ops(&mounted.surface("menu").unwrap())
                .iter()
                .any(|op| matches!(op, RenderOp::TextRun { text, .. } if text.contains("Rename")))
        );
        assert!(mounted.input(&key_event("down")).consumed);
        assert_eq!(mounted.app().menu.focused, 1);
        assert_eq!(
            mounted.surface("strip").unwrap().interactive_regions,
            before
        );
        assert!(mounted.input(&key_event("esc")).release_capture);
        assert_eq!(mounted.surface_ids(), ["strip"]);
        // With the menu closed, other keys are not the bar's.
        assert!(!mounted.input(&key_event("ctrl-a")).consumed);
        assert!(!mounted.input(&key_event("x")).consumed);
    }

    #[test]
    fn actions_use_generated_requests_and_rename_keeps_keyboard_focus() {
        for selection in [0, 1, 2] {
            let mut companion = companion();
            open(&mut companion);
            companion.menu.focused = selection;
            let mut fx = key(&mut companion, "enter");
            if selection == 2 {
                // Close for everyone asks first, defaulting to Cancel.
                assert!(companion.menu.confirming);
                assert!(fx.invocation.is_none());
                assert_eq!(companion.menu.focused, 0);
                fx = activate(&mut companion, 1);
            }
            assert!(companion.menu_tab_id.is_none());
            if selection == 1 {
                assert_eq!(fx.capture, Some(Capture::Keyboard));
                assert!(fx.invocation.is_none());
                assert_eq!(companion.editing_tab_id, Some(TAB));
                assert_eq!(companion.edit_buffer.text(), "test");
            } else {
                assert!(released(&fx));
                let invocation = fx.invocation.unwrap();
                if selection == 0 {
                    let request: tabs_commands::client::SwitchTabRequest =
                        crate::decode_action_payload(&invocation).unwrap();
                    assert_eq!(request.target, TAB.to_string());
                } else {
                    let request: tabs_commands::client::KillTabRequest =
                        crate::decode_action_payload(&invocation).unwrap();
                    assert_eq!(request.target, TAB.to_string());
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
        let mut mounted = Mounted::new(companion());
        mounted.input(&right_click(&format!("tab:{TAB}")));
        let pressed = mounted.input(&on_item("down", 0));
        assert!(pressed.consumed && pressed.service_invocation.is_none());
        let released = mounted.input(&on_item("up", 0));
        assert!(released.release_capture && released.service_invocation.is_some());
        mounted.input(&right_click(&format!("tab:{TAB}")));
        let dismissed = mounted.input(&pointer("down", "left", "menu-dismiss", "dismiss"));
        assert!(dismissed.release_capture && dismissed.service_invocation.is_none());
        assert!(mounted.app().menu_tab_id.is_none());
        assert_eq!(mounted.surface_ids(), ["strip"]);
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
            let mut fx = effects();
            super::key(
                &mut companion,
                key,
                bmux_plugin::AttachInputModifiers {
                    shift,
                    ..bmux_plugin::AttachInputModifiers::default()
                },
                &mut fx,
            );
            assert!(!fx.pass_through);
            assert_eq!(companion.menu.focused, expected, "{key}");
        }
    }

    #[test]
    fn release_over_another_item_does_not_activate() {
        let mut mounted = Mounted::new(companion());
        mounted.input(&right_click(&format!("tab:{TAB}")));
        mounted.input(&on_item("down", 0));
        let result = mounted.input(&on_item("up", 2));
        assert!(result.service_invocation.is_none());
        assert!(mounted.app().menu_tab_id.is_some());
    }

    #[test]
    fn focus_loss_removes_menu_and_republishes_without_an_editor() {
        let mut mounted = Mounted::new(companion());
        mounted.input(&right_click(&format!("tab:{TAB}")));
        let publication = mounted.ui.focus_lost();
        mounted.registry.apply(OWNER, publication).unwrap();
        assert!(mounted.app().menu_tab_id.is_none());
        assert!(
            mounted
                .registry
                .surface_arcs()
                .iter()
                .all(|surface| !surface.modal)
        );
    }

    #[test]
    fn ctrl_click_toggles_without_switching_and_group_move_captures_ids() {
        let mut mounted = Mounted::new(companion());
        let mut click = pointer("down", "left", "strip", &format!("tab:{TAB}"));
        click.modifiers.control = true;
        let result = mounted.input(&click);
        assert!(result.consumed && result.preserve_focus);
        assert!(result.service_invocation.is_none());
        assert!(mounted.app().multi_selection.contains(&TAB));
        assert!(mounted.app().pointer_source.is_none());
        let mut companion = mounted.ui.into_app();
        companion
            .workspace_choices
            .push(crate::workspaces_state::WorkspaceSummary {
                id: Uuid::from_u128(99),
                name: "destination".into(),
                tab_ids: Vec::new(),
                active: false,
            });
        open(&mut companion);
        assert_eq!(companion.menu.group, vec![TAB]);
        let fx = activate(&mut companion, 0);
        assert_eq!(
            fx.invocation.as_ref().unwrap().endpoint.operation,
            "list-destinations"
        );
        companion.multi_selection.clear();
        let fx = activate(&mut companion, 2);
        let request: MoveSelectionRequest =
            crate::decode_action_payload(&fx.invocation.unwrap()).unwrap();
        assert_eq!(request.tabs, vec![TAB]);
        assert_eq!(request.workspace, Uuid::from_u128(99));
    }

    #[test]
    fn escape_clears_selection_without_sending_an_action() {
        let mut companion = companion();
        companion.multi_selection.insert(TAB);
        let mut mounted = Mounted::new(companion);
        let shortcut = AttachInputEvent {
            event_kind: "shortcut".to_string(),
            ..key_event("esc")
        };
        let result = mounted.input(&shortcut);
        assert!(result.consumed && result.dirty);
        assert!(result.service_invocation.is_none());
        assert!(mounted.app().multi_selection.is_empty());
        assert!(!mounted.input(&shortcut).consumed);
    }

    #[test]
    fn group_close_defaults_to_cancel_and_new_destination_is_explicit() {
        let mut companion = companion();
        open(&mut companion);
        companion.menu.group = vec![TAB];
        activate(&mut companion, 3);
        assert!(companion.menu.confirming);
        assert_eq!(companion.menu.focused, 0);
        assert!(activate(&mut companion, 0).invocation.is_none());
        open(&mut companion);
        companion.menu.group = vec![TAB];
        companion.menu.destinations = Some(Vec::new());
        assert_eq!(items(&companion).len(), 2);
        let request: MoveSelectionRequest =
            crate::decode_action_payload(&activate(&mut companion, 1).invocation.unwrap()).unwrap();
        assert_eq!(request.action, "new");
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
        assert_eq!(
            items(&companion),
            [
                "Switch",
                "Rename for everyone…",
                "Rename for me…",
                "Remove from view",
                "Close for everyone…"
            ]
        );
        let invocation = activate(&mut companion, 3).invocation.unwrap();
        assert_eq!(
            invocation.endpoint.interface_id,
            crate::tabs_personal_actions::INTERFACE_ID.as_str()
        );
        let request: crate::tabs_personal_actions::client::RemoveTabRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.context_id, TAB);

        // Closing for everyone is destructive: confirm, Cancel first.
        open(&mut companion);
        assert!(activate(&mut companion, 4).invocation.is_none());
        assert!(companion.menu.confirming);
        assert_eq!(items(&companion)[0], "Cancel");
        let request: tabs_commands::client::KillTabRequest =
            crate::decode_action_payload(&activate(&mut companion, 1).invocation.unwrap()).unwrap();
        assert_eq!(request.target, TAB.to_string());

        // The group menu removes from the view and reorders the view.
        let group = |companion: &mut CompanionState, index| {
            open(companion);
            companion.menu.group = vec![TAB];
            activate(companion, index).invocation.map(|invocation| {
                crate::decode_action_payload::<MoveSelectionRequest>(&invocation)
                    .unwrap()
                    .action
            })
        };
        open(&mut companion);
        companion.menu.group = vec![TAB];
        assert_eq!(items(&companion)[3], "Remove selected from view");
        assert_eq!(group(&mut companion, 1).as_deref(), Some("view-left"));
        assert_eq!(group(&mut companion, 2).as_deref(), Some("view-right"));
        assert_eq!(group(&mut companion, 3).as_deref(), Some("remove"));
        assert_eq!(group(&mut companion, 4), None, "close asks first");
        assert!(companion.menu.confirming);

        // Without a personal view there is nothing to remove from.
        let mut shared = self::companion();
        open(&mut shared);
        assert!(!items(&shared).iter().any(|item| item.contains("view")));
        assert_eq!(group(&mut shared, 1).as_deref(), Some("left"));
    }

    #[test]
    fn renaming_for_me_sets_a_label_apart_from_renaming_for_everyone() {
        let mut companion = with_personal_view(companion());
        // The shared name is what a rename for everyone edits.
        companion.catalog.tabs[0].name = "shared".into();
        let enter = |companion: &mut CompanionState| {
            send(
                companion,
                Msg::Key {
                    key: "enter".into(),
                    modifiers: bmux_plugin::AttachInputModifiers::default(),
                    shortcut: false,
                },
            )
        };

        // "Rename for everyone…" edits the shared name and renames the tab.
        open(&mut companion);
        activate(&mut companion, 1);
        assert_eq!(companion.edit_buffer.text(), "shared");
        assert!(!companion.editing_label);
        crate::cancel_rename(&mut companion);

        // "Rename for me…" edits the shown name and sets this view's label.
        open(&mut companion);
        activate(&mut companion, 2);
        assert!(companion.editing_label);
        assert_eq!(companion.editing_tab_id, Some(TAB));
        // The editor starts from the shown name.
        let invocation = enter(&mut companion).invocation.unwrap();
        assert_eq!(
            invocation.endpoint.interface_id,
            crate::tabs_personal_labels::INTERFACE_ID.as_str()
        );
        let request: crate::tabs_personal_labels::client::SetLabelRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.context_id, TAB);
        assert_eq!(request.label.as_deref(), Some("test"));
        assert!(!companion.editing_label && companion.editing_tab_id.is_none());

        // An emptied label clears it (an emptied shared name is refused).
        open(&mut companion);
        activate(&mut companion, 2);
        companion.edit_buffer = bmux_text_edit::TextEditBuffer::from_text(String::new()).into();
        let request: crate::tabs_personal_labels::client::SetLabelRequest =
            crate::decode_action_payload(&enter(&mut companion).invocation.unwrap()).unwrap();
        assert_eq!(request.label, None);

        // With a label, the menu offers to clear it.
        let mut labelled = companion.personal.clone().unwrap();
        labelled.workspaces[0].members[0].label = Some("m".into());
        companion.replace_personal(labelled);
        open(&mut companion);
        assert_eq!(items(&companion)[3], "Clear my label");
        let request: crate::tabs_personal_labels::client::SetLabelRequest =
            crate::decode_action_payload(&activate(&mut companion, 3).invocation.unwrap()).unwrap();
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
        let mut mounted = Mounted::new(companion);
        for (clicked, expected) in [
            (5, vec![3, 4, 5, 6]),
            (1, vec![1, 2, 3, 4, 5, 6]),
            (3, vec![1, 2, 3, 4, 5, 6]),
        ] {
            let mut click = pointer(
                "down",
                "left",
                "strip",
                &format!("tab:{}", Uuid::from_u128(clicked)),
            );
            click.modifiers.alt = true;
            let result = mounted.input(&click);
            assert!(result.consumed && result.preserve_focus);
            assert!(result.service_invocation.is_none());
            let state = mounted.app();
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
        let open_workspace = |companion: &mut CompanionState| {
            let mut fx = effects();
            super::open(companion, id, true, &mut fx);
            assert_eq!(fx.capture, Some(Capture::Keyboard));
        };
        open_workspace(&mut companion);
        assert_eq!(items(&companion).len(), 2);
        activate(&mut companion, 0);
        assert_eq!(companion.editing_workspace_id, Some(id));
        assert!(companion.menu_tab_id.is_none());
        // Escape leaves the editor; the label takes a menu again.
        crate::cancel_rename(&mut companion);
        open_workspace(&mut companion);
        assert!(activate(&mut companion, 1).invocation.is_none());
        assert!(companion.menu.confirming);
        assert_eq!(companion.menu.focused, 0);
        assert!(activate(&mut companion, 0).invocation.is_none());
        assert!(companion.menu_tab_id.is_none());
        open_workspace(&mut companion);
        activate(&mut companion, 1);
        let invocation = activate(&mut companion, 1).invocation.unwrap();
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
        let mut fx = effects();
        super::open(&mut companion, id, true, &mut fx);
        companion.workspace_id = Some(Uuid::from_u128(99));
        assert!(activate(&mut companion, 1).invocation.is_none());
        assert!(companion.menu_tab_id.is_none());
    }

    #[test]
    fn menus_fit_the_terminal_and_a_missing_viewport_never_captures() {
        for placement in [Placement::Top, Placement::Bottom] {
            for (cols, rows) in [(80, 24), (4, 2), (1, 1)] {
                let mut companion = companion();
                companion.settings.placement = placement;
                companion.local_presentation.viewport_cols = cols;
                companion.local_presentation.viewport_rows = rows;
                let mut mounted = Mounted::new(companion);
                let opened = mounted.input(&right_click(&format!("tab:{TAB}")));
                if let Some(menu) = mounted.surface("menu") {
                    // The host keeps the popup on screen; its size never exceeds it.
                    let PluginSurfaceTarget::Overlay(OverlayPlacement::Attached { size, .. }) =
                        menu.target
                    else {
                        panic!("attached");
                    };
                    assert!(size.width.resolve(cols) <= cols && size.height.resolve(rows) <= rows);
                } else {
                    // Extremely narrow strips have no tab to anchor to.
                    assert!(!opened.consumed);
                    assert!(mounted.app().menu_tab_id.is_none());
                }
            }
        }
        let mut companion = companion();
        companion.local_presentation.viewport_rows = 0;
        assert!(open(&mut companion).pass_through);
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
        assert!(key(&mut first, "x").skip_render);
    }
}
