//! The files configuration is captured from: the operating system's, or a simulation run's.
use crate::{Error, ErrorKind};

#[cfg(not(feature = "simulator"))]
#[path = "files/native.rs"]
mod backend;
#[cfg(feature = "simulator")]
#[path = "files/simulated.rs"]
mod backend;

pub use backend::*;

pub fn io_error(error: std::io::Error) -> Error {
    Error::new(if error.kind() == std::io::ErrorKind::NotFound {
        ErrorKind::Missing
    } else {
        ErrorKind::Io
    })
}
