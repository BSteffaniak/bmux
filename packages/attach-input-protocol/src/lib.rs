//! Typed input contract of attach UI published from outside the attach client.
//!
//! A plugin that publishes its presentation as retained state (see
//! `bmux_plugin::surface::PublishedPresentation`) takes the input on it
//! through the `@provider-scoped` interface [`attach_input`]: it provides the
//! interface under the capability its own BPDL world names and serves it with
//! a generated provider. The attach client invokes `handle-input` at the
//! [`endpoint`] the presentation publishes, with the request [`invocation`]
//! encodes through the generated endpoint.
//!
//! The wire records convert to and from the attach client's input types
//! ([`AttachInputEvent`], [`AttachInputResult`]). The contract is
//! domain-agnostic: pointer, key and allocation input, nothing about what is
//! drawn.
//!
//! The package also declares the attach host's presentation extension point
//! (`extension_points::presentation_v1`): a plugin that contributes to it is
//! kept by each attachment for its lifetime, and takes the attachment's input
//! as that point's operations. [`kept`] is its plugin side.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

bmux_plugin_schema_macros::schema! {
    source: "bpdl/attach-input-protocol.bpdl",
    export: export_schema,
}

pub mod kept;

use attach_input::client::{HandleInputEndpoint, HandleInputRequest};
use attach_input::{
    InputEndpoint, InputEvent, InputModifiers, InputRect, InputResult, InputServiceInvocation,
    InputTarget,
};
use bmux_plugin::{
    AttachInputEndpoint, AttachInputEvent, AttachInputModifiers, AttachInputResult,
    AttachInputServiceInvocation, AttachInputTarget, ExtensionRect,
};
use bmux_plugin_sdk::ScopedServiceEndpoint;

/// The endpoint of the `attach-input` provider guarded by `capability`: what
/// a published presentation names for its input.
#[must_use]
pub fn endpoint(capability: impl Into<String>) -> AttachInputEndpoint {
    AttachInputEndpoint {
        capability: capability.into(),
        interface_id: HandleInputEndpoint::INTERFACE_ID.as_str().to_owned(),
        operation: HandleInputEndpoint::OPERATION.as_str().to_owned(),
    }
}

/// Whether `endpoint` is an `attach-input` provider's `handle-input`.
#[must_use]
pub fn is_endpoint(endpoint: &AttachInputEndpoint) -> bool {
    endpoint.interface_id == HandleInputEndpoint::INTERFACE_ID.as_str()
        && endpoint.operation == HandleInputEndpoint::OPERATION.as_str()
}

/// The invocation of `handle-input` with `event` at `endpoint`, its request
/// encoded through the generated endpoint (a checked frame).
///
/// # Errors
///
/// Returns an error when `endpoint` is not an `attach-input` provider's
/// `handle-input`, or the request does not encode.
pub fn invocation(
    endpoint: &AttachInputEndpoint,
    event: &AttachInputEvent,
) -> Result<AttachInputServiceInvocation, String> {
    if !is_endpoint(endpoint) {
        return Err(format!(
            "'{}:{}' is not '{}:{}'",
            endpoint.interface_id,
            endpoint.operation,
            HandleInputEndpoint::INTERFACE_ID.as_str(),
            HandleInputEndpoint::OPERATION.as_str()
        ));
    }
    let payload =
        bmux_plugin_sdk::encode_scoped_request::<HandleInputEndpoint>(&HandleInputRequest {
            event: event.into(),
        })
        .map_err(|error| error.to_string())?;
    Ok(AttachInputServiceInvocation {
        endpoint: endpoint.clone(),
        response_endpoint: None,
        payload,
    })
}

impl From<ExtensionRect> for InputRect {
    fn from(rect: ExtensionRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
        }
    }
}

impl From<InputRect> for ExtensionRect {
    fn from(rect: InputRect) -> Self {
        Self::new(rect.x, rect.y, rect.w, rect.h)
    }
}

impl From<AttachInputModifiers> for InputModifiers {
    fn from(modifiers: AttachInputModifiers) -> Self {
        Self {
            shift: modifiers.shift,
            alt: modifiers.alt,
            control: modifiers.control,
            super_key: modifiers.super_key,
            hyper: modifiers.hyper,
            meta: modifiers.meta,
        }
    }
}

impl From<InputModifiers> for AttachInputModifiers {
    fn from(modifiers: InputModifiers) -> Self {
        Self {
            shift: modifiers.shift,
            alt: modifiers.alt,
            control: modifiers.control,
            super_key: modifiers.super_key,
            hyper: modifiers.hyper,
            meta: modifiers.meta,
        }
    }
}

impl From<AttachInputTarget> for InputTarget {
    fn from(target: AttachInputTarget) -> Self {
        Self {
            surface: target.surface,
            region: target.region,
            revision: target.revision,
            key: target.key.map(|key| key.0),
        }
    }
}

impl From<InputTarget> for AttachInputTarget {
    fn from(target: InputTarget) -> Self {
        Self {
            surface: target.surface,
            region: target.region,
            revision: target.revision,
            key: target.key.map(bmux_presentation_scene::scene::HitKey),
        }
    }
}

/// The event as the contract carries it: the attach client's own context of
/// what lies around the pointer stays in the attach client, since a published
/// UI addresses only its own regions.
impl From<&AttachInputEvent> for InputEvent {
    fn from(event: &AttachInputEvent) -> Self {
        Self {
            hook_id: event.hook_id.clone(),
            event_kind: event.event_kind.clone(),
            phase: event.phase.clone(),
            button: event.button.clone(),
            key: event.key.clone(),
            col: event.col,
            row: event.row,
            wheel_delta: event.wheel_delta,
            screen_col: event.screen_col,
            screen_row: event.screen_row,
            modifiers: event.modifiers.into(),
            target: event.target.clone().map(Into::into),
            click_count: event.click_count,
            allocation: event.allocation.map(Into::into),
        }
    }
}

impl From<InputEvent> for AttachInputEvent {
    fn from(event: InputEvent) -> Self {
        Self {
            hook_id: event.hook_id,
            event_kind: event.event_kind,
            phase: event.phase,
            button: event.button,
            key: event.key,
            col: event.col,
            row: event.row,
            wheel_delta: event.wheel_delta,
            screen_col: event.screen_col,
            screen_row: event.screen_row,
            modifiers: event.modifiers.into(),
            focused_pane: None,
            hovered_pane: None,
            target: event.target.map(Into::into),
            click_count: event.click_count,
            allocation: event.allocation.map(Into::into),
        }
    }
}

impl From<AttachInputEndpoint> for InputEndpoint {
    fn from(endpoint: AttachInputEndpoint) -> Self {
        Self {
            capability: endpoint.capability,
            interface_id: endpoint.interface_id,
            operation: endpoint.operation,
        }
    }
}

impl From<InputEndpoint> for AttachInputEndpoint {
    fn from(endpoint: InputEndpoint) -> Self {
        Self {
            capability: endpoint.capability,
            interface_id: endpoint.interface_id,
            operation: endpoint.operation,
        }
    }
}

impl From<AttachInputServiceInvocation> for InputServiceInvocation {
    fn from(invocation: AttachInputServiceInvocation) -> Self {
        Self {
            endpoint: invocation.endpoint.into(),
            response_endpoint: invocation
                .response_endpoint
                .map(|endpoint| (*endpoint).into()),
            payload: invocation.payload,
        }
    }
}

impl From<InputServiceInvocation> for AttachInputServiceInvocation {
    fn from(invocation: InputServiceInvocation) -> Self {
        Self {
            endpoint: invocation.endpoint.into(),
            response_endpoint: invocation
                .response_endpoint
                .map(|endpoint| Box::new(endpoint.into())),
            payload: invocation.payload,
        }
    }
}

impl From<AttachInputResult> for InputResult {
    fn from(result: AttachInputResult) -> Self {
        Self {
            consumed: result.consumed,
            preserve_focus: result.preserve_focus,
            capture_pointer: result.capture_pointer,
            capture_keyboard: result.capture_keyboard,
            release_capture: result.release_capture,
            preserve_capture_across_revisions: result.preserve_capture_across_revisions,
            dirty: result.dirty,
            status_message: result.status_message,
            service_invocation: result.service_invocation.map(Into::into),
        }
    }
}

impl From<InputResult> for AttachInputResult {
    fn from(result: InputResult) -> Self {
        Self {
            consumed: result.consumed,
            preserve_focus: result.preserve_focus,
            capture_pointer: result.capture_pointer,
            capture_keyboard: result.capture_keyboard,
            release_capture: result.release_capture,
            preserve_capture_across_revisions: result.preserve_capture_across_revisions,
            dirty: result.dirty,
            status_message: result.status_message,
            service_invocation: result.service_invocation.map(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click() -> AttachInputEvent {
        AttachInputEvent {
            hook_id: "example:panel:button".into(),
            event_kind: "pointer".into(),
            phase: "down".into(),
            button: Some("left".into()),
            col: Some(2),
            row: Some(1),
            screen_col: Some(72),
            screen_row: Some(1),
            modifiers: AttachInputModifiers {
                shift: true,
                ..AttachInputModifiers::default()
            },
            target: Some(AttachInputTarget {
                surface: "panel".into(),
                region: "button".into(),
                revision: 3,
                key: Some(bmux_presentation_scene::scene::HitKey(9)),
            }),
            click_count: 2,
            allocation: Some(ExtensionRect::new(70, 0, 18, 24)),
            ..AttachInputEvent::default()
        }
    }

    #[test]
    fn events_and_results_round_trip_the_wire_records() {
        let event = click();
        assert_eq!(AttachInputEvent::from(InputEvent::from(&event)), event);
        let result = AttachInputResult {
            consumed: true,
            capture_keyboard: vec!["Escape".into()],
            dirty: true,
            status_message: Some("ok".into()),
            service_invocation: Some(AttachInputServiceInvocation {
                endpoint: endpoint("example.input"),
                response_endpoint: Some(Box::new(endpoint("example.other"))),
                payload: vec![1, 2, 3],
            }),
            ..AttachInputResult::default()
        };
        assert_eq!(
            AttachInputResult::from(InputResult::from(result.clone())),
            result
        );
    }

    #[test]
    fn invocations_carry_a_checked_generated_request_to_the_named_provider() {
        let endpoint = endpoint("example.input");
        assert!(is_endpoint(&endpoint));
        let invocation = invocation(&endpoint, &click()).unwrap();
        assert_eq!(invocation.endpoint, endpoint);
        assert!(bmux_plugin_sdk::service_contract::is_checked(
            &invocation.payload
        ));
        let body = bmux_plugin_sdk::service_contract::decode_for(
            attach_input::INTERFACE_ID.as_str(),
            attach_input::SERVICE_CONTRACT,
            &invocation.payload,
        )
        .unwrap();
        let request: HandleInputRequest = bmux_plugin_sdk::decode_service_message(body).unwrap();
        assert_eq!(AttachInputEvent::from(request.event), click());
    }

    #[test]
    fn other_endpoints_are_refused() {
        let mut other = endpoint("example.input");
        other.interface_id = "presentation-input".into();
        assert!(!is_endpoint(&other));
        assert!(invocation(&other, &click()).is_err());
    }
}
