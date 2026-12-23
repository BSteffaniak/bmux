//! Which tiers kernels use: what the CPU has, less what the environment, the host process and
//! the calling scope rule out.

use std::fmt;

use crate::{Limit, Tiers};

/// The environment variable that overrides every other choice for one run: a [`Limit`].
pub const ENV_VAR: &str = "BMUX_CPU_TIER";

/// What decided the process's tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// The CPU alone: nothing set a limit.
    Detected,
    /// [`set_process_limit`].
    Process,
    /// [`ENV_VAR`].
    Environment,
    /// This crate's `force-portable` or `simulator` feature.
    Build,
}

/// The process's choice of tiers and how it came about, for diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Selection {
    /// The tiers kernels use outside [`with_limit`].
    pub tiers: Tiers,
    /// The tiers the CPU has. [`Tiers::PORTABLE`] when the build never asks it.
    pub detected: Tiers,
    /// The limit applied to them.
    pub limit: Limit,
    /// Where the limit comes from.
    pub source: Source,
    /// The value of [`ENV_VAR`], if it is set to something that is no [`Limit`] and so was
    /// ignored.
    pub ignored_environment: Option<String>,
}

/// [`set_process_limit`] came too late: kernels already run with other tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessLimitError {
    /// The tiers the process uses, and keeps using.
    pub tiers: Tiers,
}

impl fmt::Display for ProcessLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the SIMD level is already decided for this process ({})",
            self.tiers.best()
        )
    }
}

impl std::error::Error for ProcessLimitError {}

/// The name of the most preferred tier in use, for telemetry and logs.
#[must_use]
pub fn tier_name() -> &'static str {
    active().best().name()
}

pub use choice::{active, available, selection, set_process_limit, with_limit, with_tiers};

#[cfg(not(any(feature = "force-portable", feature = "simulator")))]
mod choice {
    use std::cell::Cell;
    use std::sync::OnceLock;

    use super::{ENV_VAR, ProcessLimitError, Selection, Source};
    use crate::{Limit, Tiers};

    static SELECTION: OnceLock<Selection> = OnceLock::new();

    thread_local! {
        #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
        static SCOPE: Cell<Option<Tiers>> = const { Cell::new(None) };
    }

    /// The process's choice of tiers. The first call (or the first kernel) decides it.
    #[must_use]
    pub fn selection() -> &'static Selection {
        SELECTION.get_or_init(|| decide_here(None))
    }

    /// The tiers the calling thread's kernels may use now.
    #[inline]
    #[must_use]
    pub fn active() -> Tiers {
        SCOPE.get().unwrap_or_else(|| selection().tiers)
    }

    /// Limit the tiers of the whole process. Call it before the first kernel runs, typically
    /// with a setting read at startup. [`ENV_VAR`] wins over it.
    ///
    /// # Errors
    ///
    /// * If the process already uses other tiers than this limit gives; they stay
    pub fn set_process_limit(limit: Limit) -> Result<(), ProcessLimitError> {
        let selection = SELECTION.get_or_init(|| decide_here(Some(limit)));
        if selection.source == Source::Environment
            || limit.apply(selection.detected) == selection.tiers
        {
            Ok(())
        } else {
            Err(ProcessLimitError {
                tiers: selection.tiers,
            })
        }
    }

    /// Run `work` with `limit` in place of the process's limit, on this thread: work it hands
    /// to other threads needs its own scope there. [`ENV_VAR`] still caps it.
    pub fn with_limit<R>(limit: Limit, work: impl FnOnce() -> R) -> R {
        with_tiers(limit.apply(available()), work)
    }

    /// The tiers a scope may use: the CPU's, capped by the environment. Crate-private.
    pub fn available() -> Tiers {
        let selection = selection();
        if selection.source == Source::Environment {
            selection.tiers
        } else {
            selection.detected
        }
    }

    /// Run `work` with exactly `tiers`, as far as they are [`available`]. Crate-private.
    pub fn with_tiers<R>(tiers: Tiers, work: impl FnOnce() -> R) -> R {
        struct Restore(Option<Tiers>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SCOPE.set(self.0);
            }
        }
        // Never more than the CPU has: entering a tier it lacks would be undefined behaviour.
        let tiers = tiers.intersection(available());
        let _restore = Restore(SCOPE.replace(Some(tiers)));
        work()
    }

    fn decide_here(process: Option<Limit>) -> Selection {
        let environment = std::env::var_os(ENV_VAR);
        let environment = environment.as_ref().map(|value| value.to_string_lossy());
        decide(Tiers::detect(), environment.as_deref(), process)
    }

    /// The choice for a CPU with `detected`, an [`ENV_VAR`] of `environment` and a process
    /// limit of `process`. An empty variable counts as unset.
    pub(super) fn decide(
        detected: Tiers,
        environment: Option<&str>,
        process: Option<Limit>,
    ) -> Selection {
        let mut ignored_environment = None;
        let environment = environment
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| {
                value
                    .parse::<Limit>()
                    .inspect_err(|_| ignored_environment = Some(value.to_owned()))
                    .ok()
            });
        let (limit, source) = match (environment, process) {
            (Some(limit), _) => (limit, Source::Environment),
            (None, Some(limit)) => (limit, Source::Process),
            (None, None) => (Limit::Auto, Source::Detected),
        };
        Selection {
            tiers: limit.apply(detected),
            detected,
            limit,
            source,
            ignored_environment,
        }
    }
}

/// Builds that always run the portable version. Everything is a constant, so kernels' other
/// versions are dropped from the program.
#[cfg(any(feature = "force-portable", feature = "simulator"))]
mod choice {
    use super::{ProcessLimitError, Selection, Source};
    use crate::{Limit, Tiers};

    /// The process's choice of tiers: always portable in this build.
    #[must_use]
    pub const fn selection() -> &'static Selection {
        &Selection {
            tiers: Tiers::PORTABLE,
            detected: Tiers::PORTABLE,
            limit: Limit::OFF,
            source: Source::Build,
            ignored_environment: None,
        }
    }

    /// The tiers the calling thread's kernels may use now: always portable in this build.
    #[inline]
    #[must_use]
    pub const fn active() -> Tiers {
        Tiers::PORTABLE
    }

    /// Limit the tiers of the whole process: nothing to do in this build.
    ///
    /// # Errors
    ///
    /// * Never in this build
    pub const fn set_process_limit(_limit: Limit) -> Result<(), ProcessLimitError> {
        Ok(())
    }

    /// Run `work`: this build is always portable.
    pub fn with_limit<R>(_limit: Limit, work: impl FnOnce() -> R) -> R {
        work()
    }

    pub const fn available() -> Tiers {
        Tiers::PORTABLE
    }

    pub fn with_tiers<R>(_tiers: Tiers, work: impl FnOnce() -> R) -> R {
        work()
    }
}

#[cfg(all(test, not(any(feature = "force-portable", feature = "simulator"))))]
mod tests {
    use super::choice::decide;
    use super::*;
    use crate::Tier;

    /// Every tier of this architecture.
    fn full() -> Tiers {
        Tier::ALL
            .into_iter()
            .filter(|tier| tier.is_native())
            .fold(Tiers::PORTABLE, Tiers::with)
    }

    #[test]
    fn the_environment_wins_over_the_process_limit() {
        let detected = decide(full(), None, None);
        assert_eq!(
            (detected.tiers, detected.source),
            (full(), Source::Detected)
        );
        let limited = decide(full(), None, Some(Limit::OFF));
        assert_eq!(
            (limited.tiers, limited.source),
            (Tiers::PORTABLE, Source::Process)
        );
        let forced = decide(full(), Some("portable"), Some(Limit::Auto));
        assert_eq!(
            (forced.tiers, forced.source),
            (Tiers::PORTABLE, Source::Environment)
        );
        let lifted = decide(full(), Some("auto"), Some(Limit::OFF));
        assert_eq!((lifted.tiers, lifted.source), (full(), Source::Environment));
    }

    #[test]
    fn an_unknown_environment_value_is_ignored_and_reported() {
        let selection = decide(full(), Some("avx9"), Some(Limit::OFF));
        assert_eq!(selection.source, Source::Process);
        assert_eq!(selection.ignored_environment.as_deref(), Some("avx9"));
        let empty = decide(full(), Some(" "), None);
        assert_eq!(
            (empty.source, empty.ignored_environment),
            (Source::Detected, None)
        );
    }

    #[test]
    fn scopes_nest_end_with_their_closure_and_stay_on_their_thread() {
        let outside = active();
        let inside = with_limit(Limit::OFF, || {
            assert_eq!(active(), Tiers::PORTABLE);
            assert_eq!(with_limit(Limit::Auto, active), available());
            let other = std::thread::scope(|scope| scope.spawn(active).join().unwrap());
            assert_eq!(other, outside);
            active()
        });
        assert_eq!(inside, Tiers::PORTABLE);
        assert_eq!(active(), outside);
        let panicked = std::panic::catch_unwind(|| with_limit(Limit::OFF, || panic!("expected")));
        assert!(panicked.is_err());
        assert_eq!(active(), outside);
    }

    #[test]
    fn a_scope_never_exceeds_the_cpu() {
        assert_eq!(with_tiers(full(), active), available());
    }
}
