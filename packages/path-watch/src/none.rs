//! Systems on which nothing is heard.

use std::io;
use std::path::Path;

#[derive(Debug)]
pub struct Watcher {}

impl Watcher {
    pub fn new(_tell: impl Fn() + Send + 'static) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[allow(clippy::unused_self)] // Elsewhere it holds something.
    pub fn follow<'a>(&mut self, _paths: impl IntoIterator<Item = (&'a Path, bool)>) -> bool {
        false
    }
}
