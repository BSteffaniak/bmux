//! Recording policy applied before activation, including when no capture backend is installed.
use bmux_config::{
    BmuxConfig, ConfigPaths, RecordingExportConfig, RecordingExportFormatSetting,
    RecordingExportVideoQuality,
};
use bmux_recording_plugin_api::{
    ManualRecordingStartOptions, RecordingExportFormat, RecordingExportSettings,
    RecordingPluginConfig, RecordingVideoQuality, RollingRecordingSettings,
};
use bmux_recording_protocol::RecordingRollingStartOptions;

/// A rolling recording request that cannot be satisfied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollingStartError {
    /// `--rolling-window-secs 0`.
    ZeroWindowOption,
    /// Rolling capture was asked for explicitly while the effective window is 0s.
    ZeroWindow,
    /// Rolling capture is enabled with no event kinds selected.
    NoEventKinds,
}

impl std::fmt::Display for RollingStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ZeroWindowOption => "--rolling-window-secs must be greater than 0",
            Self::ZeroWindow => {
                "rolling recording was explicitly enabled but window is 0s; set `recording.rolling_window_secs` in config or pass `--rolling-window-secs <secs>`"
            }
            Self::NoEventKinds => {
                "rolling recording is enabled but no rolling event kinds are selected; enable rolling capture flags or pass --rolling-event-kind/--rolling-event-kind-all"
            }
        })
    }
}

impl std::error::Error for RollingStartError {}

/// Resolve capture intent separately from server startup and process ownership.
///
/// # Errors
///
/// Returns [`RollingStartError`] when the request contradicts itself or the
/// effective settings.
pub fn rolling_auto_start(
    configured_enabled: bool,
    rolling_enabled_override: Option<bool>,
    rolling_options: &RecordingRollingStartOptions,
    effective_rolling_settings: &RollingRecordingSettings,
) -> Result<bool, RollingStartError> {
    if let Some(window_secs) = rolling_options.window_secs
        && window_secs == 0
    {
        return Err(RollingStartError::ZeroWindowOption);
    }
    let explicit_rolling_event_selection = rolling_options.event_kinds.is_some()
        || rolling_options.capture_input.is_some()
        || rolling_options.capture_output.is_some()
        || rolling_options.capture_events.is_some()
        || rolling_options.capture_protocol_replies.is_some()
        || rolling_options.capture_images.is_some();
    let rolling_requested = rolling_enabled_override == Some(true)
        || rolling_options.window_secs.is_some()
        || explicit_rolling_event_selection
        || (rolling_enabled_override.is_none() && configured_enabled);
    if rolling_requested
        && effective_rolling_settings.window_secs == 0
        && (rolling_enabled_override == Some(true)
            || rolling_options.window_secs.is_some()
            || explicit_rolling_event_selection)
    {
        return Err(RollingStartError::ZeroWindow);
    }
    let effective_rolling_enabled = if rolling_enabled_override == Some(false) {
        false
    } else if rolling_options.window_secs.is_some() || explicit_rolling_event_selection {
        true
    } else {
        rolling_enabled_override.unwrap_or(configured_enabled)
    } && effective_rolling_settings.window_secs > 0;
    if effective_rolling_enabled && effective_rolling_settings.event_kinds.is_empty() {
        return Err(RollingStartError::NoEventKinds);
    }
    Ok(effective_rolling_enabled)
}

/// GPUs renderers may not use, which exports then do not encode on either: the
/// configured ones unless the environment says otherwise.
fn excluded_gpus(configured: &[String], get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    get("BMUX_RENDER_EXCLUDE_ADAPTERS")
        .filter(|value| !value.trim().is_empty())
        .map_or_else(
            || configured.to_vec(),
            |value| value.split(',').map(|one| one.trim().to_string()).collect(),
        )
}

fn export_settings(
    config: &RecordingExportConfig,
    gpus_exclude: Vec<String>,
) -> RecordingExportSettings {
    RecordingExportSettings {
        format: match config.format {
            RecordingExportFormatSetting::Auto => RecordingExportFormat::Auto,
            RecordingExportFormatSetting::Gif => RecordingExportFormat::Gif,
            RecordingExportFormatSetting::Mp4 => RecordingExportFormat::Mp4,
            RecordingExportFormatSetting::Webm => RecordingExportFormat::Webm,
        },
        threads: config.threads,
        video_encoders: config.video_encoders.clone(),
        video_encoders_exclude: config.video_encoders_exclude.clone(),
        gpus_exclude,
        video_quality: match config.video_quality {
            RecordingExportVideoQuality::Sharp => RecordingVideoQuality::Sharp,
            RecordingExportVideoQuality::Compatible => RecordingVideoQuality::Compatible,
        },
        vaapi_device: config.vaapi_device.clone(),
        ffmpeg: config.ffmpeg.clone(),
    }
}

/// Build the same recording configuration for daemon and standalone command hosts.
#[must_use]
pub fn recording_plugin_config(
    config: &BmuxConfig,
    paths: &ConfigPaths,
    rolling_auto_start: bool,
    rolling_settings: &RollingRecordingSettings,
    startup_recording: Option<ManualRecordingStartOptions>,
) -> RecordingPluginConfig {
    let auto_export_dir = config.recording_auto_export_dir(paths);
    RecordingPluginConfig {
        recordings_dir: config.recordings_dir(paths),
        rolling_recordings_dir: paths.rolling_recordings_dir(),
        rolling_segment_mb: config.recording.segment_mb,
        retention_days: config.recording.retention_days,
        rolling_defaults: rolling_settings.clone(),
        rolling_auto_start,
        auto_export: config.recording.auto_export || auto_export_dir.is_some(),
        auto_export_dir,
        auto_export_fps: config.recording.export.fps.max(1),
        auto_export_scale_percent: config.recording.export.scale_percent.max(1),
        export: export_settings(
            &config.recording.export,
            excluded_gpus(&config.rendering.exclude_adapters, |name| {
                switchy_env::var(name).ok()
            }),
        ),
        startup_recording,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_recording_protocol::RecordingEventKind;

    #[test]
    fn explicit_capture_selects_rolling_but_explicit_off_wins() {
        let options = RecordingRollingStartOptions {
            capture_images: Some(false),
            ..Default::default()
        };
        let settings = RollingRecordingSettings {
            window_secs: 20,
            event_kinds: vec![RecordingEventKind::ServerEvent],
        };
        assert!(rolling_auto_start(false, None, &options, &settings).unwrap());
        assert!(!rolling_auto_start(true, Some(false), &options, &settings).unwrap());
    }

    #[test]
    fn exports_leave_alone_the_gpus_renderers_do() {
        let configured = ["nvidia".to_string()];
        assert_eq!(excluded_gpus(&configured, |_| None), ["nvidia"]);
        let environment = |name: &str| {
            assert_eq!(name, "BMUX_RENDER_EXCLUDE_ADAPTERS");
            Some("rtx 4070, software".to_string())
        };
        assert_eq!(
            excluded_gpus(&configured, environment),
            ["rtx 4070", "software"]
        );
        let mut config = BmuxConfig::default();
        config.rendering.exclude_adapters = configured.to_vec();
        let settings = export_settings(
            &config.recording.export,
            excluded_gpus(&config.rendering.exclude_adapters, |_| None),
        );
        assert_eq!(settings.gpus_exclude, ["nvidia"]);
    }

    #[test]
    fn implicit_zero_window_is_dormant_but_explicit_start_requires_capacity() {
        let settings = RollingRecordingSettings {
            window_secs: 0,
            event_kinds: vec![],
        };
        let options = RecordingRollingStartOptions::default();
        assert!(!rolling_auto_start(true, None, &options, &settings).unwrap());
        assert!(
            rolling_auto_start(false, Some(true), &options, &settings)
                .unwrap_err()
                .to_string()
                .contains("window is 0s")
        );
        let settings = RollingRecordingSettings {
            window_secs: 5,
            event_kinds: vec![],
        };
        assert_eq!(
            rolling_auto_start(false, Some(true), &options, &settings)
                .unwrap_err()
                .to_string(),
            "rolling recording is enabled but no rolling event kinds are selected; enable rolling capture flags or pass --rolling-event-kind/--rolling-event-kind-all"
        );
        let options = RecordingRollingStartOptions {
            window_secs: Some(0),
            ..RecordingRollingStartOptions::default()
        };
        assert_eq!(
            rolling_auto_start(true, Some(false), &options, &settings)
                .unwrap_err()
                .to_string(),
            "--rolling-window-secs must be greater than 0"
        );
    }
}
