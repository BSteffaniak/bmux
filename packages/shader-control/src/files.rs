//! Tells when files change.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

/// Editors write a file in several steps; it is told of once this long nothing changed.
const QUIET: Duration = Duration::from_millis(40);

/// Watches files that need not exist yet, on a thread of its own, until it is dropped.
#[derive(Debug)]
pub struct FileWatch {
    _watcher: RecommendedWatcher,
}

impl FileWatch {
    /// Calls `changed` on that thread after any of `files` was written, replaced or removed.
    /// `None` where the system cannot watch files.
    #[must_use]
    pub fn new(files: &[PathBuf], changed: impl FnMut() + Send + 'static) -> Option<Self> {
        let mut files = files.to_vec();
        // A link's own directory says when the link changes, not when the file behind it does.
        let behind: Vec<_> = files
            .iter()
            .filter_map(|file| std::fs::canonicalize(file).ok())
            .collect();
        files.extend(behind);
        files.sort_unstable();
        files.dedup();
        let mut directories: Vec<PathBuf> = files
            .iter()
            .filter_map(|file| file.parent())
            .map(Path::to_owned)
            .collect();
        directories.dedup();
        let (sender, receiver) = channel::<()>();
        let mut watcher = watcher(files, sender)?;
        std::thread::Builder::new()
            .name("file-watch".into())
            .spawn(move || run(&receiver, changed))
            .ok()?;
        // Files are replaced as often as they are written, which only their directory tells.
        for directory in directories.iter().filter(|directory| directory.is_dir()) {
            let _ = watcher.watch(directory, RecursiveMode::NonRecursive);
        }
        Some(Self { _watcher: watcher })
    }
}

fn watcher(files: Vec<PathBuf>, sender: Sender<()>) -> Option<RecommendedWatcher> {
    notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let concerns = event.map_or(true, |event| {
            !matches!(event.kind, EventKind::Access(_))
                && (event.need_rescan() || event.paths.iter().any(|path| files.contains(path)))
        });
        if concerns {
            let _ = sender.send(());
        }
    })
    .ok()
}

/// Until the watcher, which has the only sender, is gone.
fn run(receiver: &std::sync::mpsc::Receiver<()>, mut changed: impl FnMut()) {
    while receiver.recv().is_ok() {
        loop {
            match receiver.recv_timeout(QUIET) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_a_written_and_a_replaced_file_are_told_of_and_others_are_not() {
        let root = bmux_test_tmp::FixtureDir::create("file-watch").unwrap();
        // As macOS names its temporary files in events.
        let root = std::fs::canonicalize(root.path()).unwrap();
        let file = root.join("settings.toml");
        let (sender, told) = channel();
        let watch = FileWatch::new(std::slice::from_ref(&file), move || {
            let _ = sender.send(());
        })
        .unwrap();
        let soon = Duration::from_secs(30);
        std::fs::write(&file, "a = 1").unwrap();
        told.recv_timeout(soon).expect("new");
        std::fs::write(root.join("other"), "").unwrap();
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        let next = root.join("next");
        std::fs::write(&next, "a = 2").unwrap();
        std::fs::rename(&next, &file).unwrap();
        told.recv_timeout(soon).expect("replaced");
        drop(watch);
        assert!(told.recv_timeout(soon).is_err(), "its thread ends");
    }
}
