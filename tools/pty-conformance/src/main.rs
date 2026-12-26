//! Runs an external terminal conformance suite against bmux on a real pseudo-terminal and
//! gates on its checked-in per-test expectations.
//!
//! A suite is declared in `suites/<name>.toml` (pinned source, command line, log format); its
//! expected outcomes live in `expectations/<name>.toml`. See the README.

mod esctest;
mod expectations;
mod host;
mod outcome;
mod suite;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use bmux_cli_args::Parser;
use bmux_pty::PtySize;

use crate::expectations::Expectations;
use crate::suite::Suite;

const SUITES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/suites");
const EXPECTATIONS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/expectations");
/// The workspace's build directory, unless `CARGO_TARGET_DIR` names another.
const DEFAULT_TARGET_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target");
/// Under the build directory: fetched suite sources and run logs.
const CACHE_SUBDIR: &str = "pty-conformance";
/// The suite's log, in its cache directory.
const LOG_FILE: &str = "run.log";
/// Set (to anything) to rewrite the expectations to this run's outcomes instead of checking.
const BLESS_ENV: &str = "BMUX_BLESS";

bmux_cli_args::args! {
struct Cli {
    /// The suite to run: `suites/<SUITE>.toml`.
    suite: String [],
    /// Where suite sources are fetched to and logs written [default: <target dir>/pty-conformance].
    cache_dir: Option<PathBuf> [.long()],
}
}

impl Parser for Cli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bmux-pty-conformance")
                .about(env!("CARGO_PKG_DESCRIPTION")),
        )
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli, env::var_os(BLESS_ENV).is_some()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("bmux-pty-conformance: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Run the suite, then check its expectations (or rewrite them, blessing); whether it passed.
fn run(cli: &Cli, bless: bool) -> Result<bool, String> {
    let name = cli.suite.as_str();
    let suite = Suite::load(&Path::new(SUITES_DIR).join(format!("{name}.toml")))?;
    let cache = cli
        .cache_dir
        .clone()
        .unwrap_or_else(|| {
            env::var_os("CARGO_TARGET_DIR")
                .map_or_else(|| PathBuf::from(DEFAULT_TARGET_DIR), PathBuf::from)
                .join(CACHE_SUBDIR)
        })
        .join(name);
    let source = suite.fetch(&cache)?;
    let log = cache.join(LOG_FILE);
    let mut results = outcome::Results::new();
    for run in suite.runs() {
        for (test, outcome) in run_suite(name, &suite, &suite.command(run, &source, &log), &log)? {
            if results.insert(test.clone(), outcome).is_some() {
                return Err(format!("{name}: two runs include {test}"));
            }
        }
    }

    let path = Path::new(EXPECTATIONS_DIR).join(format!("{name}.toml"));
    let mut expected = Expectations::load(&path)?;
    let changes = expected.changes(&results);
    for change in &changes {
        println!("  {change}");
    }
    let changed = changes.len();
    if bless {
        expected = expected.blessed(&results);
        expected.write(&path)?;
    }
    let problems = expected.reason_problems();
    for problem in &problems {
        println!("  {problem}");
    }
    println!(
        "{name}: {}; {} change(s) from {}{}",
        outcome::summary(&results),
        changed,
        path.display(),
        if bless { " (blessed)" } else { "" }
    );
    if changed > 0 && !bless {
        println!("{name}: fix the changes, or accept them with {BLESS_ENV}=1");
    }
    if !problems.is_empty() {
        println!("{name}: each failing test needs a [reasons] entry");
    }
    Ok((bless || changed == 0) && problems.is_empty())
}

/// Each test's outcome in one run of the suite's `command`, which writes `log`.
fn run_suite(
    name: &str,
    suite: &Suite,
    command: &[String],
    log: &Path,
) -> Result<outcome::Results, String> {
    if log.exists() {
        fs::remove_file(log).map_err(|err| format!("remove {}: {err}", log.display()))?;
    }
    let exit = host::run(
        command,
        &suite.term,
        PtySize {
            cols: suite.cols,
            rows: suite.rows,
        },
        Duration::from_secs(suite.timeout_secs),
    )?;
    if !exit.success() {
        return Err(format!("{name} exited unsuccessfully: {exit:?}"));
    }
    let text = fs::read_to_string(log).map_err(|err| format!("read {}: {err}", log.display()))?;
    suite.results(&text)
}
