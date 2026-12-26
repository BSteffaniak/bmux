//! Neutral primitive crate for the performance-plugin domain.
//!
//! Hosts the `PerformanceCaptureSettings` record, `Reader`/`Writer`
//! traits, a handle newtype for registry lookup, and a `DefaultNoOp`
//! fallback impl.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use bmux_config::{BmuxConfig, PerformanceRecordingLevel as ConfigPerformanceRecordingLevel};
use std::time::{Duration, UNIX_EPOCH};
use switchy_thread::sync::{Arc, RwLock};
use switchy_time::{Instant, now as system_now};

/// Runtime performance telemetry capture level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceRecordingLevel {
    #[default]
    Off,
    Basic,
    Detailed,
    Trace,
}

/// Mutable runtime settings used for performance telemetry capture.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PerformanceRuntimeSettings {
    pub recording_level: PerformanceRecordingLevel,
    pub window_ms: u64,
    pub max_events_per_sec: u32,
    pub max_payload_bytes_per_sec: usize,
}

/// The plug-rt activation service through which a dynamic library reaches
/// the host's capture settings (the host offers it with the in-process
/// [`PerformanceSettingsHandle`]).
pub const PERFORMANCE_SETTINGS_SERVICE: &str = "bmux.performance-settings";

/// One call to [`PERFORMANCE_SETTINGS_SERVICE`]; answered with the
/// settings now in effect ([`PerformanceRuntimeSettings`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PerformanceSettingsRequest {
    Get,
    Set(PerformanceRuntimeSettings),
}

/// Canonical source identifier for bmux performance custom recording events.
pub const PERF_RECORDING_SOURCE: &str = "bmux.perf";

/// Current schema version for bmux performance custom recording payloads.
pub const PERF_RECORDING_SCHEMA_VERSION: u8 = 1;

/// Normalized performance capture settings.
///
/// Lives here because server's event-push rate limiter reads it on
/// the hot path. The performance plugin's typed handlers read/write
/// it via the `PerformanceSettingsWriter` trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerformanceCaptureSettings {
    pub level: PerformanceRecordingLevel,
    pub window_ms: u64,
    pub max_events_per_sec: u32,
    pub max_payload_bytes_per_sec: usize,
}

impl Default for PerformanceCaptureSettings {
    fn default() -> Self {
        Self::from_config(&BmuxConfig::default())
    }
}

impl PerformanceCaptureSettings {
    const fn from_config_level(
        level: ConfigPerformanceRecordingLevel,
    ) -> PerformanceRecordingLevel {
        match level {
            ConfigPerformanceRecordingLevel::Off => PerformanceRecordingLevel::Off,
            ConfigPerformanceRecordingLevel::Basic => PerformanceRecordingLevel::Basic,
            ConfigPerformanceRecordingLevel::Detailed => PerformanceRecordingLevel::Detailed,
            ConfigPerformanceRecordingLevel::Trace => PerformanceRecordingLevel::Trace,
        }
    }

    #[must_use]
    pub fn from_config(config: &BmuxConfig) -> Self {
        let perf = &config.performance;
        Self {
            level: Self::from_config_level(perf.recording_level),
            window_ms: perf.window_ms.max(1),
            max_events_per_sec: perf.max_events_per_sec.max(1),
            max_payload_bytes_per_sec: perf.max_payload_bytes_per_sec.max(1),
        }
    }

    /// These settings after the configuration changed from `before` to `after`: what is the same
    /// in both stays, since it may have been set while bmux runs.
    #[must_use]
    pub fn with_changes(self, before: &Self, after: &Self) -> Self {
        fn pick<T: PartialEq>(current: T, before: &T, after: T) -> T {
            if *before == after { current } else { after }
        }
        Self {
            level: pick(self.level, &before.level, after.level),
            window_ms: pick(self.window_ms, &before.window_ms, after.window_ms),
            max_events_per_sec: pick(
                self.max_events_per_sec,
                &before.max_events_per_sec,
                after.max_events_per_sec,
            ),
            max_payload_bytes_per_sec: pick(
                self.max_payload_bytes_per_sec,
                &before.max_payload_bytes_per_sec,
                after.max_payload_bytes_per_sec,
            ),
        }
    }

    #[must_use]
    pub fn from_runtime_settings(settings: &PerformanceRuntimeSettings) -> Self {
        Self {
            level: settings.recording_level,
            window_ms: settings.window_ms.max(1),
            max_events_per_sec: settings.max_events_per_sec.max(1),
            max_payload_bytes_per_sec: settings.max_payload_bytes_per_sec.max(1),
        }
    }

    #[must_use]
    pub const fn to_runtime_settings(self) -> PerformanceRuntimeSettings {
        PerformanceRuntimeSettings {
            recording_level: self.level,
            window_ms: self.window_ms,
            max_events_per_sec: self.max_events_per_sec,
            max_payload_bytes_per_sec: self.max_payload_bytes_per_sec,
        }
    }

    const fn level_rank(level: PerformanceRecordingLevel) -> u8 {
        match level {
            PerformanceRecordingLevel::Off => 0,
            PerformanceRecordingLevel::Basic => 1,
            PerformanceRecordingLevel::Detailed => 2,
            PerformanceRecordingLevel::Trace => 3,
        }
    }

    #[must_use]
    pub const fn level_at_least(self, level: PerformanceRecordingLevel) -> bool {
        Self::level_rank(self.level) >= Self::level_rank(level)
    }

    #[must_use]
    pub const fn enabled(self) -> bool {
        !matches!(self.level, PerformanceRecordingLevel::Off)
    }

    #[must_use]
    pub const fn level_label(self) -> &'static str {
        match self.level {
            PerformanceRecordingLevel::Off => "off",
            PerformanceRecordingLevel::Basic => "basic",
            PerformanceRecordingLevel::Detailed => "detailed",
            PerformanceRecordingLevel::Trace => "trace",
        }
    }
}

/// Canonical in-process storage for performance capture settings.
///
/// Wraps an `Arc<RwLock<PerformanceCaptureSettings>>` and implements
/// both [`PerformanceSettingsReader`] and [`PerformanceSettingsWriter`].
/// Used by both the server (during startup, to seed the registry from
/// config) and the performance plugin (to mutate settings in response
/// to client commands) without either side naming the other's domain.
///
/// This type is cheap to clone (internally `Arc`); clones share storage.
#[derive(Debug, Clone, Default)]
pub struct PerformanceSettingsStore {
    inner: Arc<RwLock<PerformanceCaptureSettings>>,
}

impl PerformanceSettingsStore {
    #[must_use]
    pub fn new(initial: PerformanceCaptureSettings) -> Self {
        Self {
            inner: Arc::new(RwLock::new(initial)),
        }
    }

    /// Construct from the current [`BmuxConfig`] performance section.
    #[must_use]
    pub fn from_config(config: &BmuxConfig) -> Self {
        Self::new(PerformanceCaptureSettings::from_config(config))
    }
}

impl PerformanceSettingsReader for PerformanceSettingsStore {
    fn current(&self) -> PerformanceCaptureSettings {
        self.inner
            .read()
            .map_or_else(|poisoned| *poisoned.into_inner(), |guard| *guard)
    }
}

impl PerformanceSettingsWriter for PerformanceSettingsStore {
    fn set(&self, settings: PerformanceCaptureSettings) {
        match self.inner.write() {
            Ok(mut guard) => *guard = settings,
            Err(poisoned) => *poisoned.into_inner() = settings,
        }
    }
}

/// Read-only view over performance settings.
pub trait PerformanceSettingsReader: Send + Sync {
    /// Snapshot the current settings.
    fn current(&self) -> PerformanceCaptureSettings;
}

/// Mutation surface over performance settings.
pub trait PerformanceSettingsWriter: PerformanceSettingsReader {
    /// Replace the current settings with `settings`.
    fn set(&self, settings: PerformanceCaptureSettings);
}

/// Registry newtype wrapping an `Arc<dyn PerformanceSettingsWriter>`.
#[derive(Clone)]
pub struct PerformanceSettingsHandle(pub Arc<dyn PerformanceSettingsWriter>);

impl PerformanceSettingsHandle {
    #[must_use]
    pub fn new<W: PerformanceSettingsWriter + 'static>(writer: W) -> Self {
        Self(Arc::new(writer))
    }

    #[must_use]
    pub fn from_arc(writer: Arc<dyn PerformanceSettingsWriter>) -> Self {
        Self(writer)
    }

    #[must_use]
    pub fn noop() -> Self {
        Self::new(NoopPerformanceSettings)
    }
}

/// No-op default impl. Returns default settings for reads; silently
/// drops writes. Registered by server at startup; performance plugin
/// overwrites during `activate`.
#[derive(Debug, Default)]
pub struct NoopPerformanceSettings;

impl PerformanceSettingsReader for NoopPerformanceSettings {
    fn current(&self) -> PerformanceCaptureSettings {
        PerformanceCaptureSettings::default()
    }
}

impl PerformanceSettingsWriter for NoopPerformanceSettings {
    fn set(&self, _settings: PerformanceCaptureSettings) {}
}

/// Sliding-window rate limiter for performance-recording events.
///
/// Owned by server's event-push pump (one instance per client). Reads
/// [`PerformanceCaptureSettings`] on each call and mutates its own
/// window/counters.
#[derive(Debug)]
pub struct PerformanceEventRateLimiter {
    settings: PerformanceCaptureSettings,
    rate_window_started_at: Instant,
    emitted_events_in_window: u32,
    emitted_payload_bytes_in_window: usize,
    dropped_events_since_emit: u64,
    dropped_payload_bytes_since_emit: u64,
}

impl PerformanceEventRateLimiter {
    #[must_use]
    pub fn new(settings: PerformanceCaptureSettings) -> Self {
        Self {
            settings,
            rate_window_started_at: Instant::now(),
            emitted_events_in_window: 0,
            emitted_payload_bytes_in_window: 0,
            dropped_events_since_emit: 0,
            dropped_payload_bytes_since_emit: 0,
        }
    }

    fn reset_rate_window_if_needed(&mut self) {
        if self.rate_window_started_at.elapsed() >= Duration::from_secs(1) {
            self.rate_window_started_at = Instant::now();
            self.emitted_events_in_window = 0;
            self.emitted_payload_bytes_in_window = 0;
        }
    }

    pub fn can_emit_payload(&mut self, payload_len: usize) -> bool {
        if !self.settings.enabled() {
            return false;
        }

        self.reset_rate_window_if_needed();

        let event_limit_hit = self.emitted_events_in_window >= self.settings.max_events_per_sec;
        let payload_limit_hit = self
            .emitted_payload_bytes_in_window
            .saturating_add(payload_len)
            > self.settings.max_payload_bytes_per_sec;
        if event_limit_hit || payload_limit_hit {
            self.dropped_events_since_emit = self.dropped_events_since_emit.saturating_add(1);
            self.dropped_payload_bytes_since_emit = self
                .dropped_payload_bytes_since_emit
                .saturating_add(u64::try_from(payload_len).unwrap_or(u64::MAX));
            return false;
        }

        self.emitted_events_in_window = self.emitted_events_in_window.saturating_add(1);
        self.emitted_payload_bytes_in_window = self
            .emitted_payload_bytes_in_window
            .saturating_add(payload_len);
        true
    }

    pub fn encode_payload(&mut self, payload: serde_json::Value) -> Option<Vec<u8>> {
        if !self.settings.enabled() {
            return None;
        }

        let mut object = match payload {
            serde_json::Value::Object(map) => map,
            other => {
                let mut map = serde_json::Map::new();
                map.insert("value".to_string(), other);
                map
            }
        };

        object.insert(
            "schema_version".to_string(),
            serde_json::Value::from(PERF_RECORDING_SCHEMA_VERSION),
        );
        object.insert(
            "level".to_string(),
            serde_json::Value::String(self.settings.level_label().to_string()),
        );
        object.insert(
            "runtime".to_string(),
            serde_json::Value::String("server".to_string()),
        );
        object.insert(
            "ts_epoch_ms".to_string(),
            serde_json::Value::from(epoch_millis_now()),
        );

        if self.dropped_events_since_emit > 0 || self.dropped_payload_bytes_since_emit > 0 {
            object.insert(
                "dropped_events_since_emit".to_string(),
                serde_json::Value::from(self.dropped_events_since_emit),
            );
            object.insert(
                "dropped_payload_bytes_since_emit".to_string(),
                serde_json::Value::from(self.dropped_payload_bytes_since_emit),
            );
            self.dropped_events_since_emit = 0;
            self.dropped_payload_bytes_since_emit = 0;
        }

        let encoded = serde_json::to_vec(&serde_json::Value::Object(object)).ok()?;
        if self.can_emit_payload(encoded.len()) {
            Some(encoded)
        } else {
            None
        }
    }
}

#[allow(clippy::cast_possible_truncation)]
fn epoch_millis_now() -> u64 {
    let now = system_now().duration_since(UNIX_EPOCH).unwrap_or_default();
    now.as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_configuration_leaves_what_was_set_at_runtime() {
        let before = PerformanceCaptureSettings::default();
        let running = PerformanceCaptureSettings {
            level: PerformanceRecordingLevel::Trace,
            window_ms: 5,
            ..before
        };
        let after = PerformanceCaptureSettings {
            window_ms: 70,
            max_events_per_sec: 9,
            ..before
        };
        assert_eq!(
            running.with_changes(&before, &after),
            PerformanceCaptureSettings {
                level: PerformanceRecordingLevel::Trace,
                ..after
            }
        );
        assert_eq!(running.with_changes(&before, &before), running);
    }
}
