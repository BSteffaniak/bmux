//! The files dynamic libraries are loaded from. No simulation loads one: a library's code would
//! run outside what a run controls.
use super::{DefinitionArtifact, Retained, failure, hex_digest};
use bmux_plugin_sdk::Result;
use std::path::Path;

/// The private, read-only image a dynamic artifact is loaded from, in a
/// directory of this load's own that is removed with the artifact.
pub(super) struct PrivateArtifact {
    _directory: PrivateDirectory,
    pub(super) image: std::path::PathBuf,
}

/// The directories of the images this process still holds.
static PRIVATE_DIRECTORIES: std::sync::Mutex<std::collections::BTreeSet<std::path::PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn private_directories()
-> std::sync::MutexGuard<'static, std::collections::BTreeSet<std::path::PathBuf>> {
    PRIVATE_DIRECTORIES
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
}

/// A directory removed with the artifact in it, or by
/// [`remove_private_plugin_images`].
enum PrivateDirectory {
    /// Beside the images it can link.
    #[cfg(unix)]
    Cache(super::super::executable_identity::ProcessDirectory),
    /// Among the system's temporary files, where there is no usable cache.
    Temporary(switchy_fs::standard::temp_dir::TempDir),
}

impl PrivateDirectory {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        let cache = super::super::executable_identity::process_directory().map(Self::Cache);
        #[cfg(not(unix))]
        let cache = None;
        let directory = match cache {
            Some(directory) => directory,
            None => Self::Temporary(switchy_fs::standard::temp_dir::tempdir()?),
        };
        private_directories().insert(directory.path().to_path_buf());
        Ok(directory)
    }

    fn path(&self) -> &Path {
        match self {
            #[cfg(unix)]
            Self::Cache(directory) => directory.directory.path(),
            Self::Temporary(directory) => directory.path(),
        }
    }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        private_directories().remove(self.path());
    }
}

/// Remove the private images of the libraries this process loaded.
///
/// Call it as the process ends. Libraries are not unloaded, so nothing else
/// would, and each image keeps a plugin's library on disk after that version is
/// gone. Until then the files stay for backtraces, which read them.
///
/// Windows does not remove a library that is loaded; its images stay.
pub fn remove_private_plugin_images() {
    let directories = std::mem::take(&mut *private_directories());
    for directory in directories {
        let _ = std::fs::remove_dir_all(directory);
    }
}

/// Owner of the retained images the library of `plugin_id` is loaded from. Each plugin
/// has its own, so that many installed plugins do not push out each other's images.
#[cfg(unix)]
fn retained_artifact_owner(plugin_id: &str) -> String {
    format!("bmux.dynamic-plugin-artifact.{plugin_id}")
}

impl PrivateArtifact {
    /// A private image of the artifact at `source` and the SHA-256 of its bytes.
    ///
    /// Where it can, the image is a hard link to an image of the same bytes an
    /// earlier load retained (a read-only file only this user can reach, found
    /// through the executable digest cache), so every host loads one file.
    /// macOS registers a library's code signature when a file is first mapped,
    /// and those registrations are serialized across the whole machine (about
    /// 0.6 s each for a debug plugin): a fresh copy per load made every host on
    /// a busy machine wait behind every other host's load, for tens of seconds.
    /// An image already mapped once is registered already. Within one process
    /// each load still maps a file of its own (see [`first_mapping_here`]),
    /// unless `loaded` has the library with that digest.
    #[cfg_attr(not(unix), allow(unused_variables))] // The plugin names a Unix image's owner.
    pub(super) fn retain(
        plugin_id: &str,
        source: &Path,
        loaded: impl Fn(&str) -> Option<DefinitionArtifact>,
    ) -> Result<(Retained, String)> {
        let directory = PrivateDirectory::new()?;
        #[cfg(unix)]
        {
            let retained = source
                .canonicalize()
                .map_err(|error| error.to_string())
                .and_then(|source| {
                    super::super::executable_identity::retain_process_snapshot(
                        &source,
                        directory.path(),
                        &retained_artifact_owner(plugin_id),
                    )
                });
            if let Ok((_, digest)) = &retained
                && let Some(artifact) = loaded(digest)
            {
                return Ok((Retained::Loaded(Box::new(artifact)), digest.clone()));
            }
            match retained.and_then(|(image, digest)| {
                first_mapping_here(&image).map(|first| (image, digest, first))
            }) {
                Ok((image, digest, true)) => {
                    return Ok((
                        Retained::Image(Self {
                            _directory: directory,
                            image,
                        }),
                        digest,
                    ));
                }
                // An image this process already loaded would be that same
                // library again: this load gets a file of its own.
                Ok((_, _, false)) => {}
                // Not retainable as an image (not executable, say): copy it.
                Err(error) => switchy_log::debug!(
                    source = %source.display(),
                    %error,
                    "plugin.artifact.retain_unavailable"
                ),
            }
        }
        let image = directory.path().join(
            source
                .file_name()
                .ok_or_else(|| failure("artifact filename missing"))?,
        );
        let digest = copy_private(source, &image)?;
        let retained = loaded(&digest).map_or_else(
            || {
                Retained::Image(Self {
                    _directory: directory,
                    image,
                })
            },
            |artifact| Retained::Loaded(Box::new(artifact)),
        );
        Ok((retained, digest))
    }
}

/// Whether this process has not been handed `image`'s file to load before,
/// recording that it now has. The dynamic loader returns the library already
/// mapped from a file (matched by device and inode, whatever the path)
/// instead of loading it again, so each artifact a process loads needs a file
/// of its own to get its own statics, plug-rt table and lifetime.
#[cfg(unix)]
fn first_mapping_here(image: &Path) -> std::result::Result<bool, String> {
    use std::os::unix::fs::MetadataExt as _;
    static MAPPED: std::sync::Mutex<std::collections::BTreeSet<(u64, u64)>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let metadata = std::fs::metadata(image).map_err(|error| error.to_string())?;
    Ok(MAPPED
        .lock()
        .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
        .insert((metadata.dev(), metadata.ino())))
}

/// Refuse a native library that a user other than this one (or root) owns or
/// could replace: one in a group/world-writable directory, or itself writable
/// by others. Loading it would run their code as this user. A sticky
/// directory (others may add files, not replace this user's) is acceptable,
/// and group write only for this user's own primary group, which is private
/// under the common user-private-group layout.
#[cfg(unix)]
pub(super) fn ensure_artifact_not_replaceable(source: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid and getegid have no preconditions and cannot fail.
    let (user, group) = unsafe { (libc::geteuid(), libc::getegid()) };
    let protected = |metadata: &std::fs::Metadata, directory: bool| {
        let mode = metadata.mode();
        let sticky = directory && mode & 0o1000 != 0;
        (metadata.uid() == user || metadata.uid() == 0)
            && (mode & 0o002 == 0 || sticky)
            && (mode & 0o020 == 0 || metadata.gid() == group || sticky)
    };
    let canonical = source.canonicalize()?;
    let file = std::fs::metadata(&canonical)?;
    let parent = canonical.parent().map(std::fs::metadata).transpose()?;
    if protected(&file, false)
        && parent
            .as_ref()
            .is_some_and(|parent| protected(parent, true))
    {
        return Ok(());
    }
    Err(failure(format!(
        "refusing plugin library {}: it must be owned by this user or root and not writable by other users",
        canonical.display()
    )))
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)] // Matches the Unix check's signature.
pub(super) const fn ensure_artifact_not_replaceable(_source: &Path) -> Result<()> {
    Ok(())
}

/// Copy `source` to the new read-only file `destination`, returning the
/// SHA-256 of the bytes copied.
fn copy_private(source: &Path, destination: &Path) -> Result<String> {
    use std::io::{Read, Write};
    use switchy_digest::Sha256;
    let mut input = std::fs::File::open(source)?;
    if !input.metadata()?.is_file() {
        return Err(failure("selected artifact is not a regular file"));
    }
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 65536];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        hash.update(&buffer[..count]);
    }
    // Not synced: the copy is of no use after this process.
    drop(output);
    let mut permissions = std::fs::metadata(destination)?.permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(destination, permissions)?;
    Ok(hex_digest(&hash.finalize()))
}
