//! Scenario data and divergence ledgers shared by bmux's differential oracles.
//!
//! Scenarios live in `tools/oracle-vectors/*.toml`, one `[[scenario]]` table
//! each, so the tmux and xterm.js oracles read the same inputs. Bytes are TOML
//! literal strings with the escapes [`EscapedBytes`] decodes.
//!
//! A scenario may expect a backend to diverge, naming an entry of that
//! backend's ledger (`tools/<backend>-oracle/divergences.json`) under
//! `[scenario.divergence]`. [`Verdicts`] then fails the run both when a
//! scenario diverges without such an entry and when an expected divergence no
//! longer reproduces, so the ledger cannot go stale.
//!
//! Each ledger also names the exact reference version it was blessed against
//! (`blessed_against`). [`Verdicts::new`] fails when the backend that runs is
//! a different version, so an upgraded tmux or xterm.js cannot silently change
//! which scenarios match: the ledger is re-blessed on purpose instead.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// The repository root, found from this crate's manifest directory.
#[must_use]
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("packages/test-support sits two levels below the repository root")
        .to_path_buf()
}

/// The directory holding the shared scenario files.
#[must_use]
pub fn vectors_dir() -> PathBuf {
    repo_root().join("tools").join("oracle-vectors")
}

/// A reference implementation an oracle compares bmux against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Tmux,
    Xterm,
}

impl Backend {
    pub const ALL: [Self; 2] = [Self::Tmux, Self::Xterm];

    const fn name(self) -> &'static str {
        match self {
            Self::Tmux => "tmux",
            Self::Xterm => "xterm",
        }
    }

    /// This backend's ledger of expected divergences.
    #[must_use]
    pub fn ledger_path(self) -> PathBuf {
        repo_root()
            .join("tools")
            .join(format!("{}-oracle", self.name()))
            .join("divergences.json")
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Bytes written as a string with C-style escapes: `\xHH`, `\r`, `\n`, `\t`
/// and `\\`. Everything else is taken as UTF-8 text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EscapedBytes(pub Vec<u8>);

impl EscapedBytes {
    /// Decodes `text`.
    ///
    /// # Errors
    ///
    /// Returns a description of the first malformed escape.
    pub fn decode(text: &str) -> Result<Self, String> {
        let mut out = Vec::with_capacity(text.len());
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                let mut buf = [0; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                continue;
            }
            match chars.next() {
                Some('x') => {
                    let hex: String = chars.by_ref().take(2).collect();
                    let byte = (hex.len() == 2)
                        .then(|| u8::from_str_radix(&hex, 16).ok())
                        .flatten()
                        .ok_or_else(|| format!("bad \\x escape `\\x{hex}` in {text:?}"))?;
                    out.push(byte);
                }
                Some('r') => out.push(b'\r'),
                Some('n') => out.push(b'\n'),
                Some('t') => out.push(b'\t'),
                Some('\\') => out.push(b'\\'),
                other => return Err(format!("unknown escape `\\{other:?}` in {text:?}")),
            }
        }
        Ok(Self(out))
    }
}

impl<'de> Deserialize<'de> for EscapedBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::decode(&text).map_err(serde::de::Error::custom)
    }
}

/// A terminal size in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

/// One screen scenario: `input` is fed, then the terminal is resized if
/// `resize` is set, then `tail` is fed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    pub input: EscapedBytes,
    #[serde(default)]
    pub tail: EscapedBytes,
    pub resize: Option<Size>,
    /// Feed bmux `input` in pieces of this many bytes instead of at once.
    pub chunk: Option<usize>,
    /// Compare the scrollback too, where the backend's oracle can read it.
    #[serde(default)]
    pub history: bool,
    /// Ledger ids of divergences this scenario reproduces, by backend.
    #[serde(default)]
    pub divergence: BTreeMap<Backend, String>,
}

impl Scenario {
    /// The ledger id `backend` is expected to diverge with, if any.
    #[must_use]
    pub fn expected_divergence(&self, backend: Backend) -> Option<&str> {
        self.divergence.get(&backend).map(String::as_str)
    }

    /// `input` split the way bmux should receive it.
    #[must_use]
    pub fn input_chunks(&self) -> Vec<&[u8]> {
        match self.chunk {
            Some(size) => self.input.0.chunks(size).collect(),
            None => vec![&self.input.0],
        }
    }

    /// The size after the scenario's resize, if any.
    #[must_use]
    pub fn final_size(&self) -> Size {
        self.resize.unwrap_or(Size {
            cols: self.cols,
            rows: self.rows,
        })
    }
}

#[derive(Deserialize)]
struct ScenarioFile<T> {
    scenario: Vec<T>,
}

/// The `[[scenario]]` tables of `tools/oracle-vectors/<file>`.
///
/// # Panics
///
/// Panics when the file is missing or does not parse as `T`.
#[must_use]
pub fn load_scenarios<T: DeserializeOwned>(file: &str) -> Vec<T> {
    let path = vectors_dir().join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    bmux_toml::from_str::<ScenarioFile<T>>(&text)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
        .scenario
}

/// One documented divergence.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerEntry {
    pub id: String,
    /// What differs and why bmux keeps its behaviour.
    pub summary: String,
}

/// A backend's ledger: the reference version it was blessed against and
/// the divergences documented for that version.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    /// The reference implementation's exact version, as the oracle reports
    /// it (`tmux -V`, or `@xterm/headless <version>`).
    pub blessed_against: String,
    pub divergences: Vec<LedgerEntry>,
}

/// `backend`'s ledger.
///
/// # Panics
///
/// Panics when the ledger is missing or malformed.
#[must_use]
pub fn load_ledger(backend: Backend) -> Ledger {
    let path = backend.ledger_path();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str::<Ledger>(&text)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// `backend`'s ledger entries.
///
/// # Panics
///
/// Panics when the ledger is missing or malformed.
#[must_use]
pub fn ledger(backend: Backend) -> Vec<LedgerEntry> {
    load_ledger(backend).divergences
}

/// The part of any scenario table the ledger check reads.
#[derive(Deserialize)]
struct DivergenceRefs {
    name: String,
    #[serde(default)]
    divergence: BTreeMap<Backend, String>,
}

/// Checks that every id `backend`'s scenarios reference is in its ledger,
/// and every ledger entry is referenced by some scenario.
///
/// # Errors
///
/// Returns every problem found, one per line.
///
/// # Panics
///
/// Panics when a scenario file or the ledger cannot be read.
pub fn check_ledger_references(backend: Backend) -> Result<(), String> {
    let entries = ledger(backend);
    let ids: BTreeSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
    let mut problems = Vec::new();
    if ids.len() != entries.len() {
        problems.push(format!("{backend} ledger repeats an id"));
    }
    let mut referenced = BTreeSet::new();
    let dir = vectors_dir();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("list {}: {error}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    files.sort();
    for path in files {
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        for scenario in load_scenarios::<DivergenceRefs>(&file) {
            if let Some(id) = scenario.divergence.get(&backend) {
                if !ids.contains(id.as_str()) {
                    problems.push(format!(
                        "{file}: scenario `{}` names {id}, which is not in the {backend} ledger",
                        scenario.name
                    ));
                }
                referenced.insert(id.clone());
            }
        }
    }
    for id in ids {
        if !referenced.contains(id) {
            problems.push(format!(
                "{backend} ledger entry {id} is not referenced by any scenario"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

/// Collects each scenario's outcome against a backend and fails on any that
/// the ledger does not account for.
#[derive(Debug)]
pub struct Verdicts {
    backend: Backend,
    matched: usize,
    reproduced: usize,
    failures: Vec<String>,
}

impl Verdicts {
    /// Starts collecting verdicts against `backend`, whose running version is
    /// `reference` (spelled as the ledger's `blessed_against`).
    ///
    /// # Panics
    ///
    /// Panics when `reference` is not the version the ledger was blessed
    /// against: the ledger's verdicts only hold for that version.
    #[must_use]
    pub fn new(backend: Backend, reference: &str) -> Self {
        let blessed = load_ledger(backend).blessed_against;
        assert_eq!(
            reference.trim(),
            blessed,
            "the {backend} oracle is running `{}`, but {} was blessed against `{blessed}`. \
             Run the pinned version (see tools/{backend}-oracle/README.md), or re-bless: \
             run the oracle on the new version, update the ledger's entries, then its \
             `blessed_against`, and the CI pin together.",
            reference.trim(),
            backend.ledger_path().display()
        );
        Self {
            backend,
            matched: 0,
            reproduced: 0,
            failures: Vec::new(),
        }
    }

    /// Records one scenario: `mismatch` describes how bmux differed from the
    /// backend, `expected` is the ledger id the scenario declares.
    pub fn record(&mut self, name: &str, expected: Option<&str>, mismatch: Option<String>) {
        match (expected, mismatch) {
            (None, None) => self.matched += 1,
            (Some(_), Some(_)) => self.reproduced += 1,
            (None, Some(mismatch)) => self.failures.push(format!(
                "{name}: diverged from {} without a ledger entry\n{mismatch}",
                self.backend
            )),
            (Some(id), None) => self.failures.push(format!(
                "{name}: expected divergence {id} no longer reproduces; remove it from the scenario and the {} ledger",
                self.backend
            )),
        }
    }

    /// Prints the counts and panics with every unaccounted outcome.
    ///
    /// # Panics
    ///
    /// Panics when any recorded scenario failed.
    pub fn finish(self) {
        let total = self.matched + self.reproduced + self.failures.len();
        eprintln!(
            "{} oracle: {total} cases, {} matched, {} expected divergences reproduced, {} failed",
            self.backend,
            self.matched,
            self.reproduced,
            self.failures.len()
        );
        assert!(total > 0, "{} oracle ran no cases", self.backend);
        assert!(
            self.failures.is_empty(),
            "{} oracle failures:\n\n{}",
            self.backend,
            self.failures.join("\n\n")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_decode_to_bytes() {
        assert_eq!(
            EscapedBytes::decode(r"a\x1b[1m\r\n\t\\日").unwrap().0,
            "a\x1b[1m\r\n\t\\日".as_bytes()
        );
        assert!(EscapedBytes::decode(r"\q").is_err());
        assert!(EscapedBytes::decode(r"\x1").is_err());
    }

    #[test]
    fn every_ledger_entry_is_referenced_and_every_reference_exists() {
        for backend in Backend::ALL {
            if let Err(problems) = check_ledger_references(backend) {
                panic!("{problems}");
            }
        }
    }
}
