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

use bmux_plugin_sdk::rt::time::{Instant, sleep};
use switchy_async::sync::Notify;
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

pub use bmux_snapshot_protocol::SnapshotStatusReport;

mod own_participants;
mod saved_state;
pub use own_participants::OwnParticipants;
pub use saved_state::{Poisoned, Saved, SavedState, SavedStateGuard};

// ── Dirty flag ──────────────────────────────────────────────────────

/// How many debounce windows a change waits at most while others follow it.
const MAX_WINDOWS: u32 = 10;

/// How long a removal waits at most. What was closed comes back, its command running
/// again, if the server is killed before that is saved; what one close removes in several
/// plugins is one save.
const REMOVAL_WINDOW: Duration = Duration::from_millis(50);

/// The least time between two saves for removals: many closes in a row are a few saves.
const REMOVAL_PAUSE: Duration = Duration::from_millis(500);

/// When the changes not saved yet were marked.
#[derive(Debug, Clone, Copy)]
struct Marks {
    first: Instant,
    last: Instant,
    /// The first removal among them.
    removed: Option<Instant>,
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
pub struct SnapshotDirtyFlag {
    marks: Mutex<Option<Marks>>,
    /// When a save last took a removal.
    removal_taken: Mutex<Option<Instant>>,
    /// Wakes [`Self::settled`] and [`Self::woken`].
    wake: Notify,
    /// Ends a wait of [`Self::settled`] that began before a removal.
    removal: Notify,
}

impl SnapshotDirtyFlag {
    /// Create a fresh flag in the clean state.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)] // the simulator's lock is not made in a constant
    pub fn new() -> Self {
        Self {
            marks: Mutex::new(None),
            removal_taken: Mutex::new(None),
            wake: Notify::new(),
            removal: Notify::new(),
        }
    }

    fn marks(&self) -> MutexGuard<'_, Option<Marks>> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn removal_taken(&self) -> MutexGuard<'_, Option<Instant>> {
        self.removal_taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Mark state as dirty, now.
    pub fn mark_dirty(&self) {
        self.mark(false);
    }

    /// Mark that something saved was removed, now: due without the debounce.
    pub fn mark_removed(&self) {
        self.mark(true);
    }

    fn mark(&self, removed: bool) {
        let now = Instant::now();
        {
            let mut marks = self.marks();
            let marks = marks.get_or_insert(Marks {
                first: now,
                last: now,
                removed: None,
            });
            marks.last = now;
            if removed {
                marks.removed.get_or_insert(now);
            }
        }
        if removed {
            self.removal.notify_one();
        }
        self.wake();
    }

    /// Wake the task that waits for this flag, to look at what else it saves by.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Wait for the next mark or [`Self::wake`]. One that came while nobody waited is not lost.
    /// Only one task waits for a flag.
    pub async fn woken(&self) {
        self.wake.notified().await;
    }

    /// Wait until the marked changes [are due](Self::is_due). While the flag is
    /// clean, no timer runs.
    pub async fn settled(&self, debounce: Duration) {
        loop {
            match self.due_in(debounce) {
                Some(Duration::ZERO) => return,
                Some(left) => {
                    switchy_async::select! {
                        () = sleep(left) => {}
                        () = self.removal.notified() => {}
                    }
                }
                None => self.woken().await,
            }
        }
    }

    /// Whether the flag is currently dirty.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.marks().is_some()
    }

    /// Whether the marked changes are to be saved now: none followed for
    /// `debounce`, or the first has waited for ten times that, so that
    /// changes that never pause are saved too. A removal waits for a moment only.
    #[must_use]
    pub fn is_due(&self, debounce: Duration) -> bool {
        self.due_in(debounce) == Some(Duration::ZERO)
    }

    /// How long until the marked changes are due; `None` while there are none.
    fn due_in(&self, debounce: Duration) -> Option<Duration> {
        self.marks().map(|marks| {
            let settled = debounce.saturating_sub(marks.last.elapsed()).min(
                debounce
                    .saturating_mul(MAX_WINDOWS)
                    .saturating_sub(marks.first.elapsed()),
            );
            marks.removed.map_or(settled, |removed| {
                let pause = self.removal_taken().map_or(Duration::ZERO, |taken| {
                    REMOVAL_PAUSE.saturating_sub(taken.elapsed())
                });
                settled.min(REMOVAL_WINDOW.saturating_sub(removed.elapsed()).max(pause))
            })
        })
    }

    /// Clear the flag for a save that starts now. Unless the save is
    /// [done](Collecting::done), dropping what this returns marks the flag
    /// again: the save failed or was abandoned, and the changes are still to
    /// be saved.
    #[must_use = "dropping it marks the flag again"]
    pub fn take(&self) -> Collecting<'_> {
        let marks = self.marks().take();
        if marks.is_some_and(|marks| marks.removed.is_some()) {
            *self.removal_taken() = Some(Instant::now());
        }
        Collecting {
            flag: self,
            was_dirty: marks.is_some(),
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

    #[switchy_async::test]
    async fn a_removal_does_not_wait_for_the_changes_around_it() {
        let hour = Duration::from_hours(1);
        let flag = switchy_thread::sync::Arc::new(SnapshotDirtyFlag::new());
        flag.mark_dirty();
        let marking = switchy_thread::sync::Arc::clone(&flag);
        let removal = switchy_async::task::spawn(async move {
            // The wait for the first change has begun.
            sleep(Duration::from_millis(20)).await;
            marking.mark_removed();
            marking.mark_dirty();
        });
        switchy_async::time::timeout(Duration::from_mins(1), flag.settled(hour))
            .await
            .unwrap();
        removal.await.unwrap();
        flag.take().done();
        flag.mark_dirty();
        assert!(!flag.is_due(hour), "the removal was saved");
    }

    /// A script that closes tab after tab: a few saves, not one for each.
    #[switchy_async::test]
    async fn removals_in_a_row_share_saves() {
        let hour = Duration::from_hours(1);
        let flag = SnapshotDirtyFlag::new();
        let started = Instant::now();
        let mut saves = 0;
        for _ in 0..40 {
            flag.mark_removed();
            if flag.is_due(hour) {
                flag.take().done();
                saves += 1;
            }
            sleep(Duration::from_millis(20)).await;
        }
        let most = 1 + started.elapsed().as_millis() / REMOVAL_PAUSE.as_millis();
        assert!(saves >= 1 && saves <= most, "{saves} saves, at most {most}");
        // The last ones are not forgotten.
        flag.mark_removed();
        switchy_async::time::timeout(Duration::from_mins(1), flag.settled(hour))
            .await
            .unwrap();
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

    #[switchy_async::test]
    async fn settled_waits_for_a_mark_and_for_the_last_one() {
        let window = Duration::from_millis(200);
        let flag = switchy_thread::sync::Arc::new(SnapshotDirtyFlag::new());
        // Nothing marked: no time makes it settle.
        assert!(
            switchy_async::time::timeout(window * 2, flag.settled(window))
                .await
                .is_err()
        );
        flag.mark_dirty();
        let marked = Instant::now();
        let marking = switchy_thread::sync::Arc::clone(&flag);
        let again = switchy_async::task::spawn(async move {
            sleep(Duration::from_millis(100)).await;
            marking.mark_dirty();
        });
        flag.settled(window).await;
        again.await.unwrap();
        assert!(marked.elapsed() >= window + Duration::from_millis(100));
        assert!(flag.is_due(window));
    }

    /// Changes that never pause settle ten windows after the first.
    #[switchy_async::test]
    async fn settled_ends_while_changes_keep_coming() {
        let window = Duration::from_millis(200);
        let flag = switchy_thread::sync::Arc::new(SnapshotDirtyFlag::new());
        flag.mark_dirty();
        let marked = Instant::now();
        let marking = switchy_thread::sync::Arc::clone(&flag);
        let again = switchy_async::task::spawn(async move {
            loop {
                sleep(Duration::from_millis(20)).await;
                marking.mark_dirty();
            }
        });
        switchy_async::time::timeout(window * 50, flag.settled(window))
            .await
            .unwrap();
        again.abort();
        // The mark was made just before `marked`.
        assert!(marked.elapsed() + window / 4 >= window * MAX_WINDOWS);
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
