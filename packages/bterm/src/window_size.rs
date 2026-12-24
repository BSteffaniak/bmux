//! The window size remembered between runs (`[bterm.window].remember_size`).
//!
//! A window that closes at a size of its own (not maximized or fullscreen, where the screen
//! chose it) saves it; the next window opens at it. The file is small JSON in Bterm's state
//! directory, written once when the window closes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "window-size.json";

/// A logical window size.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RememberedSize {
    pub width: f64,
    pub height: f64,
}

impl RememberedSize {
    const fn plausible(self) -> bool {
        self.width.is_finite()
            && self.height.is_finite()
            && self.width >= 64.0
            && self.height >= 64.0
            && self.width <= 32768.0
            && self.height <= 32768.0
    }
}

/// Where the remembered size of windows using `state_dir` is kept.
#[must_use]
pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

/// The remembered size, if one was saved and is plausible.
#[must_use]
pub fn load(path: &Path) -> Option<RememberedSize> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<RememberedSize>(&text)
        .ok()
        .filter(|size| size.plausible())
}

/// Remember `size`, replacing the file atomically.
///
/// # Errors
/// The state directory or file cannot be written.
pub fn save(path: &Path, size: RememberedSize) -> std::io::Result<()> {
    if !size.plausible() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staged = path.with_extension("json.tmp");
    std::fs::write(&staged, serde_json::to_vec(&size)?)?;
    std::fs::rename(staged, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_size_is_loaded_and_implausible_ones_are_not() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let file = path(&root.path().join("state"));
        assert_eq!(load(&file), None);
        let size = RememberedSize {
            width: 1200.5,
            height: 800.0,
        };
        save(&file, size).unwrap();
        assert_eq!(load(&file), Some(size));
        save(
            &file,
            RememberedSize {
                width: 10.0,
                height: 800.0,
            },
        )
        .unwrap();
        assert_eq!(load(&file), Some(size), "a tiny size is never remembered");
        std::fs::write(&file, b"{\"width\": 1e9, \"height\": 2}").unwrap();
        assert_eq!(load(&file), None);
    }
}
