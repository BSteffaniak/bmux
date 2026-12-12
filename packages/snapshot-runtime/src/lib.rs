//! Neutral primitive crate for snapshot orchestration.
//!
//! Shared by the `bmux.snapshot` plugin and its participant plugins: the
//! dirty flag the plugin debounces saves with, the orchestration error and
//! report types, and [`OwnParticipants`], through which a participant plugin
//! serves its `StatefulPlugin` handles on the snapshot plugin's participant
//! extension point. Snapshot-domain primitives stay out of
//! `bmux_plugin_sdk` and the host.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use std::time::Duration;

use bmux_plugin_sdk::rt::time::Instant;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

pub use bmux_snapshot_protocol::SnapshotStatusReport;

mod own_participants;
pub use own_participants::OwnParticipants;

// ── Dirty flag ──────────────────────────────────────────────────────

/// Atomic dirty-mark + the time it was last marked.
///
/// The snapshot plugin marks it when a participant reports a change of
/// its saved state; its debounce loop takes it
/// ([`take_dirty_after_debounce`](SnapshotDirtyFlag::take_dirty_after_debounce))
/// and saves once the flag has been set long enough ago. Times are on the
/// plugin's clock (`rt::time`), monotonic, as its debounce timer's.
#[derive(Debug, Default)]
pub struct SnapshotDirtyFlag {
    dirty: AtomicBool,
    last_marked: Mutex<Option<Instant>>,
}

impl SnapshotDirtyFlag {
    /// Create a fresh flag in the clean state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dirty: AtomicBool::new(false),
            last_marked: Mutex::new(None),
        }
    }

    fn last_marked_slot(&self) -> MutexGuard<'_, Option<Instant>> {
        self.last_marked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Mark state as dirty. Records the current time for the debounce
    /// window.
    pub fn mark_dirty(&self) {
        *self.last_marked_slot() = Some(Instant::now());
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// Whether the flag is currently dirty.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    /// Clear the flag. Idempotent.
    pub fn clear(&self) {
        self.dirty.store(false, Ordering::SeqCst);
    }

    /// When the flag was most recently marked dirty, if ever.
    #[must_use]
    pub fn last_marked(&self) -> Option<Instant> {
        *self.last_marked_slot()
    }

    /// If the flag is dirty and was last marked at least `debounce` ago,
    /// atomically clear it and return `true`. Otherwise return `false`.
    ///
    /// Used by the snapshot plugin's background task to decide when
    /// to flush.
    pub fn take_dirty_after_debounce(&self, debounce: Duration) -> bool {
        if !self.is_dirty() {
            return false;
        }
        if self
            .last_marked()
            .is_some_and(|marked| marked.elapsed() < debounce)
        {
            return false;
        }
        self.dirty
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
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
    fn dirty_flag_starts_clean() {
        let flag = SnapshotDirtyFlag::new();
        assert!(!flag.is_dirty());
        assert_eq!(flag.last_marked(), None);
    }

    #[test]
    fn dirty_flag_mark_sets_bit_and_time() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        assert!(flag.is_dirty());
        assert!(flag.last_marked().is_some());
    }

    #[test]
    fn dirty_flag_clear_resets_bit_but_keeps_time() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        let marked = flag.last_marked();
        flag.clear();
        assert!(!flag.is_dirty());
        assert_eq!(flag.last_marked(), marked);
    }

    #[test]
    fn take_dirty_after_debounce_waits_for_window() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        // Immediately: debounce window (1h) not yet elapsed.
        assert!(!flag.take_dirty_after_debounce(Duration::from_secs(3600)));
        // Zero debounce always takes.
        assert!(flag.take_dirty_after_debounce(Duration::ZERO));
        // Flag is now clean.
        assert!(!flag.is_dirty());
    }
}
