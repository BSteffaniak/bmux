/// Where a device-seal broker request came from.
///
/// Only a server on this machine (reached without a transport connector) may
/// use this client's Keychain: a remote host could otherwise read the seal key
/// or plant one it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeviceSealBrokerOrigin {
    /// The server shares this machine.
    Local,
    /// The server was reached over a transport connector.
    Remote,
}

impl DeviceSealBrokerOrigin {
    pub(super) const fn for_transport(local_transport: bool) -> Self {
        if local_transport {
            Self::Local
        } else {
            Self::Remote
        }
    }
}

const REMOTE_REFUSAL: &str = "device-seal broker refuses requests from a remote connection";

/// Answers a device-seal broker request from `origin`, refusing remote ones
/// before the payload is looked at.
pub(super) fn handle_device_seal_broker_request(
    origin: DeviceSealBrokerOrigin,
    payload: &[u8],
) -> (bool, Vec<u8>, Option<String>) {
    match origin {
        DeviceSealBrokerOrigin::Local => execute_local_request(payload),
        // Same sshenv error envelope as other refusals.
        DeviceSealBrokerOrigin::Remote => (
            false,
            format!(r#"{{"error":"{REMOTE_REFUSAL}"}}"#).into_bytes(),
            Some(REMOTE_REFUSAL.into()),
        ),
    }
}

#[cfg(not(feature = "device-seal"))]
fn execute_local_request(_payload: &[u8]) -> (bool, Vec<u8>, Option<String>) {
    // Older servers may forward requests: use the existing sshenv error envelope.
    (
        false,
        br#"{"error":"device-seal broker is disabled"}"#.to_vec(),
        Some("device-seal broker is disabled".into()),
    )
}

#[cfg(feature = "device-seal")]
fn execute_local_request(payload: &[u8]) -> (bool, Vec<u8>, Option<String>) {
    let result = sshenv_vault::device::execute_device_seal_broker_payload(payload);
    (result.ok, result.response_payload, result.error)
}

#[cfg(test)]
mod tests {
    use super::{DeviceSealBrokerOrigin, handle_device_seal_broker_request};

    // Pinned sshenv 3d38a1e. Never send valid operations to a real keychain.
    #[test]
    fn device_seal_rejection_vectors() {
        for (request, mac_error) in [
            ("{", "device-seal broker request was not valid sshenv JSON"),
            (
                r#"{"operation":"load","backend":"macos-keychain","service":"sshenv device seal","account":"invalid"}"#,
                "unsupported device-seal broker account",
            ),
            (
                r#"{"operation":"load","backend":"macos-keychain","service":"invalid","account":"default"}"#,
                "unsupported device-seal broker target",
            ),
            (
                r#"{"operation":"store","backend":"macos-keychain","service":"sshenv device seal","account":"default"}"#,
                "store request is missing secret_hex",
            ),
            (
                r#"{"operation":"store","backend":"macos-keychain","service":"sshenv device seal","account":"default","secret_hex":"xx"}"#,
                "macOS Keychain device seal secret is not valid hex",
            ),
            (
                r#"{"operation":"store","backend":"macos-keychain","service":"sshenv device seal","account":"default","secret_hex":"00"}"#,
                "macOS Keychain device seal secret is 1 bytes, expected 32",
            ),
        ] {
            let error = if !cfg!(feature = "device-seal") {
                "device-seal broker is disabled"
            } else if cfg!(target_os = "macos") {
                mac_error
            } else {
                "macOS Keychain device seal broker is only supported on macOS"
            };
            assert_eq!(
                handle_device_seal_broker_request(
                    DeviceSealBrokerOrigin::Local,
                    request.as_bytes()
                ),
                (
                    false,
                    format!(r#"{{"error":"{error}"}}"#).into_bytes(),
                    Some(error.into())
                )
            );
        }
    }

    #[test]
    fn remote_hosts_cannot_reach_the_keychain() {
        // Valid-looking load and store requests: a remote origin is refused
        // before the payload is parsed, so no Keychain call is ever made.
        for request in [
            r#"{"operation":"load","backend":"macos-keychain","service":"sshenv device seal","account":"default"}"#,
            r#"{"operation":"store","backend":"macos-keychain","service":"sshenv device seal","account":"default","secret_hex":"0000000000000000000000000000000000000000000000000000000000000000"}"#,
        ] {
            let (ok, payload, error) = handle_device_seal_broker_request(
                DeviceSealBrokerOrigin::Remote,
                request.as_bytes(),
            );
            assert!(!ok);
            assert_eq!(
                payload,
                br#"{"error":"device-seal broker refuses requests from a remote connection"}"#
            );
            assert!(error.is_some_and(|error| error.contains("remote connection")));
        }
    }
}
