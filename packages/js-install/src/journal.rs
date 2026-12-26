//! What the person's cache says of the installs in a project: whether one is running, and the mark
//! of one that broke off. A project can bring directories and files with the names that an install
//! uses, but it cannot know the mark.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher as _, RandomState};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use crate::error::{Result, io, wrong};
use crate::store::hex;

/// The file of a project, locked: it keeps other installs out until it is dropped, or the process
/// ends.
pub struct Journal {
    file: File,
    path: PathBuf,
}

impl Journal {
    /// # Errors
    ///
    /// * Another install is running in `project`, or the file cannot be made.
    pub fn open(cache: &Path, project: &Path) -> Result<Self> {
        let directory = cache.join("locks");
        fs::create_dir_all(&directory).map_err(io("create", &directory))?;
        let digest = Sha256::digest(project.as_os_str().as_encoded_bytes());
        let path = directory.join(hex(&digest[..16]));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(io("open", &path))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file, path }),
            Err(TryLockError::WouldBlock) => wrong(format!(
                "Another install is running in {}, or a script that one started",
                project.display()
            )),
            Err(TryLockError::Error(error)) => Err(io("lock", &path)(error)),
        }
    }

    /// The mark of the last install if it broke off, else nothing.
    ///
    /// # Errors
    ///
    /// * The file cannot be read.
    pub fn mark(&mut self) -> Result<String> {
        let mut read = || {
            let mut mark = String::new();
            self.file.rewind()?;
            (&self.file).take(1024).read_to_string(&mut mark)?;
            Ok(mark)
        };
        read().map_err(io("read", &self.path))
    }

    /// Notes that an install begins; returns its mark.
    ///
    /// # Errors
    ///
    /// * The file cannot be written.
    pub fn begin(&mut self) -> Result<String> {
        // Each has keys that the system chose at random.
        let part = || RandomState::new().hash_one(std::process::id());
        let mark = format!("{:016x}{:016x}", part(), part());
        self.write(&mark)?;
        Ok(mark)
    }

    /// Notes that nothing of an install is left to repair.
    ///
    /// # Errors
    ///
    /// * The file cannot be written.
    pub fn end(&mut self) -> Result<()> {
        self.write("")
    }

    /// For the scripts of the install, which hold its lock as well.
    pub const fn file(&self) -> &File {
        &self.file
    }

    fn write(&mut self, mark: &str) -> Result<()> {
        let mut write = || {
            self.file.set_len(0)?;
            self.file.rewind()?;
            self.file.write_all(mark.as_bytes())?;
            self.file.sync_all()
        };
        let written: io::Result<()> = write();
        written.map_err(io("write", &self.path))
    }
}

impl Drop for Journal {
    /// Also for a program that a script left running, which has the file open as well.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::Journal;
    use crate::testing::Directory;

    #[test]
    fn a_mark_stays_until_the_install_ends() {
        let directory = Directory::new();
        let (cache, project) = (directory.path("cache"), directory.path("p"));
        let mut journal = Journal::open(&cache, &project).unwrap();
        assert_eq!(journal.mark(), Ok(String::new()));
        let mark = journal.begin().unwrap();
        assert_eq!(mark.len(), 32);
        assert!(Journal::open(&cache, &project).is_err());
        assert!(Journal::open(&cache, &directory.path("q")).is_ok());
        drop(journal);
        let mut journal = Journal::open(&cache, &project).unwrap();
        assert_eq!(journal.mark(), Ok(mark.clone()));
        assert_ne!(journal.begin().unwrap(), mark);
        journal.end().unwrap();
        assert_eq!(journal.mark(), Ok(String::new()));
    }
}
