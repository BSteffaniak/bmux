//! Which process writes a recording directory.
//!
//! The writer holds a lock on `owner.lock` in its directory from before the
//! manifest exists until the recording is finished, and then removes the file.
//! The system drops the lock when the process ends, however it ends, so a
//! recording that is not finished and whose lock is free was interrupted.
use super::is_busy;
use bmux_error::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;
use switchy_fs::sync::File;
use switchy_time::Instant;

pub(super) const OWNER_LOCK_FILE_NAME: &str = "owner.lock";

/// How long a new owner waits for a reader that is probing the lock.
const PROBE_GRACE: Duration = Duration::from_secs(1);

/// The writer's lock on one recording directory.
#[derive(Debug)]
pub(super) struct OwnerLock {
    file: File,
    path: PathBuf,
}

impl OwnerLock {
    /// Own the new directory `dir`. `None` where the file system has no locks: the recording
    /// goes on, and counts as one whose owner is unknown.
    ///
    /// # Errors
    /// The lock file cannot be created, or another process owns the directory.
    pub(super) fn create(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(OWNER_LOCK_FILE_NAME);
        let file = crate::platform::open_append(&path)?;
        let deadline = Instant::now() + PROBE_GRACE;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(Self { file, path })),
                Err(error) if is_busy(&error) && Instant::now() < deadline => {
                    switchy_thread::thread::sleep(Duration::from_millis(2));
                }
                Err(error) if is_busy(&error) => {
                    bmux_error::bail!("{} is owned by another process", dir.display())
                }
                Err(error) => {
                    switchy_log::warn!("recording {} has no owner lock: {error}", dir.display());
                    drop(file);
                    let _ = switchy_fs::sync::remove_file(&path);
                    return Ok(None);
                }
            }
        }
    }

    /// The recording is finished: nothing owns it any more.
    pub(super) fn finish(self) {
        if let Err(error) = switchy_fs::sync::remove_file(&self.path) {
            switchy_log::warn!("failed removing {}: {error}", self.path.display());
        }
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // Closing the file is not enough: a child process being started at this moment holds a
        // copy of it until it runs its program.
        let _ = self.file.unlock();
    }
}

/// Who owns a recording directory.
#[derive(Debug)]
pub(super) enum Owner {
    /// A running process, this one included.
    Live,
    /// A process that is gone. The lock is now held here.
    Abandoned(OwnerLock),
    /// There is no lock file: the recording is finished, or was written by an older bmux.
    Unknown,
}

pub(super) fn owner_of(dir: &Path) -> Owner {
    let path = dir.join(OWNER_LOCK_FILE_NAME);
    let file = match File::options().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Owner::Unknown,
        // A lock that cannot be read says nothing about its owner: leave the recording alone.
        Err(_) => return Owner::Live,
    };
    match file.try_lock() {
        Ok(()) => Owner::Abandoned(OwnerLock { file, path }),
        Err(_) => Owner::Live,
    }
}
