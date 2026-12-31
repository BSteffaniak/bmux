//! What the start screen remembers between launches: what to always do, which scene it was in,
//! and when each session was used.
//!
//! Small JSON in the program's state directory. Losing it costs a question, so a file that cannot be
//! read counts as empty.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bmux_config::OnLaunch;
use bmux_start_screen::Always;
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

const FILE_NAME: &str = "start.json";
/// Sessions whose last use is kept: far more than anybody chooses among.
const KEPT: usize = 200;

/// What to do at every start for somebody who ticked "always" on `chosen`.
#[must_use]
pub const fn always(chosen: Always) -> OnLaunch {
    match chosen {
        Always::Continue => OnLaunch::Continue,
        Always::BringBack => OnLaunch::Saved,
        Always::Fresh => OnLaunch::Fresh,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartMemory {
    /// What "always do this" was ticked for.
    pub on_launch: Option<OnLaunch>,
    /// The scene the start screen was in.
    pub scene: Option<String>,
    /// When sessions were gone into, in milliseconds of the epoch.
    pub used: BTreeMap<Uuid, u64>,
}

impl StartMemory {
    #[must_use]
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(FILE_NAME)
    }

    #[must_use]
    pub fn load(path: &Path) -> Self {
        let text = switchy_fs::sync::read(path).ok();
        text.and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default()
    }

    /// Note that `session` is used at `now`.
    pub fn uses(&mut self, session: Uuid, now: u64) {
        self.used.insert(session, now);
        while self.used.len() > KEPT {
            let oldest = self.used.iter().min_by_key(|(_, used)| **used);
            let Some(oldest) = oldest.map(|(session, _)| *session) else {
                break;
            };
            self.used.remove(&oldest);
        }
    }

    /// Replace the file, whole or not at all.
    ///
    /// # Errors
    /// The state directory or file cannot be written.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            switchy_fs::sync::create_dir_all(parent)?;
        }
        // Windows opened at once do not write the same file.
        let staged = path.with_extension(format!("json.{}.tmp", Uuid::new_v4()));
        switchy_fs::sync::write(&staged, serde_json::to_vec_pretty(self)?)?;
        switchy_fs::sync::rename(staged, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_kept_and_a_damaged_file_only_asks_again() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = StartMemory::path(&root.path().join("state"));
        assert_eq!(StartMemory::load(&path), StartMemory::default());
        let mut memory = StartMemory {
            on_launch: Some(OnLaunch::Continue),
            scene: Some("deep-space".into()),
            ..StartMemory::default()
        };
        memory.uses(Uuid::from_u128(7), 1234);
        memory.save(&path).unwrap();
        assert_eq!(StartMemory::load(&path), memory);
        std::fs::write(&path, "{").unwrap();
        assert_eq!(StartMemory::load(&path), StartMemory::default());
    }

    #[test]
    fn the_sessions_used_longest_ago_are_forgotten_first() {
        let mut memory = StartMemory::default();
        for at in 0..KEPT as u64 + 5 {
            memory.uses(Uuid::from_u128(u128::from(at)), at);
        }
        assert_eq!(memory.used.len(), KEPT);
        assert_eq!(memory.used.values().min(), Some(&5));
    }
}
