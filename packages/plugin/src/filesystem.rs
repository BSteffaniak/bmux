//! Filesystem publication primitives. Callers own transaction locking and format validation.
use std::io::{self, Write as _};
use std::path::Path;

/// Publish a complete, flushed file without replacing existing state.
///
/// # Errors
/// Returns filesystem errors, including an existing destination.
pub fn publish_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    let mut stage = switchy_fs::standard::temp_dir::NamedTempFile::new_in(parent)?;
    stage.write_all(bytes)?;
    stage.as_file().sync_all()?;
    #[cfg(windows)]
    {
        // Close the staging handle before moving it on Windows.
        let stage = stage.into_temp_path();
        rename_new(&stage, path)
    }
    #[cfg(not(windows))]
    {
        stage.persist_noclobber(path).map_err(|error| error.error)?;
        sync_parent(path)
    }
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
    stage: switchy_fs::standard::temp_dir::NamedTempFile,
    path: std::path::PathBuf,
}

/// Write and flush `bytes` for `path` without publishing them.
///
/// # Errors
/// Returns staging and flush errors.
pub fn stage(path: &Path, bytes: &[u8]) -> io::Result<Staged> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    let mut stage = switchy_fs::standard::temp_dir::NamedTempFile::new_in(parent)?;
    stage.write_all(bytes)?;
    stage.as_file().sync_all()?;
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
        #[cfg(windows)]
        {
            use windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
            let stage = self.stage.into_temp_path();
            windows_move(&stage, &self.path, MOVEFILE_REPLACE_EXISTING)
        }
        #[cfg(not(windows))]
        {
            self.stage
                .persist(&self.path)
                .map_err(|error| error.error)?;
            Ok(())
        }
    }
}

#[cfg(windows)]
fn windows_move(source: &Path, destination: &Path, flags: u32) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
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

/// Rename canonical state without replacement, durably publishing the name.
///
/// Callers must serialize directory mutations on Unix (the existence check and
/// rename are separate operations). Both paths must be on the same filesystem.
///
/// # Errors
/// Returns filesystem errors; a failure after rename requires retry/recovery.
pub fn rename_new(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_move(source, destination, 0)
    }
    #[cfg(not(windows))]
    {
        if destination.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination exists",
            ));
        }
        std::fs::rename(source, destination)?;
        sync_parent(destination)?;
        if source.parent() != destination.parent() {
            sync_parent(source)?;
        }
        Ok(())
    }
}

/// Make a published name durable. Windows moves are written through already.
///
/// # Errors
/// Returns errors opening or flushing the parent directory.
pub fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    #[cfg(windows)]
    let _ = parent;
    #[cfg(not(windows))]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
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
