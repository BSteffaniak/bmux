//! The claim on starting one companion: a file of which only one window, and then the
//! companion it started, has hold.
//!
//! On Unix it is a lock, which the companion inherits with the open file. A Windows lock is
//! not inherited, so there the file itself is opened for nobody else: that lasts until the last
//! copy of the handle closes, the companion's among them.
use std::fs::File;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use bmux_error::{Context as _, Result};

/// A claim that is not held yet.
pub(super) struct StartupClaim {
    /// Opened once, so that waiting windows all wait for the same file.
    #[cfg(unix)]
    file: Option<File>,
    #[cfg(windows)]
    path: PathBuf,
}

#[cfg(unix)]
impl StartupClaim {
    pub(super) fn open(path: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .context("open runtime startup ownership file")?;
        Ok(Self { file: Some(file) })
    }

    /// The claim, now held, or `None` while somebody else holds it.
    pub(super) fn try_take(&mut self) -> Result<Option<File>> {
        let file = self.file.as_ref().context("startup claim was taken")?;
        match file.try_lock() {
            Ok(()) => Ok(self.file.take()),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error).context("lock runtime startup"),
        }
    }
}

#[cfg(windows)]
impl StartupClaim {
    #[allow(clippy::unnecessary_wraps)] // as on Unix, which opens the file here
    pub(super) fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// The claim, now held, or `None` while somebody else holds it.
    #[allow(clippy::needless_pass_by_ref_mut)] // as on Unix, which gives its file away
    pub(super) fn try_take(&mut self) -> Result<Option<File>> {
        bmux_windows_launch::files::take(&self.path).context("open runtime startup ownership file")
    }
}

pub(super) fn validate_claim(path: &Path, file: &File) -> Result<()> {
    let named = std::fs::symlink_metadata(path).context("inspect named startup claim")?;
    let opened = file.metadata().context("inspect opened startup claim")?;
    bmux_error::ensure!(
        named.is_file() && opened.is_file(),
        "startup claim is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        bmux_error::ensure!(
            named.dev() == opened.dev() && named.ino() == opened.ino(),
            "startup claim was replaced while waiting"
        );
    }
    #[cfg(windows)]
    bmux_error::ensure!(
        bmux_windows_launch::files::names(path, file),
        "startup claim was replaced while waiting"
    );
    Ok(())
}
