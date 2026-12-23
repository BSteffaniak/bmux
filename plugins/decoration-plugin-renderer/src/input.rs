//! The attach side of the decoration plugin's input hooks: events for the
//! plugin and its results, over the contract its API declares.

use std::sync::Arc;

use bmux_decoration_plugin_api::decoration_input_hooks::{self as wire, client};
use bmux_plugin::render::AttachInputCodec;
use bmux_plugin::{AttachInputEndpoint, AttachInputEvent, AttachInputResult};
use bmux_plugin_sdk::TypedServiceEndpoint;

struct DecorationInputCodec;

/// Checked input codec used by the attach-side decoration renderer.
#[must_use]
pub fn input_codec() -> Arc<dyn AttachInputCodec> {
    Arc::new(DecorationInputCodec)
}

impl AttachInputCodec for DecorationInputCodec {
    fn endpoint(&self) -> AttachInputEndpoint {
        AttachInputEndpoint {
            capability: client::HandleInputEndpoint::CAPABILITY.to_string(),
            interface_id: client::HandleInputEndpoint::INTERFACE_ID.to_string(),
            operation: client::HandleInputEndpoint::OPERATION.to_string(),
        }
    }

    fn encode_event(&self, event: &AttachInputEvent) -> Result<Vec<u8>, String> {
        let payload = bmux_plugin_sdk::encode_service_message(&client::HandleInputRequest {
            event: event_to_wire(event.clone()),
        })
        .map_err(|error| error.to_string())?;
        bmux_plugin_sdk::service_contract::encode(
            client::HandleInputEndpoint::INTERFACE_ID.as_str(),
            client::HandleInputEndpoint::SERVICE_CONTRACT,
            &payload,
        )
        .map_err(|error| error.to_string())
    }

    fn decode_result(&self, payload: &[u8]) -> Result<AttachInputResult, String> {
        let accepted = bmux_plugin_sdk::service_contract::decode_response(payload)
            .map_err(|error| error.to_string())?;
        bmux_plugin_sdk::decode_service_message::<wire::InputResult>(accepted)
            .map(result_from_wire)
            .map_err(|error| error.to_string())
    }
}

fn rect_to_wire(value: bmux_plugin::ExtensionRect) -> wire::InputRect {
    wire::InputRect {
        x: value.x,
        y: value.y,
        w: value.w,
        h: value.h,
    }
}

fn modifiers_to_wire(value: bmux_plugin::AttachInputModifiers) -> wire::InputModifiers {
    wire::InputModifiers {
        shift: value.shift,
        alt: value.alt,
        control: value.control,
        super_key: value.super_key,
        hyper: value.hyper,
        meta: value.meta,
    }
}

fn pane_to_wire(value: &bmux_plugin::AttachInputPaneContext) -> wire::InputPaneContext {
    wire::InputPaneContext {
        pane_id: value.pane_id,
        surface_id: value.surface_id,
        rect: rect_to_wire(value.rect),
        content_rect: rect_to_wire(value.content_rect),
        focused: value.focused,
        modes: modes_to_wire(value.modes),
    }
}

fn modes_to_wire(value: bmux_plugin::AttachInputPaneModes) -> wire::InputPaneModes {
    use bmux_plugin::AttachInputMouseTracking as Tracking;
    wire::InputPaneModes {
        mouse_tracking: match value.mouse.tracking {
            Tracking::None => "none",
            Tracking::Press => "press",
            Tracking::PressRelease => "press-release",
            Tracking::ButtonMotion => "button-motion",
            Tracking::AnyMotion => "any-motion",
        }
        .to_owned(),
        mouse_sgr: value.mouse.sgr,
        application_cursor: value.keys.application_cursor,
        application_keypad: value.keys.application_keypad,
        bracketed_paste: value.keys.bracketed_paste,
        alternate_screen: value.alternate_screen,
    }
}

fn event_to_wire(value: bmux_plugin::AttachInputEvent) -> wire::InputEvent {
    wire::InputEvent {
        hook_id: value.hook_id,
        event_kind: value.event_kind,
        phase: value.phase,
        button: value.button,
        key: value.key,
        col: value.col,
        row: value.row,
        wheel_delta: value.wheel_delta,
        modifiers: modifiers_to_wire(value.modifiers),
        focused_pane: value.focused_pane.as_ref().map(pane_to_wire),
        hovered_pane: value.hovered_pane.as_ref().map(pane_to_wire),
    }
}

fn endpoint_from_wire(value: wire::InputEndpoint) -> bmux_plugin::AttachInputEndpoint {
    bmux_plugin::AttachInputEndpoint {
        capability: value.capability,
        interface_id: value.interface_id,
        operation: value.operation,
    }
}

fn invocation_from_wire(
    value: wire::InputServiceInvocation,
) -> bmux_plugin::AttachInputServiceInvocation {
    bmux_plugin::AttachInputServiceInvocation {
        endpoint: endpoint_from_wire(value.endpoint),
        response_endpoint: value
            .response_endpoint
            .map(|endpoint| Box::new(endpoint_from_wire(endpoint))),
        payload: value.payload,
    }
}

fn result_from_wire(value: wire::InputResult) -> bmux_plugin::AttachInputResult {
    bmux_plugin::AttachInputResult {
        consumed: value.consumed,
        preserve_focus: value.preserve_focus,
        capture_pointer: value.capture_pointer,
        capture_keyboard: value.capture_keyboard,
        release_capture: value.release_capture,
        preserve_capture_across_revisions: value.preserve_capture_across_revisions,
        dirty: value.dirty,
        status_message: value.status_message,
        service_invocation: value.service_invocation.map(invocation_from_wire),
    }
}
