#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

/// Plugin declaration generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::plugin_manifest! {
        package: {
            schema: ::bmux_clipboard_plugin_api::export_schema,
            crate_path: ::bmux_clipboard_plugin_api,
        },
    }
}

use std::path::Path;

use bmux_clipboard::{ClipboardError, ClipboardPayload as OsClipboardPayload};
use bmux_clipboard_plugin_api::clipboard_location::Location;
use bmux_clipboard_plugin_api::clipboard_types::{ClipboardPayload, Materialized, MaterializedV1};
use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::prelude::*;
use declaration::provides::{
    clipboard_location, clipboard_read, clipboard_remote_sync_v1, clipboard_remote_sync_v2,
    clipboard_write,
};
use switchy_thread::sync::{Mutex, PoisonError};

/// The clipboard provider. Its bodies are short synchronous clipboard and
/// file steps, run inline as the hand-routed bodies they replace were.
#[derive(Default)]
pub struct ClipboardPlugin {
    /// The activation's state directory, where image payloads are
    /// materialized.
    state_dir: Mutex<Option<String>>,
}

impl Plugin for ClipboardPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn clipboard_write::v1::ClipboardWrite>()
            .provide::<dyn clipboard_read::v1::ClipboardRead>()
            .provide::<dyn clipboard_location::v1::ClipboardLocation>()
            .provide::<dyn clipboard_remote_sync_v1::v1::ClipboardRemoteSync>()
            .provide::<dyn clipboard_remote_sync_v2::v2::ClipboardRemoteSync>();
    }

    fn activate(
        &self,
        cx: &mut Activation,
    ) -> impl std::future::Future<Output = author::Result<()>> + Send {
        *self
            .state_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some(cx.native().connection.state_dir.clone());
        std::future::ready(Ok(()))
    }
}

impl ClipboardPlugin {
    /// Refuse a cancelled invocation before any clipboard effect, and enter
    /// the operation's tracing span.
    fn begin(cx: &Call, interface_id: &str, operation: &str) -> author::Result<switchy_log::Span> {
        if cx
            .cancellation()
            .is_some_and(bmux_plugin_sdk::ServiceCancellation::is_cancelled)
        {
            return Err(PluginCommandError::unavailable(
                "clipboard invocation cancelled",
            ));
        }
        Ok(switchy_log::debug_span!(
            "clipboard_plugin_service",
            bmux.component = "clipboard.remote_sync",
            bmux.operation = %operation,
            interface_id = %interface_id,
        ))
    }

    fn state_dir(&self) -> author::Result<String> {
        self.state_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| PluginCommandError::unavailable("clipboard plugin is not active"))
    }

    fn materialize(&self, payload: &PayloadV2) -> author::Result<Materialized> {
        materialize_payload(payload, &self.state_dir()?).map_err(PluginCommandError::failed)
    }
}

// Every body is a short synchronous step with nothing to await.
impl clipboard_write::v1::ClipboardWrite for ClipboardPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn copy_text(&self, cx: &Call, text: String) -> author::Result<()> {
        let span = Self::begin(cx, "clipboard-write/v1", "copy_text")?;
        let _guard = span.enter();
        switchy_log::debug!("clipboard copy_text invoked");
        bmux_clipboard::copy_text(&text).map_err(map_clipboard_error)
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn copy_image_png(&self, cx: &Call, bytes: Vec<u8>) -> author::Result<()> {
        let span = Self::begin(cx, "clipboard-write/v1", "copy_image_png")?;
        let _guard = span.enter();
        switchy_log::debug!(bytes_len = bytes.len(), "clipboard copy_image_png invoked");
        bmux_clipboard::copy_png_image(&bytes).map_err(map_clipboard_error)
    }
}

impl clipboard_read::v1::ClipboardRead for ClipboardPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn read_payload(
        &self,
        cx: &Call,
        prefer_image: bool,
    ) -> author::Result<ClipboardPayload> {
        let span = Self::begin(cx, "clipboard-read/v1", "read_payload")?;
        let _guard = span.enter();
        switchy_log::debug!(prefer_image, "clipboard read_payload invoked");
        let payload = bmux_clipboard::read_payload(prefer_image).map_err(map_clipboard_error)?;
        Ok(payload_from_os(payload))
    }
}

impl clipboard_location::v1::ClipboardLocation for ClipboardPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn locate(&self, _cx: &Call) -> author::Result<Location> {
        Ok(Location {
            machine: bmux_clipboard::machine(),
            desktop: bmux_clipboard::desktop(),
        })
    }
}

impl clipboard_remote_sync_v1::v1::ClipboardRemoteSync for ClipboardPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn materialize_payload(
        &self,
        cx: &Call,
        mime: String,
        bytes: Vec<u8>,
        text: Option<String>,
    ) -> author::Result<MaterializedV1> {
        let span = Self::begin(cx, "clipboard-remote-sync/v1", "materialize_payload")?;
        let _guard = span.enter();
        switchy_log::debug!(mime = %mime, bytes_len = bytes.len(), "clipboard materialize_payload v1 invoked");
        let materialized = self.materialize(&PayloadV2 {
            mime,
            bytes,
            text,
            source: "unknown".to_string(),
            attempts: String::new(),
        })?;
        Ok(MaterializedV1 {
            mime: materialized.mime,
            bytes_len: materialized.bytes_len,
            path: materialized.path,
        })
    }
}

impl clipboard_remote_sync_v2::v2::ClipboardRemoteSync for ClipboardPlugin {
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn materialize_payload(
        &self,
        cx: &Call,
        mime: String,
        bytes: Vec<u8>,
        text: Option<String>,
        source: String,
        attempts: String,
    ) -> author::Result<Materialized> {
        let span = Self::begin(cx, "clipboard-remote-sync/v2", "materialize_payload")?;
        let _guard = span.enter();
        switchy_log::debug!(mime = %mime, bytes_len = bytes.len(), source = %source, attempts = %attempts, "clipboard materialize_payload v2 invoked");
        self.materialize(&PayloadV2 {
            mime,
            bytes,
            text,
            source,
            attempts,
        })
    }
}

bmux_plugin_sdk::plugin!(ClipboardPlugin);

/// A remote payload to materialize (v1 payloads have no provenance).
struct PayloadV2 {
    mime: String,
    bytes: Vec<u8>,
    text: Option<String>,
    source: String,
    attempts: String,
}

fn payload_from_os(payload: OsClipboardPayload) -> ClipboardPayload {
    match payload {
        OsClipboardPayload::Text(text) => ClipboardPayload {
            mime: "text/plain".to_string(),
            bytes: text.as_bytes().to_vec(),
            text: Some(text),
        },
        OsClipboardPayload::ImagePng(bytes) => ClipboardPayload {
            mime: "image/png".to_string(),
            bytes,
            text: None,
        },
    }
}

fn materialize_payload(payload: &PayloadV2, state_dir: &str) -> Result<Materialized, String> {
    match payload.mime.as_str() {
        "text/plain" => {
            let text = payload
                .text
                .clone()
                .unwrap_or_else(|| String::from_utf8_lossy(&payload.bytes).into_owned());
            bmux_clipboard::copy_text(&text).map_err(|error| error.to_string())?;
            switchy_log::info!(
                bytes_len = text.len(),
                source = payload.source.as_str(),
                attempts = payload.attempts.as_str(),
                clipboard_written = true,
                "clipboard text materialized"
            );
            Ok(Materialized {
                mime: payload.mime.clone(),
                bytes_len: text.len() as u64,
                path: None,
                clipboard_written: true,
                backend: Some("native_or_command".to_string()),
                warning: None,
            })
        }
        "image/png" => {
            let hash = stable_hash_hex(&payload.bytes);
            let dir = Path::new(state_dir).join("clipboard");
            switchy_fs::sync::create_dir_all(&dir).map_err(|error| error.to_string())?;
            let path = dir.join(format!("{hash}.png"));
            switchy_fs::sync::write(&path, &payload.bytes).map_err(|error| error.to_string())?;
            let (clipboard_written, warning) = match bmux_clipboard::copy_png_image(&payload.bytes)
            {
                Ok(()) => {
                    switchy_log::info!(path = %path.display(), bytes_len = payload.bytes.len(), source = payload.source.as_str(), attempts = payload.attempts.as_str(), clipboard_written = true, "clipboard image materialized and copied");
                    (true, None)
                }
                Err(error) => {
                    switchy_log::warn!(path = %path.display(), error = %error, source = payload.source.as_str(), attempts = payload.attempts.as_str(), clipboard_written = false, "clipboard image materialized but OS clipboard write failed");
                    (false, Some(error.to_string()))
                }
            };
            Ok(Materialized {
                mime: payload.mime.clone(),
                bytes_len: payload.bytes.len() as u64,
                path: Some(path.to_string_lossy().into_owned()),
                clipboard_written,
                backend: Some("native".to_string()),
                warning,
            })
        }
        other => Err(format!("unsupported clipboard payload MIME type '{other}'")),
    }
}

fn stable_hash_hex(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn map_clipboard_error(error: ClipboardError) -> PluginCommandError {
    match error {
        ClipboardError::BackendUnavailable { .. } => {
            PluginCommandError::unavailable("clipboard backend unavailable")
        }
        ClipboardError::BackendFailed { message, .. }
        | ClipboardError::CommandFailed { message, .. } => {
            PluginCommandError::failed(format!("clipboard operation failed: {message}"))
        }
    }
}

/// The modeled interfaces keep the wire shapes core and remote peers send
/// and decode (`packages/cli/src/runtime/attach/runtime.rs`): their
/// hand-written structs are mirrored here.
#[cfg(test)]
mod wire_tests {
    use super::declaration::provides::{clipboard_remote_sync_v1, clipboard_remote_sync_v2};
    use bmux_clipboard_plugin_api::clipboard_types::{
        ClipboardPayload, Materialized, MaterializedV1,
    };
    use bmux_plugin_sdk::{decode_service_message, encode_service_message};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize)]
    struct CoreWriteRequest {
        text: String,
    }

    #[derive(Serialize)]
    struct CoreRemotePayloadV1 {
        mime: String,
        #[serde(with = "bmux_codec::serde_bytes_vec")]
        bytes: Vec<u8>,
        text: Option<String>,
    }

    #[derive(Serialize)]
    struct CoreRemotePayloadV2 {
        mime: String,
        #[serde(with = "bmux_codec::serde_bytes_vec")]
        bytes: Vec<u8>,
        text: Option<String>,
        source: String,
        attempts: String,
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
    struct CoreMaterializedV1 {
        mime: String,
        bytes_len: usize,
        path: Option<String>,
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
    struct CoreMaterializedV2 {
        mime: String,
        bytes_len: usize,
        path: Option<String>,
        clipboard_written: bool,
        backend: Option<String>,
        warning: Option<String>,
    }

    #[derive(Serialize)]
    struct LegacyPayload {
        mime: String,
        bytes: Vec<u8>,
        text: Option<String>,
    }

    #[test]
    fn requests_decode_from_the_shapes_callers_send() {
        let request: super::declaration::provides::clipboard_write::client::CopyTextRequest =
            decode_service_message(
                &encode_service_message(&CoreWriteRequest { text: "hi".into() }).unwrap(),
            )
            .unwrap();
        assert_eq!(request.text, "hi");

        let v1 = CoreRemotePayloadV1 {
            mime: "image/png".into(),
            bytes: vec![1, 2, 3],
            text: None,
        };
        let request: clipboard_remote_sync_v1::client::MaterializePayloadRequest =
            decode_service_message(&encode_service_message(&v1).unwrap()).unwrap();
        assert_eq!(
            (
                request.mime.as_str(),
                request.bytes.as_slice(),
                request.text
            ),
            ("image/png", &[1_u8, 2, 3][..], None)
        );

        let v2 = CoreRemotePayloadV2 {
            mime: "text/plain".into(),
            bytes: b"x".to_vec(),
            text: Some("x".into()),
            source: "osc52".into(),
            attempts: "1".into(),
        };
        let request: clipboard_remote_sync_v2::client::MaterializePayloadRequest =
            decode_service_message(&encode_service_message(&v2).unwrap()).unwrap();
        assert_eq!(request.source, "osc52");
        assert_eq!(request.attempts, "1");
        assert_eq!(request.text.as_deref(), Some("x"));
    }

    #[test]
    fn responses_encode_as_the_hand_routed_bodies_did() {
        let generated = Materialized {
            mime: "image/png".into(),
            bytes_len: 3,
            path: Some("/state/clipboard/x.png".into()),
            clipboard_written: false,
            backend: Some("native".into()),
            warning: Some("no display".into()),
        };
        let hand = CoreMaterializedV2 {
            mime: "image/png".into(),
            bytes_len: 3,
            path: Some("/state/clipboard/x.png".into()),
            clipboard_written: false,
            backend: Some("native".into()),
            warning: Some("no display".into()),
        };
        let bytes = encode_service_message(&generated).unwrap();
        assert_eq!(bytes, encode_service_message(&hand).unwrap());
        assert_eq!(
            decode_service_message::<CoreMaterializedV2>(&bytes).unwrap(),
            hand
        );

        let generated = MaterializedV1 {
            mime: "text/plain".into(),
            bytes_len: 2,
            path: None,
        };
        let hand = CoreMaterializedV1 {
            mime: "text/plain".into(),
            bytes_len: 2,
            path: None,
        };
        // The generated body leaves the unset `path` off the wire where the
        // hand-routed one wrote `None`; each side still decodes the other.
        let bytes = encode_service_message(&generated).unwrap();
        assert_ne!(bytes, encode_service_message(&hand).unwrap());
        assert_eq!(
            decode_service_message::<CoreMaterializedV1>(&bytes).unwrap(),
            hand
        );
        assert_eq!(
            decode_service_message::<MaterializedV1>(&encode_service_message(&hand).unwrap())
                .unwrap(),
            generated
        );

        let generated = ClipboardPayload {
            mime: "text/plain".into(),
            bytes: b"hi".to_vec(),
            text: Some("hi".into()),
        };
        let hand = LegacyPayload {
            mime: "text/plain".into(),
            bytes: b"hi".to_vec(),
            text: Some("hi".into()),
        };
        // `read_payload` is the one shape that changed: BPDL encodes
        // `list<u8>` as a byte string, the hand-routed body as a sequence. No
        // caller with the old shape exists in this repository; its decoder fails.
        assert_ne!(
            encode_service_message(&generated).unwrap(),
            encode_service_message(&hand).unwrap()
        );
    }
}

#[cfg(test)]
mod definition_tests {
    #[test]
    fn shared_definition_preserves_clipboard_contract_identity() {
        let definition = super::plugin_definition();
        assert_eq!(definition.metadata.plugin_id, "bmux.clipboard");
        // write/v1, read/v1, location/v1, remote-sync/v1 and remote-sync/v2.
        assert_eq!(definition.metadata.contracts.len(), 5);
        let services = definition.declarations().unwrap().services;
        for interface in [
            "clipboard-write/v1",
            "clipboard-read/v1",
            "clipboard-location/v1",
            "clipboard-remote-sync/v1",
            "clipboard-remote-sync/v2",
        ] {
            assert!(
                services
                    .iter()
                    .any(|service| service.interface_id == interface),
                "{interface}"
            );
        }
        definition
            .validate()
            .expect("embedded declaration must match metadata");
    }
}
