//! The files configuration is captured from: the operating system's, or a simulation run's.
use crate::{Error, ErrorKind};

#[cfg(not(feature = "simulator"))]
#[path = "files/native.rs"]
mod backend;
#[cfg(feature = "simulator")]
#[path = "files/simulated.rs"]
mod backend;

pub use backend::*;

/// Whether nothing is at `path` because it, or a directory on the way there, is a symbolic link
/// to something that is gone. Without such a link the path is merely absent.
pub fn leads_nowhere(path: &std::path::Path) -> bool {
    let nearest = path.ancestors().find(|path| symlink_metadata(path).is_ok());
    nearest.is_some_and(|path| {
        canonicalize(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

pub fn io_error(error: std::io::Error) -> Error {
    Error::new(if error.kind() == std::io::ErrorKind::NotFound {
        ErrorKind::Missing
    } else {
        ErrorKind::Io
    })
}
