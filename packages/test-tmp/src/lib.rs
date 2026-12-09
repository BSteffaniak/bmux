//! Where bmux tests create their temporary directories.
//!
//! Fixtures that start servers keep Unix socket paths short (macOS allows 103 bytes),
//! so they cannot use the platform temporary directory (`/var/folders/...` on macOS)
//! and once wrote straight to `/tmp`. Their trees are not small: a fixture server
//! retains a copy of the bmux executable for nested shells (over a gigabyte for a debug
//! build), hard-linked only when it shares a file system with the run's executable
//! digest cache. `BMUX_TEST_TMP_ROOT` moves all of it, together with nextest's
//! per-test `TMPDIR` (see `scripts/nextest-test-tmpdir.sh`), to another short root
//! when `/tmp`'s volume cannot hold a full run.
//!
//! Every test fixture creating a directory outside its own `TMPDIR`-relative
//! temporary files goes through [`root`]; `packages/cli/tests/test_tmp_guardrail.rs`
//! rejects test code that names `/tmp` or calls `std::env::temp_dir()` itself.
use std::path::{Path, PathBuf};

/// The variable naming the root: an absolute, short directory (a socket fixture adds
/// up to about 80 bytes below it).
pub const ROOT_ENV: &str = "BMUX_TEST_TMP_ROOT";

/// The directory tests create their private fixture directories in, canonical (no
/// symbolic links: `/tmp` is one on macOS): `BMUX_TEST_TMP_ROOT` when it is set
/// (created if missing), otherwise `/tmp` on Unix and the platform temporary directory
/// elsewhere.
///
/// # Panics
/// When `BMUX_TEST_TMP_ROOT` is not an absolute path, or the root cannot be created
/// or resolved.
#[must_use]
pub fn root() -> PathBuf {
    let root = match std::env::var_os(ROOT_ENV).filter(|root| !root.is_empty()) {
        Some(root) => {
            let root = PathBuf::from(root);
            assert!(
                root.is_absolute(),
                "{ROOT_ENV} must be an absolute path, not {}",
                root.display()
            );
            std::fs::create_dir_all(&root)
                .unwrap_or_else(|error| panic!("create {ROOT_ENV} {}: {error}", root.display()));
            root
        }
        None => default_root(),
    };
    root.canonicalize()
        .unwrap_or_else(|error| panic!("resolve test root {}: {error}", root.display()))
}

#[cfg(unix)]
fn default_root() -> PathBuf {
    PathBuf::from("/tmp")
}

#[cfg(not(unix))]
fn default_root() -> PathBuf {
    std::env::temp_dir()
}

/// The file a live fixture directory's owner holds an exclusive lock on.
const OWNER_LOCK: &str = ".bmux-fixture-owner";

/// Present in a fixture directory retained on purpose (`BMUX_TEST_KEEP_ARTIFACTS`):
/// never swept.
const KEEP_MARKER: &str = ".bmux-fixture-keep";

/// Lists, one relative path per line, lock files a process other than the owner
/// (a fixture server) holds while it may still use the directory.
const FENCES: &str = ".bmux-fixture-fences";

/// A private fixture directory under [`root`], owned by this process while the value
/// lives.
///
/// Its owner holds a lock on a file inside it, so a directory whose owner died (a
/// test process killed on timeout, or one that left the directory behind because a
/// server's retirement went unconfirmed) can be told from one still in use. The
/// first fixture a process creates sweeps such abandoned directories, unless any
/// fence a fixture declared with [`FixtureDir::fence`] is still held (a server that
/// outlived its test) or the directory was retained with [`FixtureDir::keep`].
///
/// Dropping the value releases ownership but does not remove the directory: the
/// fixture decides when that is safe.
#[derive(Debug)]
pub struct FixtureDir {
    path: PathBuf,
    _owner: std::fs::File,
}

impl FixtureDir {
    /// Creates `<root>/<name>` (which must not exist) and takes ownership of it.
    ///
    /// # Errors
    /// When the directory or its owner lock cannot be created.
    pub fn create(name: &str) -> std::io::Result<Self> {
        let root = root();
        sweep_abandoned_once(&root);
        let path = root.join(name);
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path)?;
        // Locked before it takes its name, so a sweep never finds an unlocked owner
        // file in a directory still being created.
        let pending = path.join(format!("{OWNER_LOCK}.pending"));
        let owner = std::fs::File::create(&pending)?;
        owner.lock()?;
        std::fs::rename(&pending, path.join(OWNER_LOCK))?;
        Ok(Self {
            path,
            _owner: owner,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Declares `relative`, a lock file another process holds while it may use this
    /// directory: a sweep leaves the directory alone while that lock is held.
    ///
    /// # Errors
    /// When the fence list cannot be written.
    pub fn fence(&self, relative: &str) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut fences = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path.join(FENCES))?;
        writeln!(fences, "{relative}")
    }

    /// Marks the directory as retained on purpose, so no sweep removes it.
    ///
    /// # Errors
    /// When the marker cannot be written.
    pub fn keep(&self) -> std::io::Result<()> {
        std::fs::write(self.path.join(KEEP_MARKER), b"")
    }
}

fn sweep_abandoned_once(root: &Path) {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| sweep_abandoned(root));
}

/// Removes fixture directories under `root` whose owner died, whose fences are all
/// free, and that were not kept. Errors only skip a directory: a concurrent sweep or
/// another user's directory is not this run's failure.
pub fn sweep_abandoned(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) && abandoned(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn abandoned(path: &Path) -> bool {
    // Directories without an owner file are not fixtures (or predate them).
    let Ok(owner) = std::fs::File::open(path.join(OWNER_LOCK)) else {
        return false;
    };
    if owner.try_lock().is_err() || path.join(KEEP_MARKER).exists() {
        return false;
    }
    let fences = std::fs::read_to_string(path.join(FENCES)).unwrap_or_default();
    fences
        .lines()
        .filter(|line| !line.is_empty())
        .all(|relative| match std::fs::File::open(path.join(relative)) {
            Ok(fence) => fence.try_lock().is_ok(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("bmux-test-tmp-{label}-{}-{nanos}", std::process::id())
    }

    #[test]
    fn a_directory_whose_owner_is_gone_is_swept() {
        let dir = FixtureDir::create(&unique("gone")).unwrap();
        let path = dir.path().to_path_buf();
        drop(dir);
        sweep_abandoned(&root());
        assert!(!path.exists());
    }

    #[test]
    fn a_directory_still_owned_is_not_swept() {
        let dir = FixtureDir::create(&unique("owned")).unwrap();
        sweep_abandoned(&root());
        assert!(dir.path().exists());
        std::fs::remove_dir_all(dir.path()).unwrap();
    }

    #[test]
    fn a_kept_directory_is_not_swept() {
        let dir = FixtureDir::create(&unique("kept")).unwrap();
        dir.keep().unwrap();
        let path = dir.path().to_path_buf();
        drop(dir);
        sweep_abandoned(&root());
        assert!(path.exists());
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn a_directory_whose_fence_is_held_is_swept_only_once_it_is_free() {
        let dir = FixtureDir::create(&unique("fenced")).unwrap();
        std::fs::create_dir(dir.path().join("runtime")).unwrap();
        let fence_path = dir.path().join("runtime/server.lock");
        let server = std::fs::File::create(&fence_path).unwrap();
        server.lock().unwrap();
        dir.fence("runtime/server.lock").unwrap();
        let path = dir.path().to_path_buf();
        drop(dir);

        sweep_abandoned(&root());
        assert!(path.exists(), "a held fence keeps the directory");

        drop(server);
        sweep_abandoned(&root());
        assert!(!path.exists());
    }

    #[test]
    fn a_directory_without_an_owner_file_is_not_swept() {
        let path = root().join(unique("foreign"));
        std::fs::create_dir(&path).unwrap();
        sweep_abandoned(&root());
        assert!(path.exists());
        std::fs::remove_dir_all(&path).unwrap();
    }
}
