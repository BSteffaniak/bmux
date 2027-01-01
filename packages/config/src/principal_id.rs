//! The identity a profile's programs present to its server, kept in
//! [`ConfigPaths::principal_id_file`].

use crate::ConfigPaths;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use switchy_error_derive::Error;
use switchy_uuid::Uuid;

/// Why a principal id could not be had.
#[derive(Debug, Error)]
pub enum PrincipalIdError {
    #[error("failed reading principal id file {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("failed writing principal id file {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },
    #[error("invalid principal id in {}: {value}", path.display())]
    Invalid { path: PathBuf, value: String },
}

/// The profile's principal id, made and kept on first use.
///
/// Programs that start at once agree on it, and neither a crash nor a full disk leaves a file
/// that later starts cannot use: the id is written whole before the file appears.
///
/// # Errors
///
/// * If the file cannot be read or written, or holds something else than an id
pub fn load_or_create(paths: &ConfigPaths) -> Result<Uuid, PrincipalIdError> {
    let path = paths.principal_id_file();
    if let Some(id) = load(&path)? {
        return Ok(id);
    }
    let id = Uuid::new_v4();
    match create(&path, id) {
        Ok(()) => Ok(id),
        // Another program was first: its id is the profile's.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if let Some(id) = load(&path)? {
                return Ok(id);
            }
            // An empty file, which an older version left when it was interrupted.
            replace(&path, id)
                .map(|()| id)
                .map_err(|source| PrincipalIdError::Write { path, source })
        }
        Err(source) => Err(PrincipalIdError::Write { path, source }),
    }
}

/// The id in `path`, if it holds anything.
fn load(path: &Path) -> Result<Option<Uuid>, PrincipalIdError> {
    let content = match switchy_fs::sync::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(PrincipalIdError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let value = content.trim();
    if value.is_empty() {
        return Ok(None);
    }
    Uuid::parse_str(value)
        .map(Some)
        .map_err(|_| PrincipalIdError::Invalid {
            path: path.to_path_buf(),
            value: value.to_string(),
        })
}

/// Put `id` in `path`, unless something is there.
fn create(path: &Path, id: Uuid) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_directories(parent)?;
    }
    staged(path, id, |staging| {
        switchy_fs::sync::rename_noreplace(staging, path)
    })
}

/// Put `id` in `path`, over what is there.
fn replace(path: &Path, id: Uuid) -> io::Result<()> {
    staged(path, id, |staging| switchy_fs::sync::rename(staging, path))
}

/// Write `id` to a file beside `path`, then `publish` it.
fn staged(path: &Path, id: Uuid, publish: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    // Named after the new id, so no two programs share one.
    let staging = path.with_extension(format!("{id}.tmp"));
    let written = switchy_fs::sync::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
        .and_then(|mut file| {
            file.write_all(id.to_string().as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| publish(&staging));
    if written.is_err() {
        let _ = switchy_fs::sync::remove_file(&staging);
    }
    written?;
    path.parent().map_or(Ok(()), sync_directory)
}

/// Create `directory` and what is missing above it, so that they outlast a power cut.
pub(crate) fn create_directories(directory: &Path) -> io::Result<()> {
    let missing: Vec<_> = directory
        .ancestors()
        .take_while(|directory| !switchy_fs::exists(directory))
        .collect();
    switchy_fs::sync::create_dir_all(directory)?;
    missing
        .iter()
        .rev()
        .filter_map(|directory| directory.parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .try_for_each(sync_directory)
}

/// Make changes to `directory`'s entries durable, where the system can.
pub(crate) fn sync_directory(directory: &Path) -> io::Result<()> {
    match switchy_fs::sync::sync_directory(directory) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::{Condvar, Mutex};

    fn paths(root: &Path) -> ConfigPaths {
        ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        )
    }

    fn with_contents(contents: &str) -> (switchy_fs::TempDir, ConfigPaths) {
        let root = switchy_fs::tempdir().unwrap();
        let paths = paths(root.path());
        let file = paths.principal_id_file();
        switchy_fs::sync::create_dir_all(file.parent().unwrap()).unwrap();
        switchy_fs::sync::write(file, contents).unwrap();
        (root, paths)
    }

    #[test]
    fn an_id_is_kept_and_leaves_nothing_else_behind() {
        let root = switchy_fs::tempdir().unwrap();
        let paths = paths(root.path());
        let id = load_or_create(&paths).unwrap();
        assert_eq!(load_or_create(&paths).unwrap(), id);
        let directory = paths.principal_id_file().parent().unwrap().to_path_buf();
        assert_eq!(
            switchy_fs::sync::read_dir_sorted(directory).unwrap().len(),
            1
        );
    }

    #[test]
    fn an_empty_file_is_replaced() {
        let (_root, paths) = with_contents("");
        let id = load_or_create(&paths).unwrap();
        assert_eq!(load_or_create(&paths).unwrap(), id);
    }

    #[test]
    fn something_else_is_refused_and_kept() {
        let (_root, paths) = with_contents("not-a-uuid");
        let error = load_or_create(&paths).unwrap_err();
        assert!(error.to_string().contains("invalid principal id"));
        let kept = switchy_fs::sync::read_to_string(paths.principal_id_file()).unwrap();
        assert_eq!(kept, "not-a-uuid");
    }

    #[test]
    fn programs_that_start_at_once_agree() {
        let root = switchy_fs::tempdir().unwrap();
        let paths = paths(root.path());
        let (started, all) = (Mutex::new(0), Condvar::new());
        let ids: std::collections::BTreeSet<_> = switchy_thread::thread::scope(|scope| {
            let programs: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        *started.lock().unwrap() += 1;
                        all.notify_all();
                        drop(
                            all.wait_while(started.lock().unwrap(), |count| *count < 8)
                                .unwrap(),
                        );
                        load_or_create(&paths).unwrap()
                    })
                })
                .collect();
            programs.into_iter().map(|p| p.join().unwrap()).collect()
        });
        assert_eq!(ids.len(), 1);
    }
}
