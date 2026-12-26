//! Cluster-owned durable mutation coordination; no daemon-wide lifetime claim.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;
use switchy_thread::sync::{Arc, Condvar, Mutex, PoisonError};

use bmux_plugin_runtime::run_shared::RunShared;
use bmux_plugin_sdk::rt::time::Instant;
use switchy_fs::sync::{File, OpenOptions};

/// In-process writer exclusion for one durable store.
///
/// The cross-process authority is the `bmux.cluster.mutation.lock` file
/// lock, but a process can hold several open handles to one store, so
/// writers inside one process also exclude each other. That exclusion is a
/// property of the store on disk, not of a plugin instance: two instances
/// writing the same store must still serialize. It is therefore kept in a
/// process-level table with exactly one entry per canonical store path
/// (plus one for the store-less test configuration), and stores at
/// different paths never contend.
struct StoreLock {
    held: Mutex<bool>,
    released: Condvar,
}

/// Holding this keeps the store's in-process writer slot.
struct StoreLockGuard(Arc<StoreLock>);

impl StoreLock {
    fn for_store(root: Option<&Path>) -> Result<Arc<Self>, String> {
        static STORES: RunShared<Mutex<BTreeMap<Option<PathBuf>, Arc<StoreLock>>>> =
            RunShared::new(Mutex::default); // simulation-safe: one per run
        let key = match root {
            Some(root) => {
                switchy_fs::sync::create_dir_all(root).map_err(|error| error.to_string())?;
                Some(switchy_fs::sync::canonicalize(root).map_err(|error| error.to_string())?)
            }
            None => None,
        };
        let stores = STORES.get();
        let mut stores = stores
            .lock()
            .map_err(|_| "cluster storage lock table poisoned")?;
        Ok(Arc::clone(stores.entry(key).or_insert_with(|| {
            Arc::new(Self {
                held: Mutex::new(false),
                released: Condvar::new(),
            })
        })))
    }

    fn acquire(self: Arc<Self>) -> Result<StoreLockGuard, String> {
        let mut held = self
            .held
            .lock()
            .map_err(|_| "cluster storage lock poisoned")?;
        while *held {
            held = self
                .released
                .wait(held)
                .map_err(|_| "cluster storage lock poisoned")?;
        }
        *held = true;
        drop(held);
        Ok(StoreLockGuard(self))
    }

    #[cfg(test)]
    fn is_held(&self) -> bool {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for StoreLockGuard {
    fn drop(&mut self) {
        *self.0.held.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.0.released.notify_one();
    }
}

const CONTRACT: &[u8] = b"bmux.cluster/durable-writer-v1\n";

pub fn configure(data_dir: &str) -> Result<(), String> {
    validate_data_dir(data_dir)
}

fn validate_data_dir(data_dir: &str) -> Result<(), String> {
    if !Path::new(data_dir).is_absolute() {
        return Err("cluster durable data directory must be nonempty and absolute".into());
    }
    Ok(())
}

// simulation-safe: a lease never leaves the thread that took it, nor outlives its call
thread_local! {
    // The lease this thread already holds, so nested synchronous membership
    // readers reuse it instead of deadlocking on their own store lock. It
    // only ever names this thread's own lease (never host state found by
    // lookup), and a nested request for a different store is rejected.
    // Rc retains the actual fence until the last nested guard drops, even when
    // callers explicitly release guards out of lexical order.
    #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
    static ACTIVE: RefCell<Weak<MutationLease>> = const { RefCell::new(Weak::new()) };
}

struct MutationLease {
    _local: StoreLockGuard,
    file: Option<File>,
    root: Option<PathBuf>,
}

impl Drop for MutationLease {
    fn drop(&mut self) {
        // Release the file lock explicitly rather than by closing the file: the
        // lock belongs to the open file description, which a child forked elsewhere
        // in the process shares until it execs.
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

pub struct MutationGuard {
    _lease: Rc<MutationLease>,
}

pub fn mutation_at(root: Option<&Path>) -> Result<MutationGuard, String> {
    let active_lease = ACTIVE.with(|active| active.borrow().upgrade());
    if let Some(lease) = active_lease {
        if lease.root.as_deref() != root {
            return Err("nested cluster mutation changed storage authority".into());
        }
        return Ok(MutationGuard { _lease: lease });
    }
    let local = StoreLock::for_store(root)?.acquire()?;
    let file = match root {
        Some(root) => Some(acquire(root, Duration::from_secs(2))?),
        #[cfg(test)]
        None => None,
        #[cfg(not(test))]
        None => return Err("cluster durable storage has not been activated".into()),
    };
    let lease = Rc::new(MutationLease {
        _local: local,
        file,
        root: root.map(Path::to_path_buf),
    });
    ACTIVE.with(|active| *active.borrow_mut() = Rc::downgrade(&lease));
    Ok(MutationGuard { _lease: lease })
}

fn acquire(root: &Path, timeout: Duration) -> Result<File, String> {
    switchy_fs::sync::create_dir_all(root).map_err(|error| error.to_string())?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("bmux.cluster.mutation.lock"))
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                switchy_thread::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(format!(
                    "cluster durable authority busy or unavailable: {error}"
                ));
            }
        }
    }
    let contract = root.join("bmux.cluster.writer");
    match switchy_fs::sync::read(&contract) {
        Ok(bytes) if bytes == CONTRACT => {}
        Ok(_) => return Err("unsupported or corrupt cluster writer contract".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bmux_plugin::filesystem::publish_new(&contract, CONTRACT)
                .map_err(|error| error.to_string())?;
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(file)
}

/// A private durable scope for one test caller, so fixtures that run several
/// nodes in one process do not share (and serialize on) a store lock.
#[cfg(test)]
pub struct TestScope {
    _root: switchy_fs::standard::temp_dir::TempDir,
    pub connection: bmux_plugin_sdk::HostConnectionInfo,
}

#[cfg(test)]
impl Default for TestScope {
    fn default() -> Self {
        let root = switchy_fs::standard::temp_dir::tempdir().expect("test durable scope");
        let data_dir = root.path().to_string_lossy().into_owned();
        Self {
            _root: root,
            connection: bmux_plugin_sdk::HostConnectionInfo {
                config_dir: data_dir.clone(),
                config_dir_candidates: Vec::new(),
                runtime_dir: data_dir.clone(),
                state_dir: data_dir.clone(),
                data_dir,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_mutation_cannot_switch_installations() {
        let directory = std::env::temp_dir().join(format!(
            "bmux-cluster-scope-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        let other = directory.join("other");
        let outer = mutation_at(Some(&directory)).unwrap();
        assert!(mutation_at(Some(&other)).is_err());
        let same = mutation_at(Some(&directory)).unwrap();
        drop(same);
        drop(outer);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn mutation_ownership_releases_after_full_transaction() {
        let root = std::env::temp_dir().join(format!(
            "bmux-cluster-authority-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        let mutation = acquire(&root, Duration::ZERO).unwrap();
        assert!(acquire(&root, Duration::ZERO).is_err());
        drop(mutation);
        let next = acquire(&root, Duration::ZERO).unwrap();
        drop(next);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn reentrant_read_side_migration_retains_outer_authority() {
        let outer = mutation_at(None).unwrap();
        let inner = mutation_at(None).unwrap();
        drop(outer);
        assert!(StoreLock::for_store(None).unwrap().is_held());
        drop(inner);
        assert!(!StoreLock::for_store(None).unwrap().is_held());
        assert!(ACTIVE.with(|active| active.borrow().upgrade().is_none()));
    }

    #[test]
    fn stores_at_different_paths_never_contend() {
        let base = std::env::temp_dir().join(format!(
            "bmux-cluster-stores-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        let (first, second) = (base.join("first"), base.join("second"));
        let held = StoreLock::for_store(Some(&first))
            .unwrap()
            .acquire()
            .unwrap();
        assert!(StoreLock::for_store(Some(&first)).unwrap().is_held());
        assert!(!StoreLock::for_store(Some(&second)).unwrap().is_held());
        // The same store reached through another spelling shares one slot.
        assert!(
            StoreLock::for_store(Some(&base.join("second/../first")))
                .unwrap()
                .is_held()
        );
        drop(held);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn corrupt_contract_is_never_reinitialized() {
        let root = std::env::temp_dir().join(format!(
            "bmux-cluster-contract-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let contract = root.join("bmux.cluster.writer");
        std::fs::write(&contract, b"corrupt").unwrap();
        assert!(acquire(&root, Duration::ZERO).is_err());
        assert_eq!(std::fs::read(contract).unwrap(), b"corrupt");
        std::fs::remove_dir_all(root).unwrap();
    }
}
