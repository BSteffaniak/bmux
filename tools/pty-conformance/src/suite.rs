//! A conformance suite as declared in `suites/<name>.toml`: where its pinned source comes from,
//! how it is run and how its log reads.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::esctest;
use crate::outcome::Results;

/// Where a command line names the unpacked suite source.
const SOURCE_PLACEHOLDER: &str = "{source}";
/// Where a command line names the log file the results are read from.
const LOG_PLACEHOLDER: &str = "{log}";
/// The file in a suite's cache directory the archive is downloaded to.
const ARCHIVE_FILE: &str = "archive.tar.gz";
/// The directory in a suite's cache directory its verified source is unpacked to.
const SOURCE_DIR: &str = "source";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    /// A GitHub repository, whose tarball of `revision` is the suite's source.
    repository: String,
    /// The pinned revision; also names the cache directory.
    revision: String,
    /// The tarball's SHA-256, hex.
    sha256: String,
    log_format: LogFormat,
    /// `TERM` for the suite, which also picks bmux's reply profile.
    pub term: String,
    pub cols: u16,
    pub rows: u16,
    pub timeout_secs: u64,
    command: Vec<String>,
    /// The suite is run once for each, one after the other; their results are taken together.
    runs: Vec<Run>,
}

/// One run of a suite's command.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// Arguments added to the suite's command.
    args: Vec<String>,
}

/// How a suite reports per-test results.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum LogFormat {
    Esctest,
}

impl Suite {
    /// Read the suite declared in `path`.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|err| format!("read suite {}: {err}", path.display()))?;
        bmux_toml::from_str(&text).map_err(|err| format!("parse suite {}: {err}", path.display()))
    }

    /// The suite's source, unpacked under `cache`: downloaded and verified against the pinned
    /// checksum the first time, reused after.
    pub fn fetch(&self, cache: &Path) -> Result<PathBuf, String> {
        let dir = cache.join(&self.revision);
        let source = dir.join(SOURCE_DIR);
        if source.is_dir() {
            return Ok(source);
        }
        fs::create_dir_all(&dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
        let url = format!("{}/archive/{}.tar.gz", self.repository, self.revision);
        let archive = dir.join(ARCHIVE_FILE);
        run(Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--output",
            ])
            .arg(&archive)
            .arg(&url))?;
        let bytes =
            fs::read(&archive).map_err(|err| format!("read {}: {err}", archive.display()))?;
        let actual = switchy_digest::sha256_hex(&bytes);
        if actual != self.sha256 {
            return Err(format!(
                "{url} has sha256 {actual}, expected {}",
                self.sha256
            ));
        }
        // The tarball's single top-level directory is stripped. Unpacked beside the final directory and renamed into place, so a source directory
        // only ever exists complete and verified.
        let partial = dir.join(format!("{SOURCE_DIR}.partial"));
        if partial.exists() {
            fs::remove_dir_all(&partial)
                .map_err(|err| format!("remove {}: {err}", partial.display()))?;
        }
        fs::create_dir_all(&partial)
            .map_err(|err| format!("create {}: {err}", partial.display()))?;
        run(Command::new("tar")
            .args(["--extract", "--gzip", "--strip-components=1", "--file"])
            .arg(&archive)
            .arg("--directory")
            .arg(&partial))?;
        fs::rename(&partial, &source)
            .map_err(|err| format!("rename {}: {err}", partial.display()))?;
        Ok(source)
    }

    /// The runs the suite is made of.
    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    /// The command line of `run`, its placeholders filled in.
    pub fn command(&self, run: &Run, source: &Path, log: &Path) -> Vec<String> {
        let source = source.to_string_lossy();
        let log = log.to_string_lossy();
        self.command
            .iter()
            .chain(&run.args)
            .map(|arg| {
                arg.replace(SOURCE_PLACEHOLDER, &source)
                    .replace(LOG_PLACEHOLDER, &log)
            })
            .collect()
    }

    /// Each test's outcome, read from the suite's log.
    pub fn results(&self, log: &str) -> Result<Results, String> {
        match self.log_format {
            LogFormat::Esctest => esctest::parse(log),
        }
    }
}

fn run(command: &mut Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|err| format!("run {command:?}: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command:?} failed: {status}"))
    }
}
