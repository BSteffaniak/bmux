//! This process's files and executable, on Windows (through `switchy_fs`'s native backend).
#[path = "atomic.rs"]
pub(crate) mod atomic;

use std::path::{Path, PathBuf};
use switchy_fs::sync::{File, OpenOptions};

pub(crate) use super::native::{
    current_executable, process_id, retain_executable, retain_executable_snapshot,
};

/// `path`'s identity: size, attributes, and last-write and creation times.
pub(crate) fn file_identity(path: &Path) -> Option<super::FileIdentity> {
    use std::os::windows::fs::MetadataExt as _;
    // simulation-safe: native Windows backend only; simulated targets track no identity
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some(super::FileIdentity([
        metadata.file_size(),
        u64::from(metadata.file_attributes()),
        metadata.last_write_time(),
        metadata.creation_time(),
        0,
        0,
        0,
        0,
    ]))
}

/// Retained executable images are not pruned on Windows (see [`retained_images_in_use`]).
pub(crate) const PRUNES_RETAINED_IMAGES: bool = false;

/// Whether a live process may still use each retained executable image: not told on Windows,
/// so every image counts as in use (see the Unix version).
pub(crate) const fn retained_images_in_use(_images: &[(PathBuf, String)]) -> Option<Vec<bool>> {
    None
}

/// Windows executables are identified by a digest their launcher attests.
pub(crate) const EXECUTABLE_MAPPED: bool = false;

/// There is no mapped executable image to hash.
#[allow(clippy::needless_pass_by_value)] // the same signature as on Unix, which consumes the file
pub(crate) fn mapped_executable_sha256(_file: File) -> Result<String, String> {
    Err("no mapped executable image".into())
}

/// Windows has no mapped executable image to pin.
pub(crate) fn open_mapped_executable() -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no mapped executable image",
    ))
}

/// `path` as every program reads it: `C:\...` rather than the verbatim `\\?\C:\...`, in which
/// the shells of MSYS2, Git for Windows and Cygwin take the `?` for a pattern and lose the
/// separators. A path that is another file's, or none, without that prefix stays as it is.
pub(crate) fn path_for_programs(path: &Path) -> PathBuf {
    let usual = path
        .to_str()
        .and_then(|path| path.strip_prefix(r"\\?\"))
        .filter(|path| path.get(1..3) == Some(r":\"))
        .map(PathBuf::from);
    // simulation-safe: native Windows backend only
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    usual
        .filter(|usual| real(usual).is_some_and(|usual| Some(usual) == real(path)))
        .unwrap_or_else(|| path.to_path_buf())
}

/// Directories inherit their parent's access control on Windows.
///
/// # Errors
/// Never.
#[allow(clippy::unnecessary_wraps)] // as on Unix, where setting permissions can fail
pub(crate) const fn restrict_directory(_directory: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Files inherit their directory's access control on Windows.
pub(crate) const fn private_file(options: OpenOptions) -> OpenOptions {
    options
}

/// As [`private_file`] (`switchy_fs` cannot refuse a final symbolic link on Windows).
pub(crate) const fn private_file_no_follow(options: OpenOptions) -> OpenOptions {
    options
}
