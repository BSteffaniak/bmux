//! Typed public API of the bmux recording plugin.
//!
//! The [`recording_types`], [`recording_state`], and
//! [`recording_commands`] modules are generated from
//! `bpdl/recording-plugin.bpdl` at compile time via the
//! [`bmux_plugin_schema_macros::schema!`] macro. This crate also exposes:
//!
//! - [`RollingRecordingSettings`] — normalized rolling-recording
//!   configuration (window-secs + event kinds).
//! - [`RecordingPluginConfig`] — recordings/rolling-recordings
//!   directory paths + segment size; the host selects it and serves it to
//!   the recording plugin through the recording bridge.
//! - [`ManualRecordingStartOptions`] — optional one-shot startup
//!   recording request for capture that must begin during plugin activation.
//!
//! The `RecordingRuntime` concrete type + the `DualRuntimeSink`
//! fan-out impl + `ManualRecordingRuntimeHandle` /
//! `RollingRecordingRuntimeHandle` registry newtypes all live in the
//! plugin impl crate (`bmux_recording_plugin`) so the server never
//! names the concrete runtime type.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

pub mod offline_prune;

pub use bmux_recording_runtime::RollingRecordingSettings;
pub use offline_prune::prune_old_recordings;

use bmux_recording_protocol as protocol;

bmux_plugin_schema_macros::schema! {
    source: "bpdl/recording-plugin.bpdl",
    export: export_schema,
    imports: {
        pane: {
            schema: ::bmux_pane_runtime_plugin_api::export_schema,
            crate_path: ::bmux_pane_runtime_plugin_api,
        },
    },
}

impl From<recording_types::RecordingProfile> for protocol::RecordingProfile {
    fn from(value: recording_types::RecordingProfile) -> Self {
        match value {
            recording_types::RecordingProfile::Full => Self::Full,
            recording_types::RecordingProfile::Functional => Self::Functional,
            recording_types::RecordingProfile::Visual => Self::Visual,
        }
    }
}

impl From<protocol::RecordingProfile> for recording_types::RecordingProfile {
    fn from(value: protocol::RecordingProfile) -> Self {
        match value {
            protocol::RecordingProfile::Full => Self::Full,
            protocol::RecordingProfile::Functional => Self::Functional,
            protocol::RecordingProfile::Visual => Self::Visual,
        }
    }
}

impl From<recording_types::RecordingEventKind> for protocol::RecordingEventKind {
    fn from(value: recording_types::RecordingEventKind) -> Self {
        match value {
            recording_types::RecordingEventKind::PaneInputRaw => Self::PaneInputRaw,
            recording_types::RecordingEventKind::PaneOutputRaw => Self::PaneOutputRaw,
            recording_types::RecordingEventKind::ProtocolReplyRaw => Self::ProtocolReplyRaw,
            recording_types::RecordingEventKind::PaneImage => Self::PaneImage,
            recording_types::RecordingEventKind::ServerEvent => Self::ServerEvent,
            recording_types::RecordingEventKind::RequestStart => Self::RequestStart,
            recording_types::RecordingEventKind::RequestDone => Self::RequestDone,
            recording_types::RecordingEventKind::RequestError => Self::RequestError,
            recording_types::RecordingEventKind::Custom => Self::Custom,
        }
    }
}

impl From<protocol::RecordingEventKind> for recording_types::RecordingEventKind {
    fn from(value: protocol::RecordingEventKind) -> Self {
        match value {
            protocol::RecordingEventKind::PaneInputRaw => Self::PaneInputRaw,
            protocol::RecordingEventKind::PaneOutputRaw => Self::PaneOutputRaw,
            protocol::RecordingEventKind::ProtocolReplyRaw => Self::ProtocolReplyRaw,
            protocol::RecordingEventKind::PaneImage => Self::PaneImage,
            protocol::RecordingEventKind::ServerEvent => Self::ServerEvent,
            protocol::RecordingEventKind::RequestStart => Self::RequestStart,
            protocol::RecordingEventKind::RequestDone => Self::RequestDone,
            protocol::RecordingEventKind::RequestError => Self::RequestError,
            protocol::RecordingEventKind::Custom => Self::Custom,
        }
    }
}

impl From<protocol::RecordingSummary> for recording_types::RecordingSummary {
    fn from(value: protocol::RecordingSummary) -> Self {
        Self {
            id: value.id,
            name: value.name,
            format_version: value.format_version,
            session_id: value.session_id,
            capture_input: value.capture_input,
            profile: value.profile.into(),
            event_kinds: value.event_kinds.into_iter().map(Into::into).collect(),
            started_epoch_ms: value.started_epoch_ms,
            ended_epoch_ms: value.ended_epoch_ms,
            event_count: value.event_count,
            payload_bytes: value.payload_bytes,
            path: value.path,
            segments: value.segments,
            total_segment_bytes: value.total_segment_bytes,
        }
    }
}

impl From<recording_types::RecordingSummary> for protocol::RecordingSummary {
    fn from(value: recording_types::RecordingSummary) -> Self {
        Self {
            id: value.id,
            name: value.name,
            format_version: value.format_version,
            session_id: value.session_id,
            capture_input: value.capture_input,
            profile: value.profile.into(),
            event_kinds: value.event_kinds.into_iter().map(Into::into).collect(),
            started_epoch_ms: value.started_epoch_ms,
            ended_epoch_ms: value.ended_epoch_ms,
            event_count: value.event_count,
            payload_bytes: value.payload_bytes,
            path: value.path,
            segments: value.segments,
            total_segment_bytes: value.total_segment_bytes,
        }
    }
}

impl From<protocol::RecordingStatus> for recording_types::RecordingStatus {
    fn from(value: protocol::RecordingStatus) -> Self {
        Self {
            active: value.active.map(Into::into),
            queue_len: u64::try_from(value.queue_len).unwrap_or(u64::MAX),
        }
    }
}

impl From<recording_types::RecordingStatus> for protocol::RecordingStatus {
    fn from(value: recording_types::RecordingStatus) -> Self {
        Self {
            active: value.active.map(Into::into),
            queue_len: usize::try_from(value.queue_len).unwrap_or(usize::MAX),
        }
    }
}

impl From<protocol::RecordingCaptureTarget> for recording_types::RecordingCaptureTarget {
    fn from(value: protocol::RecordingCaptureTarget) -> Self {
        Self {
            recording_id: value.recording_id,
            path: value.path,
            rolling_window_secs: value.rolling_window_secs,
        }
    }
}

impl From<recording_types::RecordingCaptureTarget> for protocol::RecordingCaptureTarget {
    fn from(value: recording_types::RecordingCaptureTarget) -> Self {
        Self {
            recording_id: value.recording_id,
            path: value.path,
            rolling_window_secs: value.rolling_window_secs,
        }
    }
}

impl From<recording_types::RecordingRollingStartOptions>
    for protocol::RecordingRollingStartOptions
{
    fn from(value: recording_types::RecordingRollingStartOptions) -> Self {
        Self {
            window_secs: value.window_secs,
            name: value.name,
            event_kinds: value
                .event_kinds
                .map(|kinds| kinds.into_iter().map(Into::into).collect()),
            capture_input: value.capture_input,
            capture_output: value.capture_output,
            capture_events: value.capture_events,
            capture_protocol_replies: value.capture_protocol_replies,
            capture_images: value.capture_images,
        }
    }
}

impl From<protocol::RecordingRollingStartOptions>
    for recording_types::RecordingRollingStartOptions
{
    fn from(value: protocol::RecordingRollingStartOptions) -> Self {
        Self {
            window_secs: value.window_secs,
            name: value.name,
            event_kinds: value
                .event_kinds
                .map(|kinds| kinds.into_iter().map(Into::into).collect()),
            capture_input: value.capture_input,
            capture_output: value.capture_output,
            capture_events: value.capture_events,
            capture_protocol_replies: value.capture_protocol_replies,
            capture_images: value.capture_images,
        }
    }
}

impl From<protocol::RecordingRollingUsage> for recording_types::RecordingRollingUsage {
    fn from(value: protocol::RecordingRollingUsage) -> Self {
        Self {
            bytes: value.bytes,
            files: value.files,
            directories: value.directories,
            recording_dirs: value.recording_dirs,
        }
    }
}

impl From<recording_types::RecordingRollingUsage> for protocol::RecordingRollingUsage {
    fn from(value: recording_types::RecordingRollingUsage) -> Self {
        Self {
            bytes: value.bytes,
            files: value.files,
            directories: value.directories,
            recording_dirs: value.recording_dirs,
        }
    }
}

impl From<protocol::RecordingRollingStatus> for recording_types::RecordingRollingStatus {
    fn from(value: protocol::RecordingRollingStatus) -> Self {
        Self {
            root_path: value.root_path,
            auto_start: value.auto_start,
            available: value.available,
            active: value.active.map(Into::into),
            rolling_window_secs: value.rolling_window_secs,
            event_kinds: value.event_kinds.into_iter().map(Into::into).collect(),
            usage: value.usage.into(),
        }
    }
}

impl From<recording_types::RecordingRollingStatus> for protocol::RecordingRollingStatus {
    fn from(value: recording_types::RecordingRollingStatus) -> Self {
        Self {
            root_path: value.root_path,
            auto_start: value.auto_start,
            available: value.available,
            active: value.active.map(Into::into),
            rolling_window_secs: value.rolling_window_secs,
            event_kinds: value.event_kinds.into_iter().map(Into::into).collect(),
            usage: value.usage.into(),
        }
    }
}

impl From<protocol::RecordingRollingClearReport> for recording_types::RecordingRollingClearReport {
    fn from(value: protocol::RecordingRollingClearReport) -> Self {
        Self {
            root_path: value.root_path,
            was_active: value.was_active,
            restarted: value.restarted,
            stopped_recording_id: value.stopped_recording_id,
            restarted_recording: value.restarted_recording.map(Into::into),
            usage_before: value.usage_before.into(),
            usage_after: value.usage_after.into(),
        }
    }
}

impl From<recording_types::RecordingRollingClearReport> for protocol::RecordingRollingClearReport {
    fn from(value: recording_types::RecordingRollingClearReport) -> Self {
        Self {
            root_path: value.root_path,
            was_active: value.was_active,
            restarted: value.restarted,
            stopped_recording_id: value.stopped_recording_id,
            restarted_recording: value.restarted_recording.map(Into::into),
            usage_before: value.usage_before.into(),
            usage_after: value.usage_after.into(),
        }
    }
}

/// Optional startup recording request used when capture must begin
/// during the recording plugin's `activate` callback.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ManualRecordingStartOptions {
    /// Whether raw pane input bytes should be captured.
    pub capture_input: bool,
    /// Optional human-readable recording name.
    pub name: Option<String>,
    /// Optional recording profile; `None` uses the recording runtime's default.
    pub profile: Option<protocol::RecordingProfile>,
    /// Optional event-kind allowlist; `None` uses the recording runtime's default.
    pub event_kinds: Option<Vec<protocol::RecordingEventKind>>,
}

const fn default_auto_export_scale_percent() -> u16 {
    100
}

/// The kind of file a recording export writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingExportFormat {
    /// What the output file's extension names, otherwise GIF.
    #[default]
    Auto,
    Gif,
    Mp4,
    Webm,
    /// asciicast v3, the terminal recordings asciinema plays.
    Asciicast,
}

/// What a video export favours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingVideoQuality {
    /// Exact text: full colour resolution where the encoder has it.
    #[default]
    Sharp,
    /// Halved colour resolution, which every player decodes.
    Compatible,
}

/// How recordings are exported, besides frame rate and size.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RecordingExportSettings {
    pub format: RecordingExportFormat,
    /// Worker threads; 0 picks half the machine's cores.
    pub threads: u16,
    /// Video encoders to try, in order: ffmpeg names, or `nvenc`, `vaapi`,
    /// `videotoolbox`, `hardware`, `software`. Empty tries every known one.
    pub video_encoders: Vec<String>,
    /// Video encoders never to run, named like `video_encoders`.
    pub video_encoders_exclude: Vec<String>,
    /// GPUs never to encode on, as `rendering.exclude_adapters` writes them.
    pub gpus_exclude: Vec<String>,
    pub video_quality: RecordingVideoQuality,
    /// The render node VAAPI encoders open; `None` finds one.
    pub vaapi_device: Option<std::path::PathBuf>,
    /// The ffmpeg to run; `None` finds it on `PATH`.
    pub ffmpeg: Option<std::path::PathBuf>,
}

/// Host-selected configuration the recording plugin's activation builds its
/// manual and rolling runtimes from. The host composition serves it (as
/// JSON) through the recording sink bridge in both packaging modes, so the
/// plugin never depends on `packages/server` or CLI internals.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RecordingPluginConfig {
    /// Root directory for the (non-rolling) manual recordings.
    pub recordings_dir: std::path::PathBuf,
    /// Root directory for rolling-recording buffers.
    pub rolling_recordings_dir: std::path::PathBuf,
    /// Segment size in MB for rolling recording buffers.
    pub rolling_segment_mb: usize,
    /// Retention cutoff in days for completed recordings (hourly prune
    /// loop owned by the recording plugin reads this).
    pub retention_days: u64,
    /// Default rolling-recording settings (window + event kinds).
    pub rolling_defaults: RollingRecordingSettings,
    /// Whether to auto-start a rolling recording on plugin activation.
    pub rolling_auto_start: bool,
    /// Whether user-initiated completed recordings/cuts should be auto-exported.
    pub auto_export: bool,
    /// Optional directory for auto-exported media files.
    pub auto_export_dir: Option<std::path::PathBuf>,
    /// Default GIF frames per second for auto-export jobs.
    pub auto_export_fps: u32,
    /// Exported pixel size as a percentage of the recorded terminal's logical
    /// pixels (100: 1x, 200: 2x).
    #[serde(default = "default_auto_export_scale_percent")]
    pub auto_export_scale_percent: u16,
    /// Format, encoders and threads of every export.
    #[serde(default)]
    pub export: RecordingExportSettings,
    /// Optional one-shot manual recording to start during plugin activation.
    pub startup_recording: Option<ManualRecordingStartOptions>,
}
