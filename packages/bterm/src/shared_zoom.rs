//! One text size for every open window: asked for in one, it is written to a file that all of
//! them watch. Windows on other servers have the same file, and none of them needs its server.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use bmux_shader_control::FileWatch;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "text-size.json";

/// Where windows using `state_dir` share it.
#[must_use]
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

#[derive(Serialize, Deserialize)]
struct Asked {
    /// The font size, in logical pixels.
    size: f64,
}

fn read(file: &Path) -> Option<f64> {
    let asked: Asked = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    (asked.size.is_finite() && asked.size > 0.0).then_some(asked.size)
}

/// What a window has of it.
pub struct SharedZoom {
    file: PathBuf,
    /// The size asked for since the window opened, until it is taken. What was asked for before
    /// that is of no concern: a new window has the last zoom.
    news: Arc<Mutex<Option<f64>>>,
    watch: Option<FileWatch>,
}

impl SharedZoom {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            news: Arc::default(),
            watch: None,
        }
    }

    /// Starts watching, once. `changed` is called when there is a size to take.
    pub fn start(&mut self, changed: impl Fn() + Send + 'static) {
        if self.watch.is_some() {
            return;
        }
        if let Some(directory) = self.file.parent() {
            // Only an existing directory can be watched. `ask` says if it cannot be made.
            let _ = std::fs::create_dir_all(directory);
        }
        let (file, news) = (self.file.clone(), Arc::clone(&self.news));
        self.watch = FileWatch::new(std::slice::from_ref(&self.file), move || {
            if let Some(size) = read(&file) {
                *news.lock().unwrap_or_else(PoisonError::into_inner) = Some(size);
                changed();
            }
        });
    }

    pub fn take(&self) -> Option<f64> {
        self.news
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Asks every window for `size`, this one included.
    ///
    /// # Errors
    /// The file cannot be written.
    pub fn ask(&self, size: f64) -> std::io::Result<()> {
        if let Some(directory) = self.file.parent() {
            std::fs::create_dir_all(directory)?;
        }
        // Never half written, and of its own name: windows are programs of their own.
        let staged = self
            .file
            .with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&staged, serde_json::to_vec(&Asked { size })?)?;
        std::fs::rename(staged, &self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn a_size_asked_for_in_one_window_reaches_the_open_ones() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let file = path(&root.path().join("state"));
        let (sender, told) = channel();
        let window = || {
            let mut window = SharedZoom::new(file.clone());
            let sender = sender.clone();
            window.start(move || sender.send(()).unwrap());
            window
        };
        let (first, second) = (window(), window());
        assert_eq!(first.take(), None);
        first.ask(20.0).unwrap();
        for _ in 0..2 {
            told.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        assert_eq!((first.take(), second.take()), (Some(20.0), Some(20.0)));
        assert_eq!(second.take(), None);
        // One that opens later goes by the last zoom instead.
        assert_eq!(window().take(), None);
    }

    #[test]
    fn a_file_that_says_no_size_is_no_size() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let file = path(root.path());
        for text in [
            "",
            "{}",
            "{\"size\": 0}",
            "{\"size\": -3}",
            "{\"size\": \"20\"}",
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(read(&file), None, "{text}");
        }
        std::fs::write(&file, "{\"size\": 17.5}").unwrap();
        assert_eq!(read(&file), Some(17.5));
    }
}
