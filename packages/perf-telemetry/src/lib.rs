// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
use std::sync::{Mutex, OnceLock};
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
use std::time::Duration;
use switchy_time::Instant;

use serde::Serialize;
use serde_json::{Map, Value};

pub mod trace;

const TIMING_MODE_ENV: &str = "BMUX_PHASE_TIMING_MODE";
const BUFFERED_ENV: &str = "BMUX_PHASE_TIMING_BUFFERED";
const FILTER_ENV: &str = "BMUX_PHASE_TIMING_FILTER";
const BUFFER_LIMIT_ENV: &str = "BMUX_PHASE_TIMING_BUFFER_LIMIT";
const DEFAULT_BUFFER_LIMIT: usize = 16_384;

#[derive(Debug, Clone)]
struct BufferedPhaseEvent {
    channel: PhaseChannel,
    payload: Value,
}

// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static PHASE_BUFFER: OnceLock<Mutex<Vec<BufferedPhaseEvent>>> = OnceLock::new();
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static ENABLED_CHANNELS: OnceLock<u8> = OnceLock::new();
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static BUFFERED_MODE: OnceLock<bool> = OnceLock::new();
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static BUFFER_LIMIT: OnceLock<usize> = OnceLock::new();
// simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
static PHASE_FILTER: OnceLock<Option<Vec<String>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseChannel {
    Plugin,
    Attach,
    Service,
    Ipc,
    Storage,
    /// Timestamped stage marks of one unit of work across threads and processes
    /// (see [`trace`]), such as a keystroke's path from window to display.
    Latency,
}

pub const ALL_PHASE_CHANNELS: [PhaseChannel; 6] = [
    PhaseChannel::Plugin,
    PhaseChannel::Attach,
    PhaseChannel::Service,
    PhaseChannel::Ipc,
    PhaseChannel::Storage,
    PhaseChannel::Latency,
];

impl PhaseChannel {
    const fn bit(self) -> u8 {
        match self {
            Self::Plugin => 1 << 0,
            Self::Attach => 1 << 1,
            Self::Service => 1 << 2,
            Self::Ipc => 1 << 3,
            Self::Storage => 1 << 4,
            Self::Latency => 1 << 5,
        }
    }

    #[must_use]
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Plugin => "[bmux-plugin-phase-json]",
            Self::Attach => "[bmux-attach-phase-json]",
            Self::Service => "[bmux-service-phase-json]",
            Self::Ipc => "[bmux-ipc-phase-json]",
            Self::Storage => "[bmux-storage-phase-json]",
            Self::Latency => "[bmux-latency-phase-json]",
        }
    }

    #[must_use]
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::Plugin => "BMUX_PLUGIN_PHASE_TIMING",
            Self::Attach => "BMUX_ATTACH_PHASE_TIMING",
            Self::Service => "BMUX_SERVICE_PHASE_TIMING",
            Self::Ipc => "BMUX_IPC_PHASE_TIMING",
            Self::Storage => "BMUX_PLUGIN_STORAGE_PHASE_TIMING",
            Self::Latency => "BMUX_LATENCY_TRACE",
        }
    }

    #[must_use]
    pub fn enabled(self) -> bool {
        is_enabled(self)
    }
}

fn compute_enabled_mask<F>(mut is_set: F) -> u8
where
    F: FnMut(&str) -> bool,
{
    let mut mask = 0u8;
    for channel in ALL_PHASE_CHANNELS {
        if is_set(channel.env_var()) {
            mask |= channel.bit();
        }
    }
    mask
}

fn enabled_channels_mask() -> u8 {
    // simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
    *ENABLED_CHANNELS.get_or_init(|| compute_enabled_mask(|var| std::env::var_os(var).is_some()))
}

/// Fast cached check for whether telemetry is enabled for `channel`.
///
/// The process environment is read once on first check and cached in a
/// `OnceLock`, avoiding global environment lock contention and allocations on
/// disabled hot paths.
#[must_use]
pub fn is_enabled(channel: PhaseChannel) -> bool {
    (enabled_channels_mask() & channel.bit()) != 0
}

/// Fast cached check for whether any telemetry channel is enabled.
#[must_use]
pub fn any_enabled() -> bool {
    enabled_channels_mask() != 0
}

#[must_use]
pub fn phase_marker_payload(line: &str) -> Option<&str> {
    ALL_PHASE_CHANNELS.iter().find_map(|channel| {
        line.split_once(channel.marker())
            .map(|(_, payload)| payload.trim())
    })
}

pub fn emit(channel: PhaseChannel, payload: &Value) {
    if !is_enabled(channel) {
        return;
    }
    emit_enabled(channel, payload);
}

/// Emit a phase timing event only when `channel` is enabled, skipping `build`
/// (and any payload/JSON allocations inside it) when telemetry is disabled.
pub fn emit_with<F>(channel: PhaseChannel, build: F)
where
    F: FnOnce() -> Value,
{
    if !is_enabled(channel) {
        return;
    }
    let payload = build();
    emit_enabled(channel, &payload);
}

fn emit_enabled(channel: PhaseChannel, payload: &Value) {
    if !phase_filter_allows(payload) {
        return;
    }
    if buffered_mode_enabled() {
        buffer_event(channel, payload.clone());
    } else {
        write_phase_event(channel, payload);
    }
}

pub fn flush() {
    let Some(buffer) = PHASE_BUFFER.get() else {
        return;
    };
    let events = match buffer.lock() {
        Ok(mut guard) if !guard.is_empty() => guard.drain(..).collect::<Vec<_>>(),
        Ok(_) | Err(_) => return,
    };
    for event in events {
        write_phase_event(event.channel, &event.payload);
    }
}

/// Take the buffered events of `channel` (in buffered mode), leaving the rest buffered.
///
/// For a process that reports its own events itself (a benchmark writing them to a file)
/// rather than to stderr at its flush. Empty outside buffered mode, where events were
/// already written.
#[must_use]
pub fn take_buffered(channel: PhaseChannel) -> Vec<Value> {
    let Some(buffer) = PHASE_BUFFER.get() else {
        return Vec::new();
    };
    let Ok(mut guard) = buffer.lock() else {
        return Vec::new();
    };
    let mut taken = Vec::new();
    guard.retain(|event| {
        if event.channel == channel {
            taken.push(event.payload.clone());
            false
        } else {
            true
        }
    });
    taken
}

fn buffered_mode_enabled() -> bool {
    *BUFFERED_MODE.get_or_init(|| {
        // simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
        let set = std::env::var_os(BUFFERED_ENV).is_some();
        // simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
        let mode = std::env::var(TIMING_MODE_ENV);
        set || matches!(
            mode.as_deref(),
            Ok("buffered" | "buffer" | "batch" | "batched")
        )
    })
}

fn buffer_event(channel: PhaseChannel, payload: Value) {
    let buffer = PHASE_BUFFER.get_or_init(|| Mutex::new(Vec::new()));
    let should_flush = {
        let Ok(mut guard) = buffer.lock() else {
            write_phase_event(channel, &payload);
            return;
        };
        guard.push(BufferedPhaseEvent { channel, payload });
        guard.len() >= buffer_limit()
    };
    if should_flush {
        flush();
    }
}

fn buffer_limit() -> usize {
    *BUFFER_LIMIT.get_or_init(|| {
        // simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
        std::env::var(BUFFER_LIMIT_ENV)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_BUFFER_LIMIT)
    })
}

fn write_phase_event(channel: PhaseChannel, payload: &Value) {
    switchy_process::eprintln!("{}{payload}", channel.marker());
}

fn phase_filter_allows(payload: &Value) -> bool {
    let Some(patterns) = PHASE_FILTER
        .get_or_init(|| {
            // simulation-safe: only for telemetry, which writes to stderr and which no run reads back.
            std::env::var_os(FILTER_ENV).map(|filter| {
                filter
                    .to_string_lossy()
                    .split(',')
                    .map(str::trim)
                    .filter(|pattern| !pattern.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
        })
        .as_ref()
    else {
        return true;
    };
    let Some(phase) = payload.get("phase").and_then(Value::as_str) else {
        return true;
    };
    patterns
        .iter()
        .any(|pattern| phase_matches_filter(phase, pattern))
}

fn phase_matches_filter(phase: &str, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        phase.starts_with(prefix)
    } else {
        phase == pattern
    }
}

#[derive(Debug, Clone)]
pub struct PhasePayload {
    fields: Map<String, Value>,
}

impl PhasePayload {
    #[must_use]
    pub fn new(phase: impl Into<String>) -> Self {
        let mut fields = Map::new();
        fields.insert("phase".to_string(), Value::String(phase.into()));
        Self { fields }
    }

    #[must_use]
    pub fn field(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        self.fields.insert(key.into(), to_value(value));
        self
    }

    #[must_use]
    pub fn service_fields(
        self,
        capability: impl Serialize,
        kind: impl Serialize,
        interface_id: impl Serialize,
        operation: impl Serialize,
    ) -> Self {
        self.field("capability", capability)
            .field("kind", kind)
            .field("interface_id", interface_id)
            .field("operation", operation)
    }

    #[must_use]
    pub fn extend(mut self, fields: Map<String, Value>) -> Self {
        self.fields.extend(fields);
        self
    }

    #[must_use]
    pub fn finish(self) -> Value {
        Value::Object(self.fields)
    }

    #[must_use]
    pub fn into_fields(self) -> Map<String, Value> {
        self.fields
    }
}

fn to_value(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

#[derive(Debug, Clone)]
pub struct PhaseTimer {
    started_at: Instant,
}

impl PhaseTimer {
    #[must_use]
    pub fn start() -> Self {
        Self {
            started_at: Instant::now(),
        }
    }

    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    #[must_use]
    pub fn elapsed_us(&self) -> u128 {
        self.elapsed().as_micros()
    }

    #[must_use]
    pub fn elapsed_ms(&self) -> u128 {
        self.elapsed().as_millis()
    }
}

#[must_use]
pub fn elapsed_us_since(started_at: Instant) -> u128 {
    started_at.elapsed().as_micros()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_marker_payload_extracts_known_channel_payload() {
        assert_eq!(
            phase_marker_payload("INFO [bmux-plugin-phase-json]{\"phase\":\"plugin.command\"}"),
            Some("{\"phase\":\"plugin.command\"}")
        );
    }

    #[test]
    fn phase_marker_payload_ignores_unmarked_lines() {
        assert_eq!(phase_marker_payload("plain stderr"), None);
    }

    #[test]
    fn phase_filter_supports_exact_and_prefix_patterns() {
        assert!(phase_matches_filter(
            "service_pipeline.step",
            "service_pipeline.*"
        ));
        assert!(phase_matches_filter(
            "service.server_invoke",
            "service.server_invoke"
        ));
        assert!(!phase_matches_filter("plugin.command", "service.*"));
    }

    #[test]
    fn compute_enabled_mask_tracks_individual_channels() {
        let empty = compute_enabled_mask(|_| false);
        assert_eq!(empty, 0);
        for channel in ALL_PHASE_CHANNELS {
            let mask = compute_enabled_mask(|var| var == channel.env_var());
            assert_ne!(mask & channel.bit(), 0);
            for other in ALL_PHASE_CHANNELS {
                if other != channel {
                    assert_eq!(mask & other.bit(), 0);
                }
            }
        }
    }

    #[test]
    fn emit_with_skips_payload_builder_when_channel_disabled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Ensure this test runs when telemetry is disabled for at least one channel.
        let Some(disabled) = ALL_PHASE_CHANNELS
            .into_iter()
            .find(|channel| !is_enabled(*channel))
        else {
            return;
        };

        let builds = AtomicUsize::new(0);
        emit_with(disabled, || {
            builds.fetch_add(1, Ordering::SeqCst);
            PhasePayload::new("should.not.allocate").finish()
        });
        assert_eq!(builds.load(Ordering::SeqCst), 0);
    }
}
