//! State the pane runtime shares between its activations.
//!
//! Some bounds (writer threads, cleanup tasks, probes) are per process natively: every
//! activation in the process draws from them. Concurrent simulated runs in one process must not
//! share them, or one run's load would change what another does; with the `simulator` feature
//! each run has its own, and each whole program of a run that has several.

use switchy_thread::sync::Arc;

/// A value for key `K` (one state slot per key, even for values of one type).
#[cfg(feature = "simulator")]
struct Keyed<K, T>(Arc<T>, std::marker::PhantomData<fn() -> K>);

#[cfg(feature = "simulator")]
impl<K, T> Keyed<K, T> {
    fn new(value: T) -> Self {
        Self(Arc::new(value), std::marker::PhantomData)
    }
}

/// The run's value keyed by `K`, whichever process asks: for what the simulated system knows, not
/// one of its processes.
#[cfg(feature = "simulator")]
pub(crate) fn system_shared<K: 'static, T: Send + Sync + 'static>(
    init: impl FnOnce() -> T,
) -> Arc<T> {
    Arc::clone(&switchy_simulation::state_with(|| Keyed::<K, T>::new(init())).0)
}

/// The value keyed by `K`, created with `init` on first use: one per process natively, and with
/// the `simulator` feature one per simulated process, or per run for what runs in none.
pub(crate) fn run_shared<K: 'static, T: Send + Sync + 'static>(init: impl FnOnce() -> T) -> Arc<T> {
    #[cfg(feature = "simulator")]
    {
        Arc::clone(&switchy_simulation::process::state_with(|| Keyed::<K, T>::new(init())).0)
    }
    #[cfg(not(feature = "simulator"))]
    {
        use std::{
            any::{Any, TypeId},
            collections::BTreeMap,
            sync::{LazyLock, Mutex, PoisonError},
        };
        type Shared = BTreeMap<TypeId, Arc<dyn Any + Send + Sync>>;
        static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Mutex::default);
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        let value = Arc::clone(
            shared
                .entry(TypeId::of::<K>())
                .or_insert_with(|| Arc::new(init())),
        );
        drop(shared);
        value
            .downcast::<T>()
            .unwrap_or_else(|_| unreachable!("each key holds one type"))
    }
}
