use bmux_cli_args::{Args, Command as CliCommand, Error, Matches, Parser};
use std::path::PathBuf;

bmux_cli_args::args! {
#[derive(Debug)]
pub(crate) struct Cli {
    pub command: Command [subcommand],
}
}

impl Parser for Cli {
    fn command() -> CliCommand {
        <Self as Args>::augment_args(
            CliCommand::new("bmux-bench")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Portable terminal benchmarks; write acceptance is not visible rendering"),
        )
    }
}

bmux_cli_args::subcommands! {
#[derive(Debug)]
pub(crate) enum Command {
    /// List deterministic benchmark cases without opening a terminal.
    List {
        json: bool [.long()],
    } [],
    /// Describe one case and its measurement limitations.
    Explain {
        case: String [],
        json: bool [.long()],
    } [],
    /// Measure the controlling terminal (/dev/tty); never uses stdout as a sink.
    Run(RunArgs) [],
    /// Compare two versioned artifact bundles.
    Compare {
        base: PathBuf [],
        candidate: PathBuf [],
        json: bool [.long()],
    } [],
    /// Play a frame corpus into this terminal at a fixed rate; inside a BMUX pane whose attach
    /// client runs with BMUX_REPLAY_LOG, report end-to-end latency per frame.
    Replay(ReplayArgs) [],
    /// Reproduce heavy host/pane load and measure input-to-echo, scheduler wakeup jitter, and
    /// frame delivery latencies against responsiveness budgets.
    Stress(StressArgs) [],
    /// Render a stored run without opening a terminal.
    Report {
        run: PathBuf [],
        format: ReportFormat [.long().default_value("markdown")],
    } [],
}
}

bmux_cli_args::value_enum! {
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReportFormat {
    Markdown,
    Json,
}
}

bmux_cli_args::args! {
#[derive(Debug)]
pub(crate) struct RunArgs {
    /// Built-in or configured profile (default: quick).
    pub profile: String [.long().default_value("quick")],
    /// Suite or catalog category; repeat to select several.
    pub category: Vec<String> [.long()],
    /// Exact case identifier; repeat to select several.
    pub cases: Vec<String> [.long_named("case").value_name("CASE")],
    pub samples: Option<usize> [.long()],
    /// Strict TOML profile configuration.
    pub config: Option<PathBuf> [.long()],
    pub label: String [.long().default_value("")],
    /// Destination artifact bundle directory (default: bmux-bench-results/<run-id>).
    pub output: Option<PathBuf> [.long().conflicts_with("no_artifacts")],
    /// Explicitly disable artifact retention.
    pub no_artifacts: bool [.long().conflicts_with("output")],
    pub internal: InternalFlag [flatten],
    pub plugin: PluginFlag [flatten],
    /// Disable inline decoration (real-terminal measurements still require a tty).
    pub plain: bool [.long()],
    /// Emit exactly one RunRecord JSON value on stdout; benchmark writes go to /dev/tty.
    pub json: bool [.long()],
    pub seed: Option<u64> [.long()],
    pub columns: Option<u16> [.long()],
    pub rows: Option<u16> [.long()],
    /// Request cursor-position response timing, not a rendering fence.
    pub probe: Option<bool> [.long().num_args(0, 1).default_missing_value("true").require_equals(true)],
    /// Explicitly enable/disable synchronized-update workloads; not auto-detected.
    pub synchronized_updates: Option<bool> [.long().num_args(0, 1).default_missing_value("true").require_equals(true)],
}
}

/// `--internal`: benchmark in-process BMUX primitives without opening a
/// terminal. Declared only with the `internal` feature; otherwise the flag is
/// unknown and this is always false.
#[derive(Debug, Clone, Copy)]
// Read only by the `internal` feature's code paths.
#[cfg_attr(not(feature = "internal"), allow(dead_code))]
pub(crate) struct InternalFlag(pub bool);

impl Args for InternalFlag {
    fn augment_args(cmd: CliCommand) -> CliCommand {
        #[cfg(feature = "internal")]
        let cmd = cmd.arg(
            bmux_cli_args::Arg::new("internal")
                .long()
                .action(bmux_cli_args::Action::Flag)
                .help("Benchmark in-process BMUX primitives without opening a terminal"),
        );
        cmd
    }

    fn from_matches(matches: &Matches) -> Result<Self, Error> {
        Ok(Self(matches.flag("internal")))
    }
}

/// `--plugin`: benchmark one plugin bundled and as a dynamic library
/// (`bmux_bench::plugin`). Declared only with the `plugin` feature; otherwise
/// the flag is unknown and this is always false.
#[derive(Debug, Clone, Copy)]
// Read only by the `plugin` feature's code paths.
#[cfg_attr(not(feature = "plugin"), allow(dead_code))]
pub(crate) struct PluginFlag(pub bool);

impl Args for PluginFlag {
    fn augment_args(cmd: CliCommand) -> CliCommand {
        #[cfg(feature = "plugin")]
        let cmd = cmd.arg(
            bmux_cli_args::Arg::new("plugin")
                .long()
                .action(bmux_cli_args::Action::Flag)
                .help("Benchmark a plugin bundled and as a dynamic library; needs this bmux checkout (python3 3.11+, cargo)"),
        );
        cmd
    }

    fn from_matches(matches: &Matches) -> Result<Self, Error> {
        Ok(Self(matches.flag("plugin")))
    }
}

bmux_cli_args::args! {
#[derive(Debug)]
pub(crate) struct ReplayArgs {
    /// Corpus file (records of an 8-byte little-endian length, then a frame).
    pub corpus: Option<std::path::PathBuf> [],
    /// A generated corpus at this terminal's size, when no file is given.
    pub generated: Option<String> [.long().conflicts_with("corpus")],
    /// Frames to generate.
    pub frames: usize [.long().default_value("300")],
    pub fps: u32 [.long().default_value("60")],
    /// The attach client's BMUX_REPLAY_LOG file, read after playing.
    pub log: Option<std::path::PathBuf> [.long()],
}
}

bmux_cli_args::value_enum! {
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StressModeArg {
    /// Use /dev/tty when available; fall back to headless loopback otherwise.
    Auto,
    /// Require a controlling terminal (/dev/tty).
    Tty,
    /// Run headless using OS loopback echo and in-process frame ingestion.
    Headless,
}
}

bmux_cli_args::args! {
#[derive(Debug)]
pub(crate) struct StressArgs {
    /// Bounded duration of the stress run in seconds (1..=3600).
    pub duration_secs: u64 [.long().default_value("5")],
    /// Number of host CPU saturation worker threads (default: available parallelism; 0 for baseline).
    pub cpu_workers: Option<usize> [.long()],
    /// Run a background pane output flood while probing the focused pane.
    pub bg_pane_flood: bool [.long()],
    /// Target tty/device path (e.g. another BMUX pane's /dev/pts/N) for --bg-pane-flood.
    pub bg_pane_tty: Option<PathBuf> [.long().conflicts_with("bg_pane_cmd")],
    /// Shell command to spawn as a background flood process for --bg-pane-flood (terminated on exit).
    pub bg_pane_cmd: Option<String> [.long().conflicts_with("bg_pane_tty")],
    /// Execution backend mode: auto, tty, or headless.
    pub mode: StressModeArg [.long().default_value("auto")],
    /// Target interval between timed input-to-echo probes in milliseconds.
    pub probe_interval_ms: u64 [.long().default_value("50")],
    /// Target sleep interval for event-loop/scheduler wakeup jitter probes in milliseconds.
    pub wakeup_interval_ms: u64 [.long().default_value("10")],
    /// Target frame rate for frame delivery probes.
    pub fps: u32 [.long().default_value("60")],
    /// Optional corpus file for frame delivery replay.
    pub corpus: Option<PathBuf> [.long().conflicts_with("generated")],
    /// Generated corpus name when no --corpus file is given (default: su-scroll).
    pub generated: Option<String> [.long().conflicts_with("corpus")],
    /// Attach client's BMUX_REPLAY_LOG file for end-to-end host frame latency measurement.
    pub replay_log: Option<PathBuf> [.long()],
    /// Budget threshold for input-to-echo p99 latency in milliseconds.
    pub budget_input_p99_ms: f64 [.long().default_value("5.0")],
    /// Budget threshold for scheduler wakeup jitter p99 latency in milliseconds.
    pub budget_jitter_p99_ms: f64 [.long().default_value("10.0")],
    /// Budget threshold for frame delivery p99 latency in milliseconds.
    pub budget_frame_p99_ms: f64 [.long().default_value("16.0")],
    /// Deterministic seed for CPU worker loops and probe payloads.
    pub seed: u64 [.long().default_value("1")],
    /// Emit a single structured StressReport JSON object on stdout.
    pub json: bool [.long()],
}
}
