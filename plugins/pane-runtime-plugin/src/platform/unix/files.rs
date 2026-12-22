//! This process's files and executable, on Unix (through `switchy_fs`'s native backend).
use std::path::{Path, PathBuf};
use switchy_fs::sync::{File, OpenOptions, Permissions};

pub(crate) use super::native::{
    current_executable, process_id, retain_executable, retain_executable_snapshot,
};

/// `path`'s identity: device, inode, size, mode, and modification and status-change times
/// (which no unprivileged process can set back).
pub(crate) fn file_identity(path: &Path) -> Option<super::FileIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    // simulation-safe: native Unix backend only; simulated targets track no identity
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let signed = |value: i64| value.cast_unsigned();
    Some(super::FileIdentity([
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        u64::from(metadata.mode()),
        signed(metadata.mtime()),
        signed(metadata.mtime_nsec()),
        signed(metadata.ctime()),
        signed(metadata.ctime_nsec()),
    ]))
}

/// Whether this process's executable is identified by its mapped image (Linux), rather than by
/// a digest its launcher attests.
pub(crate) const EXECUTABLE_MAPPED: bool = cfg!(target_os = "linux");

/// The SHA-256 of the pinned mapped executable `file`, remembered across processes
/// while the file is unchanged, so each build is read once rather than by every server.
pub(crate) fn mapped_executable_sha256(file: File) -> Result<String, String> {
    bmux_plugin::opened_executable_sha256(&mut file.into_inner())
}

/// This process's mapped executable image, pinned for hashing (Linux).
pub(crate) fn open_mapped_executable() -> std::io::Result<File> {
    if EXECUTABLE_MAPPED {
        File::open("/proc/self/exe")
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no mapped executable image",
        ))
    }
}

/// Whether retained executable images of other builds are pruned: where `/proc` shows which
/// a live process may still use (see [`retained_images_in_use`]).
pub(crate) const PRUNES_RETAINED_IMAGES: bool = cfg!(target_os = "linux");

/// Which of the retained executable `images` (each an image file and the digest naming it) a
/// live process of this user may still use: it runs or maps the image, holds it open (a server
/// pins its own), names it in its environment or arguments (a pane shell's
/// `BMUX_SHELL_CALLBACK`), or runs an executable with the image's file name and digest (a
/// server of that build that pinned nothing). Read from `/proc` on Linux; `None` elsewhere,
/// which callers treat as every image in use.
pub(crate) fn retained_images_in_use(images: &[(PathBuf, String)]) -> Option<Vec<bool>> {
    use std::os::unix::ffi::OsStrExt as _;
    if !cfg!(target_os = "linux") {
        return None;
    }
    // A directory's path names every file in it, including a mapped image the kernel shows
    // as "(deleted)".
    let needles: Vec<Vec<u8>> = images
        .iter()
        .map(|(image, _)| {
            image
                .parent()
                .unwrap_or(image)
                .as_os_str()
                .as_bytes()
                .to_vec()
        })
        .collect();
    let mut used = vec![false; images.len()];
    let mut hashed = std::collections::BTreeMap::<(u64, u64), Option<String>>::new();
    // simulation-safe: native Unix backend only; the simulated target never prunes
    let processes = std::fs::read_dir("/proc").ok()?;
    for process in processes.flatten() {
        if !process
            .file_name()
            .as_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let directory = process.path();
        let mut seen: Vec<Vec<u8>> = Vec::new();
        // simulation-safe: native Unix backend only
        if let Ok(executable) = std::fs::read_link(directory.join("exe")) {
            seen.push(executable.as_os_str().as_bytes().to_vec());
            mark_executable(images, &directory, &executable, &mut hashed, &mut used);
        }
        // simulation-safe: native Unix backend only
        if let Ok(descriptors) = std::fs::read_dir(directory.join("fd")) {
            for descriptor in descriptors.flatten() {
                // simulation-safe: native Unix backend only
                if let Ok(target) = std::fs::read_link(descriptor.path()) {
                    seen.push(target.as_os_str().as_bytes().to_vec());
                }
            }
        }
        for file in ["maps", "environ", "cmdline"] {
            // simulation-safe: native Unix backend only
            if let Ok(bytes) = std::fs::read(directory.join(file)) {
                seen.push(bytes);
            }
        }
        for (index, needle) in needles.iter().enumerate() {
            if !used[index] && seen.iter().any(|bytes| contains(bytes, needle)) {
                used[index] = true;
            }
        }
        if used.iter().all(|used| *used) {
            break;
        }
    }
    Some(used)
}

/// Mark the images whose file name and digest are those of the executable `executable` that
/// the process at `/proc` directory `process` runs. Each distinct executable file is hashed
/// once (the digest cache remembers unchanged builds across processes).
fn mark_executable(
    images: &[(PathBuf, String)],
    process: &Path,
    executable: &Path,
    hashed: &mut std::collections::BTreeMap<(u64, u64), Option<String>>,
    used: &mut [bool],
) {
    use std::os::unix::fs::MetadataExt as _;
    let named = |image: &PathBuf| image.file_name() == executable.file_name();
    if !images
        .iter()
        .zip(used.iter())
        .any(|((image, _), used)| !*used && named(image))
    {
        return;
    }
    // simulation-safe: native Unix backend only
    let Ok(mut file) = std::fs::File::open(process.join("exe")) else {
        return;
    };
    let Ok(metadata) = file.metadata() else {
        return;
    };
    let digest = hashed
        .entry((metadata.dev(), metadata.ino()))
        .or_insert_with(|| bmux_plugin::opened_executable_sha256(&mut file).ok());
    let Some(digest) = digest.as_deref() else {
        return;
    };
    for ((image, image_digest), used) in images.iter().zip(used.iter_mut()) {
        if named(image) && image_digest == digest {
            *used = true;
        }
    }
}

/// Whether `needle` occurs in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// Make `directory` private to this user.
///
/// # Errors
/// When its permissions cannot be set.
pub(crate) fn restrict_directory(directory: &Path) -> std::io::Result<()> {
    switchy_fs::sync::set_permissions(directory, Permissions::from_mode(0o700))
}

/// Files `options` creates are private to this user.
pub(crate) const fn private_file(options: OpenOptions) -> OpenOptions {
    options.mode(0o600)
}

/// As [`private_file`], and `options` refuses to open through a symbolic link.
pub(crate) const fn private_file_no_follow(options: OpenOptions) -> OpenOptions {
    options.mode(0o600).nofollow(true)
}

/// Durable whole-file replacement.
pub(crate) mod atomic {
    use std::path::Path;
    use switchy_fs::sync::File;

    /// Exclusively create the staging file `path`, private to this user.
    pub(crate) fn create(path: &Path) -> std::io::Result<File> {
        switchy_fs::sync::create_private_file(path)
    }

    /// Replace `path` with `temporary`, and make the replacement durable in `parent`.
    pub(crate) fn publish(temporary: &Path, path: &Path, parent: &Path) -> std::io::Result<()> {
        switchy_fs::sync::rename(temporary, path)?;
        switchy_fs::sync::sync_directory(parent)
    }

    /// Make the entries of directory `directory` durable (a file or directory created or
    /// renamed in it).
    pub(crate) fn sync_directory(directory: &Path) -> std::io::Result<()> {
        switchy_fs::sync::sync_directory(directory)
    }
}
