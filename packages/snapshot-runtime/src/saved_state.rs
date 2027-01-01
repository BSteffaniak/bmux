//! State a snapshot contains, behind a lock that reports every change of it.
//!
//! A participant plugin that had to report its changes at each place that
//! makes one would forget some. It keeps its state in a [`SavedState`]
//! instead: whoever takes the write lock and leaves the saved part different
//! has reported it.
use core::ops::{Deref, DerefMut};
use switchy_thread::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// State of which a snapshot contains a part.
pub trait Saved {
    /// The part a snapshot contains.
    type Part: PartialEq;

    /// The part a snapshot taken now would contain.
    fn saved(&self) -> Self::Part;

    /// Whether something in `before` is gone from `after`: a user closed it, and it must not
    /// come back, so this is reported apart from other changes.
    fn removed(_before: &Self::Part, _after: &Self::Part) -> bool {
        false
    }
}

type Report = dyn Fn() + Send + Sync;

/// The lock is poisoned: a change of the state panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Poisoned;

/// A lock over state a snapshot contains a part of.
///
/// The part is compared at each write, so this is for small state that is
/// not written on a hot path.
pub struct SavedState<T> {
    state: RwLock<T>,
    report: Option<Box<Report>>,
    /// Told of removals, instead of `report`.
    report_removal: Option<Box<Report>>,
}

impl<T> core::fmt::Debug for SavedState<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SavedState")
            .field("reports_changes", &self.report.is_some())
            .finish_non_exhaustive()
    }
}

impl<T: Saved> SavedState<T> {
    /// `state`, whose changes nobody is told of.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)] // the simulator's lock is not made in a constant
    pub fn new(state: T) -> Self {
        Self {
            state: RwLock::new(state),
            report: None,
            report_removal: None,
        }
    }

    /// `state`, which calls `report` after each change of its saved part,
    /// with the lock released.
    #[must_use]
    pub fn reporting(state: T, report: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            state: RwLock::new(state),
            report: Some(Box::new(report)),
            report_removal: None,
        }
    }

    /// Call `report` instead after a change that [removed](Saved::removed) something.
    #[must_use]
    pub fn reporting_removals(mut self, report: impl Fn() + Send + Sync + 'static) -> Self {
        self.report_removal = Some(Box::new(report));
        self
    }

    /// Read the state.
    ///
    /// # Errors
    /// The lock is poisoned.
    pub fn read(&self) -> Result<RwLockReadGuard<'_, T>, Poisoned> {
        self.state.read().map_err(|_| Poisoned)
    }

    /// Change the state. Dropping the guard reports the change, if it was one
    /// of the saved part.
    ///
    /// # Errors
    /// The lock is poisoned.
    pub fn write(&self) -> Result<SavedStateGuard<'_, T>, Poisoned> {
        let state = self.state.write().map_err(|_| Poisoned)?;
        let reports = self.report.as_deref().map(|report| {
            let removal = self.report_removal.as_deref().unwrap_or(report);
            (state.saved(), report, removal)
        });
        Ok(SavedStateGuard {
            state: Some(state),
            reports,
        })
    }
}

/// Write access to a [`SavedState`].
pub struct SavedStateGuard<'a, T: Saved> {
    /// Held until the guard is dropped.
    state: Option<RwLockWriteGuard<'a, T>>,
    /// The saved part as it was, and whom to tell when it differs, or lacks something.
    reports: Option<(T::Part, &'a Report, &'a Report)>,
}

impl<T: Saved> Deref for SavedStateGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.state.as_deref().expect("held until dropped")
    }
}

impl<T: Saved> DerefMut for SavedStateGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.state.as_deref_mut().expect("held until dropped")
    }
}

impl<T: Saved> Drop for SavedStateGuard<'_, T> {
    fn drop(&mut self) {
        let Some(state) = self.state.take() else {
            return;
        };
        let report = self.reports.take().and_then(|(before, report, removal)| {
            let after = state.saved();
            if T::removed(&before, &after) {
                Some(removal)
            } else {
                (after != before).then_some(report)
            }
        });
        drop(state);
        if let Some(report) = report {
            report();
        }
    }
}

/// A report of saved-state changes to the snapshot plugin.
///
/// Its task is named `$name` and it goes through the host services
/// `$services`; without a snapshot plugin the report fails and nothing is
/// saved. The calling crate depends on `bmux_plugin`, `bmux_plugin_sdk` and
/// `bmux_snapshot_plugin_api`.
#[macro_export]
macro_rules! changes_report {
    ($name:expr, $services:expr) => {{
        let services: ::bmux_plugin_sdk::PluginHostServices = $services;
        ::bmux_plugin::coalesced_report::CoalescedReport::new($name, move || {
            let changes = ::bmux_snapshot_plugin_api::snapshot_changes_v1::v1::Client::remote(
                services.clone(),
            );
            async move {
                let _ = changes.mark_dirty().await;
            }
        })
    }};
}

/// As [`changes_report!`], for what a user closed: it is saved without the wait for other
/// changes, or it would come back if the server were killed meanwhile. A snapshot plugin
/// that does not know of removals is told of a change.
#[macro_export]
macro_rules! removals_report {
    ($name:expr, $services:expr) => {{
        let services: ::bmux_plugin_sdk::PluginHostServices = $services;
        ::bmux_plugin::coalesced_report::CoalescedReport::new($name, move || {
            let removals = ::bmux_snapshot_plugin_api::snapshot_removals_v1::v1::Client::remote(
                services.clone(),
            );
            let changes = ::bmux_snapshot_plugin_api::snapshot_changes_v1::v1::Client::remote(
                services.clone(),
            );
            async move {
                if removals.mark_removed().await.is_err() {
                    let _ = changes.mark_dirty().await;
                }
            }
        })
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::Arc;
    use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct State {
        saved: u32,
        transient: u32,
    }

    impl Saved for State {
        type Part = u32;

        fn saved(&self) -> u32 {
            self.saved
        }

        fn removed(before: &u32, after: &u32) -> bool {
            after < before
        }
    }

    #[test]
    fn a_removal_is_reported_apart() {
        let reports = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let (changes, removals) = (Arc::clone(&reports), Arc::clone(&reports));
        let state = SavedState::reporting(State::default(), move || {
            changes.0.fetch_add(1, Ordering::SeqCst);
        })
        .reporting_removals(move || {
            removals.1.fetch_add(1, Ordering::SeqCst);
        });
        let counts = || {
            (
                reports.0.load(Ordering::SeqCst),
                reports.1.load(Ordering::SeqCst),
            )
        };
        state.write().unwrap().saved = 2;
        assert_eq!(counts(), (1, 0));
        state.write().unwrap().saved = 1;
        assert_eq!(counts(), (1, 1));
        state.write().unwrap().transient = 5;
        assert_eq!(counts(), (1, 1));
    }

    #[test]
    fn only_a_change_of_the_saved_part_is_reported() {
        let reports = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reports);
        let state = SavedState::reporting(State::default(), move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        let reported = || reports.load(Ordering::SeqCst);

        drop(state.write().unwrap());
        state.write().unwrap().transient = 1;
        state.write().unwrap().saved = 0;
        assert_eq!(reported(), 0);

        let mut guard = state.write().unwrap();
        guard.saved = 1;
        guard.saved = 2;
        assert_eq!(reported(), 0);
        drop(guard);
        assert_eq!(reported(), 1);
        assert_eq!(state.read().unwrap().saved, 2);
        assert_eq!(state.read().unwrap().transient, 1);
    }
}
