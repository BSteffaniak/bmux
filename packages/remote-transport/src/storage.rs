//! Owner-only private records under `state_dir/connections`.
//!
//! Every directory is opened without following links and must be owned by the
//! current user with no group/other access. Records are replaced atomically.

use bmux_error::{Context, Result, bail};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};

// A simulation has Unix's directory handles on every system.
#[cfg(any(unix, feature = "simulator"))]
mod unix;
#[cfg(all(windows, not(feature = "simulator")))]
mod windows;
#[cfg(any(unix, feature = "simulator"))]
pub use unix::PrivateDirectory;
#[cfg(all(windows, not(feature = "simulator")))]
pub use windows::PrivateDirectory;
#[cfg(any(unix, feature = "simulator"))]
type LockFile = switchy_fs::sync::File;
#[cfg(all(windows, not(feature = "simulator")))]
type LockFile = std::fs::File; // simulation-safe: Windows only, never simulated

/// Largest private record accepted.
pub const RECORD_LIMIT: u64 = 1_048_576;

/// Whether something is stored at `path`; asking creates nothing.
#[must_use]
pub fn exists(path: &Path) -> bool {
    switchy_fs::exists(path)
}

/// `state_dir/connections`, created owner-only.
///
/// # Errors
///
/// Fails when `state_dir` is not absolute, can't be created or resolved, or
/// when `connections` can't be created or isn't an owner-only directory.
pub fn connections_dir(state_dir: &Path) -> Result<PathBuf> {
    if !switchy_fs::is_absolute(state_dir) {
        bail!("connections storage requires an absolute state directory");
    }
    create_dir_all_durably(state_dir).context("create state directory")?;
    let root = switchy_fs::sync::canonicalize(state_dir)
        .context("resolve state directory")?
        .join("connections");
    PrivateDirectory::open(&root)?;
    Ok(root)
}

/// Create `directory` and its missing parents, so that a power cut does not take them
/// (and every key and device in them) away again.
///
/// Each is durable before the next is made, so an interrupted call leaves at most the
/// innermost existing one to finish, which every call does.
fn create_dir_all_durably(directory: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind;

    let mut missing = Vec::new();
    for path in directory.ancestors() {
        if switchy_fs::sync::metadata(path).is_err() {
            missing.push(path);
            continue;
        }
        match path.parent().map_or(Ok(()), sync_directory) {
            // Not a parent this user could have made it in.
            Err(error) if error.kind() == ErrorKind::PermissionDenied => {}
            result => result?,
        }
        break;
    }
    for path in missing.into_iter().rev() {
        match switchy_fs::sync::create_dir(path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            result => result?,
        }
        path.parent().map_or(Ok(()), sync_directory)?;
    }
    Ok(())
}

/// Make changes to `directory`'s entries durable, where the system can (not on Windows).
pub(crate) fn sync_directory(directory: &Path) -> std::io::Result<()> {
    match switchy_fs::sync::sync_directory(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => Ok(()),
        result => result,
    }
}

/// Open (creating) the private subdirectory `name` of `state_dir/connections`.
///
/// # Errors
///
/// Fails when `state_dir/connections` or `name` inside it can't be created or
/// isn't an owner-only directory.
pub fn private_subdirectory(state_dir: &Path, name: &str) -> Result<(PathBuf, PrivateDirectory)> {
    let path = connections_dir(state_dir)?.join(name);
    let directory = PrivateDirectory::open(&path)?;
    Ok((path, directory))
}

/// A profile, alias or device name usable as one file name component.
#[must_use]
pub fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !name.starts_with('-')
}

/// One record replaced atomically under its own lock.
pub struct RecordStore {
    directory: PrivateDirectory,
    record: CString,
    lock: CString,
}

impl RecordStore {
    /// `record` in an already opened private directory.
    ///
    /// # Errors
    ///
    /// Fails when `record` contains a NUL byte.
    pub fn new(directory: PrivateDirectory, record: &str) -> Result<Self> {
        Ok(Self {
            directory,
            record: CString::new(record)?,
            lock: CString::new(format!("{record}.lock"))?,
        })
    }

    /// Read the record without taking the lock (atomic replace keeps it whole).
    ///
    /// # Errors
    ///
    /// Fails when the record can't be opened or read, isn't owner-only, or is
    /// larger than [`RECORD_LIMIT`].
    pub fn read(&self) -> Result<Option<Vec<u8>>> {
        self.directory.read_record(&self.record, RECORD_LIMIT)
    }

    /// Serialized read/modify/write. A record set to `None` is removed.
    ///
    /// # Errors
    ///
    /// Fails when the lock can't be taken, the record can't be read, `f` fails,
    /// the new value is larger than [`RECORD_LIMIT`], or the record can't be
    /// replaced or removed.
    pub fn transaction<T>(&self, f: impl FnOnce(&mut Option<Vec<u8>>) -> Result<T>) -> Result<T> {
        let _lock = self.directory.lock(&self.lock)?;
        let original = self.directory.read_record(&self.record, RECORD_LIMIT)?;
        let mut value = original.clone();
        let result = f(&mut value)?;
        if value
            .as_ref()
            .is_some_and(|bytes| bytes.len() as u64 > RECORD_LIMIT)
        {
            bail!("private record exceeds 1 MiB limit");
        }
        if value != original {
            if let Some(bytes) = value {
                self.directory.replace_record(&self.record, &bytes)?;
            } else if original.is_some() {
                self.directory.remove_record(&self.record)?;
            }
        }
        Ok(result)
    }
}

/// A held exclusive lock file; released on drop.
///
/// Released explicitly: the lock belongs to the open file, and a child this process is
/// starting shares that until it executes. Closing alone would refuse the lock to its next
/// holder for as long.
pub struct HeldLock {
    file: LockFile,
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        // On failure (Windows, where children share nothing, locks a range of the file),
        // closing the file still releases it.
        let _ = self.file.unlock();
    }
}

/// Take `name` in `directory` without waiting.
///
/// Returns `None` when another holder has the lock.
///
/// # Errors
///
/// Fails when the lock file can't be created or opened, isn't owner-only, or
/// the lock attempt fails for a reason other than being held.
pub fn try_lock(directory: &PrivateDirectory, name: &CStr) -> Result<Option<HeldLock>> {
    Ok(directory.try_lock(name)?.map(|file| HeldLock { file }))
}

#[cfg(all(test, unix, not(feature = "simulator")))]
mod tests {
    use super::*;

    #[test]
    fn a_copy_of_the_open_lock_file_does_not_keep_the_lock() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = PrivateDirectory::open(&connections_dir(root.path()).unwrap()).unwrap();
        let held = try_lock(&directory, c"host.lock").unwrap().unwrap();
        // What a child has between its fork and its exec.
        let _copy = held.file.inner().try_clone().unwrap();
        assert!(try_lock(&directory, c"host.lock").unwrap().is_none());
        drop(held);
        assert!(try_lock(&directory, c"host.lock").unwrap().is_some());
    }
}
