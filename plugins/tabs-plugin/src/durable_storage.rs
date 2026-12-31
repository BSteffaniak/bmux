//! Tabs arrangement transactions span read/modify/write, not just file publication.
//!
//! A transaction holds an in-process lock and the installation's file lock.
//! Async operations hold it across their onward calls ([`ArrangementMutation::lock`]);
//! synchronous storage bodies (snapshot participants, the personal view
//! repository on the blocking pool) take the same lock blocking
//! ([`ArrangementMutation::lock_blocking`]).
use std::path::{Path, PathBuf};
use std::time::Duration;
use switchy_async::sync::{Mutex, MutexGuard};
use switchy_fs::sync::{self, File, OpenOptions};
use switchy_time::Instant;

const CONTRACT: &[u8] = b"bmux.tabs/arrangements-writer-v2\n";
const CONTRACT_FILE: &str = "bmux.tabs.arrangements.writer";
const PERSONAL_VIEWS_CONTRACT: &[u8] = b"bmux.tabs/personal-views-writer-v1\n";
const PERSONAL_VIEWS_CONTRACT_FILE: &str = "bmux.tabs.personal-views.writer";

fn installation_root(data_dir: &str) -> Result<PathBuf, String> {
    validate_data_dir(data_dir)?;
    Ok(Path::new(data_dir).join("plugin-storage"))
}

/// The installation root an activation's transactions lock. Each plugin
/// instance keeps its own (in its `TabsHost`), so instances of different
/// installations in one process never share one.
#[cfg(not(test))]
pub fn activation_root(data_dir: &str) -> Result<Option<PathBuf>, String> {
    installation_root(data_dir).map(Some)
}

// Unit service callers use in-memory storage and synthetic `/data` roots;
// lock behavior is tested directly with real temporary roots below.
#[cfg(test)]
pub fn activation_root(data_dir: &str) -> Result<Option<PathBuf>, String> {
    installation_root(data_dir).map(|_| None)
}

/// Refuse a call naming a different installation than its instance's.
pub fn check_installation(root: Option<&Path>, data_dir: &str) -> Result<(), String> {
    let named = installation_root(data_dir)?;
    match root {
        Some(root) if root != named => {
            Err("tabs durable installation changed inside one plugin instance".into())
        }
        _ => Ok(()),
    }
}

fn validate_data_dir(data_dir: &str) -> Result<(), String> {
    if !switchy_fs::is_absolute(data_dir) {
        return Err("tabs durable data directory must be nonempty and absolute".into());
    }
    Ok(())
}

/// Which on-disk writer contract a lock enforces: the contract file name and
/// the exact bytes every compatible writer agrees on.
#[derive(Clone, Copy)]
struct WriterContract {
    file: &'static str,
    bytes: &'static [u8],
}

const ARRANGEMENTS_WRITER: WriterContract = WriterContract {
    file: CONTRACT_FILE,
    bytes: CONTRACT,
};

/// One plugin instance's transaction locks. Instances on one installation, whichever process
/// they are in, exclude each other by the file lock each of these takes.
pub struct Transactions {
    /// Read, change and write of the shared arrangement, across command and event dispatch.
    /// Readers use persisted state, never attachment-local order caches.
    pub order: ArrangementMutation,
    /// Moving a tab to another workspace, which takes [`Self::order`] more than once.
    pub transfer: ArrangementMutation,
    /// Every read, change and write of personal views.
    pub personal_views: ArrangementMutation,
}

impl Default for Transactions {
    fn default() -> Self {
        Self {
            order: ArrangementMutation::new(),
            transfer: ArrangementMutation::transfer(),
            personal_views: ArrangementMutation::personal_views(),
        }
    }
}

pub struct ArrangementMutation {
    local: Mutex<()>,
    name: &'static str,
    contract: WriterContract,
}
impl ArrangementMutation {
    pub const fn new() -> Self {
        Self {
            local: Mutex::const_new(()),
            name: "bmux.tabs.arrangements.lock",
            contract: ARRANGEMENTS_WRITER,
        }
    }

    pub const fn transfer() -> Self {
        Self {
            local: Mutex::const_new(()),
            name: "bmux.tabs.transfer.lock",
            contract: ARRANGEMENTS_WRITER,
        }
    }

    /// Serializes personal-view repository transactions. Independent of the
    /// shared arrangement lock and writer contract, so personal documents can
    /// evolve their format without touching the shared order's writers.
    pub const fn personal_views() -> Self {
        Self {
            local: Mutex::const_new(()),
            name: "bmux.tabs.personal-views.lock",
            contract: WriterContract {
                file: PERSONAL_VIEWS_CONTRACT_FILE,
                bytes: PERSONAL_VIEWS_CONTRACT,
            },
        }
    }

    /// Take the transaction lock, waiting for the in-process holder without
    /// blocking a runtime worker; the file lock is taken on the blocking pool.
    pub async fn lock(&self, root: Option<&Path>) -> Result<ArrangementGuard<'_>, String> {
        let local = self.local.lock().await;
        let Some(root) = root else {
            return Self::unconfigured(local);
        };
        let (root, name, contract) = (root.to_path_buf(), self.name, self.contract);
        let file = bmux_plugin_sdk::author::blocking(name, move || {
            acquire_named(&root, name, &contract, LOCK_TIMEOUT)
        })
        .await
        .map_err(|error| error.to_string())??;
        Ok(ArrangementGuard {
            _local: local,
            _file: Some(file),
        })
    }

    /// Take the transaction lock from synchronous code, blocking the thread.
    ///
    /// Synchronous snapshot participants run on threads that may be inside
    /// the host runtime, where waiting on the async mutex's blocking path is
    /// refused, so the in-process holder is waited out by polling, as the
    /// file lock already is.
    pub fn lock_blocking(&self, root: Option<&Path>) -> Result<ArrangementGuard<'_>, String> {
        let local = loop {
            match self.local.try_lock() {
                Ok(local) => break local,
                Err(_) => switchy_thread::thread::sleep(LOCK_POLL),
            }
        };
        let Some(root) = root else {
            return Self::unconfigured(local);
        };
        let file = acquire_named(root, self.name, &self.contract, LOCK_TIMEOUT)?;
        Ok(ArrangementGuard {
            _local: local,
            _file: Some(file),
        })
    }

    /// Unit tests use fake callers without activating an installation.
    #[cfg(test)]
    #[allow(clippy::unnecessary_wraps)] // The production build refuses instead.
    const fn unconfigured(local: MutexGuard<'_, ()>) -> Result<ArrangementGuard<'_>, String> {
        Ok(ArrangementGuard {
            _local: local,
            _file: None,
        })
    }

    /// A production instance must activate its installation first.
    #[cfg(not(test))]
    fn unconfigured(local: MutexGuard<'_, ()>) -> Result<ArrangementGuard<'_>, String> {
        drop(local);
        Err("tabs durable storage has not been activated".into())
    }
}

/// How often a synchronous waiter retries a held lock.
const LOCK_POLL: Duration = Duration::from_millis(10);

/// How long a transaction waits for another process's file lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

pub struct ArrangementGuard<'a> {
    _local: MutexGuard<'a, ()>,
    _file: Option<File>,
}

#[cfg(test)]
fn acquire(root: &Path, timeout: Duration) -> Result<File, String> {
    acquire_named(
        root,
        "bmux.tabs.arrangements.lock",
        &ARRANGEMENTS_WRITER,
        timeout,
    )
}

fn acquire_named(
    root: &Path,
    name: &str,
    writer: &WriterContract,
    timeout: Duration,
) -> Result<File, String> {
    sync::create_dir_all(root).map_err(|error| error.to_string())?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(name))
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                switchy_thread::thread::sleep(LOCK_POLL);
            }
            Err(error) => {
                return Err(format!(
                    "tabs arrangement authority busy or unavailable: {error}"
                ));
            }
        }
    }
    let contract = root.join(writer.file);
    match sync::read(&contract) {
        Ok(bytes) if bytes == writer.bytes => {}
        Ok(_) => {
            return Err(format!(
                "unsupported or corrupt tabs writer contract {}",
                writer.file
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bmux_plugin::filesystem::publish_new(&contract, writer.bytes)
                .map_err(|error| error.to_string())?;
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_handles_exclude_until_transaction_release() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tabs-authority-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        let first = acquire(&root, Duration::ZERO).unwrap();
        assert!(acquire(&root, Duration::ZERO).is_err());
        drop(first);
        let next = acquire(&root, Duration::ZERO).unwrap();
        drop(next);
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[test]
    fn independently_opened_transactions_preserve_every_read_modify_write() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tabs-writers-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        switchy_fs::sync::create_dir_all(&root).unwrap();
        let state = root.join("counter");
        switchy_fs::sync::write(&state, "0").unwrap();
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let root = root.clone();
                let state = state.clone();
                switchy_thread::thread::spawn(move || {
                    for _ in 0..20 {
                        // Polling try_lock is unfair: on a loaded machine one
                        // writer can lose many rounds in a row. This checks
                        // exclusion, not latency, so the bound is generous.
                        let _transaction = acquire(&root, Duration::from_secs(60)).unwrap();
                        let value: u32 = switchy_fs::sync::read_to_string(&state)
                            .unwrap()
                            .parse()
                            .unwrap();
                        switchy_fs::sync::write(&state, (value + 1).to_string()).unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(switchy_fs::sync::read_to_string(state).unwrap(), "80");
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[test]
    fn personal_view_lock_has_its_own_lock_and_writer_contract() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tabs-personal-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        let personal = ArrangementMutation::personal_views();
        let held = acquire_named(&root, personal.name, &personal.contract, Duration::ZERO).unwrap();
        // The shared arrangement authority stays available while a personal
        // transaction runs, and each keeps its own contract file.
        drop(acquire(&root, Duration::ZERO).unwrap());
        assert!(acquire_named(&root, personal.name, &personal.contract, Duration::ZERO).is_err());
        drop(held);
        assert_eq!(
            switchy_fs::sync::read(root.join(PERSONAL_VIEWS_CONTRACT_FILE)).unwrap(),
            PERSONAL_VIEWS_CONTRACT
        );
        assert_eq!(
            switchy_fs::sync::read(root.join(CONTRACT_FILE)).unwrap(),
            CONTRACT
        );
        switchy_fs::sync::write(root.join(PERSONAL_VIEWS_CONTRACT_FILE), b"future").unwrap();
        assert!(acquire_named(&root, personal.name, &personal.contract, Duration::ZERO).is_err());
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incompatible_contract_is_not_replaced() {
        let root = std::env::temp_dir().join(format!(
            "bmux-tabs-contract-{}",
            switchy_uuid::Uuid::new_v4()
        ));
        switchy_fs::sync::create_dir_all(&root).unwrap();
        let contract = root.join("bmux.tabs.arrangements.writer");
        switchy_fs::sync::write(&contract, b"future-writer").unwrap();
        assert!(acquire(&root, Duration::ZERO).is_err());
        assert_eq!(switchy_fs::sync::read(contract).unwrap(), b"future-writer");
        switchy_fs::sync::remove_dir_all(root).unwrap();
    }
}
