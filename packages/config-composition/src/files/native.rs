//! The operating system's files.
use super::io_error;
use crate::{Error, ErrorKind, Result};
#[cfg(unix)]
use std::path::Component;
use std::path::Path;

#[cfg(not(unix))]
use std::fs::OpenOptions;
pub use std::fs::{DirEntry, File, Metadata, canonicalize, metadata, read_dir, symlink_metadata};

/// Whether `path` is absolute.
pub fn is_absolute(path: &Path) -> bool {
    path.is_absolute()
}

/// Open the regular file at `path`, never blocking on a special file.
#[cfg(unix)]
pub fn open(path: &Path) -> Result<File> {
    // Follow callers supply the canonical target. Walk it without following any
    // newly introduced links, closing the canonicalize/open symlink race.
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let mut directory: OwnedFd = File::open("/").map_err(io_error)?.into();
    let parts: Vec<_> = path
        .components()
        .filter_map(|part| {
            if matches!(part, Component::Normal(_) | Component::ParentDir) {
                Some(part.as_os_str())
            } else {
                None
            }
        })
        .collect();
    if parts.is_empty() {
        return Err(Error::new(ErrorKind::NotRegular));
    }
    for (index, part) in parts.iter().enumerate() {
        let name =
            CString::new(part.as_bytes()).map_err(|_| Error::new(ErrorKind::InvalidPolicy))?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | libc::O_NOFOLLOW
            | if index + 1 < parts.len() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: name is NUL terminated; directory owns a live descriptor;
        // successful openat returns a new descriptor owned exclusively below.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        // SAFETY: fd was just returned by openat and is not owned elsewhere.
        directory = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Ok(File::from(directory))
}
/// Open the regular file at `path`.
#[cfg(not(unix))]
pub fn open(path: &Path) -> Result<File> {
    // No portable nonblocking open is available. Do not risk blocking on special files.
    if !metadata(path).map_err(io_error)?.is_file() {
        return Err(Error::new(ErrorKind::NotRegular));
    }
    OpenOptions::new().read(true).open(path).map_err(io_error)
}

/// Whether both describe the same file.
#[cfg(unix)]
pub fn same_file(left: &Metadata, right: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}
/// Whether both describe the same file, as far as this system says.
#[cfg(not(unix))]
pub fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.len() == right.len() && left.is_file() == right.is_file()
}

/// Which file a path leads to.
#[derive(Clone, PartialEq, Eq)]
pub struct Identity {
    directory: bool,
    #[cfg(unix)]
    node: (u64, u64),
}
/// Which file `path` leads to; canonical paths only.
pub fn identity(path: &Path) -> std::io::Result<Identity> {
    Ok(identity_of(&metadata(path)?))
}
fn identity_of(metadata: &Metadata) -> Identity {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Identity {
        directory: metadata.is_dir(),
        #[cfg(unix)]
        node: (metadata.dev(), metadata.ino()),
    }
}
/// What tells that a file or a directory's list of entries changed, without reading it.
#[derive(Clone, PartialEq, Eq)]
pub struct Stamp {
    identity: Identity,
    len: u64,
    modified: Option<std::time::SystemTime>,
    // Moves on where the modification time is set back or is too coarse.
    #[cfg(unix)]
    changed: (i64, i64),
}
impl Stamp {
    /// Whether it is of a file that holds nothing.
    pub fn is_empty_file(&self) -> bool {
        !self.identity.directory && self.len == 0
    }
}
/// The stamp of what is at `path` now; canonical paths only.
pub fn stamp(path: &Path) -> std::io::Result<Stamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let metadata = metadata(path)?;
    Ok(Stamp {
        identity: identity_of(&metadata),
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}
