//! Copies of an executable while they are being made, before they have an image's name.
//!
//! A copy can take seconds and gigabytes, and its process may be killed at any time. On
//! Linux the file has no name until it is complete, so the kernel frees it with its
//! process, however that ends. Elsewhere (and on Linux file systems without unnamed files)
//! it is a `.tmp` file that a killed process leaves behind: [`remove_abandoned`] removes
//! those, once no process can still be writing them.
use std::fs::File;
use std::path::Path;
use switchy_fs::standard::temp_dir::{Builder, NamedTempFile};

/// How the names of staged copies start.
const PREFIX: &str = ".tmp";

/// A copy being made.
pub(super) enum Staging {
    /// A file without a name (`O_TMPFILE`).
    #[cfg(target_os = "linux")]
    Unnamed(File),
    /// A file removed when dropped.
    Named(NamedTempFile),
}

impl Staging {
    /// A new, empty, private file on `directory`'s file system.
    pub(super) fn new_in(directory: &Path) -> std::io::Result<Self> {
        #[cfg(target_os = "linux")]
        if let Some(file) = unnamed_in(directory) {
            return Ok(Self::Unnamed(file));
        }
        Self::named_by(directory, |path| {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            options.open(path)
        })
    }

    /// The file `make` creates at the new name in `directory` it is given.
    pub(super) fn named_by(
        directory: &Path,
        make: impl FnMut(&Path) -> std::io::Result<File>,
    ) -> std::io::Result<Self> {
        let staging = Builder::new().prefix(PREFIX).make_in(directory, make)?;
        // Held until the file is closed: see `unwritten`.
        #[cfg(all(unix, not(target_os = "linux")))]
        let _ = staging.as_file().try_lock();
        Ok(Self::Named(staging))
    }

    pub(super) const fn as_file(&self) -> &File {
        match self {
            #[cfg(target_os = "linux")]
            Self::Unnamed(file) => file,
            Self::Named(file) => file.as_file(),
        }
    }

    pub(super) const fn as_file_mut(&mut self) -> &mut File {
        match self {
            #[cfg(target_os = "linux")]
            Self::Unnamed(file) => file,
            Self::Named(file) => file.as_file_mut(),
        }
    }

    /// Give the copy its name, `destination`, unless something has it
    /// ([`std::io::ErrorKind::AlreadyExists`]).
    pub(super) fn persist_noclobber(self, destination: &Path) -> std::io::Result<File> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Unnamed(file) => name(&file, destination).map(|()| file),
            Self::Named(file) => file
                .persist_noclobber(destination)
                .map_err(|error| error.error),
        }
    }
}

/// The path that names `file`, open in this process.
#[cfg(target_os = "linux")]
fn descriptor_path(file: &File) -> String {
    use std::os::fd::AsRawFd as _;
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

/// A file without a name on `directory`'s file system. `None` where that has none, or
/// without `/proc`, which [`name`] needs.
#[cfg(target_os = "linux")]
fn unnamed_in(directory: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_TMPFILE)
        .open(directory)
        .ok()?;
    std::fs::symlink_metadata(descriptor_path(&file)).ok()?;
    Some(file)
}

/// Give the unnamed `file` the name `destination`, which must be free.
#[cfg(target_os = "linux")]
fn name(file: &File, destination: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let source = std::ffi::CString::new(descriptor_path(file))?;
    let destination = std::ffi::CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and live through the call. Following the
    // link in `/proc` is what names the open file itself.
    let status = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Remove the unfinished copies in `owner_directory`, and in its images' directories, that
/// no process writes any more. One that might still be written stays.
pub(super) fn remove_abandoned(owner_directory: &Path) {
    remove_abandoned_in(owner_directory);
    for entry in std::fs::read_dir(owner_directory)
        .into_iter()
        .flatten()
        .flatten()
    {
        // Not through symbolic links: `file_type` does not follow them.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_abandoned_in(&entry.path());
        }
    }
}

fn remove_abandoned_in(directory: &Path) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(PREFIX)
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            // Kept on failure: the next process that retains an image tries again.
            let _ = remove_unwritten(&entry.path());
        }
    }
}

/// Remove `path` if no process has it open for writing. A copy's process has, from the
/// moment the file exists, also one of an earlier bmux.
///
/// The kernel says so by granting a write lease, which it refuses while the file is open
/// for writing anywhere (and on network file systems, where nothing is removed).
#[cfg(target_os = "linux")]
fn remove_unwritten(path: &Path) -> std::io::Result<()> {
    use std::os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _};
    /// `F_SETSIG`, which the `libc` crate lacks: the signal that asks for a lease back.
    const F_SETSIG: libc::c_int = 10;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    // A process that opens the file during the lease has this one signalled. The default
    // signal would end it; SIGURG is ignored unless handled.
    // SAFETY: the descriptor stays open for both calls, which take integers.
    let leased = unsafe {
        libc::fcntl(file.as_raw_fd(), F_SETSIG, libc::SIGURG) == 0
            && libc::fcntl(
                file.as_raw_fd(),
                libc::F_SETLEASE,
                libc::c_int::from(libc::F_WRLCK),
            ) == 0
    };
    if !leased {
        return Err(std::io::Error::last_os_error());
    }
    std::fs::remove_file(path)
}

/// Remove `path` if no process writes it: a copy's process holds a lock on it (see
/// [`Staging::named_by`]). An earlier bmux took none, and a new file has none for a moment,
/// so the file must also have been unchanged for a day.
#[cfg(all(unix, not(target_os = "linux")))]
fn remove_unwritten(path: &Path) -> std::io::Result<()> {
    remove_unlocked(path, std::time::Duration::from_hours(24))
}

/// Remove `path` if it is not locked and has been unchanged for `age`.
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
fn remove_unlocked(path: &Path, age: std::time::Duration) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    // The status-change time too: a clone has its source's modification time.
    let changed = std::time::UNIX_EPOCH
        + std::time::Duration::from_secs(u64::try_from(metadata.ctime()).unwrap_or(0));
    let changed = metadata.modified()?.max(changed);
    if changed.elapsed().is_ok_and(|elapsed| elapsed >= age) {
        file.try_lock()?;
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Remove `path` if no process has it open: only then can it be opened without sharing it.
/// A copy's process has it open from the moment the file exists.
#[cfg(windows)]
fn remove_unwritten(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    // Closing this handle removes the file.
    std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map(drop)
}

#[cfg(not(any(unix, windows)))]
fn remove_unwritten(_path: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Leftovers go, beside the images and in their directories; a copy being made, images
    /// and other files stay.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn copies_nobody_writes_are_removed_and_others_are_not() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let image = root.path().join("a".repeat(64));
        std::fs::create_dir(&image).unwrap();
        for file in [".tmpleft", "other"] {
            std::fs::write(root.path().join(file), b"half").unwrap();
        }
        for file in [".tmpleft", "bmux"] {
            std::fs::write(image.join(file), b"half").unwrap();
        }
        let writing = std::fs::File::create(root.path().join(".tmpwriting")).unwrap();

        remove_abandoned(root.path());
        assert_eq!(
            names(root.path()),
            [".tmpwriting", &"a".repeat(64), "other"]
        );
        assert_eq!(names(&image), ["bmux"]);

        drop(writing);
        remove_abandoned(root.path());
        assert_eq!(names(root.path()), [&"a".repeat(64), "other"]);
    }

    #[cfg(unix)]
    #[test]
    fn unlocked_copies_are_removed_once_old() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = root.path().join(".tmpleft");
        let writing = std::fs::File::create(&path).unwrap();
        writing.lock().unwrap();
        assert!(remove_unlocked(&path, std::time::Duration::ZERO).is_err());
        drop(writing);
        remove_unlocked(&path, std::time::Duration::from_hours(1)).unwrap();
        assert!(path.exists(), "it may be about to take its lock");
        remove_unlocked(&path, std::time::Duration::ZERO).unwrap();
        assert!(!path.exists());
    }

    /// A copy whose process is killed leaves nothing: it has no name until it is complete.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_has_no_name_until_it_is_complete() {
        use std::io::Write as _;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut staging = Staging::new_in(root.path()).unwrap();
        staging.as_file_mut().write_all(b"image").unwrap();
        assert!(matches!(staging, Staging::Unnamed(_)));
        assert_eq!(names(root.path()), [""; 0]);

        let destination = root.path().join("bmux");
        staging.persist_noclobber(&destination).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"image");

        let second = Staging::new_in(root.path()).unwrap();
        let error = second.persist_noclobber(&destination).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(names(root.path()), ["bmux"]);
        assert_eq!(std::fs::read(&destination).unwrap(), b"image");
    }

    /// Where files must have a name, publishing one still never replaces another.
    #[test]
    fn a_named_copy_is_published_or_removed() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let named = || Staging::named_by(root.path(), |path| File::create_new(path)).unwrap();
        let destination = root.path().join("bmux");
        named().persist_noclobber(&destination).unwrap();
        let error = named().persist_noclobber(&destination).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(names(root.path()), ["bmux"]);
    }
}
