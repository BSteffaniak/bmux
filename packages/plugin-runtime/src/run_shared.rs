//! State a process shares between everything it runs.
//!
//! Registries and counters behind a `static` are per process. Simulated runs share a process,
//! where one run must not see another's: with the `simulator` feature, each run has its own, or
//! each process of a run that has several: a [`SimulatedProcess`], or a whole program
//! (`switchy_process::simulator::run_program`).

/// A process-wide value, made on first use; in simulation, one per run
/// or simulated process.
pub struct RunShared<T: 'static> {
    init: fn() -> T,
    #[cfg(not(feature = "simulator"))]
    value: std::sync::OnceLock<T>,
}

/// Access to a [`RunShared`] value.
#[cfg(not(feature = "simulator"))]
pub type Shared<T> = &'static T;
/// Access to a [`RunShared`] value.
#[cfg(feature = "simulator")]
pub type Shared<T> = std::sync::Arc<T>;

impl<T: Send + Sync + 'static> RunShared<T> {
    /// A value `init` makes when first needed.
    #[must_use]
    pub const fn new(init: fn() -> T) -> Self {
        Self {
            init,
            #[cfg(not(feature = "simulator"))]
            value: std::sync::OnceLock::new(),
        }
    }

    /// What `read` makes of the value.
    pub fn with<R>(&'static self, read: impl FnOnce(&T) -> R) -> R {
        #[cfg(not(feature = "simulator"))]
        let value = self.get();
        #[cfg(feature = "simulator")]
        let value = &*self.get();
        read(value)
    }

    /// The value. Keep it in a variable of its own while borrowing from it.
    #[cfg(not(feature = "simulator"))]
    #[must_use]
    pub fn get(&'static self) -> Shared<T> {
        self.value.get_or_init(self.init)
    }

    /// The run's value. Keep it in a variable of its own while borrowing from it.
    #[cfg(feature = "simulator")]
    #[must_use]
    pub fn get(&'static self) -> Shared<T> {
        use std::sync::{Arc, PoisonError}; // simulation-safe: held for one lookup

        let values = if switchy_simulation::process::current().is_some() {
            switchy_simulation::process::state::<simulated::Values>()
        } else {
            switchy_simulation::inherited::<simulated::Values>()
                .unwrap_or_else(switchy_simulation::state::<simulated::Values>)
        };
        let mut values = values.0.lock().unwrap_or_else(PoisonError::into_inner);
        let value = Arc::clone(
            values
                .entry(std::ptr::from_ref(self).addr())
                .or_insert_with(|| Arc::new((self.init)())),
        );
        drop(values);
        value
            .downcast()
            .unwrap_or_else(|_| unreachable!("each static holds one type"))
    }
}

#[cfg(feature = "simulator")]
pub use simulated::SimulatedProcess;

#[cfg(feature = "simulator")]
mod simulated {
    use std::{
        any::Any,
        collections::BTreeMap,
        sync::{Arc, Mutex}, // simulation-safe: a run's or process's own, held for one lookup
    };

    /// The values of a run or process, by the static they belong to.
    #[derive(Default)]
    // simulation-safe: as above; addresses only tell statics apart
    pub struct Values(pub Mutex<BTreeMap<usize, Arc<dyn Any + Send + Sync>>>);

    /// One of several processes in a run: what runs in it, on threads it starts too, has its
    /// own [`RunShared`](super::RunShared) values. Clones are the same process.
    #[derive(Clone, Default)]
    pub struct SimulatedProcess(Arc<Values>);

    impl SimulatedProcess {
        /// Run `work` in this process.
        pub fn enter<R>(&self, work: impl FnOnce() -> R) -> R {
            switchy_simulation::with_inherited(Arc::clone(&self.0), work)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RunShared;
    use std::sync::Mutex;

    static NAMES: RunShared<Mutex<Vec<&str>>> = RunShared::new(Mutex::default);

    #[test]
    fn everyone_gets_the_same_value() {
        let first = NAMES.get();
        first.lock().unwrap().push("kept");
        let second = NAMES.get();
        assert_eq!(*second.lock().unwrap(), ["kept"]);
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn simulated_processes_share_nothing() {
        static COUNT: RunShared<Mutex<u32>> = RunShared::new(Mutex::default);
        let count = || {
            let count = COUNT.get();
            let mut count = count.lock().unwrap();
            *count += 1;
            *count
        };
        let (one, other) = (
            super::SimulatedProcess::default(),
            super::SimulatedProcess::default(),
        );
        assert_eq!((one.enter(count), one.enter(count)), (1, 2));
        assert_eq!(other.enter(count), 1);
        assert_eq!(one.clone().enter(count), 3);
        assert_eq!(count(), 1);
    }
}
