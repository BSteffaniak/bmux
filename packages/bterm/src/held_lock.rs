//! A file lock that ends exactly when its holder does.
use std::{
    fs::{File, TryLockError},
    ops::Deref,
};

/// An exclusive advisory lock on an open file, released explicitly.
///
/// Closing a file releases its lock only once every copy of the open file is
/// closed, and a program this process starts at the same moment (a companion, a
/// link opener) holds a copy until it executes. Relying on that would refuse the
/// lock to its next user for as long.
///
/// Not for a lock a child inherits on purpose: this releases it for the child too.
pub(crate) struct HeldLock(File);

impl HeldLock {
    /// Lock `file`, without waiting.
    pub(crate) fn try_new(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Deref for HeldLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        // On failure, closing the file still releases it.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_of_the_open_file_does_not_outlive_the_lock() {
        let temp = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = temp.path().join("lock");
        let file = File::create(&path).unwrap();
        // What a child holds between fork and exec: the same open file.
        let inherited = file.try_clone().unwrap();
        let held = HeldLock::try_new(file).unwrap();
        assert!(matches!(
            HeldLock::try_new(File::open(&path).unwrap()),
            Err(TryLockError::WouldBlock)
        ));
        drop(held);
        assert!(HeldLock::try_new(File::open(&path).unwrap()).is_ok());
        drop(inherited);
    }
}
