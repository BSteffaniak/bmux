//! Filesystem publication primitives. Callers own transaction locking and format validation.
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use switchy_fs::sync::{self, OpenOptions};

/// Publish a complete, flushed file without replacing existing state.
///
/// # Errors
/// Returns filesystem errors, including an existing destination.
pub fn publish_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let staged = stage(path, bytes)?;
    names::publish_new(&staged.stage.0, path)?;
    sync_parent(path)
}

/// Make the entries of `directory` durable: what was created, renamed or removed in it. Nothing
/// to do on Windows, whose moves here are written through.
///
/// # Errors
/// Returns errors opening or flushing the directory.
// Could be const on Windows alone, where there is nothing to do.
#[cfg_attr(windows, allow(clippy::missing_const_for_fn))]
pub fn sync_directory(directory: &Path) -> io::Result<()> {
    names::sync_directory(directory)
}

/// Create directory `path` and any missing parents, and make all of them durable: a directory
/// lost to a power cut takes along every file published in it.
///
/// One that exists is no exception: whoever made it, another program perhaps, may not have
/// flushed it. This flushes up to every ancestor, so call it once for a directory, not for
/// each file.
///
/// # Errors
/// Returns errors creating a directory, or flushing `path`'s parent or one created here.
pub fn create_dir_all_durable(path: &Path) -> io::Result<()> {
    let existing = path
        .ancestors()
        .find(|directory| directory.as_os_str().is_empty() || switchy_fs::exists(directory))
        .map(Path::to_owned);
    sync::create_dir_all(path)?;
    let parents = path
        .ancestors()
        .filter_map(Path::parent)
        .map(|parent| {
            if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            }
        })
        .collect::<Vec<_>>();
    let mut ours = true;
    for (depth, (directory, flushed)) in path.ancestors().zip(flush_all(&parents)).enumerate() {
        ours &= existing.as_deref() != Some(directory);
        if let Err(error) = flushed {
            // A directory this user may not open, or on a file system that does not flush
            // directories, is the system's own and older than `path`.
            if ours || depth == 0 {
                return Err(error);
            }
            break;
        }
    }
    Ok(())
}

/// Flush each of `directories`, whose order does not matter, side by side: a disk that is
/// asked for several flushes at once answers them together, where one after the other each
/// waits for the disk again. Returns once all are done, with each one's result.
fn flush_all(directories: &[&Path]) -> Vec<io::Result<()>> {
    enum Flush {
        Begun(switchy_thread::thread::JoinHandle<io::Result<()>>),
        Done(io::Result<()>),
    }
    // Every one is begun before the first is waited for.
    let mut flushes = Vec::with_capacity(directories.len());
    for (index, directory) in directories.iter().enumerate() {
        // The last one here; and here too what no thread could be started for, or where
        // there is nothing to wait for.
        let begun = (names::FLUSHES_DIRECTORIES && index + 1 < directories.len())
            .then(|| directory.to_path_buf())
            .and_then(|owned| {
                switchy_thread::thread::Builder::new()
                    .name("bmux-flush".into())
                    .spawn(move || names::sync_directory(&owned))
                    .ok()
            });
        flushes.push(begun.map_or_else(
            || Flush::Done(names::sync_directory(directory)),
            Flush::Begun,
        ));
    }
    flushes
        .into_iter()
        .map(|flush| match flush {
            Flush::Begun(thread) => thread
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("flushing a directory panicked"))),
            Flush::Done(result) => result,
        })
        .collect()
}

/// Atomically replace a value after flushing its complete contents.
///
/// # Errors
/// Returns staging, flush, or publication errors without accepting partial state.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    stage(path, bytes)?.replace()?;
    sync_parent(path)
}

/// Complete, flushed contents next to the file they will replace. Dropping it
/// removes them.
///
/// Staging does the slow part of [`replace`], so a caller that serializes
/// writers can hold its lock for [`Staged::replace`] alone.
pub struct Staged {
    stage: StagingFile,
    path: PathBuf,
}

/// A staging file, removed when dropped (one that was published has another name by then).
struct StagingFile(PathBuf);

impl Drop for StagingFile {
    fn drop(&mut self) {
        let _ = sync::remove_file(&self.0);
    }
}

/// Write and flush `bytes` for `path` without publishing them.
///
/// # Errors
/// Returns staging and flush errors.
pub fn stage(path: &Path, bytes: &[u8]) -> io::Result<Staged> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    // Unique to this write: concurrent writers, in other processes too, never share one.
    let name = parent.join(format!(".tmp-{}", switchy_uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&name)?;
    let stage = StagingFile(name);
    file.write_all(bytes)?;
    file.sync_all()?;
    // Closed before it is moved, which Windows needs.
    drop(file);
    Ok(Staged {
        stage,
        path: path.to_owned(),
    })
}

impl Staged {
    /// Atomically replace the file. Call [`sync_parent`] to make the new name durable.
    ///
    /// # Errors
    /// Returns publication errors; the previous file is kept.
    pub fn replace(self) -> io::Result<()> {
        names::replace(&self.stage.0, &self.path)
    }
}

/// Rename canonical state without replacement, durably publishing the name.
///
/// Callers must serialize directory mutations on Unix (the existence check and
/// rename are separate operations). Both paths must be on the same filesystem.
///
/// # Errors
/// Returns filesystem errors; a failure after rename requires retry/recovery.
pub fn rename_new(source: &Path, destination: &Path) -> io::Result<()> {
    names::move_new(source, destination)?;
    sync_parent(destination)?;
    if source.parent() != destination.parent() {
        sync_parent(source)?;
    }
    Ok(())
}

/// Make a published name durable. Windows moves are written through already.
///
/// # Errors
/// Returns errors opening or flushing the parent directory.
pub fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    names::sync_directory(parent)
}

/// How this system gives a file another name.
#[cfg(any(not(windows), feature = "simulator"))]
mod names {
    use std::io;
    use std::path::Path;

    use switchy_fs::sync;

    pub(super) const FLUSHES_DIRECTORIES: bool = true;

    pub(super) fn publish_new(stage: &Path, path: &Path) -> io::Result<()> {
        sync::rename_noreplace(stage, path)
    }

    pub(super) fn replace(stage: &Path, path: &Path) -> io::Result<()> {
        sync::rename(stage, path)
    }

    pub(super) fn move_new(source: &Path, destination: &Path) -> io::Result<()> {
        match sync::symlink_metadata(destination) {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination exists",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                sync::rename(source, destination)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn sync_directory(directory: &Path) -> io::Result<()> {
        sync::sync_directory(directory)
    }
}

/// How this system gives a file another name: moves that are written through.
#[cfg(all(windows, not(feature = "simulator")))]
mod names {
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    pub(super) const FLUSHES_DIRECTORIES: bool = false;

    pub(super) fn publish_new(stage: &Path, path: &Path) -> io::Result<()> {
        move_file(stage, path, 0)
    }

    pub(super) fn replace(stage: &Path, path: &Path) -> io::Result<()> {
        move_file(stage, path, MOVEFILE_REPLACE_EXISTING)
    }

    pub(super) fn move_new(source: &Path, destination: &Path) -> io::Result<()> {
        move_file(source, destination, 0)
    }

    #[allow(clippy::unnecessary_wraps)] // As the other systems' is.
    pub(super) const fn sync_directory(_directory: &Path) -> io::Result<()> {
        Ok(())
    }

    fn move_file(source: &Path, destination: &Path, flags: u32) -> io::Result<()> {
        fn wide(path: &Path) -> io::Result<Vec<u16>> {
            let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
            if value.contains(&0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains NUL",
                ));
            }
            value.push(0);
            Ok(value)
        }
        let source = wide(source)?;
        let destination = wide(destination)?;
        // No COPY_ALLOWED: publication must be a same-filesystem move.
        // SAFETY: the NUL-terminated buffers remain live throughout the call.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                flags | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_is_complete_and_never_replaces_state() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = root.path().join("state");
        publish_new(&path, b"original").unwrap();
        assert!(publish_new(&path, b"replacement").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn replacement_publishes_complete_values_and_cleans_failed_stages() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = root.path().join("state");
        replace(&path, b"original").unwrap();
        replace(&path, b"replacement").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        let directory = root.path().join("directory");
        std::fs::create_dir(&directory).unwrap();
        assert!(replace(&directory, b"invalid").is_err());
        assert!(directory.is_dir());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn staged_contents_are_invisible_until_published_and_dropped_when_not() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = root.path().join("state");
        replace(&path, b"original").unwrap();
        drop(stage(&path, b"abandoned").unwrap());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        let staged = stage(&path, b"replacement").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        staged.replace().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn durable_directories_are_made_with_their_parents_and_may_exist() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = root.path().join("a").join("b");
        create_dir_all_durable(&path).unwrap();
        create_dir_all_durable(&path).unwrap();
        assert!(path.is_dir());
        publish_new(&path.join("state"), b"x").unwrap();
        assert!(create_dir_all_durable(&path.join("state")).is_err());
    }

    #[test]
    fn directory_moves_preserve_state_and_reject_conflicts() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let old = root.path().join("old");
        let new = root.path().join("new");
        std::fs::create_dir(&old).unwrap();
        publish_new(&old.join("state"), b"original").unwrap();
        rename_new(&old, &new).unwrap();
        assert_eq!(std::fs::read(new.join("state")).unwrap(), b"original");
        std::fs::create_dir(&old).unwrap();
        assert!(rename_new(&old, &new).is_err());
        assert!(old.exists());
    }
}
