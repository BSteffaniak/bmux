//! Files in a temporary directory.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use bmux_js_resolve::{FileKind, Files};

pub struct RealFiles;

impl Files for RealFiles {
    fn kind(&self, path: &Path) -> Option<FileKind> {
        let data = fs::metadata(path).ok()?;
        Some(if data.is_dir() {
            FileKind::Directory
        } else {
            FileKind::File
        })
    }

    fn read(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let file = fs::File::open(path)?;
        file.take(limit as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }
}

/// A directory that goes with this value.
pub struct Tree {
    root: PathBuf,
}

impl Tree {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("bmux-js-resolve-{}-{next}", std::process::id());
        let root = bmux_test_tmp::root().join(name);
        fs::create_dir(&root).unwrap();
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    pub fn directory(&self, path: &str) {
        fs::create_dir_all(self.path(path)).unwrap();
    }

    pub fn file(&self, path: &str, content: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// A file that nobody may read. `false` if this user (root) can all the same.
    pub fn closed(&self, path: &str, content: &str) -> bool {
        self.file(path, content);
        let path = self.path(path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o0)).unwrap();
        fs::File::open(path).is_err()
    }

    pub fn link(&self, path: &str, target: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
