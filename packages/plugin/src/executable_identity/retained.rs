//! Content-addressed executable images survive replacement of their source package.
//! There is deliberately no automatic pruning: activation lifetime does not prove
//! that a process launched from an image (or its recovery work) has finished.
use super::{digest_cache, open_verified_executable};

#[cfg(all(test, unix))]
#[path = "retained/tests.rs"]
mod tests;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use switchy_digest::Sha256;

/// Atomically retain a verified executable under an owner-scoped digest path.
/// Existing images are verified and never overwritten; no automatic pruning occurs.
///
/// # Errors
/// Rejects unsafe directories, invalid digests, invalid executable files, and
/// source bytes that do not match the caller-selected SHA-256 identity.
pub fn retain(source: &Path, root: &Path, owner: &str, expected: &str) -> Result<PathBuf, String> {
    let result = (|| {
        if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("invalid executable SHA-256 identity".into());
        }
        let owner_directory = owner_directory(root, owner)?;
        let filename = source
            .file_name()
            .ok_or("executable image has no filename")?;
        if let Some(image) = reuse(&owner_directory, filename, expected)? {
            return Ok(image);
        }
        let directory = owner_directory.join(expected);
        let destination = directory.join(filename);
        let (mut input, _) = open_verified_executable(source)?;
        let (staging, digest) = stage(&mut input, &directory)?;
        if digest != expected {
            return Err("executable image checksum mismatch".into());
        }
        publish(staging, &directory, &destination, expected)
    })();
    result.map_err(|error: String| {
        format!(
            "retain executable {} in {}: {error}",
            source.display(),
            root.display()
        )
    })
}

/// Retain a private copy of the executable `source` as it is now, under the
/// digest of the copied bytes, and return the image and that digest.
///
/// Equivalent to hashing `source` and then calling [`retain`] with its digest,
/// but reads the executable once: the copy is staged first and its own bytes
/// name it. A source modified or replaced while it is copied is rejected rather
/// than retained torn.
///
/// # Errors
/// Rejects unsafe directories, invalid executable files, and sources that
/// change while they are copied.
pub fn retain_snapshot(
    source: &Path,
    root: &Path,
    owner: &str,
) -> Result<(PathBuf, String), String> {
    let result = (|| {
        let owner_directory = owner_directory(root, owner)?;
        let filename = source
            .file_name()
            .ok_or("executable image has no filename")?;
        let (mut input, opened) = open_verified_executable(source)?;
        // A source whose bytes are already known needs no copy when an image of
        // them exists here or elsewhere on this file system.
        if let Some(digest) = digest_cache::recorded(&input)
            && let Some(image) = reuse(&owner_directory, filename, &digest)?
        {
            return Ok((image, digest));
        }
        let (staging, digest) = stage(&mut input, &owner_directory)?;
        let after = input.metadata().map_err(|error| error.to_string())?;
        let unchanged =
            after.len() == opened.len() && after.modified().ok() == opened.modified().ok();
        #[cfg(unix)]
        let unchanged = unchanged && {
            use std::os::unix::fs::MetadataExt as _;
            after.ctime() == opened.ctime() && after.ctime_nsec() == opened.ctime_nsec()
        };
        if !unchanged {
            return Err("executable modified while it was retained".into());
        }
        if let Some(image) = reuse(&owner_directory, filename, &digest)? {
            return Ok((image, digest));
        }
        let directory = owner_directory.join(&digest);
        let destination = directory.join(filename);
        publish(staging, &directory, &destination, &digest).map(|path| (path, digest))
    })();
    result.map_err(|error: String| {
        format!(
            "retain executable {} in {}: {error}",
            source.display(),
            root.display()
        )
    })
}

/// The image of `digest` named `filename` in `owner_directory`: verified when it
/// already exists, otherwise hard-linked from a verified image of the same bytes
/// published elsewhere on this file system. `None` when a copy is needed.
fn reuse(
    owner_directory: &Path,
    filename: &std::ffi::OsStr,
    digest: &str,
) -> Result<Option<PathBuf>, String> {
    let directory = owner_directory.join(digest);
    private_directory(&directory)?;
    let destination = directory.join(filename);
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {
            verify(&destination, digest)?;
            return Ok(Some(destination));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    link_known(&directory, &destination, digest)
}

/// Hard-link `destination` to a remembered image of `digest`: a read-only file of
/// this user's whose identity still matches its verified digest. Retained images
/// are never written, so the link shares bytes nobody changes (build output, which
/// is rewritten, is never linked). Images on another file system, removed, or
/// changed since are skipped.
fn link_known(
    directory: &Path,
    destination: &Path,
    digest: &str,
) -> Result<Option<PathBuf>, String> {
    for candidate in digest_cache::known_images(digest) {
        if candidate == destination {
            continue;
        }
        let Ok((file, metadata)) = open_verified_executable(&candidate) else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // SAFETY: geteuid only reads the effective user identity.
            let user = unsafe { libc::geteuid() };
            if metadata.mode() & 0o222 != 0 || metadata.uid() != user {
                continue;
            }
        }
        #[cfg(not(unix))]
        let _ = metadata;
        match digest_cache::link_verified(&file, digest, || {
            std::fs::hard_link(&candidate, destination)
        }) {
            Ok(true) => {
                #[cfg(unix)]
                File::open(directory)
                    .and_then(|file| file.sync_all())
                    .map_err(|error| error.to_string())?;
                #[cfg(not(unix))]
                let _ = directory;
                digest_cache::anchor(&file, destination, owner_name(directory), digest);
                digest_cache::remember_image(digest, destination);
                return Ok(Some(destination.to_path_buf()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // A concurrent publisher won. Never overwrite even a corrupt image.
                verify(destination, digest)?;
                return Ok(Some(destination.to_path_buf()));
            }
            Ok(false) | Err(_) => {}
        }
    }
    Ok(None)
}

/// The private, canonical directory holding `owner`'s images under `root`.
fn owner_directory(root: &Path, owner: &str) -> Result<PathBuf, String> {
    if !root.is_absolute() {
        return Err("executable image root must be absolute".into());
    }
    // Hash owner names rather than interpreting arbitrary plugin IDs as paths.
    let directory = root.join(hex(&switchy_digest::sha256(owner.as_bytes())));
    private_directory(root)?;
    private_directory(&directory)?;
    directory.canonicalize().map_err(|error| error.to_string())
}

/// The name of the owner directory that `directory`, one digest's, is in.
fn owner_name(directory: &Path) -> &str {
    directory
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
}

/// Publish a verified staged image at `destination` (in `directory`), never
/// overwriting an image someone else published first.
fn publish(
    staging: switchy_fs::standard::temp_dir::NamedTempFile,
    directory: &Path,
    destination: &Path,
    expected: &str,
) -> Result<PathBuf, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        staging
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o500))
            .map_err(|error| error.to_string())?;
    }
    staging
        .as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    // The rename keeps the staged inode verified above; only an image
    // published concurrently by someone else still needs checking.
    let published = match staging.persist_noclobber(destination) {
        Ok(file) => Some(file),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            // A concurrent publisher won. Never overwrite even a corrupt image.
            None
        }
        Err(error) => return Err(error.to_string()),
    };
    #[cfg(unix)]
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|error| error.to_string())?;
    // A directory cannot be opened as a file to flush it on Windows; NTFS
    // journals the rename itself.
    #[cfg(not(unix))]
    let _ = directory;
    match published {
        // Its bytes were hashed as they were written: later servers of this
        // build trust them without reading them again.
        Some(file) => {
            digest_cache::record_published(&file, expected);
            digest_cache::anchor(&file, destination, owner_name(directory), expected);
        }
        None => verify(destination, expected)?,
    }
    digest_cache::remember_image(expected, destination);
    Ok(destination.to_path_buf())
}

/// Stage a private copy of the opened source, never a hard link to mutable
/// build output, and return it with the digest of its bytes. Where the file
/// system can, a copy-on-write clone shares the source's blocks instead of
/// rewriting and syncing a whole (possibly very large) executable; otherwise the
/// bytes are hashed as they are copied, so the source is read once.
fn stage(
    input: &mut File,
    directory: &Path,
) -> Result<(switchy_fs::standard::temp_dir::NamedTempFile, String), String> {
    #[cfg(target_os = "macos")]
    {
        let known = digest_cache::recorded(input);
        if let Ok(mut staging) = switchy_fs::standard::temp_dir::Builder::new()
            .make_in(directory, |path| clone(input, path))
        {
            let digest = cloned_digest(input, known, staging.as_file_mut())?;
            return Ok((staging, digest));
        }
    }
    let mut staging = switchy_fs::standard::temp_dir::NamedTempFile::new_in(directory)
        .map_err(|error| error.to_string())?;
    #[cfg(target_os = "linux")]
    {
        let known = digest_cache::recorded(input);
        if clone_into(input, staging.as_file()).is_ok() {
            let digest = cloned_digest(input, known, staging.as_file_mut())?;
            return Ok((staging, digest));
        }
    }
    let digest = digest_cache::computed(input, |input| copy_hashing(input, staging.as_file_mut()))?;
    Ok((staging, digest))
}

/// The digest of `clone`, a copy-on-write clone of `input`: the source's recorded
/// digest when its identity matched the same entry before and after cloning,
/// otherwise a read of the clone's own bytes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cloned_digest(input: &File, known: Option<String>, clone: &mut File) -> Result<String, String> {
    match known {
        Some(digest) if digest_cache::recorded(input).as_ref() == Some(&digest) => Ok(digest),
        _ => file_digest(clone),
    }
}

/// Clone `input`'s blocks into the empty `staging` file (Btrfs, XFS, bcachefs and
/// other reflink-capable file systems); fails elsewhere, such as on ext4.
#[cfg(target_os = "linux")]
fn clone_into(input: &File, staging: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd as _;
    // SAFETY: both descriptors stay open for the call; FICLONE takes the source
    // descriptor as its argument and writes nothing through user memory.
    if unsafe { libc::ioctl(staging.as_raw_fd(), libc::FICLONE, input.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Copy all of `input` into `output`, returning the digest of the bytes copied.
fn copy_hashing(input: &mut File, output: &mut File) -> Result<String, String> {
    use std::io::Write as _;
    input.rewind().map_err(|error| error.to_string())?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = match input.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        };
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|error| error.to_string())?;
    }
    Ok(hex(&digest.finalize()))
}

/// Clone the already-opened source (not its path) to `path`. Clones inherit
/// file flags, so an immutable source must not yield an immutable staging file.
#[cfg(target_os = "macos")]
fn clone(input: &File, path: &Path) -> std::io::Result<File> {
    use std::os::unix::{ffi::OsStrExt as _, io::AsRawFd as _};
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let parent = File::open(path.parent().ok_or_else(invalid)?)?;
    let name = std::ffi::CString::new(path.file_name().ok_or_else(invalid)?.as_bytes())
        .map_err(|_| invalid())?;
    // SAFETY: both descriptors stay open for the call and `name` is NUL-terminated.
    if unsafe { libc::fclonefileat(input.as_raw_fd(), parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let cloned = File::open(path).and_then(|file| {
        // SAFETY: `file` is an open descriptor owned by this process.
        if unsafe { libc::fchflags(file.as_raw_fd(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(file)
    });
    if cloned.is_err() {
        let _ = std::fs::remove_file(path);
    }
    cloned
}

pub(super) fn private_directory(path: &Path) -> Result<(), String> {
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    match builder.create(path) {
        Ok(()) => {
            #[cfg(unix)]
            File::open(path.parent().ok_or("image directory has no parent")?)
                .and_then(|file| file.sync_all())
                .map_err(|error| error.to_string())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(format!(
            "image directory is not a real directory: {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid only reads the effective user identity.
        let uid = unsafe { libc::geteuid() };
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "image directory must be private and user-owned: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn verify(path: &Path, expected: &str) -> Result<(), String> {
    let (mut file, _) = open_verified_executable(path)?;
    verify_file(&mut file, expected).map_err(|error| {
        format!(
            "invalid retained executable image {}: {error}",
            path.display()
        )
    })
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut value, "{byte:02x}").expect("writing to a string cannot fail");
    }
    value
}

/// Check `file` against `expected`, through the digest cache: an image whose
/// identity is unchanged since it was last verified is not read again.
fn verify_file(file: &mut File, expected: &str) -> Result<(), String> {
    if digest_cache::image_digest(file, file_digest)? != expected {
        return Err("executable image checksum mismatch".into());
    }
    Ok(())
}

/// The SHA-256 digest of all of `file`'s bytes.
fn file_digest(file: &mut File) -> Result<String, String> {
    file.rewind().map_err(|error| error.to_string())?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(hex(&digest.finalize()))
}
