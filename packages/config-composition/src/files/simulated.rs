//! A simulation run's files.
use super::io_error;
use crate::{Error, ErrorKind, Result};
use std::io;
use std::path::Path;

pub use switchy_fs::simulator::sync::DirEntry;
pub use switchy_fs::sync::{File, Metadata, canonicalize, metadata, symlink_metadata};

/// The entries of `directory`.
pub fn read_dir(directory: &Path) -> io::Result<impl Iterator<Item = io::Result<DirEntry>>> {
    Ok(switchy_fs::sync::read_dir_sorted(directory)?
        .into_iter()
        .map(Ok))
}

/// Open the regular file at `path`.
pub fn open(path: &Path) -> Result<File> {
    if !metadata(path).map_err(io_error)?.is_file() {
        return Err(Error::new(ErrorKind::NotRegular));
    }
    File::open(path).map_err(io_error)
}

/// Whether both describe the same file.
pub fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.is_same_file(right)
}
