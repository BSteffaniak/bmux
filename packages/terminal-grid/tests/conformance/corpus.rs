//! Corpus directories, their `SOURCE.toml` provenance, and the adapter interface.

use crate::model::{Case, Unsupported};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Every corpus directory lives here.
pub fn corpora_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus")
}

/// Provenance file every corpus directory has.
pub const SOURCE_FILE: &str = "SOURCE.toml";
/// Expected failures of a corpus (absent when it has none).
pub const EXPECTATIONS_FILE: &str = "expectations.toml";

/// A corpus directory's `SOURCE.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Source {
    /// Name of the adapter that reads the corpus.
    pub adapter: String,
    /// SPDX licence expression.
    pub licence: String,
    /// The upstream licence text, relative to the corpus directory (vendored corpora only).
    pub licence_file: Option<String>,
    /// Where a vendored corpus came from; absent for corpora written in this repository.
    pub upstream: Option<Upstream>,
    /// What the corpus is and anything unusual about how it is kept.
    pub notes: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Upstream {
    pub url: String,
    /// Commit, tag or content hash the files were taken from.
    pub revision: String,
    /// Upstream location of the vendored files.
    pub path: String,
}

/// One corpus directory.
pub struct Corpus {
    pub name: String,
    pub dir: PathBuf,
    pub source: Source,
}

impl Corpus {
    pub fn load(dir: PathBuf) -> Result<Self, String> {
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{}: unnamed corpus directory", dir.display()))?
            .to_owned();
        let path = dir.join(SOURCE_FILE);
        let text = fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        let source =
            bmux_toml::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?;
        Ok(Self { name, dir, source })
    }

    /// Every corpus directory, by name.
    pub fn all() -> Result<Vec<Self>, String> {
        let root = corpora_root();
        let mut corpora = Vec::new();
        for entry in fs::read_dir(&root).map_err(|err| format!("{}: {err}", root.display()))? {
            let path = entry.map_err(|err| err.to_string())?.path();
            if path.is_dir() {
                corpora.push(Self::load(path)?);
            }
        }
        corpora.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(corpora)
    }

    /// Files the corpus has besides its cases.
    pub fn metadata_files(&self) -> BTreeSet<PathBuf> {
        [
            Some(SOURCE_FILE),
            Some(EXPECTATIONS_FILE),
            self.source.licence_file.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(|file| self.dir.join(file))
        .collect()
    }
}

/// A corpus format: how its files become cases.
pub struct Adapter {
    /// Directives the format has that cannot be checked against the grid, with why.
    pub unsupported: &'static [Unsupported],
    /// Reads the corpus's cases, through `loader` so every file read and directive skipped is
    /// accounted for.
    pub load: fn(&Corpus, &mut Loader) -> Result<Vec<Case>, String>,
}

/// Tracks what an adapter read and skipped while loading a corpus.
pub struct Loader {
    unsupported: &'static [Unsupported],
    /// Files the adapter read.
    pub read: BTreeSet<PathBuf>,
    /// How often each unsupported directive was skipped.
    pub skipped: BTreeMap<&'static str, usize>,
}

impl Loader {
    pub fn new(unsupported: &'static [Unsupported]) -> Self {
        Self {
            unsupported,
            read: BTreeSet::new(),
            skipped: BTreeMap::new(),
        }
    }

    pub fn read(&mut self, path: &Path) -> Result<Vec<u8>, String> {
        let bytes = fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
        self.read.insert(path.to_path_buf());
        Ok(bytes)
    }

    pub fn read_text(&mut self, path: &Path) -> Result<String, String> {
        String::from_utf8(self.read(path)?).map_err(|err| format!("{}: {err}", path.display()))
    }

    /// Records skipping `directive`; an error unless the adapter declared it unsupported.
    pub fn skip(&mut self, directive: &str) -> Result<(), String> {
        let declared = self
            .unsupported
            .iter()
            .flat_map(|unsupported| unsupported.directives)
            .find(|declared| **declared == directive)
            .ok_or_else(|| format!("unknown directive {directive:?}"))?;
        *self.skipped.entry(declared).or_default() += 1;
        Ok(())
    }

    /// The reason the adapter gave for not checking `directive`.
    pub fn reason(&self, directive: &str) -> &'static str {
        self.unsupported
            .iter()
            .find(|unsupported| unsupported.directives.contains(&directive))
            .map_or("", |unsupported| unsupported.reason)
    }
}

/// Files under `dir`, recursively.
pub fn files_under(dir: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let mut files = BTreeSet::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|err| format!("{}: {err}", dir.display()))? {
            let path = entry.map_err(|err| err.to_string())?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path);
            }
        }
    }
    Ok(files)
}
