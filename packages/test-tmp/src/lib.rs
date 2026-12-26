//! Where bmux tests create their temporary directories, and where they find the
//! programs of their own build ([`cargo_layout`]).
//!
//! Fixtures that start servers once kept Unix socket paths short (macOS allows 103
//! bytes) by writing straight to `/tmp`; `bmux_socket_path` now aliases over-long
//! socket paths, so the root may be any length. Their trees are not small: a fixture server
//! retains a copy of the bmux executable for nested shells (over a gigabyte for a debug
//! build), hard-linked only when it shares a file system with the run's executable
//! digest cache. `BMUX_TEST_TMP_ROOT` moves all of it, together with nextest's
//! per-test `TMPDIR` (see `scripts/nextest-test-tmpdir.sh`), to another root when
//! `/tmp`'s volume cannot hold a full run.
//!
//! Every test fixture creating a directory outside its own `TMPDIR`-relative
//! temporary files goes through [`root`]; `packages/cli/tests/test_tmp_guardrail.rs`
//! rejects test code that names `/tmp` or calls `std::env::temp_dir()` itself.
use std::path::{Path, PathBuf};

pub mod cargo_layout;
#[cfg(windows)]
mod windows;

/// The variable naming the root: an absolute directory, of any length.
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

/// The variable naming the cache of executable digests and images
/// (`bmux_plugin::EXECUTABLE_DIGEST_CACHE_ENV`).
const DIGEST_CACHE_ENV: &str = "BMUX_EXECUTABLE_DIGEST_CACHE";

/// Has this process, and every bmux it starts, share the run's [`executable_digest_cache`]
/// by setting `BMUX_EXECUTABLE_DIGEST_CACHE` when it is not set.
///
/// Test support calls this before it starts a bmux or loads a plugin's library, so tests run
/// without nextest never use the user's own cache.
///
/// # Panics
/// As [`executable_digest_cache`].
pub fn share_executable_digests() {
    static SHARED: std::sync::Once = std::sync::Once::new();
    SHARED.call_once(|| {
        let selected = std::env::var_os(DIGEST_CACHE_ENV);
        if cfg!(unix) && selected.is_none_or(|path| !Path::new(&path).is_absolute()) {
            let directory = executable_digest_cache();
            // SAFETY: a test process, before its first bmux. The standard library
            // serialises this with every access through it, as tests' other code uses.
            unsafe { std::env::set_var(DIGEST_CACHE_ENV, directory) };
        }
    });
}

/// The directory where the tests of a run remember executable digests and images: the one
/// `BMUX_EXECUTABLE_DIGEST_CACHE` names, otherwise the one nextest runs use
/// (`scripts/nextest-test-tmpdir.sh`), created if missing.
///
/// It is under [`root`], like the state of the servers that tests start. Each server keeps a
/// copy of its executable there, over a gigabyte for a debug build, which can only be a hard
/// link of a remembered one on the same mount.
///
/// # Panics
/// When the directory cannot be created, or is not the current user's alone.
#[must_use]
pub fn executable_digest_cache() -> PathBuf {
    if let Some(selected) = std::env::var_os(DIGEST_CACHE_ENV).map(PathBuf::from)
        && selected.is_absolute()
    {
        return selected;
    }
    digest_cache_in(&root())
}

#[cfg(unix)]
fn digest_cache_in(root: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt as _;
    // What this process creates is owned by its effective user.
    let probe = scratch_dir_in(root, "bmux-test-user");
    let user = std::fs::metadata(&probe)
        .unwrap_or_else(|error| panic!("inspect {}: {error}", probe.display()))
        .uid();
    let directory = root.join(format!("bmux-test-{user}"));
    let cache = directory.join("executable-digests");
    for path in [&directory, &cache] {
        match create_private_dir(path) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                panic!("create {}: {error}", path.display())
            }
            _ => {}
        }
        // Not through a symbolic link, and never a directory another user could change.
        let metadata = std::fs::symlink_metadata(path)
            .unwrap_or_else(|error| panic!("inspect {}: {error}", path.display()));
        assert!(
            metadata.is_dir() && metadata.uid() == user && metadata.mode() & 0o077 == 0,
            "{} is not a private directory of the current user",
            path.display()
        );
    }
    cache
}

/// Elsewhere executable digests are not remembered.
#[cfg(not(unix))]
fn digest_cache_in(root: &Path) -> PathBuf {
    root.join("bmux-executable-digests")
}

/// Creates the directory `path` (which must not exist; its parent must) private to
/// the current user: mode `0o700` on Unix, and on Windows owned by the current user
/// with a protected DACL granting only that user, inherited by what is created in it.
///
/// A directory made with `create_dir` under a shared root takes that root's
/// permissions instead: on Windows a directory under `BMUX_TEST_TMP_ROOT` inherits
/// the root's ACL (on CI runners, `D:\a\_temp` lets other users write), so code
/// that refuses to keep private data under a parent others may write (the
/// recording plugin's) rightly rejects it. Fixtures that hand a directory to such
/// code create it here.
///
/// # Errors
/// When the directory cannot be created, or (on Windows) the current user's
/// identity or the security descriptor cannot be built.
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(windows)]
    {
        windows::create_private_dir(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir(path)
    }
}

thread_local! {
    /// The directories [`scratch_dir`] made for this thread.
    static SCRATCH: std::cell::RefCell<Scratch> = const { std::cell::RefCell::new(Scratch(Vec::new())) };
}

/// Directories removed when dropped.
struct Scratch(Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("BMUX_TEST_KEEP_ARTIFACTS").is_some_and(|value| value == "1") {
            return;
        }
        for path in self.0.drain(..) {
            // A test may have removed it itself.
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Creates a new directory `<prefix>-<unique>`, private to the current user, in the
/// platform temporary directory (nextest's `TMPDIR`), for the files of a unit test.
///
/// It is removed when the calling thread ends, so a test, which has a thread of its own,
/// needs no cleanup of its own even when it fails. `BMUX_TEST_KEEP_ARTIFACTS=1` keeps it.
/// For a directory other processes use, or that outlives the test's thread, see
/// [`FixtureDir`].
///
/// # Panics
/// When the directory cannot be created.
#[must_use]
pub fn scratch_dir(prefix: &str) -> PathBuf {
    scratch_dir_in(&std::env::temp_dir(), prefix)
}

fn scratch_dir_in(parent: &Path, prefix: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_nanos());
    // The process id and a count: tests run at the same time, in one process or several,
    // and may read the same time.
    let path = parent.join(format!(
        "{prefix}-{nanos}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    create_private_dir(&path)
        .unwrap_or_else(|error| panic!("create test directory {}: {error}", path.display()));
    SCRATCH.with_borrow_mut(|scratch| scratch.0.push(path.clone()));
    path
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
        Self::create_in(&root, name)
    }

    /// Creates `<root>/<name>` (which must not exist) and takes ownership of it,
    /// without sweeping `root`.
    fn create_in(root: &Path, name: &str) -> std::io::Result<Self> {
        let path = root.join(name);
        create_private_dir(&path)?;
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

    /// Removes the directory, its owner file last (see [`remove_fixture`]).
    ///
    /// # Errors
    /// When an entry cannot be removed; the owner file then remains, so a later
    /// sweep still recognises the directory once this value is gone.
    pub fn remove(&self) -> std::io::Result<()> {
        remove_fixture(&self.path)
    }
}

/// Removes the fixture directory `path`, its owner file last.
///
/// `remove_dir_all` stops at the first entry it cannot remove (a file a straggling
/// process created after the removal began, or one it still writes), and by then it
/// may already have removed the owner file: what remains is a directory no sweep
/// recognises, kept forever. Removing everything else first leaves a failed removal
/// with its owner file, so the directory is swept once its owner is gone.
///
/// # Errors
/// When an entry, the owner file, or the directory cannot be removed.
pub fn remove_fixture(path: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name() == OWNER_LOCK {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    match std::fs::remove_file(path.join(OWNER_LOCK)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::remove_dir(path)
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
            let _ = remove_fixture(&path);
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

    /// A root only this test sweeps.
    ///
    /// Other processes sweep the shared [`root`] (every test binary's first fixture
    /// does), and a peer's sweep holds an abandoned directory's owner lock while it
    /// decides, so a sweep running alongside it skips that directory and returns
    /// before the peer removes it. The private root is itself an owned fixture
    /// directory, so peers leave it, and what it holds, alone until this test ends
    /// (or sweep it once this process dies).
    struct PrivateRoot(FixtureDir);

    impl PrivateRoot {
        fn new(label: &str) -> Self {
            Self(FixtureDir::create(&unique(label)).unwrap())
        }

        fn path(&self) -> &Path {
            self.0.path()
        }

        fn fixture(&self, label: &str) -> FixtureDir {
            FixtureDir::create_in(self.path(), &unique(label)).unwrap()
        }

        fn sweep(&self) {
            sweep_abandoned(self.path());
        }
    }

    impl Drop for PrivateRoot {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                self.0.remove().unwrap();
            }
        }
    }

    #[test]
    fn a_scratch_directory_lasts_as_long_as_its_thread() {
        let (first, second) = std::thread::spawn(|| {
            let (first, second) = (scratch_dir("bmux-scratch"), scratch_dir("bmux-scratch"));
            assert_ne!(first, second);
            std::fs::create_dir(first.join("a")).unwrap();
            std::fs::write(first.join("a/file"), b"").unwrap();
            // A test that cleans up itself is no error.
            std::fs::remove_dir(&second).unwrap();
            (first, second)
        })
        .join()
        .unwrap();
        assert!(!first.exists());
        assert!(!second.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_digest_cache_is_private_and_shared_by_a_run() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = PrivateRoot::new("digests");
        let cache = digest_cache_in(root.path());
        assert!(cache.starts_with(root.path()));
        for path in [&cache, cache.parent().unwrap()] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", path.display());
        }
        std::fs::write(cache.join("entry"), b"").unwrap();
        assert_eq!(digest_cache_in(root.path()), cache);
        assert!(cache.join("entry").exists());

        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shared = root.path().to_path_buf();
        assert!(
            std::thread::spawn(move || digest_cache_in(&shared))
                .join()
                .is_err()
        );
    }

    #[test]
    fn a_directory_whose_owner_is_gone_is_swept() {
        let root = PrivateRoot::new("gone");
        let dir = root.fixture("gone");
        let path = dir.path().to_path_buf();
        drop(dir);
        root.sweep();
        assert!(!path.exists());
    }

    #[test]
    fn a_directory_still_owned_is_not_swept() {
        let root = PrivateRoot::new("owned");
        let dir = root.fixture("owned");
        root.sweep();
        assert!(dir.path().exists());
    }

    #[test]
    fn a_kept_directory_is_not_swept() {
        let root = PrivateRoot::new("kept");
        let dir = root.fixture("kept");
        dir.keep().unwrap();
        let path = dir.path().to_path_buf();
        drop(dir);
        root.sweep();
        assert!(path.exists());
    }

    #[test]
    fn a_directory_whose_fence_is_held_is_swept_only_once_it_is_free() {
        let root = PrivateRoot::new("fenced");
        let dir = root.fixture("fenced");
        std::fs::create_dir(dir.path().join("runtime")).unwrap();
        let fence_path = dir.path().join("runtime/server.lock");
        let server = std::fs::File::create(&fence_path).unwrap();
        server.lock().unwrap();
        dir.fence("runtime/server.lock").unwrap();
        let path = dir.path().to_path_buf();
        drop(dir);

        root.sweep();
        assert!(path.exists(), "a held fence keeps the directory");

        drop(server);
        root.sweep();
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_removal_that_fails_partway_keeps_the_directory_sweepable() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = PrivateRoot::new("partial");
        let dir = root.fixture("partial");
        // A subdirectory whose entries cannot be unlinked, as when a straggling
        // process keeps writing into the fixture while it is removed.
        let stuck = dir.path().join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("file"), b"").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();

        assert!(dir.remove().is_err());
        assert!(
            dir.path().join(OWNER_LOCK).is_file(),
            "owner file removed first"
        );

        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().to_path_buf();
        drop(dir);
        root.sweep();
        assert!(!path.exists());
    }

    #[test]
    fn remove_deletes_the_whole_directory() {
        let root = PrivateRoot::new("remove");
        let dir = root.fixture("remove");
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/file"), b"").unwrap();
        dir.fence("a/b/file").unwrap();
        dir.remove().unwrap();
        assert!(!dir.path().exists());
    }

    #[test]
    fn a_private_directory_is_created_once_and_usable() {
        let root = PrivateRoot::new("private");
        let path = root.path().join("private");
        create_private_dir(&path).unwrap();
        std::fs::create_dir(path.join("child")).unwrap();
        std::fs::write(path.join("child/file"), b"data").unwrap();
        assert_eq!(std::fs::read(path.join("child/file")).unwrap(), b"data");
        assert_eq!(
            create_private_dir(&path).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_private_directory_is_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = PrivateRoot::new("private-mode");
        let path = root.path().join("private");
        create_private_dir(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[test]
    fn a_directory_without_an_owner_file_is_not_swept() {
        let root = PrivateRoot::new("foreign");
        let path = root.path().join(unique("foreign"));
        std::fs::create_dir(&path).unwrap();
        root.sweep();
        assert!(path.exists());
    }
}
