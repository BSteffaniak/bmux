//! A simulation run's files.
use super::io_error;
use crate::{Error, ErrorKind, Result};
use std::io;
use std::path::Path;

pub use switchy_fs::simulator::sync::DirEntry;
pub use switchy_fs::sync::{File, Metadata, canonicalize, metadata, symlink_metadata};

/// Whether `path` is absolute.
pub fn is_absolute(path: &Path) -> bool {
    switchy_fs::is_absolute(path)
}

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

/// Which file a path leads to.
#[derive(Clone, PartialEq, Eq)]
pub struct Identity {
    directory: bool,
}
/// Which file `path` leads to; canonical paths only.
pub fn identity(path: &Path) -> io::Result<Identity> {
    Ok(Identity {
        directory: metadata(path)?.is_dir(),
    })
}
/// What tells that a file or a directory's list of entries changed. A run's clock may stand
/// still between two writes, so this is the contents themselves as well as the time.
#[derive(Clone, PartialEq, Eq)]
pub enum Stamp {
    /// A file's bytes, and when they were last written.
    // simulation-safe: the time of a run's file
    File(Vec<u8>, Option<std::time::SystemTime>),
    /// A directory's entry names.
    Directory(Vec<std::ffi::OsString>),
}
impl Stamp {
    /// Whether it is of a file that holds nothing.
    pub fn is_empty_file(&self) -> bool {
        matches!(self, Self::File(bytes, _) if bytes.is_empty())
    }
}
/// The stamp of what is at `path` now; canonical paths only.
pub fn stamp(path: &Path) -> io::Result<Stamp> {
    let metadata = metadata(path)?;
    if metadata.is_dir() {
        let entries = read_dir(path)?;
        return entries
            .map(|entry| Ok(entry?.file_name()))
            .collect::<io::Result<_>>()
            .map(Stamp::Directory);
    }
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut File::open(path)?, &mut bytes)?;
    Ok(Stamp::File(bytes, metadata.modified().ok()))
}
