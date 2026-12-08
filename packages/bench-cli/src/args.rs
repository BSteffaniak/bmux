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
