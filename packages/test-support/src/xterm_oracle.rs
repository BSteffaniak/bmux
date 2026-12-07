//! Runs `tools/xterm-oracle/recovery-oracle.mjs`, which compares what bmux
//! recovers against what `@xterm/headless` shows for the original bytes.
//!
//! The oracle needs `node` and `npm ci` in `tools/xterm-oracle`; tests using it
//! are `#[ignore]`d and run with `cargo nextest run --run-ignored only`. When
//! they do run, a missing tool fails them instead of skipping.

use crate::oracle::{Backend, Verdicts, repo_root};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Terminal state a recovery path does not carry, left out of the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Unrestored {
    /// DEC private and ANSI modes, including mouse tracking and encoding.
    Modes,
    /// Whether the normal or alternate buffer is active.
    BufferType,
}

/// One comparison: xterm.js fed `initial`, resized to `resize` if set, then
/// fed `tail`, against xterm.js at the final size fed `keyframe` then `tail`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OracleVector {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    /// Scrollback rows of both xterm.js terminals.
    pub scrollback: usize,
    /// The original bytes, fed to the reference terminal.
    pub initial: Vec<u8>,
    /// The final `[cols, rows]` when the reference terminal is resized.
    pub resize: Option<[u16; 2]>,
    /// What bmux's recovery path produced for `initial`.
    pub keyframe: Vec<u8>,
    /// Bytes fed to both terminals last.
    pub tail: Vec<u8>,
    pub unrestored: Vec<Unrestored>,
    /// The xterm ledger id this vector is expected to diverge with.
    #[serde(skip)]
    pub expected_divergence: Option<String>,
}

#[derive(Serialize)]
struct Request<'a> {
    vectors: &'a [OracleVector],
}

#[derive(Deserialize)]
struct Response {
    results: Vec<VectorResult>,
}

#[derive(Deserialize)]
struct VectorResult {
    name: String,
    mismatch: Option<String>,
}

fn oracle_dir() -> PathBuf {
    repo_root().join("tools").join("xterm-oracle")
}

/// `@xterm/headless <version>` as `npm ci` installed it in `dir`.
fn installed_headless(dir: &std::path::Path) -> String {
    #[derive(Deserialize)]
    struct Package {
        version: String,
    }
    let path = dir
        .join("node_modules")
        .join("@xterm")
        .join("headless")
        .join("package.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let package: Package = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
    format!("@xterm/headless {}", package.version)
}

/// Runs every vector through xterm.js and fails on any outcome the xterm
/// ledger does not account for.
///
/// # Panics
///
/// Panics when node or the oracle's npm packages are missing, when the oracle
/// script fails, or when any vector's outcome is unaccounted for.
pub fn run(vectors: &[OracleVector]) {
    let dir = oracle_dir();
    assert!(
        dir.join("node_modules")
            .join("@xterm")
            .join("headless")
            .is_dir(),
        "@xterm/headless is not installed: run `npm ci` in {}",
        dir.display()
    );
    let mut child = Command::new("node")
        .arg(dir.join("recovery-oracle.mjs"))
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn node (is it installed?): {error}"));
    let payload = serde_json::to_vec(&Request { vectors }).expect("serialize oracle vectors");
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&payload)
        .expect("write oracle vectors");
    let output = child.wait_with_output().expect("wait for the xterm oracle");
    assert!(
        output.status.success(),
        "xterm oracle failed to run:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Response = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "xterm oracle printed unreadable results ({error}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(
        response.results.len(),
        vectors.len(),
        "xterm oracle answered for a different number of vectors"
    );
    let mut verdicts = Verdicts::new(Backend::Xterm, &installed_headless(&dir));
    for (vector, result) in vectors.iter().zip(response.results) {
        assert_eq!(
            vector.name, result.name,
            "xterm oracle answered out of order"
        );
        verdicts.record(
            &vector.name,
            vector.expected_divergence.as_deref(),
            result.mismatch,
        );
    }
    verdicts.finish();
}
