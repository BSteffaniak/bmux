//! The paths a capture looked at, and whether they changed since.
use crate::files as fs;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What about a path matters.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Aspect {
    /// Whether it exists, and which file it leads to. A directory whose entries change keeps
    /// its place.
    Place,
    /// What a file holds, or which entries a directory has.
    Contents,
}
#[derive(Clone, PartialEq, Eq)]
enum State {
    Absent,
    Unreadable(ErrorKind),
    Place(PathBuf, fs::Identity),
    Contents(PathBuf, fs::Stamp),
}
impl State {
    fn of(path: &Path, aspect: Aspect) -> Self {
        let found = fs::canonicalize(path).and_then(|target| {
            Ok(match aspect {
                Aspect::Place => {
                    let identity = fs::identity(&target)?;
                    Self::Place(target, identity)
                }
                Aspect::Contents => {
                    let stamp = fs::stamp(&target)?;
                    Self::Contents(target, stamp)
                }
            })
        });
        found.unwrap_or_else(|error| match error.kind() {
            // Not absent, so that removing a link that leads nowhere is a change.
            ErrorKind::NotFound if !fs::leads_nowhere(path) => Self::Absent,
            kind => Self::Unreadable(kind),
        })
    }
}
/// The paths a capture depended on, each as it was just before the capture used it: files,
/// listed directories, markers, and places where nothing was. Nothing else is ever looked at.
/// Debug redacts the paths.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct WatchSet(BTreeMap<(PathBuf, Aspect), State>);
impl std::fmt::Debug for WatchSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WatchSet({} paths)", self.0.len())
    }
}
impl WatchSet {
    /// Watch what the file at `path` holds (or which entries the directory has), present or
    /// not, for sources read without a [`crate::Loader`]. Call it before reading the file.
    pub fn add_contents(&mut self, path: &Path) {
        self.add(path, Aspect::Contents);
    }
    /// Watch whether `path` exists and which file it leads to, but not what it holds.
    pub fn add_place(&mut self, path: &Path) {
        self.add(path, Aspect::Place);
    }
    fn add(&mut self, path: &Path, aspect: Aspect) {
        // The earliest look counts: a change after it is one the reader may have missed.
        self.0
            .entry((path.to_owned(), aspect))
            .or_insert_with(|| State::of(path, aspect));
    }
    /// Also watch what `other` watches. For a path in both, this set's look is kept.
    pub fn merge(&mut self, other: &Self) {
        for (key, state) in &other.0 {
            self.0.entry(key.clone()).or_insert_with(|| state.clone());
        }
    }
    /// The same paths as they are now. Reads metadata of exactly these paths.
    #[must_use]
    pub fn look_again(&self) -> Self {
        Self(
            self.0
                .keys()
                .map(|(path, aspect)| ((path.clone(), *aspect), State::of(path, *aspect)))
                .collect(),
        )
    }
    /// The watched paths, in path order (explicit trusted access).
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        let mut last = None;
        self.0
            .keys()
            .map(|(path, _)| path.as_path())
            .filter(move |path| last.replace(*path) != Some(*path))
    }
}
