#[cfg(not(feature = "device-seal"))]
pub(super) fn handle_device_seal_broker_request(
    _payload: &[u8],
) -> (bool, Vec<u8>, Option<String>) {
    // Older servers may forward requests: use the existing sshenv error envelope.
    (
        false,
        br#"{"error":"device-seal broker is disabled"}"#.to_vec(),
        Some("device-seal broker is disabled".into()),
    )
}

#[cfg(feature = "device-seal")]
pub(super) fn handle_device_seal_broker_request(payload: &[u8]) -> (bool, Vec<u8>, Option<String>) {
    let result = sshenv_vault::device::execute_device_seal_broker_payload(payload);
    (result.ok, result.response_payload, result.error)
}

#[cfg(test)]
mod tests {
    use super::handle_device_seal_broker_request;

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
                handle_device_seal_broker_request(request.as_bytes()),
                (
                    false,
                    format!(r#"{{"error":"{error}"}}"#).into_bytes(),
                    Some(error.into())
                )
            );
        }
    }
}
