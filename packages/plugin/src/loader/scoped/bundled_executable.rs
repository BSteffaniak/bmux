//! The executable this process runs, which its bundled plugins are in.
use super::failure;
use bmux_plugin_sdk::Result;
use std::path::Path;

#[derive(Debug)]
pub(super) struct BundledExecutableArtifact {
    /// The observed executable, held open for the lifetime of this observation:
    /// on Linux this process's own mapped image, which stays readable after the
    /// build output is replaced or removed. Its bytes are never copied: only a
    /// manifest that pins its artifact identity needs them, and then only once.
    file: std::fs::File,
    /// The file's metadata when observed. A digest is only ever reported for
    /// the observed bytes: a file changed since then fails instead.
    observed: std::fs::Metadata,
    /// The observed bytes' SHA-256, computed when first needed (remembered across
    /// processes by the executable digest cache while the file is unchanged).
    identity: std::sync::OnceLock<std::result::Result<String, String>>,
}
/// The executable bundled plugins were loaded from: on Linux the mapped image
/// itself, which `current_exe()` stops naming once a rebuild replaces it.
pub(super) fn running_executable() -> std::io::Result<std::path::PathBuf> {
    if cfg!(target_os = "linux") {
        Ok(std::path::PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe()
    }
}

impl BundledExecutableArtifact {
    pub(super) fn capture(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        let observed = file.metadata()?;
        if !observed.is_file() {
            return Err(failure("bundled executable is not a regular file"));
        }
        Ok(Self {
            file,
            observed,
            identity: std::sync::OnceLock::new(),
        })
    }

    /// Whether the observed file is unchanged since observation.
    ///
    /// A changed status-change time counts as a change unless the file lost a
    /// link since observation: a rebuild that renames a new executable over
    /// this path (or over one of its hard links) unlinks the observed file,
    /// which updates its status-change time without touching its bytes. Size
    /// and modification time must still match, so the only write this accepts
    /// is one that restores the modification time and coincides with an unlink.
    fn unchanged(&self) -> std::io::Result<bool> {
        let current = self.file.metadata()?;
        let same = current.len() == self.observed.len()
            && current.modified()? == self.observed.modified()?;
        #[cfg(unix)]
        let same = same && {
            use std::os::unix::fs::MetadataExt as _;
            let status_unchanged = current.ctime() == self.observed.ctime()
                && current.ctime_nsec() == self.observed.ctime_nsec();
            status_unchanged || current.nlink() < self.observed.nlink()
        };
        Ok(same)
    }

    /// The SHA-256 of the observed bytes.
    pub(super) fn identity(&self) -> Result<&str> {
        self.identity
            .get_or_init(|| {
                let changed = || "bundled executable changed since it was observed".to_owned();
                if !self.unchanged().map_err(|error| error.to_string())? {
                    return Err(changed());
                }
                // A separate handle on the same file; the digest reads from its start.
                let mut file = self.file.try_clone().map_err(|error| error.to_string())?;
                let digest =
                    super::super::executable_identity::opened_executable_sha256(&mut file)?;
                // The digest names the observed bytes only if nothing changed them.
                if !self.unchanged().map_err(|error| error.to_string())? {
                    return Err(changed());
                }
                Ok(digest)
            })
            .as_deref()
            .map_err(|error| failure(format!("bundled executable identity: {error}")))
    }
}
