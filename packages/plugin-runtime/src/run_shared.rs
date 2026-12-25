//! State a process shares between everything it runs.
//!
//! Registries and counters behind a `static` are per process. Simulated runs share a process,
//! where one run must not see another's: with the `simulator` feature, each run has its own.

/// A process-wide value, made on first use; in simulation, one per run.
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
pub type Shared<T> = switchy_thread::sync::Arc<T>;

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
        use std::{
            any::Any,
            collections::BTreeMap,
            sync::{Arc, Mutex, PoisonError}, // simulation-safe: the run's own, held for one lookup
        };

        /// The run's values, by the static they belong to.
        #[derive(Default)]
        // simulation-safe: as above; addresses only tell statics apart
        struct Values(Mutex<BTreeMap<usize, Arc<dyn Any + Send + Sync>>>);

        let values = switchy_simulation::state::<Values>();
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
}
