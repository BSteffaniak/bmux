//! The files this crate works on.

use std::io;
use std::path::Path;

pub use switchy_fs::sync::{
    File, OpenOptions, Permissions, canonicalize, create_dir_all, metadata, read, read_dir_sorted,
    read_to_string, remove_dir, remove_dir_all, remove_file, rename, set_permissions,
    symlink_metadata,
};

/// Whether there is something at `path`.
pub fn exists(path: &Path) -> bool {
    metadata(path).is_ok()
}

/// Whether `path` is a directory, or a link to one.
pub fn is_dir(path: &Path) -> bool {
    metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// Whether `path` is a regular file, or a link to one.
pub fn is_file(path: &Path) -> bool {
    metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// The mode of the file at `path`, on a system whose files have owners and modes.
pub fn mode(path: &Path) -> io::Result<Option<u32>> {
    let metadata = metadata(path)?;
    Ok(metadata.uid().map(|_| metadata.mode() & 0o777))
}
