//! Private directories over directory handles, on Unix and in simulations.
#[cfg(all(test, not(feature = "simulator")))]
use super::RecordStore;
use bmux_error::{Context, Result, bail};
use std::ffi::{CStr, CString};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use switchy_fs::Metadata;
use switchy_fs::sync::{Dir, File, OpenOptions, current_uid};

pub struct PrivateDirectory {
    handle: Dir,
}

/// Open an existing entry, or fail: never through a link, and never waiting on a
/// FIFO planted under its name.
const fn existing() -> OpenOptions {
    OpenOptions::new()
        .read(true)
        .nofollow(true)
        .nonblocking(true)
}

/// Create the entry, owner-only, or fail when it exists.
const fn created() -> OpenOptions {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .nofollow(true)
        .nonblocking(true)
}

impl PrivateDirectory {
    /// Open `path` as an owner-only directory, creating it when missing.
    ///
    /// # Errors
    ///
    /// Fails when the directory can't be created or opened, it or its parent is
    /// a link, it isn't owned by the current user with no group/other access, or
    /// its parent can't be synced.
    pub fn open(path: &Path) -> Result<Self> {
        let parent = path.parent().context("identity directory needs a parent")?;
        let name = path
            .file_name()
            .context("identity directory needs a name")?;
        let parent = Dir::open(parent).context("open the private directory's parent")?;
        match parent.create_dir_at(name, 0o700) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("create private identity directory"),
        }
        let handle = parent.open_dir_at(name)?;
        check_private(&handle.metadata()?, true)?;
        // Persist the directory entry even when another initializer created it.
        parent.sync()?;
        Ok(Self { handle })
    }

    pub(crate) fn lock(&self, name: &CStr) -> Result<File> {
        let lock = self.lock_file(name).context("create pairing store lock")?;
        check_private(&lock.metadata()?, false)?;
        lock.lock().context("lock pairing store")?;
        Ok(lock)
    }

    /// Take an exclusive lock without waiting; `None` when another holder has it.
    pub(crate) fn try_lock(&self, name: &CStr) -> Result<Option<File>> {
        let lock = self.lock_file(name).context("create private lock")?;
        check_private(&lock.metadata()?, false)?;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(Some(lock)),
                Err(error) => match error.kind() {
                    ErrorKind::Interrupted => {}
                    ErrorKind::WouldBlock => return Ok(None),
                    _ => return Err(error).context("lock private record"),
                },
            }
        }
    }

    /// A fresh handle on the lock file `name`, created when missing.
    ///
    /// Fresh per transaction, to serialize threads as well as processes. Publish once
    /// exclusively, then open existing names without creating: concurrent creation and
    /// locking can race with `ENOENT` on macOS. Never unlink the shared lock name.
    fn lock_file(&self, name: &CStr) -> std::io::Result<File> {
        match self.open_file(name, &created().read(true)) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                self.open_file(name, &existing().write(true))
            }
            result => result,
        }
    }

    pub(crate) fn remove_record(&self, name: &CStr) -> Result<()> {
        self.handle
            .remove_file_at(entry(name)?)
            .context("remove pairing record")?;
        self.handle.sync()?;
        Ok(())
    }

    pub(crate) fn read_record(&self, name: &CStr, limit: u64) -> Result<Option<Vec<u8>>> {
        let mut file = match self.open_file(name, &existing()) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("open persistent endpoint identity"),
        };
        check_private(&file.metadata()?, false)?;
        let mut bytes = Vec::new();
        (&mut file).take(limit + 1).read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len())? > limit {
            bail!("private record exceeds size limit");
        }
        file.sync_all()?;
        self.handle.sync()?;
        Ok(Some(bytes))
    }

    /// Atomically create `name` unless it exists; returns the winning bytes.
    pub(crate) fn publish_record(&self, name: &CStr, bytes: &[u8]) -> Result<Vec<u8>> {
        let temporary = CString::new(format!(".publish-{}", switchy_uuid::Uuid::new_v4()))?;
        let mut file = self.open_file(&temporary, &created())?;
        let result = self.publish_from(name, &temporary, &mut file, bytes);
        // Only remove a temporary entry we successfully created, never the destination.
        let cleanup = match self.handle.remove_file_at(entry(&temporary)?) {
            // A rename-based publish (Android) already consumed the temporary entry.
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            cleanup => cleanup,
        };
        let winner = result?;
        cleanup.context("remove temporary identity record")?;
        self.handle.sync()?;
        Ok(winner)
    }

    fn publish_from(
        &self,
        name: &CStr,
        temporary: &CStr,
        file: &mut File,
        bytes: &[u8],
    ) -> Result<Vec<u8>> {
        file.write_all(bytes)?;
        file.sync_all()?;
        match self.link_new(temporary, name) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("publish private record"),
        }
        self.read_record(name, 65_536)?
            .context("published record disappeared")
    }

    /// Give `temporary`'s file the name `name`, atomically failing with `EEXIST`
    /// rather than replacing a concurrent winner.
    #[cfg(not(target_os = "android"))]
    fn link_new(&self, temporary: &CStr, name: &CStr) -> std::io::Result<()> {
        self.handle
            .hard_link_at(entry(temporary)?, &self.handle, entry(name)?)
    }

    /// Android forbids apps hard links in their data directories (`SELinux` denies
    /// `link`), so move the temporary into place instead, as atomically and with the
    /// same `EEXIST` when a concurrent winner got there first.
    #[cfg(target_os = "android")]
    fn link_new(&self, temporary: &CStr, name: &CStr) -> std::io::Result<()> {
        self.handle
            .rename_noreplace_at(entry(temporary)?, &self.handle, entry(name)?)
    }

    pub(crate) fn replace_record(&self, name: &CStr, bytes: &[u8]) -> Result<()> {
        let temporary = CString::new(format!(".pairing-{}", switchy_uuid::Uuid::new_v4()))?;
        let mut file = self.open_file(&temporary, &created())?;
        let result = (|| -> Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            self.handle
                .rename_at(entry(&temporary)?, &self.handle, entry(name)?)
                .context("replace pairing record")?;
            self.handle.sync()?;
            Ok(())
        })();
        if result.is_err() {
            // Remove only our own temporary name, never the destination.
            let _ = self.handle.remove_file_at(entry(&temporary)?);
        }
        result
    }

    /// Directory-relative IO pins the checked private directory.
    fn open_file(&self, name: &CStr, options: &OpenOptions) -> std::io::Result<File> {
        self.handle.open_file_at(entry(name)?, options)
    }
}

/// A record's name as one entry of its directory.
fn entry(name: &CStr) -> std::io::Result<&str> {
    name.to_str().map_err(std::io::Error::other)
}

fn check_private(metadata: &Metadata, directory: bool) -> Result<()> {
    if metadata.uid() != Some(current_uid()?)
        || metadata.mode() & 0o077 != 0
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        bail!("endpoint identity storage must be owner-only and owned by the current user");
    }
    Ok(())
}

// Not in simulator builds: its tests are about what a real file system does.
#[cfg(all(test, not(feature = "simulator")))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn increment(store: &RecordStore) {
        store
            .transaction(|bytes| {
                let value = bytes
                    .as_ref()
                    .map_or(0, |bytes| serde_json::from_slice::<u64>(bytes).unwrap());
                *bytes = Some(serde_json::to_vec(&(value + 1))?);
                Ok(())
            })
            .unwrap();
    }

    fn store(root: &Path) -> RecordStore {
        RecordStore::new(
            PrivateDirectory::open(&root.join("private")).unwrap(),
            "count.json",
        )
        .unwrap()
    }

    #[test]
    fn transaction_subprocess() {
        let Some(root) = std::env::var_os("BMUX_PAIRING_TEST_ROOT") else {
            return;
        };
        let store = store(Path::new(&root));
        for _ in 0..12 {
            increment(&store);
        }
    }

    #[test]
    fn transactions_serialize_across_processes_and_threads() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = store(root.path());
        let mut children: Vec<_> = (0..4)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "storage::unix::tests::transaction_subprocess"])
                    .env("BMUX_PAIRING_TEST_ROOT", root.path())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..12 {
                        increment(store);
                    }
                });
            }
        });
        for child in &mut children {
            assert!(child.wait().unwrap().success());
        }
        assert_eq!(
            serde_json::from_slice::<u64>(&store.read().unwrap().unwrap()).unwrap(),
            96
        );
    }

    #[test]
    fn errors_and_oversize_leave_state_unchanged() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let store = store(root.path());
        increment(&store);
        assert!(
            store
                .transaction::<()>(|bytes| {
                    *bytes = Some(b"changed".to_vec());
                    bail!("abort")
                })
                .is_err()
        );
        assert!(
            store
                .transaction(|bytes| {
                    *bytes = Some(vec![0; 1_048_577]);
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(store.read().unwrap().as_deref(), Some(b"1".as_slice()));
        let path = root.path().join("private/count.json");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.transaction(|_| Ok(())).is_err());
    }

    #[test]
    fn publish_keeps_the_first_winner_and_try_lock_excludes() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = PrivateDirectory::open(&root.path().join("private")).unwrap();
        assert_eq!(directory.publish_record(c"key", b"one").unwrap(), b"one");
        assert_eq!(directory.publish_record(c"key", b"two").unwrap(), b"one");
        let held = directory
            .try_lock(c"host.lock")
            .unwrap()
            .expect("first lock");
        assert!(directory.try_lock(c"host.lock").unwrap().is_none());
        drop(held);
        assert!(directory.try_lock(c"host.lock").unwrap().is_some());
    }

    #[test]
    fn directory_relative_creation_preserves_private_mode() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = PrivateDirectory::open(&root.path().join("private")).unwrap();
        let file = directory.open_file(c"created", &created()).unwrap();
        check_private(&file.metadata().unwrap(), false).unwrap();
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn symlink_records_and_directories_are_rejected() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let path = root.path().join("private");
        symlink(&target, &path).unwrap();
        assert!(PrivateDirectory::open(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        let store = store(root.path());
        symlink(&target, path.join("count.json")).unwrap();
        assert!(store.transaction(|_| Ok(())).is_err());
    }

    /// Opening a FIFO for reading waits for a writer that never comes, unless the open
    /// refuses to wait.
    #[test]
    fn a_fifo_in_place_of_a_record_or_lock_is_refused_without_waiting() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = PrivateDirectory::open(&root.path().join("private")).unwrap();
        for name in ["record", "lock"] {
            let made = std::process::Command::new("mkfifo")
                .args(["-m", "600"])
                .arg(root.path().join("private").join(name))
                .status()
                .unwrap();
            assert!(made.success());
        }
        assert!(directory.read_record(c"record", 16).is_err());
        assert!(directory.lock(c"lock").is_err());
        assert!(directory.try_lock(c"lock").is_err());
    }
}
