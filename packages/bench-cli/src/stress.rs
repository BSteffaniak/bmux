//! `bmux-bench stress`: heavy-load responsiveness harness frontend.

use crate::args::{StressArgs, StressModeArg};
use crate::{emit, emit_json, signals};
use bmux_bench::corpus::{self, Frame};
use bmux_bench::model::Geometry;
use bmux_bench::runner::Backend;
use bmux_bench::stress::{
    self, HeadlessStressBackend, StressBudgets, StressConfig, StressMode, StressReport,
    StressStatus,
};
use bmux_bench::terminal::TerminalBackend;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const GENERATED_CYCLE_FRAMES: usize = 32;

const KNOWN_GENERATED_CORPORA: &[&str] = &[
    "su-scroll",
    "region-linefeed",
    "full-repaint",
    "plain-stream",
    "unclosed-sync",
];

pub(crate) fn resolve_config(args: &StressArgs) -> Result<StressConfig, String> {
    if args.duration_secs == 0 || args.duration_secs > 3_600 {
        return Err(format!(
            "duration_secs must be between 1 and 3600 (got {})",
            args.duration_secs
        ));
    }
    let corpus_name = if let Some(path) = &args.corpus {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("custom")
            .to_string()
    } else {
        let name = args.generated.as_deref().unwrap_or("su-scroll");
        if !KNOWN_GENERATED_CORPORA.contains(&name) {
            return Err(format!(
                "unknown generated corpus '{name}' (expected one of: {})",
                KNOWN_GENERATED_CORPORA.join(", ")
            ));
        }
        name.to_string()
    };

    let bg_pane_flood =
        args.bg_pane_flood || args.bg_pane_tty.is_some() || args.bg_pane_cmd.is_some();

    let mode = match args.mode {
        StressModeArg::Tty => StressMode::Tty,
        StressModeArg::Auto | StressModeArg::Headless => StressMode::Headless,
    };

    let config = StressConfig {
        duration_ms: args.duration_secs.saturating_mul(1_000),
        cpu_workers: args.cpu_workers.unwrap_or_else(stress::default_cpu_workers),
        bg_pane_flood,
        bg_pane_tty: args
            .bg_pane_tty
            .as_ref()
            .map(|path| path.display().to_string()),
        bg_pane_cmd: args.bg_pane_cmd.clone(),
        mode,
        probe_interval_ms: args.probe_interval_ms,
        wakeup_interval_ms: args.wakeup_interval_ms,
        fps: args.fps,
        corpus_name,
        geometry: Geometry::default(),
        seed: args.seed,
        budgets: StressBudgets {
            input_p99_ms: args.budget_input_p99_ms,
            wakeup_jitter_p99_ms: args.budget_jitter_p99_ms,
            frame_p99_ms: args.budget_frame_p99_ms,
        },
    };
    config.validate()?;
    Ok(config)
}

fn load_frames(args: &StressArgs, geometry: Geometry) -> Result<Vec<Frame>, String> {
    if let Some(path) = &args.corpus {
        return corpus::read(path).map_err(|error| format!("read {}: {error}", path.display()));
    }
    let name = args.generated.as_deref().unwrap_or("su-scroll");
    corpus::generated((geometry.columns, geometry.rows), GENERATED_CYCLE_FRAMES)
        .into_iter()
        .find(|corpus| corpus.name == name)
        .map(|corpus| corpus.frames)
        .ok_or_else(|| format!("unknown generated corpus: {name}"))
}

pub(crate) fn execute_stress(args: &StressArgs) -> Result<u8, String> {
    // Reject malformed arguments before acquiring process-wide signal ownership.
    resolve_config(args)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut guard = signals::Guard::install(Arc::clone(&cancelled))?;
    let result = execute_stress_with_cancel(args, cancelled, true);
    match (result, guard.restore()) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(format!("{error}; {cleanup}")),
    }
}

pub(crate) fn execute_stress_with_cancel(
    args: &StressArgs,
    cancelled: Arc<AtomicBool>,
    scoped: bool,
) -> Result<u8, String> {
    let mut config = resolve_config(args)?;
    let mut extra_warnings = Vec::new();

    let mut report: StressReport = match args.mode {
        StressModeArg::Tty => {
            let mut backend = TerminalBackend::open()?;
            config.mode = StressMode::Tty;
            config.geometry = backend.geometry()?;
            let frames = load_frames(args, config.geometry)?;
            stress::run_stress(
                &mut backend,
                config,
                &frames,
                args.replay_log.as_deref(),
                &cancelled,
            )?
        }
        StressModeArg::Headless => {
            config.mode = StressMode::Headless;
            let mut backend = HeadlessStressBackend::new(config.geometry)?;
            let frames = load_frames(args, config.geometry)?;
            stress::run_stress(
                &mut backend,
                config,
                &frames,
                args.replay_log.as_deref(),
                &cancelled,
            )?
        }
        StressModeArg::Auto => match TerminalBackend::open() {
            Ok(mut backend) => {
                config.mode = StressMode::Tty;
                config.geometry = backend.geometry()?;
                let frames = load_frames(args, config.geometry)?;
                stress::run_stress(
                    &mut backend,
                    config,
                    &frames,
                    args.replay_log.as_deref(),
                    &cancelled,
                )?
            }
            Err(tty_error) => {
                extra_warnings.push(format!(
                    "No controlling terminal ({tty_error}); ran in headless loopback mode (use --mode tty to require a terminal)."
                ));
                config.mode = StressMode::Headless;
                let mut backend = HeadlessStressBackend::new(config.geometry)?;
                let frames = load_frames(args, config.geometry)?;
                stress::run_stress(
                    &mut backend,
                    config,
                    &frames,
                    args.replay_log.as_deref(),
                    &cancelled,
                )?
            }
        },
    };

    if scoped {
        signals::refresh(&cancelled);
    }
    if cancelled.load(Ordering::Relaxed) {
        report.status = StressStatus::Cancelled;
    }
    report.warnings.extend(extra_warnings);

    if args.json {
        emit_json(serde_json::to_string_pretty(&report))?;
    } else {
        emit(&stress::format_human_report(&report))?;
    }

    Ok(match report.status {
        StressStatus::Cancelled => 130,
        StressStatus::Complete if report.budgets.all_passed => 0,
        StressStatus::Complete => 1,
    })
}
