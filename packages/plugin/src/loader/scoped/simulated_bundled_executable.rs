//! The executable a simulated program is, as a file of its machine: only a manifest that pins
//! the executable's identity reads it.
use super::{failure, hex_digest};
use bmux_plugin_sdk::Result;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(super) struct BundledExecutableArtifact {
    path: PathBuf,
    identity: switchy_thread::sync::OnceLock<std::result::Result<String, String>>,
}

pub(super) fn running_executable() -> std::io::Result<PathBuf> {
    switchy_env::current_exe()
}

impl BundledExecutableArtifact {
    #[allow(clippy::unnecessary_wraps)] // As the native one, which opens the file.
    pub(super) fn capture(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            identity: switchy_thread::sync::OnceLock::new(),
        })
    }

    /// The SHA-256 of the executable's bytes.
    pub(super) fn identity(&self) -> Result<&str> {
        self.identity
            .get_or_init(|| {
                switchy_fs::sync::read(&self.path)
                    .map(|bytes| hex_digest(&switchy_digest::sha256(bytes)))
                    .map_err(|error| error.to_string())
            })
            .as_deref()
            .map_err(|error| failure(format!("bundled executable identity: {error}")))
    }
}
