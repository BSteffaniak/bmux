use super::{CompanionState, Uuid, command_invocation, workspaces_commands, workspaces_state};

pub fn invocation(id: Uuid, name: String) -> Option<super::AttachInputServiceInvocation> {
    command_invocation::<workspaces_commands::client::RenameWorkspaceEndpoint>(
        &workspaces_commands::client::RenameWorkspaceRequest {
            selector: workspaces_state::WorkspaceSelector {
                id: Some(id),
                name: None,
            },
            name,
        },
    )
}

pub fn start_editor(companion: &mut CompanionState, id: Uuid) {
    companion.editing_tab_id = None;
    companion.menu_tab_id = None;
    companion.pointer_source = None;
    companion.pointer_moved = false;
    companion.drag_target = None;
    companion.editing_workspace_id = Some(id);
    companion.edit_buffer = bmux_text_edit::TextEditBuffer::from_text(
        companion.workspace_label.clone().unwrap_or_default(),
    )
    .into();
    companion.edit_buffer.select_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Msg;
    use bmux_plugin::{AttachPointerButton, AttachPointerPhase};
    use bmux_plugin_ui::{Effects, PluginUi, Pointer};

    /// A left press on the workspace label, the `clicks`-th in a run (the
    /// host counts them).
    fn press(companion: &mut CompanionState, id: Uuid, clicks: u8) {
        let pointer = Pointer {
            phase: AttachPointerPhase::Down,
            button: Some(AttachPointerButton::Left),
            x: 2,
            y: 0,
            col: 2,
            row: 0,
            screen_x: 2,
            screen_y: 0,
            clicks,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
        };
        PluginUi::update(
            companion,
            Msg::Workspace(id, pointer),
            &mut Effects::default(),
        );
    }

    #[test]
    fn double_click_selects_full_name_and_pins_identity() {
        let mut companion = CompanionState::new(super::super::Settings::default());
        companion.workspace_label = Some("a long workspace 界 name".to_string());
        let id = Uuid::from_u128(12);
        companion.workspace_id = Some(id);
        press(&mut companion, id, 1);
        assert!(companion.editing_workspace_id.is_none());
        press(&mut companion, id, 2);
        assert_eq!(companion.editing_workspace_id, Some(id));
        assert_eq!(companion.edit_buffer.text(), "a long workspace 界 name");
        assert!(companion.edit_buffer.selection().is_some());
        let invocation = invocation(id, "renamed".to_string()).unwrap();
        let request: workspaces_commands::client::RenameWorkspaceRequest =
            crate::decode_action_payload(&invocation).unwrap();
        assert_eq!(request.selector.id, Some(id));
        assert_eq!(request.name, "renamed");
    }

    #[test]
    fn single_clicks_and_other_workspaces_do_not_edit() {
        let mut companion = CompanionState::new(super::super::Settings::default());
        companion.workspace_id = Some(Uuid::nil());
        press(&mut companion, Uuid::nil(), 1);
        press(&mut companion, Uuid::nil(), 1);
        // A label that is no longer this attachment's workspace is not renamed.
        press(&mut companion, Uuid::from_u128(1), 2);
        assert!(companion.editing_workspace_id.is_none());
    }
}
