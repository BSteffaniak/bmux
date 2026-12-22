//! The pane runtime's latency marks (`bmux_plugin_sdk::perf_telemetry::trace`, on when
//! `BMUX_LATENCY_TRACE` is set): where a pane's input is resolved and written, and where
//! its output is read and framed for a client. An analysis joins them to the keystrokes
//! the attach side traced by pane id and order (see `bmux-perf-tools report-key-latency`).
//!
//! Whether to mark is read once (per process natively, per run in simulation) through
//! `switchy_env`, so a simulated run, whose environment holds only `SIMULATOR_*`
//! variables, never marks and never reaches the telemetry crate.

use bmux_plugin_sdk::perf_telemetry::{PhaseChannel, trace};
use switchy_uuid::Uuid;

/// The key of [`enabled`]'s shared flag.
struct Enabled;

/// Whether latency marks are recorded.
pub(crate) fn enabled() -> bool {
    *crate::run_shared::run_shared::<Enabled, bool>(|| {
        switchy_env::var_os(PhaseChannel::Latency.env_var()).is_some()
    })
}

/// Mark `latency.<stage>` for `pane_id` now, with the bytes involved. Check [`enabled`]
/// first (once, outside any loop).
pub(crate) fn pane(stage: &str, pane_id: Uuid, bytes: usize) {
    trace::mark(stage, |fields| {
        fields.insert("pane_id".into(), pane_id.to_string().into());
        fields.insert("bytes".into(), bytes.into());
    });
}
