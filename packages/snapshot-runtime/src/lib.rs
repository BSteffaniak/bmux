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

use switchy_thread::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub use bmux_snapshot_protocol::SnapshotStatusReport;

mod own_participants;
pub use own_participants::OwnParticipants;

// ── Dirty flag ──────────────────────────────────────────────────────

/// Atomic dirty-mark + last-marked timestamp.
///
/// The snapshot plugin marks it when a participant reports a change of
/// its saved state; its debounce loop takes it
/// ([`take_dirty_after_debounce`](SnapshotDirtyFlag::take_dirty_after_debounce))
/// and saves once the flag has been set long enough ago.
#[derive(Debug, Default)]
pub struct SnapshotDirtyFlag {
    dirty: AtomicBool,
    last_marked_epoch_ms: AtomicU64,
}

impl SnapshotDirtyFlag {
    /// Create a fresh flag in the clean state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            dirty: AtomicBool::new(false),
            last_marked_epoch_ms: AtomicU64::new(0),
        }
    }

    /// Mark state as dirty. Records the current epoch-ms timestamp
    /// for the debounce window.
    pub fn mark_dirty(&self) {
        let now = epoch_millis_now();
        self.last_marked_epoch_ms.store(now, Ordering::SeqCst);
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

    /// The epoch-ms timestamp when the flag was most recently marked
    /// dirty. Returns `0` if the flag has never been marked.
    #[must_use]
    pub fn last_marked_epoch_ms(&self) -> u64 {
        self.last_marked_epoch_ms.load(Ordering::SeqCst)
    }

    /// If the flag is dirty and the last-marked timestamp is at least
    /// `debounce_ms` in the past, atomically clear the flag and
    /// return the previous timestamp. Otherwise return `None`.
    ///
    /// Used by the snapshot plugin's background task to decide when
    /// to flush.
    pub fn take_dirty_after_debounce(&self, debounce_ms: u64) -> Option<u64> {
        if !self.is_dirty() {
            return None;
        }
        let last = self.last_marked_epoch_ms();
        let now = epoch_millis_now();
        if now.saturating_sub(last) < debounce_ms {
            return None;
        }
        if self
            .dirty
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some(last)
        } else {
            None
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

// ── Utilities ───────────────────────────────────────────────────────

#[allow(clippy::cast_possible_truncation)]
fn epoch_millis_now() -> u64 {
    switchy_time::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_flag_starts_clean() {
        let flag = SnapshotDirtyFlag::new();
        assert!(!flag.is_dirty());
        assert_eq!(flag.last_marked_epoch_ms(), 0);
    }

    #[test]
    fn dirty_flag_mark_sets_bit_and_timestamp() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        assert!(flag.is_dirty());
        assert!(flag.last_marked_epoch_ms() > 0);
    }

    #[test]
    fn dirty_flag_clear_resets_bit_but_keeps_timestamp() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        let ts = flag.last_marked_epoch_ms();
        flag.clear();
        assert!(!flag.is_dirty());
        assert_eq!(flag.last_marked_epoch_ms(), ts);
    }

    #[test]
    fn take_dirty_after_debounce_waits_for_window() {
        let flag = SnapshotDirtyFlag::new();
        flag.mark_dirty();
        // Immediately: debounce window (1s) not yet elapsed.
        assert!(flag.take_dirty_after_debounce(1_000).is_none());
        // Zero-ms debounce always takes.
        assert!(flag.take_dirty_after_debounce(0).is_some());
        // Flag is now clean.
        assert!(!flag.is_dirty());
    }
}
