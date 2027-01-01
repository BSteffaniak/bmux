//! Changing a configuration file as a whole.
use crate::principal_id::{create_directories, sync_directory};
use std::fs::File;
use std::io::{self, Seek as _, Write as _};
use std::path::{Path, PathBuf};

/// How often to start again when another program changes the file meanwhile.
const ATTEMPTS: usize = 5;

/// Replace what the file at `path` holds with what `change` makes of it.
///
/// A file that is not there reads as an empty one, and is created with its directories. When
/// `change` fails or changes nothing, nothing is written.
///
/// A crash leaves the old or the new contents, never a part. No other call changes the file
/// between reading and writing; should a program that knows nothing of this do so, `change`
/// is called again with what that one wrote. The file keeps its owner, permissions, access
/// lists and attributes, and stays the target of its symbolic links.
///
/// A file with several hard links, or one that is a mount point, cannot be replaced: it is
/// written in place, with the new contents in a file beside it until that is done.
///
/// # Errors
/// Returns what `change` returns, or an error if the file cannot be read or written, is
/// read-only, or would not keep its owner; the file is unchanged then.
pub fn update_file<E: From<io::Error>>(
    path: &Path,
    mut change: impl FnMut(&str) -> Result<String, E>,
) -> Result<(), E> {
    let file = link_target(path).map_err(|error| explain(path, path, "read", &error))?;
    let directory = file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_directories(directory).map_err(|error| explain(path, &file, "written", &error))?;
    let _lock = lock(directory);
    let read = || read(&file).map_err(|error| explain(path, &file, "read", &error));
    let mut source = read()?;
    for _ in 0..ATTEMPTS {
        let contents = change(&source)?;
        if contents == source {
            return Ok(());
        }
        let replaced = replace(&file, directory, &source, &contents)
            .map_err(|error| explain(path, &file, "written", &error))?;
        if replaced {
            return Ok(());
        }
        source = read()?;
    }
    let busy = io::Error::other("another program keeps changing it");
    Err(explain(path, &file, "written", &busy).into())
}

/// `error` with what could not be done to which file, and why that file.
fn explain(path: &Path, file: &Path, done: &str, error: &io::Error) -> io::Error {
    use std::fmt::Write as _;
    // Links to directories count as well; Windows spells such a path in a way of its own.
    let real = std::fs::canonicalize(file)
        .ok()
        .filter(|_| cfg!(unix))
        .unwrap_or_else(|| file.to_owned());
    let mut message = format!("{} cannot be {done}: {error}", real.display());
    if real != path {
        let _ = write!(message, " ({} leads there)", path.display());
    }
    if real.starts_with("/nix/store") {
        message.push_str("; Nix manages this file, so change the Nix configuration it is from");
    }
    io::Error::new(error.kind(), message)
}

/// Keep other calls from changing files in `directory` until the result is dropped.
///
/// Without a lock where the file system has none: a change by another program is still seen
/// just before writing.
fn lock(directory: &Path) -> Option<File> {
    // The directory itself, since the file is replaced and nothing else should be left there.
    #[cfg(unix)]
    let lock = File::open(directory).ok()?;
    #[cfg(not(unix))]
    let lock = {
        use std::hash::{DefaultHasher, Hash as _, Hasher as _};
        let mut hasher = DefaultHasher::new();
        std::fs::canonicalize(directory).ok()?.hash(&mut hasher);
        let name = format!("bmux-config-{:016x}.lock", hasher.finish());
        File::create(std::env::temp_dir().join(name)).ok()?
    };
    lock.lock().ok()?;
    Some(lock)
}

/// The contents of `file`, or nothing if it is not there.
fn read(file: &Path) -> io::Result<String> {
    match std::fs::read_to_string(file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

/// Write `contents` to `file` if it still holds `source`; whether it did.
fn replace(file: &Path, directory: &Path, source: &str, contents: &str) -> io::Result<bool> {
    let old = open_existing(file)?;
    // Named after a new id, so no two programs share one.
    let staging = file.with_extension(format!("{}.tmp", switchy_uuid::Uuid::new_v4()));
    let put = || -> io::Result<bool> {
        stage(&staging, old.as_ref(), contents)?;
        if read(file)? != source {
            return Ok(false);
        }
        match &old {
            Some(old) if hard_links(old)? > 1 => write_in_place(old, contents, &staging)?,
            old => match (std::fs::rename(&staging, file), old) {
                (Err(error), Some(old)) if error.kind() == io::ErrorKind::ResourceBusy => {
                    write_in_place(old, contents, &staging)?;
                }
                (result, _) => result?,
            },
        }
        Ok(true)
    };
    let written = put();
    // What could not be written completely in place is only whole there.
    let error = written.as_ref().err().and_then(io::Error::get_ref);
    if error
        .and_then(|error| error.downcast_ref::<Unfinished>())
        .is_none()
    {
        let _ = std::fs::remove_file(&staging);
    }
    if written? {
        sync_directory(directory)?;
        return Ok(true);
    }
    Ok(false)
}

/// The file at `file`, if there is one, opened for writing: renaming another over it would
/// not ask whether it may be written.
fn open_existing(file: &Path) -> io::Result<Option<File>> {
    let metadata = match std::fs::metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::other("it is not a file"));
    }
    // Also for an administrator, whom the system lets write such a file.
    if metadata.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "it is read-only",
        ));
    }
    File::options().read(true).write(true).open(file).map(Some)
}

/// Write `contents` to a new file at `staging` that is to take the place of `old`.
fn stage(staging: &Path, old: Option<&File>, contents: &str) -> io::Result<()> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if old.is_some() {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    let mut new = options.open(staging).map_err(|error| {
        let directory = staging.parent().unwrap_or_else(|| Path::new("."));
        let message = format!("no file can be made in {}: {error}", directory.display());
        io::Error::new(error.kind(), message)
    })?;
    // Before the contents, which may be private.
    if let Some(old) = old {
        keep_metadata(old, &new)?;
    }
    new.write_all(contents.as_bytes())?;
    new.sync_all()
}

/// Writing in place failed part way; the new contents are in the file named.
#[derive(Debug)]
struct Unfinished {
    staging: PathBuf,
    error: io::Error,
}

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { staging, error } = self;
        write!(f, "{error}; {} has what it should hold", staging.display())
    }
}

impl std::error::Error for Unfinished {}

fn write_in_place(file: &File, contents: &str, staging: &Path) -> io::Result<()> {
    let written = write_all_but_the_start(file, contents).and_then(|()| {
        let start = &contents.as_bytes()[..contents.len().min(1)];
        write_start(file, start)
    });
    written.map_err(|error| {
        let staging = staging.to_owned();
        io::Error::other(Unfinished { staging, error })
    })
}

/// Write `contents` with a null byte in place of the first. TOML has no such byte, so whoever
/// reads the file before it is whole, or after a crash, finds it invalid: a part of a
/// configuration can be valid and mean something else.
fn write_all_but_the_start(mut file: &File, contents: &str) -> io::Result<()> {
    if !contents.is_empty() {
        write_start(file, b"\0")?;
        file.write_all(&contents.as_bytes()[1..])?;
    }
    file.set_len(contents.len() as u64)?;
    file.sync_all()
}

fn write_start(mut file: &File, start: &[u8]) -> io::Result<()> {
    file.seek(io::SeekFrom::Start(0))?;
    file.write_all(start)?;
    file.sync_all()
}

#[cfg(unix)]
fn hard_links(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(file.metadata()?.nlink())
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "it can fail on Unix")]
const fn hard_links(_file: &File) -> io::Result<u64> {
    // The standard library does not say.
    Ok(1)
}

/// Give `new` the owner, permissions, access lists and attributes of `old`.
fn keep_metadata(old: &File, new: &File) -> io::Result<()> {
    let metadata = old.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, fchown};
        let (now, owner) = (new.metadata()?, (metadata.uid(), metadata.gid()));
        if (now.uid(), now.gid()) != owner {
            fchown(new, Some(owner.0), Some(owner.1)).map_err(|error| {
                let (user, group) = owner;
                let message =
                    format!("it would no longer belong to user {user} and group {group}: {error}");
                io::Error::new(error.kind(), message)
            })?;
        }
    }
    new.set_permissions(metadata.permissions())?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    attributes::copy(old, new)?;
    Ok(())
}

/// Access lists and extended attributes. An access list is part of who may read the file, so
/// failing to keep it is an error; other attributes may be ones only the system can set.
#[cfg(target_os = "linux")]
mod attributes {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd as _;

    const ACCESS_LIST: &CStr = c"system.posix_acl_access";

    pub fn copy(old: &File, new: &File) -> io::Result<()> {
        let names = names(old)?;
        // One the directory gives to new files.
        if !names.iter().any(|name| name.as_c_str() == ACCESS_LIST)
            && self::names(new)?
                .iter()
                .any(|name| name.as_c_str() == ACCESS_LIST)
        {
            // SAFETY: the descriptor is open and the name ends with a null byte.
            check(unsafe { libc::fremovexattr(new.as_raw_fd(), ACCESS_LIST.as_ptr()) } as isize)?;
        }
        for name in names {
            let copied = value(old, &name).and_then(|value| set(new, &name, &value));
            if name.as_c_str() == ACCESS_LIST {
                copied?;
            }
        }
        Ok(())
    }

    fn names(file: &File) -> io::Result<Vec<CString>> {
        // SAFETY: the buffer is valid for the length given with it.
        let list = sized(|buffer| unsafe {
            libc::flistxattr(file.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
        });
        match list {
            Ok(list) => Ok(list
                .split_inclusive(|byte| *byte == 0)
                .filter_map(|name| CStr::from_bytes_with_nul(name).ok())
                .map(CStr::to_owned)
                .collect()),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    pub(super) fn value(file: &File, name: &CStr) -> io::Result<Vec<u8>> {
        // SAFETY: the buffer is valid for the length given with it, and the name ends with a
        // null byte.
        sized(|buffer| unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        })
    }

    fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
        // SAFETY: the value is valid for the length given with it, and the name ends with a
        // null byte.
        let result = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        check(result as isize).map(|_| ())
    }

    /// What `read` puts into a buffer of the size it says it needs for an empty one.
    fn sized(read: impl Fn(&mut [u8]) -> isize) -> io::Result<Vec<u8>> {
        loop {
            let mut buffer = vec![0; check(read(&mut []))?];
            if buffer.is_empty() {
                return Ok(buffer);
            }
            match check(read(&mut buffer)) {
                Ok(length) => {
                    buffer.truncate(length);
                    return Ok(buffer);
                }
                // It grew meanwhile.
                Err(error) if error.raw_os_error() == Some(libc::ERANGE) => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn check(result: isize) -> io::Result<usize> {
        usize::try_from(result).map_err(|_| io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
mod attributes {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd as _;

    /// Copy access lists and extended attributes.
    pub fn copy(old: &File, new: &File) -> io::Result<()> {
        let what = libc::COPYFILE_ACL | libc::COPYFILE_XATTR;
        // SAFETY: both descriptors are open, and no state is asked for.
        let result = unsafe {
            libc::fcopyfile(old.as_raw_fd(), new.as_raw_fd(), std::ptr::null_mut(), what)
        };
        if result == 0 {
            return Ok(());
        }
        match io::Error::last_os_error() {
            error if error.kind() == io::ErrorKind::Unsupported => Ok(()),
            error => Err(error),
        }
    }
}

/// Where `path` leads, also when nothing is there yet.
fn link_target(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&path) {
            Ok(target) => path = path.parent().unwrap_or_else(|| Path::new("")).join(target),
            // Not a link, or nothing there.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(path);
            }
            // Windows' ERROR_NOT_A_REPARSE_POINT has no kind of its own.
            Err(_) if !path.is_symlink() => return Ok(path),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

// These replace, lock and link real files; the files of a simulator build are in memory.
#[cfg(all(test, not(feature = "simulator")))]
mod tests {
    use super::*;

    fn put(path: &Path, contents: &str) -> io::Result<()> {
        update_file(path, |_| Ok(contents.to_owned()))
    }

    fn entries(directory: &Path) -> usize {
        std::fs::read_dir(directory).unwrap().count()
    }

    #[test]
    fn a_file_is_replaced_and_nothing_else_is_left() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("new/dir/bmux.toml");
        put(&path, "a").unwrap();
        put(&path, "b").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b");
        assert_eq!(entries(path.parent().unwrap()), 1);
    }

    #[test]
    fn a_file_partly_written_in_place_is_not_valid() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        let new = "[general]\nserver_timeout = 7\n[behavior]\n";
        std::fs::write(&path, format!("{new}kitty_keyboard = true\n")).unwrap();
        let file = open_existing(&path).unwrap().unwrap();
        write_all_but_the_start(&file, new).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let check = crate::check_config_text(&path, &text, None);
        assert_eq!(check.problems[0].kind, crate::ConfigProblemKind::Syntax);
        for contents in [new, "", "é = 1", "x"] {
            write_in_place(&file, contents, Path::new("unused")).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[test]
    fn a_change_that_fails_or_changes_nothing_writes_nothing() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        put(&path, "").unwrap();
        assert!(update_file(&path, |_| Err::<String, _>(io::Error::other("no"))).is_err());
        assert_eq!(entries(root.path()), 0);
    }

    #[test]
    fn writers_at_once_all_get_their_change_in() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for id in 0..8 {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    start.wait();
                    for round in 0..10 {
                        update_file::<io::Error>(path, |old| Ok(format!("{old}{id}.{round}\n")))
                            .unwrap();
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: std::collections::BTreeSet<_> = text.lines().collect();
        assert_eq!((lines.len(), text.lines().count()), (80, 80));
        assert_eq!(entries(root.path()), 1);
    }

    #[test]
    fn a_change_by_a_program_without_the_lock_is_kept() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        let mut calls = 0;
        update_file::<io::Error>(&path, |old| {
            calls += 1;
            if calls == 1 {
                std::fs::write(&path, "editor\n")?;
            }
            Ok(format!("{old}mine\n"))
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "editor\nmine\n");

        // One that never stops is not waited for.
        let error = update_file::<io::Error>(&path, |old| {
            std::fs::write(&path, format!("{old}more\n"))?;
            Ok(String::new())
        })
        .unwrap_err();
        assert!(error.to_string().contains("keeps changing"), "{error}");
        assert_eq!(entries(root.path()), 1);
    }

    #[test]
    fn a_failed_write_keeps_the_file() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        std::fs::create_dir(&path).unwrap();
        assert!(put(&path, "a").is_err());
        assert!(path.is_dir());
        assert_eq!(entries(root.path()), 1);
    }

    #[test]
    fn a_read_only_file_is_not_replaced() {
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        std::fs::write(&path, "a").unwrap();
        let writable = std::fs::metadata(&path).unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&path, read_only).unwrap();
        let error = put(&path, "b").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("it is read-only"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a");
        assert_eq!(entries(root.path()), 1);
        std::fs::set_permissions(&path, writable).unwrap();
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

        fn set_mode(path: &Path, mode: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        #[test]
        fn links_and_permissions_stay() {
            let root = switchy_fs::tempdir().unwrap();
            let real = root.path().join("dotfiles.toml");
            let link = root.path().join("bmux.toml");
            symlink("dotfiles.toml", &link).unwrap();
            put(&link, "a").unwrap();
            set_mode(&real, 0o600);
            put(&link, "b").unwrap();
            assert!(link.is_symlink());
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "b");
            assert_eq!(std::fs::metadata(&real).unwrap().mode() & 0o777, 0o600);
        }

        #[test]
        fn an_error_names_the_file_a_link_leads_to() {
            let root = switchy_fs::tempdir().unwrap();
            let store = root.path().join("store");
            let real = store.join("hash-bmux.toml");
            let link = root.path().join("bmux.toml");
            std::fs::create_dir(&store).unwrap();
            std::fs::write(&real, "a").unwrap();
            symlink(&real, &link).unwrap();
            set_mode(&real, 0o444);
            let read_only = put(&link, "b").unwrap_err().to_string();
            // Nobody but an administrator gets this far.
            set_mode(&real, 0o644);
            set_mode(&store, 0o555);
            let no_room = put(&link, "b").map_err(|error| error.to_string());
            set_mode(&store, 0o755);
            for error in [Err(read_only), no_room]
                .into_iter()
                .filter_map(Result::err)
            {
                for part in [
                    "/store/hash-bmux.toml cannot be written",
                    "/bmux.toml leads there",
                ] {
                    assert!(error.contains(part), "{error}");
                }
            }
            assert!(link.is_symlink());
        }

        #[test]
        fn hard_links_stay_together() {
            let root = switchy_fs::tempdir().unwrap();
            let path = root.path().join("bmux.toml");
            let other = root.path().join("other.toml");
            std::fs::write(&path, "a long text").unwrap();
            std::fs::hard_link(&path, &other).unwrap();
            put(&path, "short").unwrap();
            assert_eq!(std::fs::read_to_string(&other).unwrap(), "short");
            assert_eq!(std::fs::metadata(&path).unwrap().nlink(), 2);
            assert_eq!(entries(root.path()), 2);
        }

        #[test]
        fn the_group_stays() {
            let root = switchy_fs::tempdir().unwrap();
            let path = root.path().join("bmux.toml");
            std::fs::write(&path, "a").unwrap();
            let own = std::fs::metadata(&path).unwrap().gid();
            let mut groups = [0; 64];
            // SAFETY: the buffer holds as many groups as said.
            let count = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
            let groups = &groups[..usize::try_from(count).unwrap_or(0)];
            // Without a second group there is nothing to lose.
            let Some(group) = groups.iter().copied().find(|group| *group != own) else {
                return;
            };
            std::os::unix::fs::chown(&path, None, Some(group)).unwrap();
            put(&path, "b").unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().gid(), group);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn access_lists_and_attributes_stay() {
        use std::os::fd::AsRawFd as _;
        let root = switchy_fs::tempdir().unwrap();
        let path = root.path().join("bmux.toml");
        std::fs::write(&path, "a").unwrap();
        // user::rw-, user:65534:r--, group::---, mask::r--, other::---
        let access: Vec<u8> = [(1, 6, u32::MAX), (2, 4, 65534), (4, 0, u32::MAX)]
            .into_iter()
            .chain([(0x10, 4, u32::MAX), (0x20, 0, u32::MAX)])
            .fold(2_u32.to_le_bytes().to_vec(), |mut list, entry| {
                let (tag, permissions, id): (u16, u16, u32) = entry;
                list.extend(tag.to_le_bytes());
                list.extend(permissions.to_le_bytes());
                list.extend(id.to_le_bytes());
                list
            });
        let attributes = [
            (c"system.posix_acl_access", access.as_slice()),
            (c"user.note", b"kept".as_slice()),
        ];
        let file = File::open(&path).unwrap();
        let kept: Vec<_> = attributes
            .into_iter()
            .filter(|(name, value)| {
                // SAFETY: the name ends with a null byte, the value has the length given.
                let set = unsafe {
                    libc::fsetxattr(
                        file.as_raw_fd(),
                        name.as_ptr(),
                        value.as_ptr().cast(),
                        value.len(),
                        0,
                    )
                };
                // Not every file system has them.
                set == 0
            })
            .collect();
        put(&path, "b").unwrap();
        let new = File::open(&path).unwrap();
        assert_ne!(
            std::os::unix::fs::MetadataExt::ino(&file.metadata().unwrap()),
            std::os::unix::fs::MetadataExt::ino(&new.metadata().unwrap())
        );
        for (name, value) in kept {
            assert_eq!(attributes::value(&new, name).unwrap(), value, "{name:?}");
        }
    }
}
