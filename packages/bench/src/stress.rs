//! Heavy-load responsiveness stress harness: configurable host CPU saturation,
//! optional background pane output flood, timed interactive probes (input-to-echo,
//! event-loop/scheduler wakeup jitter, and frame delivery), percentile summaries,
//! and budget pass/fail evaluation.
//!
//! All spawned worker threads and child processes are owned by RAII drop guards
//! so normal completion, errors, panics, and Ctrl-C cancellation always leave
//! zero background workers behind.

use crate::corpus::{self, Frame};
use crate::model::{BenchResult, Geometry, SCHEMA_VERSION};
use crate::runner::Backend;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hint::black_box;
use std::io::Write;
#[cfg(unix)]
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default p99 latency budget for interactive input-to-echo probes (ms).
pub const DEFAULT_INPUT_P99_BUDGET_MS: f64 = 5.0;
/// Default p99 latency budget for event-loop / scheduler wakeup jitter (ms).
pub const DEFAULT_WAKEUP_JITTER_P99_BUDGET_MS: f64 = 10.0;
/// Default p99 latency budget for frame delivery latency (ms).
pub const DEFAULT_FRAME_P99_BUDGET_MS: f64 = 16.0;

const MAX_CPU_WORKERS: usize = 1_024;
const MIN_DURATION_MS: u64 = 50;
const MAX_DURATION_MS: u64 = 3_600_000;
const IO_TIMEOUT: Duration = Duration::from_millis(250);
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const REPLAY_SETTLE_DELAY: Duration = Duration::from_millis(250);
const SLEEP_SLICE: Duration = Duration::from_millis(5);
const ECHO_MAGIC: u64 = 0x424d_5558_5354_5253; // "BMUXSTRS"

/// Default CPU saturation worker count: host available logical parallelism.
#[must_use]
pub fn default_cpu_workers() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// Nearest-rank percentile (`percent` in `0..=100`) over an already-sorted,
/// non-decreasing slice of values. Returns `0.0` for an empty slice.
#[must_use]
pub fn percentile(sorted: &[f64], percent: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let clamped = percent.min(100);
    if clamped == 0 {
        return sorted[0];
    }
    let rank = (sorted.len() as u128)
        .saturating_mul(clamped as u128)
        .div_ceil(100);
    let index = usize::try_from(rank)
        .unwrap_or(sorted.len())
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[index]
}

/// Summary percentiles for a series of millisecond latency samples.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

impl LatencyStats {
    /// Compute percentile statistics from raw millisecond samples.
    /// Non-finite values are ignored; negative clock anomalies are clamped to `0.0`.
    #[must_use]
    pub fn from_samples_ms(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .map(|value| value.max(0.0))
            .collect();
        if sorted.is_empty() {
            return Self::default();
        }
        sorted.sort_unstable_by(f64::total_cmp);
        let sum: f64 = sorted.iter().sum();
        Self {
            count: sorted.len(),
            min_ms: sorted[0],
            p50_ms: percentile(&sorted, 50),
            p95_ms: percentile(&sorted, 95),
            p99_ms: percentile(&sorted, 99),
            max_ms: sorted.last().copied().unwrap_or(0.0),
            mean_ms: sum / sorted.len() as f64,
        }
    }
}

/// End-to-end latencies parsed from an attach client's `BMUX_REPLAY_LOG`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayLogResult {
    /// Sorted end-to-end latencies in milliseconds (`written -> presented`).
    pub latencies_ms: Vec<f64>,
    /// Distinct host presentation timestamps observed.
    pub presentations: usize,
    /// Number of written frames not seen in the log.
    pub missing_frames: usize,
}

/// Parse `BMUX_REPLAY_LOG` lines matching `written` (`frame_id -> written_unix_ns`).
#[must_use]
pub fn parse_replay_log_latencies(log: &str, written: &BTreeMap<u64, u128>) -> ReplayLogResult {
    let mut found = Vec::new();
    let mut presentations = BTreeSet::new();
    for line in log.lines() {
        // `C frame written applied started presented [host bytes, rows scrolled]`.
        let Some(client) = line.strip_prefix("C ") else {
            continue;
        };
        let mut fields = client.split(' ').map(str::parse::<u128>);
        let (
            Some(Ok(frame)),
            Some(Ok(at)),
            Some(Ok(_applied)),
            Some(Ok(_started)),
            Some(Ok(shown)),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            continue;
        };
        let Ok(frame) = u64::try_from(frame) else {
            continue;
        };
        if written.get(&frame) == Some(&at) {
            presentations.insert(shown);
            let nanos = u64::try_from(shown.saturating_sub(at)).unwrap_or(u64::MAX);
            found.push(Duration::from_nanos(nanos).as_secs_f64() * 1_000.0);
        }
    }
    found.sort_by(f64::total_cmp);
    let missing_frames = written.len().saturating_sub(found.len());
    ReplayLogResult {
        latencies_ms: found,
        presentations: presentations.len(),
        missing_frames,
    }
}

/// Latency budgets checked against p99 measurements.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StressBudgets {
    pub input_p99_ms: f64,
    pub wakeup_jitter_p99_ms: f64,
    pub frame_p99_ms: f64,
}

impl Default for StressBudgets {
    fn default() -> Self {
        Self {
            input_p99_ms: DEFAULT_INPUT_P99_BUDGET_MS,
            wakeup_jitter_p99_ms: DEFAULT_WAKEUP_JITTER_P99_BUDGET_MS,
            frame_p99_ms: DEFAULT_FRAME_P99_BUDGET_MS,
        }
    }
}

impl StressBudgets {
    /// Validate that all budget thresholds are finite and strictly positive.
    ///
    /// # Errors
    /// Returns an error if any threshold is non-finite or `<= 0.0`.
    pub fn validate(&self) -> BenchResult<()> {
        for (name, value) in [
            ("input_p99_ms", self.input_p99_ms),
            ("wakeup_jitter_p99_ms", self.wakeup_jitter_p99_ms),
            ("frame_p99_ms", self.frame_p99_ms),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(format!(
                    "budget {name} must be finite and > 0 (got {value})"
                ));
            }
        }
        Ok(())
    }
}

/// Pass/fail/skipped outcome for one latency budget check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStatus {
    Pass,
    Fail,
    Skipped,
}

/// Outcome of a single p99 budget check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetCheck {
    pub metric: String,
    pub label: String,
    pub measured_ms: Option<f64>,
    pub budget_ms: f64,
    pub status: BudgetStatus,
}

/// Aggregated budget evaluation across all stress probes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetEvaluation {
    pub checks: Vec<BudgetCheck>,
    pub all_passed: bool,
}

impl BudgetEvaluation {
    /// Number of checks that passed.
    #[must_use]
    pub fn passed_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == BudgetStatus::Pass)
            .count()
    }

    /// Number of checks that failed.
    #[must_use]
    pub fn failed_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == BudgetStatus::Fail)
            .count()
    }

    /// Number of checks that were skipped due to zero samples.
    #[must_use]
    pub fn skipped_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == BudgetStatus::Skipped)
            .count()
    }
}

fn check_budget(
    metric: &str,
    label: &str,
    stats: Option<&LatencyStats>,
    budget_ms: f64,
) -> BudgetCheck {
    match stats.filter(|s| s.count > 0) {
        Some(stats) => {
            let status = if stats.p99_ms <= budget_ms {
                BudgetStatus::Pass
            } else {
                BudgetStatus::Fail
            };
            BudgetCheck {
                metric: metric.into(),
                label: label.into(),
                measured_ms: Some(stats.p99_ms),
                budget_ms,
                status,
            }
        }
        None => BudgetCheck {
            metric: metric.into(),
            label: label.into(),
            measured_ms: None,
            budget_ms,
            status: BudgetStatus::Skipped,
        },
    }
}

/// Evaluate all three responsiveness budgets against collected probe stats.
#[must_use]
pub fn evaluate_budgets(
    budgets: &StressBudgets,
    input_echo: Option<&LatencyStats>,
    wakeup_jitter: Option<&LatencyStats>,
    frame_delivery: Option<&LatencyStats>,
) -> BudgetEvaluation {
    let checks = vec![
        check_budget(
            "input_echo_p99_ms",
            "Input-to-echo",
            input_echo,
            budgets.input_p99_ms,
        ),
        check_budget(
            "wakeup_jitter_p99_ms",
            "Wakeup jitter",
            wakeup_jitter,
            budgets.wakeup_jitter_p99_ms,
        ),
        check_budget(
            "frame_delivery_p99_ms",
            "Frame delivery",
            frame_delivery,
            budgets.frame_p99_ms,
        ),
    ];
    let all_passed = !checks
        .iter()
        .any(|check| check.status == BudgetStatus::Fail);
    BudgetEvaluation { checks, all_passed }
}

/// Overall execution status of a stress run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StressStatus {
    Complete,
    Cancelled,
}

/// Execution mode for the stress harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StressMode {
    Tty,
    Headless,
}

/// Active background pane output flood mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BgFloodMode {
    Disabled,
    LocalStream,
    TtyTarget,
    ChildCommand,
}

/// Configuration for a bounded heavy-load stress run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StressConfig {
    pub duration_ms: u64,
    pub cpu_workers: usize,
    pub bg_pane_flood: bool,
    pub bg_pane_tty: Option<String>,
    pub bg_pane_cmd: Option<String>,
    pub mode: StressMode,
    pub probe_interval_ms: u64,
    pub wakeup_interval_ms: u64,
    pub fps: u32,
    pub corpus_name: String,
    pub geometry: Geometry,
    pub seed: u64,
    pub budgets: StressBudgets,
}

impl Default for StressConfig {
    fn default() -> Self {
        Self {
            duration_ms: 5_000,
            cpu_workers: default_cpu_workers(),
            bg_pane_flood: false,
            bg_pane_tty: None,
            bg_pane_cmd: None,
            mode: StressMode::Headless,
            probe_interval_ms: 50,
            wakeup_interval_ms: 10,
            fps: 60,
            corpus_name: "su-scroll".into(),
            geometry: Geometry::default(),
            seed: 1,
            budgets: StressBudgets::default(),
        }
    }
}

impl StressConfig {
    /// Validate stress configuration bounds.
    ///
    /// # Errors
    /// Returns an error if any field is outside its supported bounds.
    pub fn validate(&self) -> BenchResult<()> {
        if !(MIN_DURATION_MS..=MAX_DURATION_MS).contains(&self.duration_ms) {
            return Err(format!(
                "duration must be between {MIN_DURATION_MS} ms and {MAX_DURATION_MS} ms (got {} ms)",
                self.duration_ms
            ));
        }
        if self.cpu_workers > MAX_CPU_WORKERS {
            return Err(format!(
                "cpu_workers must be at most {MAX_CPU_WORKERS} (got {})",
                self.cpu_workers
            ));
        }
        if !(5..=10_000).contains(&self.probe_interval_ms) {
            return Err(format!(
                "probe_interval_ms must be between 5 and 10000 (got {})",
                self.probe_interval_ms
            ));
        }
        if !(1..=1_000).contains(&self.wakeup_interval_ms) {
            return Err(format!(
                "wakeup_interval_ms must be between 1 and 1000 (got {})",
                self.wakeup_interval_ms
            ));
        }
        if !(1..=240).contains(&self.fps) {
            return Err(format!("fps must be between 1 and 240 (got {})", self.fps));
        }
        if self.geometry.columns < 2 || self.geometry.rows < 2 {
            return Err(format!(
                "geometry must be at least 2x2 (got {}x{})",
                self.geometry.columns, self.geometry.rows
            ));
        }
        if self.bg_pane_tty.is_some() && self.bg_pane_cmd.is_some() {
            return Err("cannot specify both --bg-pane-tty and --bg-pane-cmd".into());
        }
        self.budgets.validate()?;
        Ok(())
    }
}

/// Summary of CPU saturation worker activity during a stress run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuLoadSummary {
    pub workers: usize,
    pub total_work_units: u64,
}

/// Summary of background pane output flood activity during a stress run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BgFloodSummary {
    pub enabled: bool,
    pub mode: BgFloodMode,
    pub bytes_written: u64,
    pub frames_written: u64,
}

impl Default for BgFloodSummary {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: BgFloodMode::Disabled,
            bytes_written: 0,
            frames_written: 0,
        }
    }
}

/// Summary of one probe stream during a stress run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub source: String,
    pub stats: LatencyStats,
    pub timeouts: usize,
    pub missed_frames: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_presentations: Option<usize>,
}

/// Complete structured output of `bmux-bench stress`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StressReport {
    pub schema_version: u32,
    pub status: StressStatus,
    pub elapsed_ms: f64,
    pub config: StressConfig,
    pub cpu_load: CpuLoadSummary,
    pub bg_flood: BgFloodSummary,
    pub input_echo: ProbeResult,
    pub wakeup_jitter: ProbeResult,
    pub frame_delivery: ProbeResult,
    pub budgets: BudgetEvaluation,
    pub warnings: Vec<String>,
}

struct AliveCounter(Arc<AtomicUsize>);

impl Drop for AliveCounter {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard owning host CPU saturation worker threads.
///
/// Dropping this guard always signals all workers to stop and joins every thread.
pub struct CpuLoadGuard {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<u64>>,
    worker_count: usize,
    alive: Arc<AtomicUsize>,
    stopped: bool,
}

impl CpuLoadGuard {
    /// Spawn `worker_count` deterministic CPU saturation threads (`0` is a baseline no-op).
    ///
    /// # Errors
    /// Returns an error if `worker_count` exceeds the safety limit or a thread fails to spawn.
    /// Any threads already spawned before an error are cleanly stopped and joined.
    pub fn spawn(
        worker_count: usize,
        seed: u64,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> BenchResult<Self> {
        if worker_count > MAX_CPU_WORKERS {
            return Err(format!(
                "cpu_workers must be at most {MAX_CPU_WORKERS} (got {worker_count})"
            ));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicUsize::new(0));
        let mut guard = Self {
            stop: Arc::clone(&stop),
            workers: Vec::with_capacity(worker_count),
            worker_count,
            alive: Arc::clone(&alive),
            stopped: false,
        };
        for index in 0..worker_count {
            let worker_stop = Arc::clone(&stop);
            let worker_cancel = cancelled.as_ref().map(Arc::clone);
            let worker_alive = Arc::clone(&alive);
            worker_alive.fetch_add(1, Ordering::AcqRel);
            let worker_seed =
                seed ^ ((index as u64).wrapping_add(1)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            match std::thread::Builder::new()
                .name(format!("bench-stress-cpu-{index}"))
                .spawn(move || {
                    let _alive = AliveCounter(worker_alive);
                    cpu_burn_loop(worker_seed, &worker_stop, worker_cancel.as_deref())
                }) {
                Ok(handle) => guard.workers.push(handle),
                Err(error) => {
                    alive.fetch_sub(1, Ordering::AcqRel);
                    // `guard` drops here, stopping and joining any earlier workers.
                    return Err(format!("spawn CPU worker {index}: {error}"));
                }
            }
        }
        Ok(guard)
    }

    /// Configured number of CPU workers.
    #[must_use]
    pub const fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// Number of worker threads currently alive.
    #[must_use]
    pub fn alive_count(&self) -> usize {
        self.alive.load(Ordering::Acquire)
    }

    /// Stop and join all workers, returning total completed work units.
    #[must_use]
    pub fn stop(mut self) -> CpuLoadSummary {
        self.shutdown_inner()
    }

    fn shutdown_inner(&mut self) -> CpuLoadSummary {
        if self.stopped {
            return CpuLoadSummary {
                workers: self.worker_count,
                total_work_units: 0,
            };
        }
        self.stopped = true;
        self.stop.store(true, Ordering::Release);
        let mut total_work_units = 0_u64;
        for handle in self.workers.drain(..) {
            if let Ok(units) = handle.join() {
                total_work_units = total_work_units.saturating_add(units);
            }
        }
        CpuLoadSummary {
            workers: self.worker_count,
            total_work_units,
        }
    }
}

impl Drop for CpuLoadGuard {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

fn cpu_burn_loop(seed: u64, stop: &AtomicBool, cancelled: Option<&AtomicBool>) -> u64 {
    let mut state = seed.wrapping_add(0x517c_c1b7_2722_0a95);
    let mut scratch = [0_u64; 64];
    for (idx, slot) in scratch.iter_mut().enumerate() {
        *slot = state ^ (idx as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    let mut chunks = 0_u64;
    while !stop.load(Ordering::Relaxed)
        && !cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        for step in 0..1024_usize {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let slot = step & 63;
            scratch[slot] = scratch[slot].rotate_left(13) ^ z;
        }
        black_box(&scratch);
        chunks = chunks.saturating_add(1);
    }
    black_box(scratch[0]);
    chunks
}

/// Configuration for the optional background pane output flood.
#[derive(Debug, Clone)]
pub struct BgFloodConfig {
    pub enabled: bool,
    pub tty_target: Option<PathBuf>,
    pub command: Option<String>,
    pub geometry: Geometry,
    pub seed: u64,
}

/// RAII guard owning background pane flood threads or child processes.
///
/// Dropping this guard always stops threads, kills/reaps any child process,
/// and leaves no background load running.
pub struct BgPaneFloodGuard {
    enabled: bool,
    mode: BgFloodMode,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicUsize>,
    bytes_written: Arc<AtomicU64>,
    frames_written: Arc<AtomicU64>,
    threads: Vec<JoinHandle<()>>,
    child: Option<Child>,
    stopped: bool,
}

impl BgPaneFloodGuard {
    /// Start the configured background pane output flood.
    ///
    /// # Errors
    /// Returns an error if the target tty cannot be opened, the command fails to spawn,
    /// or worker threads cannot be created.
    pub fn start(config: &BgFloodConfig, cancelled: Option<Arc<AtomicBool>>) -> BenchResult<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicUsize::new(0));
        let bytes_written = Arc::new(AtomicU64::new(0));
        let frames_written = Arc::new(AtomicU64::new(0));

        if !config.enabled {
            return Ok(Self {
                enabled: false,
                mode: BgFloodMode::Disabled,
                stop,
                alive,
                bytes_written,
                frames_written,
                threads: Vec::new(),
                child: None,
                stopped: false,
            });
        }

        if let Some(cmd) = &config.command {
            let child = spawn_shell_command(cmd)?;
            return Ok(Self {
                enabled: true,
                mode: BgFloodMode::ChildCommand,
                stop,
                alive,
                bytes_written,
                frames_written,
                threads: Vec::new(),
                child: Some(child),
                stopped: false,
            });
        }

        let payload_frames = build_flood_frames(config.geometry, config.seed);

        if let Some(tty_path) = &config.tty_target {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(tty_path)
                .map_err(|error| {
                    format!(
                        "open background pane target {}: {error}",
                        tty_path.display()
                    )
                })?;
            let worker_stop = Arc::clone(&stop);
            let worker_cancel = cancelled;
            let worker_alive = Arc::clone(&alive);
            let worker_bytes = Arc::clone(&bytes_written);
            let worker_frames = Arc::clone(&frames_written);
            worker_alive.fetch_add(1, Ordering::AcqRel);
            let handle = std::thread::Builder::new()
                .name("bench-stress-bg-tty".into())
                .spawn(move || {
                    let _alive = AliveCounter(worker_alive);
                    let mut idx = 0_usize;
                    while !worker_stop.load(Ordering::Relaxed)
                        && !worker_cancel
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Relaxed))
                    {
                        let frame = &payload_frames[idx % payload_frames.len()];
                        if file.write_all(frame).is_err() {
                            break;
                        }
                        worker_bytes.fetch_add(frame.len() as u64, Ordering::Relaxed);
                        worker_frames.fetch_add(1, Ordering::Relaxed);
                        idx = idx.wrapping_add(1);
                    }
                    let _ = file.write_all(b"\x1b[0m\r\n");
                    let _ = file.flush();
                })
                .map_err(|error| {
                    alive.fetch_sub(1, Ordering::AcqRel);
                    format!("spawn background tty flood worker: {error}")
                })?;
            return Ok(Self {
                enabled: true,
                mode: BgFloodMode::TtyTarget,
                stop,
                alive,
                bytes_written,
                frames_written,
                threads: vec![handle],
                child: None,
                stopped: false,
            });
        }

        // Self-contained OS stream flood (writer + reader pair exercising kernel I/O & scheduler).
        let mut guard = Self {
            enabled: true,
            mode: BgFloodMode::LocalStream,
            stop: Arc::clone(&stop),
            alive: Arc::clone(&alive),
            bytes_written: Arc::clone(&bytes_written),
            frames_written: Arc::clone(&frames_written),
            threads: Vec::with_capacity(2),
            child: None,
            stopped: false,
        };
        start_local_stream_flood(&mut guard, payload_frames, cancelled)?;
        Ok(guard)
    }

    /// Number of background flood worker threads currently alive.
    #[must_use]
    pub fn alive_count(&self) -> usize {
        self.alive.load(Ordering::Acquire)
    }

    /// Active background flood mode.
    #[must_use]
    pub const fn mode(&self) -> BgFloodMode {
        self.mode
    }

    /// Stop the background flood cleanly and return summary statistics.
    #[must_use]
    pub fn stop(mut self) -> BgFloodSummary {
        self.shutdown_inner()
    }

    fn shutdown_inner(&mut self) -> BgFloodSummary {
        if !self.stopped {
            self.stopped = true;
            self.stop.store(true, Ordering::Release);
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            for handle in self.threads.drain(..) {
                let _ = handle.join();
            }
        }
        BgFloodSummary {
            enabled: self.enabled,
            mode: self.mode,
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            frames_written: self.frames_written.load(Ordering::Relaxed),
        }
    }
}

impl Drop for BgPaneFloodGuard {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

fn spawn_shell_command(cmd: &str) -> BenchResult<Child> {
    #[cfg(unix)]
    let mut command = {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    #[cfg(not(unix))]
    let mut command = {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn background flood command: {error}"))
}

fn build_flood_frames(geometry: Geometry, seed: u64) -> Vec<Frame> {
    let cols = geometry.columns.clamp(20, 120);
    let rows = geometry.rows.clamp(10, 40);
    let mut frames = corpus::plain_stream((cols, rows), 16);
    frames.extend(corpus::su_scroll((cols, rows), 8));
    if seed != 0 && frames.len() > 1 {
        let rotate = (seed as usize) % frames.len();
        frames.rotate_left(rotate);
    }
    frames
}

#[cfg(unix)]
fn start_local_stream_flood(
    guard: &mut BgPaneFloodGuard,
    payload_frames: Vec<Frame>,
    cancelled: Option<Arc<AtomicBool>>,
) -> BenchResult<()> {
    use std::os::unix::net::UnixStream;

    let (mut writer_stream, mut reader_stream) =
        UnixStream::pair().map_err(|error| format!("create background flood stream: {error}"))?;
    let timeout = Some(Duration::from_millis(20));
    let _ = writer_stream.set_write_timeout(timeout);
    let _ = reader_stream.set_read_timeout(timeout);

    let reader_stop = Arc::clone(&guard.stop);
    let reader_cancel = cancelled.as_ref().map(Arc::clone);
    let reader_alive = Arc::clone(&guard.alive);
    reader_alive.fetch_add(1, Ordering::AcqRel);
    let reader_handle = std::thread::Builder::new()
        .name("bench-stress-bg-rx".into())
        .spawn(move || {
            let _alive = AliveCounter(reader_alive);
            let mut buf = [0_u8; 16 * 1024];
            while !reader_stop.load(Ordering::Relaxed)
                && !reader_cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                match reader_stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => {
                        black_box(&buf[..read]);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|error| {
            guard.alive.fetch_sub(1, Ordering::AcqRel);
            format!("spawn background flood reader: {error}")
        })?;
    guard.threads.push(reader_handle);

    let writer_stop = Arc::clone(&guard.stop);
    let writer_cancel = cancelled;
    let writer_alive = Arc::clone(&guard.alive);
    let writer_bytes = Arc::clone(&guard.bytes_written);
    let writer_frames = Arc::clone(&guard.frames_written);
    writer_alive.fetch_add(1, Ordering::AcqRel);
    let writer_handle = std::thread::Builder::new()
        .name("bench-stress-bg-tx".into())
        .spawn(move || {
            let _alive = AliveCounter(writer_alive);
            let mut idx = 0_usize;
            while !writer_stop.load(Ordering::Relaxed)
                && !writer_cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                let frame = &payload_frames[idx % payload_frames.len()];
                match writer_stream.write(frame) {
                    Ok(0) => break,
                    Ok(written) => {
                        writer_bytes.fetch_add(written as u64, Ordering::Relaxed);
                        writer_frames.fetch_add(1, Ordering::Relaxed);
                        idx = idx.wrapping_add(1);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|error| {
            guard.alive.fetch_sub(1, Ordering::AcqRel);
            format!("spawn background flood writer: {error}")
        })?;
    guard.threads.push(writer_handle);
    Ok(())
}

#[cfg(not(unix))]
fn start_local_stream_flood(
    guard: &mut BgPaneFloodGuard,
    payload_frames: Vec<Frame>,
    cancelled: Option<Arc<AtomicBool>>,
) -> BenchResult<()> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(16);

    let reader_stop = Arc::clone(&guard.stop);
    let reader_cancel = cancelled.as_ref().map(Arc::clone);
    let reader_alive = Arc::clone(&guard.alive);
    reader_alive.fetch_add(1, Ordering::AcqRel);
    let reader_handle = std::thread::Builder::new()
        .name("bench-stress-bg-rx".into())
        .spawn(move || {
            let _alive = AliveCounter(reader_alive);
            while !reader_stop.load(Ordering::Relaxed)
                && !reader_cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(bytes) => {
                        black_box(bytes);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .map_err(|error| {
            guard.alive.fetch_sub(1, Ordering::AcqRel);
            format!("spawn background flood reader: {error}")
        })?;
    guard.threads.push(reader_handle);

    let writer_stop = Arc::clone(&guard.stop);
    let writer_cancel = cancelled;
    let writer_alive = Arc::clone(&guard.alive);
    let writer_bytes = Arc::clone(&guard.bytes_written);
    let writer_frames = Arc::clone(&guard.frames_written);
    writer_alive.fetch_add(1, Ordering::AcqRel);
    let writer_handle = std::thread::Builder::new()
        .name("bench-stress-bg-tx".into())
        .spawn(move || {
            let _alive = AliveCounter(writer_alive);
            let mut idx = 0_usize;
            while !writer_stop.load(Ordering::Relaxed)
                && !writer_cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                let frame = &payload_frames[idx % payload_frames.len()];
                match tx.try_send(frame.clone()) {
                    Ok(()) => {
                        writer_bytes.fetch_add(frame.len() as u64, Ordering::Relaxed);
                        writer_frames.fetch_add(1, Ordering::Relaxed);
                        idx = idx.wrapping_add(1);
                    }
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        })
        .map_err(|error| {
            guard.alive.fetch_sub(1, Ordering::AcqRel);
            format!("spawn background flood writer: {error}")
        })?;
    guard.threads.push(writer_handle);
    Ok(())
}

/// Headless stress backend that measures real OS loopback echo round-trips and
/// in-process terminal frame ingestion without requiring `/dev/tty`.
pub struct HeadlessStressBackend {
    geometry: Geometry,
    seq: u64,
    stop: Arc<AtomicBool>,
    responder: Option<JoinHandle<()>>,
    #[cfg(unix)]
    client: Option<std::os::unix::net::UnixStream>,
    #[cfg(not(unix))]
    tx: Option<std::sync::mpsc::Sender<[u8; 16]>>,
    #[cfg(not(unix))]
    rx: Option<std::sync::mpsc::Receiver<[u8; 16]>>,
    #[cfg(feature = "internal")]
    grid: bmux_terminal_grid::TerminalGridStream,
}

impl HeadlessStressBackend {
    /// Construct a new headless backend with an OS loopback echo responder thread.
    ///
    /// # Errors
    /// Returns an error if the loopback stream or echo responder thread cannot be created.
    pub fn new(geometry: Geometry) -> BenchResult<Self> {
        #[cfg(feature = "internal")]
        let grid = bmux_terminal_grid::TerminalGridStream::new(
            geometry.columns,
            geometry.rows,
            bmux_terminal_grid::GridLimits::default(),
        )
        .map_err(|error| format!("create headless terminal grid: {error}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let responder_stop = Arc::clone(&stop);

        #[cfg(unix)]
        {
            use std::os::unix::net::UnixStream;
            let (client, mut server) =
                UnixStream::pair().map_err(|error| format!("create echo loopback: {error}"))?;
            let _ = server.set_read_timeout(Some(Duration::from_millis(20)));
            let _ = server.set_write_timeout(Some(Duration::from_millis(20)));
            let responder = std::thread::Builder::new()
                .name("bench-stress-echo".into())
                .spawn(move || {
                    let mut packet = [0_u8; 16];
                    while !responder_stop.load(Ordering::Relaxed) {
                        match server.read_exact(&mut packet) {
                            Ok(()) => {
                                if server.write_all(&packet).is_err() {
                                    break;
                                }
                            }
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) => {}
                            Err(_) => break,
                        }
                    }
                })
                .map_err(|error| format!("spawn echo loopback responder: {error}"))?;
            Ok(Self {
                geometry,
                seq: 0,
                stop,
                responder: Some(responder),
                client: Some(client),
                #[cfg(feature = "internal")]
                grid,
            })
        }

        #[cfg(not(unix))]
        {
            let (req_tx, req_rx) = std::sync::mpsc::channel::<[u8; 16]>();
            let (rep_tx, rep_rx) = std::sync::mpsc::channel::<[u8; 16]>();
            let responder = std::thread::Builder::new()
                .name("bench-stress-echo".into())
                .spawn(move || {
                    while !responder_stop.load(Ordering::Relaxed) {
                        match req_rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(packet) => {
                                if rep_tx.send(packet).is_err() {
                                    break;
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
                .map_err(|error| format!("spawn echo loopback responder: {error}"))?;
            Ok(Self {
                geometry,
                seq: 0,
                stop,
                responder: Some(responder),
                tx: Some(req_tx),
                rx: Some(rep_rx),
                #[cfg(feature = "internal")]
                grid,
            })
        }
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        if let Some(client) = self.client.take() {
            let _ = client.shutdown(std::net::Shutdown::Both);
        }
        #[cfg(not(unix))]
        {
            self.tx.take();
            self.rx.take();
        }
        if let Some(handle) = self.responder.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HeadlessStressBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Backend for HeadlessStressBackend {
    fn geometry(&mut self) -> BenchResult<Geometry> {
        Ok(self.geometry)
    }

    fn write(&mut self, bytes: &[u8], _timeout: Duration) -> BenchResult<()> {
        #[cfg(feature = "internal")]
        {
            self.grid.process(black_box(bytes));
            black_box(self.grid.grid());
        }
        #[cfg(not(feature = "internal"))]
        {
            black_box(bytes);
        }
        Ok(())
    }

    fn probe(&mut self, timeout: Duration) -> BenchResult<Option<Duration>> {
        self.seq = self.seq.wrapping_add(1);
        let mut outbound = [0_u8; 16];
        outbound[..8].copy_from_slice(&self.seq.to_le_bytes());
        outbound[8..].copy_from_slice(&ECHO_MAGIC.to_le_bytes());
        let started = Instant::now();

        #[cfg(unix)]
        {
            let Some(client) = self.client.as_mut() else {
                return Ok(None);
            };
            let _ = client.set_write_timeout(Some(timeout));
            let _ = client.set_read_timeout(Some(timeout));
            if client.write_all(&outbound).is_err() {
                return Ok(None);
            }
            let mut inbound = [0_u8; 16];
            match client.read_exact(&mut inbound) {
                Ok(()) if inbound == outbound => Ok(Some(started.elapsed())),
                Ok(()) => Err("loopback echo probe sequence mismatch".into()),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(format!("loopback echo probe failed: {error}")),
            }
        }

        #[cfg(not(unix))]
        {
            let (Some(tx), Some(rx)) = (self.tx.as_ref(), self.rx.as_ref()) else {
                return Ok(None);
            };
            if tx.send(outbound).is_err() {
                return Ok(None);
            }
            match rx.recv_timeout(timeout) {
                Ok(inbound) if inbound == outbound => Ok(Some(started.elapsed())),
                Ok(_) => Err("loopback echo probe sequence mismatch".into()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            }
        }
    }

    fn restore(&mut self) -> BenchResult<()> {
        self.shutdown();
        Ok(())
    }
}

/// Drop guard for the dedicated wakeup-jitter sampler thread.
struct JitterSamplerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<f64>>>,
}

impl JitterSamplerGuard {
    fn start(
        interval: Duration,
        deadline: Instant,
        cancelled: Arc<AtomicBool>,
    ) -> BenchResult<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("bench-stress-jitter".into())
            .spawn(move || {
                let mut samples_ms = Vec::new();
                while !worker_stop.load(Ordering::Relaxed)
                    && !cancelled.load(Ordering::Relaxed)
                    && Instant::now() < deadline
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining < interval {
                        break;
                    }
                    let start = Instant::now();
                    std::thread::sleep(interval);
                    let elapsed = start.elapsed();
                    if worker_stop.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    let jitter = elapsed.saturating_sub(interval);
                    samples_ms.push(jitter.as_secs_f64() * 1_000.0);
                }
                samples_ms
            })
            .map_err(|error| format!("spawn wakeup jitter sampler: {error}"))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    fn stop(mut self) -> Vec<f64> {
        self.stop.store(true, Ordering::Release);
        self.handle
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for JitterSamplerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Drop guard ensuring terminal alt-screen/cursor/termios cleanup always runs.
struct TerminalSessionGuard<'a, B: Backend> {
    backend: &'a mut B,
    alt_screen_entered: bool,
    restored: bool,
}

impl<'a, B: Backend> TerminalSessionGuard<'a, B> {
    fn new(backend: &'a mut B, enter_alt_screen: bool) -> BenchResult<Self> {
        let mut guard = Self {
            backend,
            alt_screen_entered: false,
            restored: false,
        };
        if enter_alt_screen {
            guard.backend.write(b"\x1b[?1049h\x1b[?25l", IO_TIMEOUT)?;
            guard.alt_screen_entered = true;
        }
        Ok(guard)
    }

    fn finish(mut self) -> BenchResult<()> {
        let exit_res = if self.alt_screen_entered {
            self.alt_screen_entered = false;
            self.backend.write(b"\x1b[?25h\x1b[?1049l", IO_TIMEOUT)
        } else {
            Ok(())
        };
        let restore_res = if self.restored {
            Ok(())
        } else {
            self.restored = true;
            self.backend.restore()
        };
        match (exit_res, restore_res) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err),
            (Err(a), Err(b)) => Err(format!("{a}; terminal restoration: {b}")),
        }
    }
}

impl<B: Backend> Drop for TerminalSessionGuard<'_, B> {
    fn drop(&mut self) {
        if self.alt_screen_entered {
            self.alt_screen_entered = false;
            let _ = self.backend.write(b"\x1b[?25h\x1b[?1049l", IO_TIMEOUT);
        }
        if !self.restored {
            self.restored = true;
            let _ = self.backend.restore();
        }
    }
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}

fn sleep_interruptible(until: Instant, cancelled: &AtomicBool) {
    while !cancelled.load(Ordering::Relaxed) {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(SLEEP_SLICE));
    }
}

/// Run the full heavy-load responsiveness stress harness against `backend`.
///
/// # Errors
/// Returns an error if configuration validation fails, `frames` is empty, worker threads
/// or background processes fail to launch, backend I/O fails, or `replay_log` cannot be read.
pub fn run_stress(
    backend: &mut impl Backend,
    config: StressConfig,
    frames: &[Frame],
    replay_log: Option<&Path>,
    cancelled: &Arc<AtomicBool>,
) -> BenchResult<StressReport> {
    config.validate()?;
    if frames.is_empty() {
        return Err("stress corpus must contain at least one frame".into());
    }

    let mut warnings = Vec::new();
    let started = Instant::now();
    let duration = Duration::from_millis(config.duration_ms);
    let deadline = started
        .checked_add(duration)
        .ok_or("stress duration deadline overflow")?;

    let cpu_guard =
        CpuLoadGuard::spawn(config.cpu_workers, config.seed, Some(Arc::clone(cancelled)))?;
    let bg_guard = BgPaneFloodGuard::start(
        &BgFloodConfig {
            enabled: config.bg_pane_flood,
            tty_target: config.bg_pane_tty.as_ref().map(PathBuf::from),
            command: config.bg_pane_cmd.clone(),
            geometry: config.geometry,
            seed: config.seed,
        },
        Some(Arc::clone(cancelled)),
    )?;

    let jitter_guard = JitterSamplerGuard::start(
        Duration::from_millis(config.wakeup_interval_ms),
        deadline,
        Arc::clone(cancelled),
    )?;

    let enter_alt_screen = config.mode == StressMode::Tty;
    let session = TerminalSessionGuard::new(backend, enter_alt_screen)?;

    let frame_tick = Duration::from_secs(1) / config.fps.max(1);
    let probe_interval = Duration::from_millis(config.probe_interval_ms);

    let mut input_samples_ms = Vec::new();
    let mut input_timeouts = 0_usize;
    let mut probe_disabled_warned = false;

    let mut frame_samples_ms = Vec::new();
    let mut missed_frames = 0_usize;
    let mut written_frames = BTreeMap::<u64, u128>::new();

    let mut frame_index = 0_u64;
    let mut probe_index = 0_u64;
    let mut next_frame_due = Instant::now();
    let mut next_probe_due = Instant::now();

    while !cancelled.load(Ordering::Relaxed) && Instant::now() < deadline {
        let now = Instant::now();
        let next_event = next_frame_due.min(next_probe_due).min(deadline);
        if next_event > now {
            sleep_interruptible(next_event, cancelled);
        }
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }

        let now = Instant::now();
        if now >= next_frame_due {
            let wake_lag = now.saturating_duration_since(next_frame_due);
            if wake_lag >= frame_tick {
                missed_frames += 1;
            }
            let frame = &frames[(frame_index as usize) % frames.len()];
            let at = now_ns();
            let marked = corpus::with_marker(frame, &bmux_replay_marker::marker(frame_index, at));
            let write_start = Instant::now();
            session.backend.write(&marked, IO_TIMEOUT)?;
            let delivery = wake_lag.saturating_add(write_start.elapsed());
            frame_samples_ms.push(delivery.as_secs_f64() * 1_000.0);
            written_frames.insert(frame_index, at);
            frame_index = frame_index.wrapping_add(1);
            next_frame_due = (next_frame_due + frame_tick).max(Instant::now());
        }

        if !cancelled.load(Ordering::Relaxed)
            && Instant::now() < deadline
            && Instant::now() >= next_probe_due
        {
            probe_index = probe_index.wrapping_add(1);
            let probe_start = Instant::now();
            if config.mode == StressMode::Tty {
                let marker = format!("\x1b[1;1H\x1b[Kbmux-bench stress probe #{probe_index}");
                session.backend.write(marker.as_bytes(), IO_TIMEOUT)?;
            }
            match session.backend.probe(PROBE_TIMEOUT)? {
                Some(_) => {
                    input_samples_ms.push(probe_start.elapsed().as_secs_f64() * 1_000.0);
                }
                None => {
                    input_timeouts += 1;
                    if !probe_disabled_warned {
                        probe_disabled_warned = true;
                        warnings.push(
                            "Input-to-echo probe timed out or is unsupported on this terminal."
                                .into(),
                        );
                    }
                }
            }
            next_probe_due = Instant::now() + probe_interval;
        }
    }

    let was_cancelled = cancelled.load(Ordering::Relaxed);
    if replay_log.is_some() && !was_cancelled {
        sleep_interruptible(Instant::now() + REPLAY_SETTLE_DELAY, cancelled);
    }

    // Stop all load generators and restore terminal before post-processing.
    let jitter_samples_ms = jitter_guard.stop();
    let bg_flood = bg_guard.stop();
    let cpu_load = cpu_guard.stop();
    session.finish()?;

    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;

    let input_source = match config.mode {
        StressMode::Tty => "tty_dsr_echo",
        StressMode::Headless => "loopback_echo",
    };
    let input_echo = ProbeResult {
        source: input_source.into(),
        stats: LatencyStats::from_samples_ms(&input_samples_ms),
        timeouts: input_timeouts,
        missed_frames: 0,
        host_presentations: None,
    };

    let wakeup_jitter = ProbeResult {
        source: format!("thread_sleep_{}ms", config.wakeup_interval_ms),
        stats: LatencyStats::from_samples_ms(&jitter_samples_ms),
        timeouts: 0,
        missed_frames: 0,
        host_presentations: None,
    };

    let frame_delivery = if let Some(log_path) = replay_log {
        let log_text = std::fs::read_to_string(log_path)
            .map_err(|error| format!("read replay log {}: {error}", log_path.display()))?;
        let parsed = parse_replay_log_latencies(&log_text, &written_frames);
        if parsed.latencies_ms.is_empty() && !written_frames.is_empty() {
            warnings.push(format!(
                "No replay markers from this run were found in {}; confirm the attach client ran with BMUX_REPLAY_LOG pointing to this file.",
                log_path.display()
            ));
        }
        ProbeResult {
            source: "replay_log_e2e".into(),
            stats: LatencyStats::from_samples_ms(&parsed.latencies_ms),
            timeouts: 0,
            missed_frames: parsed.missing_frames,
            host_presentations: Some(parsed.presentations),
        }
    } else {
        let source = match config.mode {
            StressMode::Tty => "tty_frame_write",
            StressMode::Headless => {
                if cfg!(feature = "internal") {
                    "grid_frame_ingest"
                } else {
                    "frame_pacing_sink"
                }
            }
        };
        ProbeResult {
            source: source.into(),
            stats: LatencyStats::from_samples_ms(&frame_samples_ms),
            timeouts: 0,
            missed_frames,
            host_presentations: None,
        }
    };

    let budgets = evaluate_budgets(
        &config.budgets,
        Some(&input_echo.stats),
        Some(&wakeup_jitter.stats),
        Some(&frame_delivery.stats),
    );

    Ok(StressReport {
        schema_version: SCHEMA_VERSION,
        status: if was_cancelled {
            StressStatus::Cancelled
        } else {
            StressStatus::Complete
        },
        elapsed_ms,
        config,
        cpu_load,
        bg_flood,
        input_echo,
        wakeup_jitter,
        frame_delivery,
        budgets,
        warnings,
    })
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= MIB {
        format!("{:.2} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn status_tag(status: BudgetStatus) -> &'static str {
    match status {
        BudgetStatus::Pass => "PASS",
        BudgetStatus::Fail => "FAIL",
        BudgetStatus::Skipped => "SKIP",
    }
}

/// Render a human-readable summary table with p50/p95/p99/max latencies and
/// budget pass/fail indicators.
#[must_use]
pub fn format_human_report(report: &StressReport) -> String {
    let mut out = String::new();
    let status_label = match report.status {
        StressStatus::Complete => "Complete",
        StressStatus::Cancelled => "Cancelled",
    };
    let mode_label = match report.config.mode {
        StressMode::Tty => "tty",
        StressMode::Headless => "headless",
    };
    let bg_desc = if report.bg_flood.enabled {
        let mode = match report.bg_flood.mode {
            BgFloodMode::Disabled => "disabled",
            BgFloodMode::LocalStream => "local_stream",
            BgFloodMode::TtyTarget => "tty_target",
            BgFloodMode::ChildCommand => "child_command",
        };
        if report.bg_flood.bytes_written > 0 {
            format!(
                "{mode} ({}, {} frames)",
                format_bytes(report.bg_flood.bytes_written),
                report.bg_flood.frames_written
            )
        } else {
            mode.to_string()
        }
    } else {
        "off".to_string()
    };

    let _ = writeln!(
        out,
        "BMUX Heavy-Load Stress Summary ({status_label}, {:.2}s)",
        report.elapsed_ms / 1_000.0
    );
    let _ = writeln!(
        out,
        "  Mode: {mode_label} ({}x{}) | CPU workers: {} ({} work units) | BG pane flood: {bg_desc}",
        report.config.geometry.columns,
        report.config.geometry.rows,
        report.cpu_load.workers,
        report.cpu_load.total_work_units,
    );
    let _ = writeln!(
        out,
        "  Corpus: {} @ {} fps | Seed: {}",
        report.config.corpus_name, report.config.fps, report.config.seed
    );
    out.push('\n');
    let _ = writeln!(
        out,
        "{:<16} {:<18} {:>6} {:>9} {:>9} {:>9} {:>9}  {:<13} Result",
        "Probe", "Source", "n", "p50 ms", "p95 ms", "p99 ms", "max ms", "Budget (p99)"
    );
    out.push_str(&"-".repeat(104));
    out.push('\n');

    let rows: [(&str, &ProbeResult, &BudgetCheck); 3] = [
        (
            "Input-to-echo",
            &report.input_echo,
            &report.budgets.checks[0],
        ),
        (
            "Wakeup jitter",
            &report.wakeup_jitter,
            &report.budgets.checks[1],
        ),
        (
            "Frame delivery",
            &report.frame_delivery,
            &report.budgets.checks[2],
        ),
    ];

    for (label, probe, check) in rows {
        let budget_text = format!("<= {:.2} ms", check.budget_ms);
        if probe.stats.count == 0 {
            let _ = writeln!(
                out,
                "{:<16} {:<18} {:>6} {:>9} {:>9} {:>9} {:>9}  {:<13} {}",
                label,
                probe.source,
                0,
                "-",
                "-",
                "-",
                "-",
                budget_text,
                status_tag(check.status),
            );
        } else {
            let _ = writeln!(
                out,
                "{:<16} {:<18} {:>6} {:>9.2} {:>9.2} {:>9.2} {:>9.2}  {:<13} {}",
                label,
                probe.source,
                probe.stats.count,
                probe.stats.p50_ms,
                probe.stats.p95_ms,
                probe.stats.p99_ms,
                probe.stats.max_ms,
                budget_text,
                status_tag(check.status),
            );
        }
    }

    if let Some(presentations) = report.frame_delivery.host_presentations {
        let _ = writeln!(
            out,
            "\nReplay log frames: {} shown across {presentations} host presentations ({} missing)",
            report.frame_delivery.stats.count, report.frame_delivery.missed_frames
        );
    } else if report.frame_delivery.missed_frames > 0 || report.input_echo.timeouts > 0 {
        let _ = writeln!(
            out,
            "\nDiagnostics: {} input probe timeouts, {} frame pacing misses",
            report.input_echo.timeouts, report.frame_delivery.missed_frames
        );
    }

    let passed = report.budgets.passed_count();
    let failed = report.budgets.failed_count();
    let skipped = report.budgets.skipped_count();
    let total = report.budgets.checks.len();
    let overall = if report.budgets.all_passed {
        "PASS"
    } else {
        "FAIL"
    };
    let _ = writeln!(
        out,
        "\nOverall budget status: {overall} ({passed}/{total} passed, {failed} failed, {skipped} skipped)"
    );

    if !report.warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for warning in &report.warnings {
            let _ = writeln!(out, "  - {warning}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_handles_empty_single_and_ranked_distributions() {
        assert_eq!(percentile(&[], 50), 0.0);
        assert_eq!(percentile(&[], 99), 0.0);
        assert_eq!(percentile(&[4.25], 0), 4.25);
        assert_eq!(percentile(&[4.25], 50), 4.25);
        assert_eq!(percentile(&[4.25], 95), 4.25);
        assert_eq!(percentile(&[4.25], 99), 4.25);
        assert_eq!(percentile(&[4.25], 100), 4.25);

        let one_to_hundred: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&one_to_hundred, 0), 1.0);
        assert_eq!(percentile(&one_to_hundred, 50), 50.0);
        assert_eq!(percentile(&one_to_hundred, 95), 95.0);
        assert_eq!(percentile(&one_to_hundred, 99), 99.0);
        assert_eq!(percentile(&one_to_hundred, 100), 100.0);
        assert_eq!(percentile(&one_to_hundred, 250), 100.0);
    }

    #[test]
    fn latency_stats_sorts_filters_non_finite_and_computes_percentiles() {
        let stats = LatencyStats::from_samples_ms(&[
            10.0,
            f64::NAN,
            1.0,
            5.0,
            f64::INFINITY,
            2.0,
            -0.5,
            8.0,
        ]);
        // Filtered & clamped sorted: [0.0, 1.0, 2.0, 5.0, 8.0, 10.0]
        assert_eq!(stats.count, 6);
        assert_eq!(stats.min_ms, 0.0);
        assert_eq!(stats.p50_ms, 2.0);
        assert_eq!(stats.p95_ms, 10.0);
        assert_eq!(stats.p99_ms, 10.0);
        assert_eq!(stats.max_ms, 10.0);
        assert!((stats.mean_ms - (26.0 / 6.0)).abs() < 1e-9);

        let empty = LatencyStats::from_samples_ms(&[f64::NAN, f64::NEG_INFINITY]);
        assert_eq!(empty, LatencyStats::default());
    }

    #[test]
    fn budget_evaluation_classifies_pass_fail_and_skipped() {
        let budgets = StressBudgets {
            input_p99_ms: 5.0,
            wakeup_jitter_p99_ms: 10.0,
            frame_p99_ms: 16.0,
        };
        let passing_input = LatencyStats::from_samples_ms(&[1.0, 2.0, 5.0]);
        let passing_jitter = LatencyStats::from_samples_ms(&[0.5, 4.0, 9.9]);
        let passing_frame = LatencyStats::from_samples_ms(&[2.0, 8.0, 16.0]);

        let eval = evaluate_budgets(
            &budgets,
            Some(&passing_input),
            Some(&passing_jitter),
            Some(&passing_frame),
        );
        assert!(eval.all_passed);
        assert_eq!(eval.passed_count(), 3);
        assert_eq!(eval.failed_count(), 0);
        assert_eq!(eval.skipped_count(), 0);

        let failing_input = LatencyStats::from_samples_ms(&[1.0, 5.01]);
        let empty = LatencyStats::default();
        let eval_fail = evaluate_budgets(
            &budgets,
            Some(&failing_input),
            Some(&empty),
            Some(&passing_frame),
        );
        assert!(!eval_fail.all_passed);
        assert_eq!(eval_fail.checks[0].status, BudgetStatus::Fail);
        assert_eq!(eval_fail.checks[1].status, BudgetStatus::Skipped);
        assert_eq!(eval_fail.checks[2].status, BudgetStatus::Pass);
        assert_eq!(eval_fail.passed_count(), 1);
        assert_eq!(eval_fail.failed_count(), 1);
        assert_eq!(eval_fail.skipped_count(), 1);
    }

    #[test]
    fn cpu_load_guard_zero_workers_is_baseline_noop() {
        let guard = CpuLoadGuard::spawn(0, 42, None).unwrap();
        assert_eq!(guard.worker_count(), 0);
        assert_eq!(guard.alive_count(), 0);
        let summary = guard.stop();
        assert_eq!(summary.workers, 0);
        assert_eq!(summary.total_work_units, 0);
    }

    #[test]
    fn cpu_load_guard_cleans_up_on_stop_drop_and_cancel() {
        // Explicit stop path
        let guard = CpuLoadGuard::spawn(2, 7, None).unwrap();
        assert_eq!(guard.worker_count(), 2);
        assert_eq!(guard.alive_count(), 2);
        std::thread::sleep(Duration::from_millis(15));
        let summary = guard.stop();
        assert_eq!(summary.workers, 2);
        assert!(summary.total_work_units > 0);

        // Drop guard path (simulating early return / error / panic unwind)
        let alive_ref = {
            let guard = CpuLoadGuard::spawn(2, 9, None).unwrap();
            let alive = Arc::clone(&guard.alive);
            assert_eq!(alive.load(Ordering::Acquire), 2);
            std::thread::sleep(Duration::from_millis(10));
            drop(guard);
            alive
        };
        assert_eq!(alive_ref.load(Ordering::Acquire), 0);

        // External cancellation flag stops workers promptly
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = CpuLoadGuard::spawn(2, 11, Some(Arc::clone(&cancelled))).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        cancelled.store(true, Ordering::Release);
        let summary = guard.stop();
        assert_eq!(summary.workers, 2);
    }

    #[test]
    fn bg_pane_flood_guard_cleans_up_local_stream_and_child_command() {
        // Disabled mode is a no-op
        let disabled = BgPaneFloodGuard::start(
            &BgFloodConfig {
                enabled: false,
                tty_target: None,
                command: None,
                geometry: Geometry::default(),
                seed: 1,
            },
            None,
        )
        .unwrap();
        assert_eq!(disabled.mode(), BgFloodMode::Disabled);
        assert_eq!(disabled.alive_count(), 0);
        let summary = disabled.stop();
        assert!(!summary.enabled);
        assert_eq!(summary.bytes_written, 0);

        // Local stream flood runs and cleans up on drop
        let alive_ref = {
            let guard = BgPaneFloodGuard::start(
                &BgFloodConfig {
                    enabled: true,
                    tty_target: None,
                    command: None,
                    geometry: Geometry::default(),
                    seed: 3,
                },
                None,
            )
            .unwrap();
            assert_eq!(guard.mode(), BgFloodMode::LocalStream);
            let alive = Arc::clone(&guard.alive);
            std::thread::sleep(Duration::from_millis(25));
            let summary = guard.stop();
            assert!(summary.enabled);
            assert!(summary.bytes_written > 0);
            assert!(summary.frames_written > 0);
            alive
        };
        assert_eq!(alive_ref.load(Ordering::Acquire), 0);

        // Child command flood is killed and reaped on drop
        let guard = BgPaneFloodGuard::start(
            &BgFloodConfig {
                enabled: true,
                tty_target: None,
                command: Some("sleep 30".into()),
                geometry: Geometry::default(),
                seed: 1,
            },
            None,
        )
        .unwrap();
        assert_eq!(guard.mode(), BgFloodMode::ChildCommand);
        let summary = guard.stop();
        assert!(summary.enabled);
        assert_eq!(summary.mode, BgFloodMode::ChildCommand);
    }

    #[test]
    fn parse_replay_log_matches_only_current_runs_frames() {
        let written = BTreeMap::from([(0, 1_000_000), (1, 2_000_000), (2, 3_000_000)]);
        let log = "C 0 1000000 2000000 2000000 3000000\n\
                   C 1 999 0 0 4000000\n\
                   garbage\n\
                   S 2 3000000 4000000\n\
                   C 2 3000000 4000000 4000000 5000000\n\
                   C 1 2000000 3000000 3000000 5000000\n";
        let result = parse_replay_log_latencies(log, &written);
        assert_eq!(result.latencies_ms, [2.0, 2.0, 3.0]);
        assert_eq!(result.presentations, 2);
        assert_eq!(result.missing_frames, 0);
    }

    #[test]
    fn headless_stress_run_completes_and_formats_report() {
        let mut backend = HeadlessStressBackend::new(Geometry::default()).unwrap();
        let frames = corpus::su_scroll((80, 24), 4);
        let config = StressConfig {
            duration_ms: 150,
            cpu_workers: 1,
            bg_pane_flood: true,
            mode: StressMode::Headless,
            probe_interval_ms: 25,
            wakeup_interval_ms: 10,
            fps: 60,
            ..StressConfig::default()
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let report = run_stress(&mut backend, config, &frames, None, &cancelled).unwrap();
        assert_eq!(report.status, StressStatus::Complete);
        assert_eq!(report.cpu_load.workers, 1);
        assert!(report.cpu_load.total_work_units > 0);
        assert!(report.bg_flood.enabled);
        assert!(report.bg_flood.bytes_written > 0);
        assert!(report.input_echo.stats.count > 0);
        assert!(report.wakeup_jitter.stats.count > 0);
        assert!(report.frame_delivery.stats.count > 0);

        let table = format_human_report(&report);
        assert!(table.contains("BMUX Heavy-Load Stress Summary"));
        assert!(table.contains("Input-to-echo"));
        assert!(table.contains("Wakeup jitter"));
        assert!(table.contains("Frame delivery"));
        assert!(table.contains("Overall budget status:"));

        // Round-trip JSON serialization
        let json = serde_json::to_string(&report).unwrap();
        let decoded: StressReport = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.status, StressStatus::Complete);
        assert_eq!(decoded.budgets.checks.len(), 3);
    }

    #[test]
    fn pre_cancelled_stress_run_exits_immediately_as_cancelled() {
        let mut backend = HeadlessStressBackend::new(Geometry::default()).unwrap();
        let frames = corpus::su_scroll((80, 24), 2);
        let config = StressConfig {
            duration_ms: 5_000,
            cpu_workers: 1,
            bg_pane_flood: false,
            mode: StressMode::Headless,
            ..StressConfig::default()
        };
        let cancelled = Arc::new(AtomicBool::new(true));
        let started = Instant::now();
        let report = run_stress(&mut backend, config, &frames, None, &cancelled).unwrap();
        assert_eq!(report.status, StressStatus::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
