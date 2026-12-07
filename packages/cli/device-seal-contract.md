# Device-seal broker compatibility contract

BMUX relays opaque bytes; the attached client owns the vault operation. The
`bmux_cli/device-seal` default feature uses the existing `sshenv_vault`
implementation, not a replacement backend. Without it, a direct invocation must
fail before reading stdin or connecting; inbound broker IPC must be rejected,
not queued. A client-scoped pane launch must not clear the broker command and
proceed: sshenv interprets an empty command as permission to use its local
backend. Exact-environment launches keep their explicitly supplied environment.

Reference: sshenv `3d38a1e49c6968ebc78e579787f53c6cc04e1c18`,
`packages/vault/src/device.rs` and `packages/vault/models/src/lib.rs`. One JSON
object per invocation, UTF-8, no framing or trailing newline added by BMUX. The
server correlates replies with request and client IDs. The executor bypasses the
broker environment to avoid recursion. Never record payloads in diagnostics.

## Golden success examples (synthetic, not executable against a real keychain)

| Operation        | stdin                                                                                                                                                                                 | stdout (ok=true, no error)                                                          |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| store            | `{"operation":"store","backend":"macos-keychain","service":"sshenv device seal","account":"default","secret_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}` | `{}`                                                                                |
| load after store | `{"operation":"load","backend":"macos-keychain","service":"sshenv device seal","account":"default"}`                                                                                  | `{"secret_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}` |

The other permitted backend/service pairs at this broker boundary are
`macos-keychain-device-only` / `sshenv device seal device-only noninteractive
v1` and `macos-keychain-device-only-any-application` / `sshenv device seal
transparent device-only any-application v3`. Do not turn service or account into
arbitrary keychain selectors. Absent response fields are omitted, not serialized
as null. `src/runtime/attach/device_seal.rs` freezes byte-level rejection
vectors that stop before any credential access.

## Review gate

These examples cover the broker boundary, not vault-format, cryptographic,
keychain ACL or migration parity. Before replacing the upstream implementation,
run success vectors on isolated disposable storage, exercise mixed client/server
builds and cancellation/timeout/wrong-responder paths, and obtain compatibility
and security review. No production credential operations are required for the
rejection tests.
