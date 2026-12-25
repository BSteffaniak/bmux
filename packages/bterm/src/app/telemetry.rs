//! What the window prints with `BTERM_RENDER_TELEMETRY=1`: numbers only.
use std::time::{Duration, Instant};

use bterm_native_renderer::NativeRenderer;

use crate::window::NativeOutputReceiver;

/// Whether diagnostics were asked for.
pub(super) fn enabled() -> bool {
    std::env::var_os("BTERM_RENDER_TELEMETRY").is_some_and(|value| value == "1")
}

/// Per-second activity of the window, for idle diagnostics: with `BTERM_RENDER_TELEMETRY=1`
/// the first event after each second prints one `bterm_idle` line of rates over the time
/// since the last (event-loop iterations, window events, wakes, redraws, dispatched
/// events, new presentations and retained-frame replays). A window showing an idle terminal
/// should report (close to) zero of each. Disabled, it costs one branch per event.
pub(super) struct IdleWindow {
    enabled: bool,
    started: Instant,
    platform: bterm_native_platform::stats::LoopStats,
    dispatches: u64,
    pub(super) presents: u64,
    pub(super) replays: u64,
}

impl IdleWindow {
    pub(super) fn new() -> Self {
        Self {
            enabled: enabled(),
            started: Instant::now(),
            platform: bterm_native_platform::stats::loop_stats(),
            dispatches: 0,
            presents: 0,
            replays: 0,
        }
    }

    /// Count one dispatched event, and report the window once a second has passed.
    pub(super) fn dispatched(&mut self) {
        if !self.enabled {
            return;
        }
        self.dispatches += 1;
        let elapsed = self.started.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let platform = bterm_native_platform::stats::loop_stats();
        let delta = platform.since(self.platform);
        let seconds = elapsed.as_secs_f64();
        #[allow(clippy::cast_precision_loss)] // Rates for people to read.
        let rate = |count: u64| count as f64 / seconds;
        eprintln!(
            "bterm_idle window_ms={} iterations_per_s={:.2} window_events_per_s={:.2} wakes_per_s={:.2} redraws_per_s={:.2} dispatches_per_s={:.2} presents_per_s={:.2} replays_per_s={:.2}",
            elapsed.as_millis(),
            rate(delta.iterations),
            rate(delta.window_events),
            rate(delta.wakes),
            rate(delta.redraws),
            rate(self.dispatches),
            rate(self.presents),
            rate(self.replays),
        );
        *self = Self {
            enabled: true,
            started: Instant::now(),
            platform,
            dispatches: 0,
            presents: 0,
            replays: 0,
        };
    }
}

/// How many presentations each `bterm_presentation` line stands for.
const REPORT_EVERY: u64 = 120;

/// Print the latest presentation and the input queue once every [`REPORT_EVERY`]
/// presentations. UUIDs are printed as exact decimal `u128` identities.
pub(super) fn report_presentations(
    output: &NativeOutputReceiver,
    renderer: Option<&NativeRenderer>,
    input_queue: impl FnOnce() -> Option<bmux_cli::attach::QueueMetricsSnapshot>,
    refresh_millihertz: impl FnOnce() -> Option<u32>,
) {
    let Some((attempts, sample)) = output.latest_telemetry() else {
        return;
    };
    if !attempts.is_multiple_of(REPORT_EVERY) {
        return;
    }
    let frame = sample.renderer.unwrap_or_default();
    let (mode, latency) = renderer.map_or((0, 0), NativeRenderer::presentation_config);
    let refresh = refresh_millihertz();
    if let Some(queue) = input_queue().filter(|queue| queue.enabled) {
        eprintln!(
            "bterm_input_queue admitted={} dequeued={} full={} closed={} cancelled={} discarded={} pending={} high_water={} payload_bytes={} payload_high_water={} admission_p99_ns={} residence_p50_ns={} residence_p95_ns={} residence_p99_ns={}",
            queue.admitted,
            queue.dequeued,
            queue.rejected_full,
            queue.rejected_closed,
            queue.rejected_cancelled,
            queue.discarded,
            queue.pending,
            queue.pending_high_water,
            queue.payload_bytes,
            queue.payload_bytes_high_water,
            queue.admission_wait.p99_ns,
            queue.queue_residence.p50_ns,
            queue.queue_residence.p95_ns,
            queue.queue_residence.p99_ns
        );
    }
    eprintln!(
        "bterm_presentation attempts={} epoch={} revision={} attached={} viewport={} success={} superseded={} queue_ns={} output_ns={} renderer_sample={} renderer_ns={} text_ns={} image_ns={} acquire_ns={} encode_submit_ns={} gpu_wait_ns={} validation_ns={} present_call_ns={} gpu_timed={} gpu_frame_ns={} atlas_resets={} present_mode={} max_frame_latency={} refresh_known={} nominal_refresh_millihertz={} {}",
        attempts,
        sample.identity.epoch.as_u128(),
        sample.identity.revision,
        sample.identity.attached_id.as_u128(),
        sample.identity.viewport_generation,
        u8::from(sample.succeeded),
        output.superseded_count(),
        sample.queue_ns,
        sample.output_ns,
        u8::from(sample.renderer.is_some()),
        frame.total_ns,
        frame.text_cpu_ns,
        frame.image_cpu_ns,
        frame.surface_acquire_ns,
        frame.gpu_encode_submit_ns,
        frame.gpu_wait_ns,
        frame.gpu_validation_ns,
        frame.present_call_ns,
        frame.gpu_timed,
        frame.gpu_frame_ns,
        frame.atlas_resets,
        mode,
        latency,
        u8::from(refresh.is_some()),
        refresh.unwrap_or(0),
        renderer.map_or_else(String::new, NativeRenderer::adapter_summary),
    );
}
