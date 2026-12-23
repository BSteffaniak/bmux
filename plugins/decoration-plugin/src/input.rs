//! The plugin's side of its input hooks: attach events it receives and the
//! results it answers with. The attach side is the renderer's codec.

use bmux_decoration_plugin_api::decoration_input_hooks as wire;

fn rect_from_wire(value: &wire::InputRect) -> bmux_plugin::ExtensionRect {
    bmux_plugin::ExtensionRect {
        x: value.x,
        y: value.y,
        w: value.w,
        h: value.h,
    }
}

fn modifiers_from_wire(value: &wire::InputModifiers) -> bmux_plugin::AttachInputModifiers {
    bmux_plugin::AttachInputModifiers {
        shift: value.shift,
        alt: value.alt,
        control: value.control,
        super_key: value.super_key,
        hyper: value.hyper,
        meta: value.meta,
    }
}

fn modes_from_wire(value: &wire::InputPaneModes) -> bmux_plugin::AttachInputPaneModes {
    use bmux_plugin::AttachInputMouseTracking as Tracking;
    bmux_plugin::AttachInputPaneModes {
        mouse: bmux_plugin::AttachInputMouseModes {
            tracking: match value.mouse_tracking.as_str() {
                "press" => Tracking::Press,
                "press-release" => Tracking::PressRelease,
                "button-motion" => Tracking::ButtonMotion,
                "any-motion" => Tracking::AnyMotion,
                _ => Tracking::None,
            },
            sgr: value.mouse_sgr,
        },
        keys: bmux_plugin::AttachInputKeyModes {
            application_cursor: value.application_cursor,
            application_keypad: value.application_keypad,
            bracketed_paste: value.bracketed_paste,
        },
        alternate_screen: value.alternate_screen,
    }
}

fn pane_from_wire(value: &wire::InputPaneContext) -> bmux_plugin::AttachInputPaneContext {
    bmux_plugin::AttachInputPaneContext {
        pane_id: value.pane_id,
        surface_id: value.surface_id,
        rect: rect_from_wire(&value.rect),
        content_rect: rect_from_wire(&value.content_rect),
        focused: value.focused,
        modes: modes_from_wire(&value.modes),
    }
}

pub(super) fn event_from_wire(value: wire::InputEvent) -> bmux_plugin::AttachInputEvent {
    bmux_plugin::AttachInputEvent {
        click_count: 0,
        target: None,
        hook_id: value.hook_id,
        event_kind: value.event_kind,
        phase: value.phase,
        button: value.button,
        key: value.key,
        col: value.col,
        row: value.row,
        wheel_delta: value.wheel_delta,
        modifiers: modifiers_from_wire(&value.modifiers),
        focused_pane: value.focused_pane.as_ref().map(pane_from_wire),
        hovered_pane: value.hovered_pane.as_ref().map(pane_from_wire),
        screen_col: None,
        screen_row: None,
        allocation: None,
    }
}

fn endpoint_to_wire(value: bmux_plugin::AttachInputEndpoint) -> wire::InputEndpoint {
    wire::InputEndpoint {
        capability: value.capability,
        interface_id: value.interface_id,
        operation: value.operation,
    }
}

fn invocation_to_wire(
    value: bmux_plugin::AttachInputServiceInvocation,
) -> wire::InputServiceInvocation {
    wire::InputServiceInvocation {
        endpoint: endpoint_to_wire(value.endpoint),
        response_endpoint: value
            .response_endpoint
            .map(|endpoint| endpoint_to_wire(*endpoint)),
        payload: value.payload,
    }
}

pub(super) fn result_to_wire(value: bmux_plugin::AttachInputResult) -> wire::InputResult {
    wire::InputResult {
        consumed: value.consumed,
        preserve_focus: value.preserve_focus,
        capture_pointer: value.capture_pointer,
        capture_keyboard: value.capture_keyboard,
        release_capture: value.release_capture,
        preserve_capture_across_revisions: value.preserve_capture_across_revisions,
        dirty: value.dirty,
        status_message: value.status_message,
        service_invocation: value.service_invocation.map(invocation_to_wire),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_decoration_plugin_api::decoration_input_hooks::client;
    use bmux_decoration_plugin_renderer::input_codec;
    use bmux_plugin::{AttachInputEvent, AttachInputResult};
    use bmux_plugin_sdk::PluginContract;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn event() -> AttachInputEvent {
        AttachInputEvent {
            click_count: 0,
            target: None,
            hook_id: "test".into(),
            event_kind: "pointer".into(),
            phase: "wheel".into(),
            button: None,
            key: None,
            col: Some(7),
            row: Some(9),
            wheel_delta: -3,
            modifiers: bmux_plugin::AttachInputModifiers::default(),
            focused_pane: Some(bmux_plugin::AttachInputPaneContext {
                pane_id: switchy_uuid::Uuid::nil(),
                surface_id: switchy_uuid::Uuid::from_u128(1),
                rect: bmux_plugin::ExtensionRect::new(1, 2, 30, 40),
                content_rect: bmux_plugin::ExtensionRect::new(2, 3, 28, 38),
                focused: true,
                modes: bmux_plugin::AttachInputPaneModes {
                    mouse: bmux_plugin::AttachInputMouseModes {
                        tracking: bmux_plugin::AttachInputMouseTracking::ButtonMotion,
                        sgr: true,
                    },
                    keys: bmux_plugin::AttachInputKeyModes {
                        application_cursor: true,
                        application_keypad: false,
                        bracketed_paste: true,
                    },
                    alternate_screen: true,
                },
            }),
            hovered_pane: None,
            screen_col: None,
            screen_row: None,
            allocation: None,
        }
    }

    #[test]
    fn generated_input_contract_interoperates_after_provider_acceptance() {
        let codec = input_codec();
        let event = event();
        let framed = codec.encode_event(&event).unwrap();
        let interface = codec.endpoint().interface_id;
        assert_eq!(interface, "decoration-input-hooks/v3");
        let contract = bmux_decoration_plugin_api::Contract::service_contract_for(&interface)
            .expect("owning provider declares input interface");
        let payload =
            bmux_plugin_sdk::service_contract::decode_for(&interface, contract, &framed).unwrap();
        let request: client::HandleInputRequest =
            bmux_plugin_sdk::decode_service_message(payload).unwrap();
        assert_eq!(event_from_wire(request.event), event);
        let result = AttachInputResult {
            consumed: true,
            capture_pointer: true,
            preserve_focus: true,
            dirty: true,
            ..Default::default()
        };
        let response =
            bmux_plugin_sdk::encode_service_message(&result_to_wire(result.clone())).unwrap();
        assert!(codec.decode_result(&response).is_err());
        let response = bmux_plugin_sdk::service_contract::encode_response(&response);
        assert_eq!(codec.decode_result(&response).unwrap(), result);
    }

    #[test]
    fn unsupported_and_mismatched_contracts_cannot_reach_effects() {
        let codec = input_codec();
        let effects = AtomicUsize::new(0);
        let interface = codec.endpoint().interface_id;
        let contract =
            bmux_decoration_plugin_api::Contract::service_contract_for(&interface).unwrap();
        let dispatch = |bytes: &[u8]| -> Result<(), String> {
            let payload =
                bmux_plugin_sdk::service_contract::decode_for(&interface, contract, bytes)
                    .map_err(|error| error.to_string())?;
            let _: client::HandleInputRequest = bmux_plugin_sdk::decode_service_message(payload)
                .map_err(|error| error.to_string())?;
            effects.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let bare = bmux_plugin_sdk::encode_service_message(&event()).unwrap();
        assert!(dispatch(&bare).is_err());
        assert!(dispatch(b"BMUX-BPDL-CHECKED-1\0").is_err());
        let wrong = bmux_plugin_sdk::service_contract::encode(&interface, &[0; 32], &bare).unwrap();
        assert!(dispatch(&wrong).is_err());
        let wrong =
            bmux_plugin_sdk::service_contract::encode("decoration-input-hooks", contract, &bare)
                .unwrap();
        assert!(dispatch(&wrong).is_err());
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        dispatch(&codec.encode_event(&event()).unwrap()).unwrap();
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert!(
            bmux_decoration_plugin_api::Contract::service_contract_for("decoration-input-hooks")
                .is_none()
        );
    }
}
