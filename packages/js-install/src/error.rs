//! What stops an install.

use std::fmt;
use std::io;
use std::path::Path;

/// Why nothing (or not everything) was done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// What is wrong, for people. It can hold text of the project's or a server's: escape control
    /// characters before showing it.
    Message(String),
    /// A person interrupted it.
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::Interrupted => f.write_str("Interrupted"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub fn wrong<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Message(message.into()))
}

/// For `map_err`: what could not be done with `path`.
pub fn io<'a>(what: &'a str, path: &'a Path) -> impl FnOnce(io::Error) -> Error + 'a {
    move |error| Error::Message(format!("Cannot {what} {}: {error}", path.display()))
}
