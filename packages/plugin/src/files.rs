//! Questions about files, which `switchy_fs` answers through their metadata.
use std::{io, path::Path};

/// Whether there is something at `path`, following links.
///
/// # Errors
///
/// * If that cannot be said, as in a directory that may not be searched
pub fn exists(path: &Path) -> io::Result<bool> {
    match switchy_fs::sync::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn is_file(path: &Path) -> bool {
    switchy_fs::sync::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub fn is_dir(path: &Path) -> bool {
    switchy_fs::sync::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}
