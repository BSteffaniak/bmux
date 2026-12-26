//! The trust store's database file: redb's own file backend over `switchy_fs`, so a
//! simulation's disk (and its crashes) holds it, opened once and never through a link.
use redb::{DatabaseError, StorageBackend};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use switchy_fs::sync::{File, OpenOptions};
use switchy_thread::sync::{Mutex, MutexGuard, PoisonError};

/// The open file, whose lock keeps every other process (and store) out.
#[derive(Debug)]
pub struct TrustFile(Mutex<File>);

impl TrustFile {
    /// Open the existing file at `path` and lock it.
    ///
    /// # Errors
    ///
    /// Fails when the file can't be opened, is a link (on Unix), can't be locked, or is
    /// already open in another store.
    pub fn open(path: &Path) -> Result<Self, DatabaseError> {
        Self::lock(path, &OpenOptions::new())
    }

    /// Create the file at `path`, owner-only, and lock it.
    ///
    /// # Errors
    ///
    /// Fails when `path` exists or can't be created or locked.
    pub fn create(path: &Path) -> Result<Self, DatabaseError> {
        Self::lock(path, &OpenOptions::new().create_new(true).mode(0o600))
    }

    fn lock(path: &Path, options: &OpenOptions) -> Result<Self, DatabaseError> {
        let file = options
            .clone()
            .read(true)
            .write(true)
            // Windows has no such flag; there the directory's access list keeps others out.
            .nofollow(cfg!(any(unix, feature = "simulator")))
            .nonblocking(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self(Mutex::new(file))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Err(DatabaseError::DatabaseAlreadyOpen)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn file(&self) -> MutexGuard<'_, File> {
        // Every operation seeks first, so none depends on where an interrupted one stopped.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl StorageBackend for TrustFile {
    fn len(&self) -> io::Result<u64> {
        Ok(self.file().metadata()?.len())
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let mut file = self.file();
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(out)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file().set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file().sync_data()
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut file = self.file();
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(data)
    }

    fn close(&self) -> io::Result<()> {
        // Rather than by closing the handle, whose lock a child forked elsewhere in the
        // process shares until it runs its own program.
        self.file().unlock()
    }
}
