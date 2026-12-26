//! Neutral primitive crate for snapshot orchestration.
//!
//! Shared by the `bmux.snapshot` plugin and its participant plugins: the
//! dirty flag the plugin debounces saves with, the orchestration error and
//! report types, [`SavedState`], which reports every change of the state a
//! participant saves, and [`OwnParticipants`], through which a participant plugin
//! serves its `StatefulPlugin` handles on the snapshot plugin's participant
//! extension point. Snapshot-domain primitives stay out of
//! `bmux_plugin_sdk` and the host.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use std::time::Duration;

use bmux_plugin_sdk::rt::time::Instant;
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

pub use bmux_snapshot_protocol::SnapshotStatusReport;

mod own_participants;
mod saved_state;
pub use own_participants::OwnParticipants;
pub use saved_state::{Poisoned, Saved, SavedState, SavedStateGuard};

// ── Dirty flag ──────────────────────────────────────────────────────

/// How many debounce windows a change waits at most while others follow it.
const MAX_WINDOWS: u32 = 10;

/// When the changes not saved yet were marked.
#[derive(Debug, Clone, Copy)]
struct Marks {
    first: Instant,
    last: Instant,
}

/// The mark that saved state changed since it was last collected.
///
/// The snapshot plugin marks it when a participant reports a change of
/// its saved state; its debounce loop saves once the flag
/// [is due](SnapshotDirtyFlag::is_due). A save [takes](SnapshotDirtyFlag::take)
/// the flag before it collects anything, so that a change made meanwhile
/// marks it anew. Times are on the plugin's clock (`rt::time`), monotonic,
/// as its debounce timer's.
#[derive(Debug, Default)]
pub struct SnapshotDirtyFlag(Mutex<Option<Marks>>);

impl SnapshotDirtyFlag {
    /// Create a fresh flag in the clean state.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)] // the simulator's lock is not made in a constant
    pub fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn marks(&self) -> MutexGuard<'_, Option<Marks>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Mark state as dirty, now.
    pub fn mark_dirty(&self) {
        let now = Instant::now();
        self.marks()
            .get_or_insert(Marks {
                first: now,
                last: now,
            })
            .last = now;
    }

    /// Whether the flag is currently dirty.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.marks().is_some()
    }

    /// Whether the marked changes are to be saved now: none followed for
    /// `debounce`, or the first has waited for ten times that, so that
    /// changes that never pause are saved too.
    #[must_use]
    pub fn is_due(&self, debounce: Duration) -> bool {
        self.marks().is_some_and(|marks| {
            marks.last.elapsed() >= debounce
                || marks.first.elapsed() >= debounce.saturating_mul(MAX_WINDOWS)
        })
    }

    /// Clear the flag for a save that starts now. Unless the save is
    /// [done](Collecting::done), dropping what this returns marks the flag
    /// again: the save failed or was abandoned, and the changes are still to
    /// be saved.
    #[must_use = "dropping it marks the flag again"]
    pub fn take(&self) -> Collecting<'_> {
        Collecting {
            flag: self,
            was_dirty: self.marks().take().is_some(),
        }
    }
}

/// A save under way, which took the marks of a [`SnapshotDirtyFlag`].
#[derive(Debug)]
pub struct Collecting<'a> {
    flag: &'a SnapshotDirtyFlag,
    was_dirty: bool,
}

impl Collecting<'_> {
    /// Everything marked before the flag was taken is saved.
    pub fn done(mut self) {
        self.was_dirty = false;
    }
}

impl Drop for Collecting<'_> {
    fn drop(&mut self) {
        if self.was_dirty {
            self.flag.mark_dirty();
        }
    }
}

// ── Orchestration errors and reports ───────────────────────────────

/// Errors of snapshot orchestration.
#[derive(Debug, switchy_error_derive::Error)]
pub enum SnapshotOrchestratorError {
    /// Snapshot persistence is disabled (no file path configured).
    #[error("snapshot persistence is disabled")]
    Disabled,
    /// I/O failure reading or writing the snapshot file.
    #[error("snapshot I/O failure: {0}")]
    Io(String),
    /// Encode/decode failure for the combined envelope.
    #[error("snapshot codec failure: {0}")]
    Codec(String),
    /// Failure propagated from a `StatefulPlugin` participant.
    #[error("stateful plugin '{plugin}' failed: {details}")]
    Participant { plugin: String, details: String },
    /// Generic catch-all.
    #[error("snapshot orchestrator error: {0}")]
    Other(String),
}

/// Result alias for snapshot-orchestrator operations.
pub type SnapshotOrchestratorResult<T> = core::result::Result<T, SnapshotOrchestratorError>;

/// Report of a restore. Counts are aggregates over every participant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreSummary {
    /// Number of participating plugins that restored successfully.
    pub restored_plugins: usize,
    /// Number of participants that failed with a
    /// per-plugin error (orchestrator continues past per-plugin
    /// failures).
    pub failed_plugins: usize,
}

/// Report of a dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRunReport {
    /// Whether the snapshot on disk decoded cleanly.
    pub ok: bool,
    /// Human-readable summary (section count, participant ids, etc.).
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flag_is_due_once_its_window_passed() {
        let flag = SnapshotDirtyFlag::new();
        assert!(!flag.is_dirty() && !flag.is_due(Duration::ZERO));
        flag.mark_dirty();
        assert!(flag.is_dirty());
        assert!(!flag.is_due(Duration::from_hours(1)));
        assert!(flag.is_due(Duration::ZERO));
        // Looking does not take it.
        assert!(flag.is_dirty());
    }

    #[test]
    fn changes_that_never_pause_are_due_too() {
        let flag = SnapshotDirtyFlag::new();
        let window = Duration::from_millis(5);
        // Every mark is newer than the window: only the first one's age ends this.
        let looking = std::time::Instant::now();
        loop {
            flag.mark_dirty();
            if flag.is_due(window) {
                break;
            }
            assert!(looking.elapsed() < Duration::from_mins(1), "never due");
        }
    }

    #[test]
    fn a_save_takes_the_marks_before_it_and_leaves_those_after() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        let save = flag.take();
        assert!(!flag.is_dirty());
        save.done();
        assert!(!flag.is_dirty());

        flag.mark_dirty();
        let save = flag.take();
        flag.mark_dirty();
        save.done();
        assert!(flag.is_dirty(), "a change during the save is lost");
    }

    #[test]
    fn a_save_that_is_not_done_leaves_the_changes_marked() {
        let flag = SnapshotDirtyFlag::new();
        drop(flag.take());
        assert!(!flag.is_dirty(), "nothing had changed");
        flag.mark_dirty();
        drop(flag.take());
        assert!(flag.is_dirty());
    }
}
