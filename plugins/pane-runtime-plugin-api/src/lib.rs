//! Typed public API of the bmux pane-runtime plugin.
//!
//! This crate is the stable contract core + other plugins depend on
//! for the pane-runtime domain. Modules are generated from
//! `bpdl/pane-runtime-plugin.bpdl` at compile time via the
//! [`bmux_plugin_schema_macros::schema!`] macro:
//! - [`pane_runtime_state`] — queries over pane/session runtime.
//! - [`pane_runtime_commands`] — mutating pane + session-runtime commands.
//! - [`attach_runtime_commands`] — per-client attach lifecycle.
//! - [`attach_runtime_state`] — attach-view queries.
//! - [`attach_paced_frames_v1`] — frame pushes paced by the client.
//! - [`attach_image_contents_v1`] — images of panes, their bytes fetched in parts.
//! - [`attach_captured_images_v1`] — where images are in frozen scrollback.
//! - [`pane_runtime_events`] — lifecycle event stream.
//! - [`pane_runtime_pointer_grid_v3`] — explicitly selected pointer-aware
//!   snapshot/delta/window and execution presentation representation.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]
// BPDL-generated service methods accept one argument per record
// field, which trips `too_many_arguments` on rich commands like
// `launch-pane` (8 args: session_id, target, direction, ratio_percent,
// name, program, args, cwd). The macro-generated code cannot be
// refactored; allow at the crate level.
#![allow(clippy::too_many_arguments)]

pub mod input_capture;

/// Plugin bus kind of pane output pushed to an attach client after `attach-pane-output-push`: an
/// encoded `attach_runtime_state::AttachPaneOutputBatch`.
pub const OUTPUT_PUSH_KIND: &str = "bmux.pane_runtime/output-push";

/// Plugin bus kind of pane frames pushed to an attach client after `attach-pane-frame-push`: an
/// encoded `attach_runtime_state::AttachPaneFrames`.
pub const FRAME_PUSH_KIND: &str = "bmux.pane_runtime/frame-push";

/// Plugin bus kind of pane frames pushed to an attach client after `attach-paced-frames-v1`'s
/// `subscribe`: an encoded `attach_paced_frames_v1::PacedFrames`, which the client reports with
/// `applied` once it has applied it.
pub const PACED_FRAME_PUSH_KIND: &str = "bmux.pane_runtime/paced-frame-push";

/// Plugin bus kind telling an attach client that its input producer barriers changed (one began
/// or settled), so it reads them with `input-producer-barriers-v2` instead of polling. The
/// payload is empty.
pub const PRODUCER_BARRIERS_CHANGED_KIND: &str = "bmux.pane_runtime/producer-barriers-changed";

bmux_plugin_schema_macros::schema! {
    source: "bpdl/pane-runtime-plugin.bpdl",
    export: export_schema,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PaneRuntimePluginConfig {
    pub shell: String,
    pub pane_term: String,
    #[serde(default = "default_true")]
    pub bracketed_paste: bool,
    #[serde(default)]
    pub shell_integration_root: Option<std::path::PathBuf>,
    /// Lines of scrollback each pane's main screen retains.
    #[serde(default = "default_scrollback_rows")]
    pub scrollback_rows: usize,
    /// How panes keep the images their programs show.
    #[serde(default)]
    pub images: PaneImageSettings,
    /// The colors reported to programs that ask (`behavior.terminal_colors`).
    #[serde(default)]
    pub colors: bmux_terminal_protocol::ReportedColors,
}

/// How panes keep the images their programs show (`behavior.images`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PaneImageSettings {
    /// Whether panes keep images at all.
    pub enabled: bool,
    /// Bytes one image may hold (0: unlimited).
    pub max_image_bytes: u64,
    /// Images one pane keeps.
    pub max_images_per_pane: u32,
    /// Bytes one pane's images may hold together (0: unlimited).
    pub max_pane_image_bytes: u64,
    /// Bytes every pane's images may hold together (0: unlimited).
    pub max_total_image_bytes: u64,
    /// The zstd level images are sent to other machines with
    /// (`behavior.compression.level`).
    pub compression_level: i32,
}

impl Default for PaneImageSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_image_bytes: 10 * 1024 * 1024,
            max_images_per_pane: 100,
            max_pane_image_bytes: 32 * 1024 * 1024,
            max_total_image_bytes: 256 * 1024 * 1024,
            compression_level: 3,
        }
    }
}

const fn default_true() -> bool {
    true
}

const fn default_scrollback_rows() -> usize {
    10_000
}

#[cfg(test)]
mod tests {
    use super::{pane_runtime_commands, pane_runtime_state};

    #[test]
    fn resolving_an_execution_is_input_not_observe() {
        use super::pane_runtime_execution_v4::{ACCESS, OPERATION_ACCESS};
        use bmux_plugin_sdk::RouteAccess;
        let class = |operation: &str| {
            OPERATION_ACCESS
                .iter()
                .find(|(name, _)| *name == operation)
                .map(|(_, access)| *access)
                .or(ACCESS)
        };
        // `resolve` can cancel or terminate an execution.
        assert_eq!(class("resolve"), Some(RouteAccess::Input));
        assert_eq!(class("status"), Some(RouteAccess::Observe));
        assert_eq!(class("input-receipt"), Some(RouteAccess::Observe));
    }

    #[test]
    fn reusable_credentials_redact_debug_without_changing_serde() {
        use super::attach_runtime_commands::{AttachGrant, client::AttachOpenRequest};
        use super::pane_runtime_execution_v4::{TerminalExecutionRef, client::SendRequest};
        #[derive(serde::Serialize)]
        struct WireExecutionRef {
            session_id: switchy_uuid::Uuid,
            pane_id: switchy_uuid::Uuid,
            execution_token: switchy_uuid::Uuid,
        }
        let secret = switchy_uuid::Uuid::new_v4();
        let execution = TerminalExecutionRef {
            session_id: switchy_uuid::Uuid::new_v4(),
            pane_id: switchy_uuid::Uuid::new_v4(),
            execution_token: secret,
        };
        let request = SendRequest {
            execution: execution.clone(),
            data: vec![0, 255],
        };
        let grant = AttachGrant {
            token: secret,
            session_id: execution.session_id,
            context_id: None,
            expires_epoch_ms: 42,
        };
        let open = AttachOpenRequest {
            session_id: execution.session_id,
            attach_token: secret,
        };
        for debug in [
            format!("{execution:?}"),
            format!("{request:?}"),
            format!("{grant:?}"),
            format!("{open:?}"),
        ] {
            assert!(!debug.contains(&secret.to_string()));
            assert!(debug.contains("[REDACTED]"));
        }
        assert_eq!(
            serde_json::to_value(&execution).unwrap()["execution_token"],
            secret.to_string()
        );
        assert_eq!(
            serde_json::to_value(&grant).unwrap()["token"],
            secret.to_string()
        );
        assert_eq!(
            serde_json::to_value(&open).unwrap()["attach_token"],
            secret.to_string()
        );
        // Compare against the unannotated, named-field wire representation.
        let expected = bmux_codec::to_vec(&WireExecutionRef {
            session_id: execution.session_id,
            pane_id: execution.pane_id,
            execution_token: secret,
        })
        .unwrap();
        assert_eq!(bmux_codec::to_vec(&execution).unwrap(), expected);
        let decoded: TerminalExecutionRef = bmux_codec::from_bytes(&expected).unwrap();
        assert_eq!(decoded, execution);
    }

    #[test]
    fn pointer_grid_selection_is_a_distinct_generated_contract() {
        use super::pane_runtime_execution_v4::TerminalExecutionRef;
        use super::pane_runtime_pointer_grid_v3::{
            GridCapabilities,
            client::{FramesRequest, ScreenRequest, SnapshotsRequest},
        };
        let session_id = switchy_uuid::Uuid::new_v4();
        let pane_id = switchy_uuid::Uuid::new_v4();
        let snapshots = SnapshotsRequest {
            format_version: 1,
            session_id,
            pane_ids: vec![pane_id],
            max_rows_per_pane: 24,
        };
        let encoded = bmux_codec::to_vec(&snapshots).unwrap();
        let decoded: SnapshotsRequest = bmux_codec::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.format_version, 1);
        assert_eq!(decoded.pane_ids, vec![pane_id]);
        let frames = FramesRequest {
            format_version: 1,
            session_id,
            pane_ids: vec![pane_id],
            max_history_lines: 16,
        };
        let encoded = bmux_codec::to_vec(&frames).unwrap();
        let decoded: FramesRequest = bmux_codec::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.max_history_lines, 16);
        let screen = ScreenRequest {
            format_version: 1,
            execution: TerminalExecutionRef {
                session_id,
                pane_id,
                execution_token: switchy_uuid::Uuid::new_v4(),
            },
        };
        let encoded = bmux_codec::to_vec(&screen).unwrap();
        let decoded: ScreenRequest = bmux_codec::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.execution, screen.execution);
        let capabilities = GridCapabilities {
            format_versions: vec![1],
        };
        let encoded = bmux_codec::to_vec(&capabilities).unwrap();
        let decoded: GridCapabilities = bmux_codec::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.format_versions, vec![1]);
    }

    #[test]
    fn program_execution_contract_keeps_literal_binary_input_and_identity() {
        use super::pane_runtime_execution_v4::{TerminalExecutionRef, client::SendRequest};
        let execution = TerminalExecutionRef {
            session_id: switchy_uuid::Uuid::new_v4(),
            pane_id: switchy_uuid::Uuid::new_v4(),
            execution_token: switchy_uuid::Uuid::new_v4(),
        };
        let request = SendRequest {
            execution: execution.clone(),
            data: vec![0, 255, 10],
        };
        let encoded = bmux_codec::to_vec(&request).unwrap();
        let decoded: SendRequest = bmux_codec::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.execution, execution);
        assert_eq!(decoded.data, request.data);
    }

    #[test]
    fn fresh_shell_directory_is_an_explicit_versioned_contract() {
        use super::pane_runtime_spawn_commands_v1::client::NewSessionRequest;
        use super::pane_runtime_spawn_v1::InitialShellOptions;

        for cwd in [None, Some("/work/project".to_string())] {
            let request = NewSessionRequest {
                name: Some("work".to_string()),
                options: InitialShellOptions { cwd: cwd.clone() },
            };
            let encoded = bmux_codec::to_vec(&request).expect("encode spawn request");
            let decoded: NewSessionRequest =
                bmux_codec::from_bytes(&encoded).expect("decode spawn request");
            assert_eq!(decoded.options.cwd, cwd);
            assert_eq!(decoded.name, request.name);
        }
    }

    #[test]
    fn source_capture_requires_explicit_pane_identity() {
        use super::pane_runtime_spawn_v1::client::CaptureSourceRequest;
        #[derive(serde::Serialize)]
        struct MissingPane {
            session_id: switchy_uuid::Uuid,
        }
        let request = CaptureSourceRequest {
            session_id: switchy_uuid::Uuid::new_v4(),
            pane_id: switchy_uuid::Uuid::new_v4(),
        };
        let bytes = bmux_codec::to_vec(&request).unwrap();
        let decoded: CaptureSourceRequest = bmux_codec::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.session_id, request.session_id);
        assert_eq!(decoded.pane_id, request.pane_id);
        // There is deliberately no optional/global Active selector on this route.
        let missing = bmux_codec::to_vec(&MissingPane {
            session_id: request.session_id,
        })
        .unwrap();
        assert!(bmux_codec::from_bytes::<CaptureSourceRequest>(&missing).is_err());
    }

    #[test]
    fn directory_observation_preserves_execution_identity_and_provenance() {
        use super::pane_runtime_spawn_v1::{
            DirectoryObservation, ObservationMethod, SourceExecution,
        };
        let observation = DirectoryObservation {
            source: SourceExecution {
                session_id: switchy_uuid::Uuid::new_v4(),
                pane_id: switchy_uuid::Uuid::new_v4(),
                execution_token: switchy_uuid::Uuid::new_v4(),
            },
            path: "/work/project".to_string(),
            method: ObservationMethod::Shell,
        };
        let encoded = bmux_codec::to_vec(&observation).expect("encode observation");
        let decoded: DirectoryObservation =
            bmux_codec::from_bytes(&encoded).expect("decode observation");
        assert_eq!(decoded, observation);
    }

    #[test]
    fn versioned_capture_preserves_legacy_pin_wire_shape() {
        use super::attach_runtime_state::{HistoryCaptureV1, PaneScrollbackPin};
        #[derive(serde::Serialize)]
        struct LegacyPin {
            pane_id: switchy_uuid::Uuid,
            pin_id: u64,
            total_scrolled_rows: u64,
            max_scrollback_offset: u32,
            stream_end: u64,
        }
        let pin = PaneScrollbackPin {
            pane_id: switchy_uuid::Uuid::new_v4(),
            pin_id: 7,
            total_scrolled_rows: 12,
            max_scrollback_offset: 3,
            stream_end: 99,
        };
        let legacy = LegacyPin {
            pane_id: pin.pane_id,
            pin_id: pin.pin_id,
            total_scrolled_rows: pin.total_scrolled_rows,
            max_scrollback_offset: pin.max_scrollback_offset,
            stream_end: pin.stream_end,
        };
        assert_eq!(
            bmux_codec::to_vec(&pin).unwrap(),
            bmux_codec::to_vec(&legacy).unwrap()
        );
        let capture = HistoryCaptureV1 {
            width: 80,
            height: 24,
            history_truncated: true,
            history_line_count: 3,
            capture_id: switchy_uuid::Uuid::new_v4(),
            pin,
        };
        let bytes = bmux_codec::to_vec(&capture).unwrap();
        let decoded: HistoryCaptureV1 = bmux_codec::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, capture);
    }

    #[test]
    fn alternate_view_size_generated_request_preserves_source_precondition() {
        use crate::pane_runtime_execution_v4::TerminalExecutionRef;
        use crate::pane_runtime_view_size_v1::client::ResizeAlternateRequest;

        let request = ResizeAlternateRequest {
            execution: TerminalExecutionRef {
                session_id: switchy_uuid::Uuid::new_v4(),
                pane_id: switchy_uuid::Uuid::new_v4(),
                execution_token: switchy_uuid::Uuid::new_v4(),
            },
            expected_grid_revision: 42,
            cols: 91,
            rows: 31,
        };
        let encoded = bmux_codec::to_vec(&request).unwrap();
        let decoded: ResizeAlternateRequest = bmux_codec::from_bytes(&encoded).unwrap();
        assert_eq!(decoded.execution, request.execution);
        assert_eq!(decoded.expected_grid_revision, 42);
        assert_eq!((decoded.cols, decoded.rows), (91, 31));
        assert!(!format!("{request:?}").contains(&request.execution.execution_token.to_string()));
    }

    use pane_runtime_commands::client::SetPanePaddingRequest;

    #[test]
    fn pane_padding_generated_models_preserve_complete_contract_values() {
        let spec = pane_runtime_state::PanePaddingSpec {
            left: 1,
            right: 2,
            top: 3,
            bottom: 4,
            max_content_width: Some(120),
            max_content_height: Some(40),
            horizontal_alignment: "center".to_string(),
            vertical_alignment: "bottom".to_string(),
        };
        let state = pane_runtime_state::PanePaddingState {
            session_id: switchy_uuid::Uuid::new_v4(),
            pane_id: switchy_uuid::Uuid::new_v4(),
            declarative: spec.clone(),
            matched_rule_index: Some(2),
            runtime_override: Some(spec.clone()),
            effective: spec.clone(),
            source: "runtime_override".to_string(),
            outer_rect: Some(pane_runtime_state::PanePaddingRect {
                x: 0,
                y: 0,
                w: 160,
                h: 50,
            }),
            base_content_rect: None,
            effective_content_rect: Some(pane_runtime_state::PanePaddingRect {
                x: 20,
                y: 5,
                w: 120,
                h: 40,
            }),
            persist_runtime_overrides: true,
        };

        let encoded = bmux_codec::to_vec(&state).expect("encode generated padding state");
        let decoded: pane_runtime_state::PanePaddingState =
            bmux_codec::from_bytes(&encoded).expect("decode generated padding state");
        assert_eq!(decoded, state);

        let request = SetPanePaddingRequest {
            session_id: state.session_id,
            pane_id: Some(state.pane_id),
            padding: spec,
        };
        let encoded = bmux_codec::to_vec(&request).expect("encode generated set request");
        let decoded: SetPanePaddingRequest =
            bmux_codec::from_bytes(&encoded).expect("decode generated set request");
        assert_eq!(decoded.session_id, request.session_id);
        assert_eq!(decoded.pane_id, request.pane_id);
        assert_eq!(decoded.padding, request.padding);
    }
}
