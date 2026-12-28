#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(missing_docs)]
//! Hears from the operating system that something may have changed at some paths.
//!
//! [`PathWatcher`] only says that it is worth looking: what changed, and whether anything did, is
//! for the caller to find out. It says so for a file that is written, replaced, made or removed,
//! for a directory whose entries change, and for every link and directory on the way there, also
//! while the path does not exist yet.
//!
//! Where the system does not tell of every change (file systems of other machines or of
//! programs, directories that cannot be read, too many watches), [`PathWatcher::follow`] says so,
//! and the caller goes on looking by the clock. It does the same on systems without a backend
//! here.

use std::io;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "inotify.rs"]
mod backend;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[path = "none.rs"]
mod backend;

/// Hears of changes at the paths it follows, until it is dropped.
#[derive(Debug)]
pub struct PathWatcher(backend::Watcher);

impl PathWatcher {
    /// A watcher that follows nothing yet. It calls `tell` on a thread of its own when something
    /// may have changed.
    ///
    /// # Errors
    /// The system has no way to hear of changes, or no room for one more.
    pub fn new(tell: impl Fn() + Send + 'static) -> io::Result<Self> {
        backend::Watcher::new(tell).map(Self)
    }

    /// Follow `paths` from now on, and no others. With each goes whether its contents matter (of
    /// a file what it holds, of a directory which entries it has) or only what it leads to.
    /// Relative paths are not followed.
    ///
    /// Call it before looking at the paths, and again after every change: a directory that
    /// appeared may lead to more. Following the same paths again costs little.
    ///
    /// True if every change will be told. If not, some may still be.
    pub fn follow<'a>(&mut self, paths: impl IntoIterator<Item = (&'a Path, bool)>) -> bool {
        self.0.follow(paths)
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests;
