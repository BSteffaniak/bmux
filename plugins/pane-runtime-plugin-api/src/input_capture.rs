//! Owning-PTY capture negotiation for trusted cooperating terminals.
//! This is not cryptographic attestation and does not protect external recorders.

use crate::attach_runtime_commands::InputCaptureAckV1;
use switchy_uuid::Uuid;

/// Public control prefix, never a password prompt or secret payload.
pub const CAPTURE_ACK_PREFIX: &str = "bmux-input-capture-v1:";

/// The environment variable holding a pane execution's marker: a secret
/// each process started in the pane inherits. A request must carry it, so
/// output a pane merely prints cannot capture its input.
pub const SHELL_MARKER_ENV: &str = "BMUX_SHELL_MARKER";

/// Create a versioned, nonce-correlated request for the actual containing pane,
/// carrying the pane's `marker` (the value of [`SHELL_MARKER_ENV`]; without
/// one the pane is not a bmux pane, or not this process's, and no request can
/// succeed). Write and flush it before private focus; do not infer success
/// from writing.
#[must_use]
pub fn request(marker: &str, nonce: Uuid) -> String {
    format!("\x1b]633;bmux-input-capture-v1;{marker};{nonce}\x07")
}

/// Create a v2 producer-barrier request entering (or leaving) private input,
/// carrying the pane's `marker` as [`request`] does. The reply is a bracketed
/// paste `bmux-input-capture-v2:<nonce>:<pane>:<phase>:ok|denied`.
#[must_use]
pub fn barrier_request(marker: &str, nonce: Uuid, entering: bool) -> String {
    let phase = if entering { "enter-v2" } else { "exit-v2" };
    format!("\x1b]633;bmux-input-capture-v1;{marker};{phase}:{nonce}\x07")
}

/// Validate the owning-PTY's bounded public response before private activation.
/// Wrong nonce, unknown fields, unsupported versions and missing suppression fail closed.
#[must_use]
pub fn acknowledgment(text: &str, nonce: Uuid) -> Option<InputCaptureAckV1> {
    if text.len() > 512 {
        return None;
    }
    let json = text.strip_prefix(CAPTURE_ACK_PREFIX)?;
    let object: serde_json::Value = serde_json::from_str(json).ok()?;
    let fields = object.as_object()?;
    if fields.len() != 3
        || !fields.contains_key("nonce")
        || !fields.contains_key("pane_id")
        || !fields.contains_key("recording_suppressed")
    {
        return None;
    }
    let ack: InputCaptureAckV1 = serde_json::from_value(object).ok()?;
    (ack.nonce == nonce && ack.recording_suppressed && !ack.pane_id.is_nil()).then_some(ack)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requests_carry_the_marker_before_the_nonce() {
        let nonce = Uuid::nil();
        assert_eq!(
            request("m", nonce),
            format!("\x1b]633;bmux-input-capture-v1;m;{nonce}\x07")
        );
        assert_eq!(
            barrier_request("m", nonce, true),
            format!("\x1b]633;bmux-input-capture-v1;m;enter-v2:{nonce}\x07")
        );
        assert_eq!(
            barrier_request("m", nonce, false),
            format!("\x1b]633;bmux-input-capture-v1;m;exit-v2:{nonce}\x07")
        );
    }

    #[test]
    fn wrong_nonce_unsupported_and_unsuppressed_acks_fail_closed() {
        let nonce = Uuid::new_v4();
        let ack = InputCaptureAckV1 {
            nonce,
            pane_id: Uuid::new_v4(),
            recording_suppressed: true,
        };
        let text = format!(
            "{CAPTURE_ACK_PREFIX}{}",
            serde_json::to_string(&ack).unwrap()
        );
        assert!(acknowledgment(&text, nonce).is_some());
        assert!(acknowledgment(&text, Uuid::new_v4()).is_none());
        assert!(acknowledgment(&text.replace("true", "false"), nonce).is_none());
        assert!(acknowledgment(&text.replace("v1:", "v2:"), nonce).is_none());
        assert!(
            acknowledgment(&format!("{CAPTURE_ACK_PREFIX}{}", "x".repeat(513)), nonce).is_none()
        );
    }
}
