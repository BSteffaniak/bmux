//! A Cargo-built executable at a path whose file identity is stable.
//!
//! `CARGO_BIN_EXE_<name>` names the executable Cargo uplifts into the profile
//! directory, and Cargo replaces that file (a new copy, not a hard link) on every
//! invocation, even when nothing was rebuilt. macOS assesses an executable the first
//! time it runs as a new file, which for a debug bmux or bterm (over a gigabyte) takes
//! seconds: every test run paid it again on its first launch. Tests instead run a hard
//! link of the build, published once per build under the same file name (bmux derives
//! its slot from it) in a directory that identifies the build. Shared by the bmux and
//! bterm integration tests.
//!
//! Several test processes, from several Cargo invocations (two feature sets rebuild
//! bmux into the same target directory), use these links at once, so an earlier
//! build's link may be in use while a newer one is published. Each process holds a
//! shared lock on the `.in-use` file of the build it runs for its whole lifetime; an
//! earlier build is removed only by whoever takes that file's exclusive lock, which
//! no process can while another still runs the build.
use std::fs::File;
use std::path::{Path, PathBuf};

/// The executable tests run for `uplifted` (a `CARGO_BIN_EXE_<name>` path): a hard
/// link of the same build that keeps its identity until the executable is rebuilt, or
/// `uplifted` itself when no link can be made.
#[must_use]
pub fn cargo_bin(uplifted: &str) -> PathBuf {
    // The servers it starts keep a copy of it: a link of the run's, never one of the
    // user's own cache.
    bmux_test_tmp::share_executable_digests();
    // Resolved once per test process and executable.
    static RESOLVED: std::sync::Mutex<Vec<(String, PathBuf)>> = std::sync::Mutex::new(Vec::new());
    let mut resolved = RESOLVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, path)) = resolved.iter().find(|(name, _)| name == uplifted) {
        return path.clone();
    }
    let path = stable_link(Path::new(uplifted)).unwrap_or_else(|| PathBuf::from(uplifted));
    resolved.push((uplifted.to_owned(), path.clone()));
    path
}

fn stable_link(uplifted: &Path) -> Option<PathBuf> {
    let metadata = std::fs::metadata(uplifted).ok()?;
    // Length and modification time identify the build: Cargo's replacement copies
    // keep both, a rebuild changes them.
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let name = uplifted.file_name()?.to_str()?;
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("stable-executables");
    std::fs::create_dir_all(&root).ok()?;
    let build = format!("{name}-{}-{modified}", metadata.len());
    let directory = root.join(&build);
    // A reaper may remove the published build between our publishing and locking
    // it only when the build was not in use; publishing again is then safe. Each
    // round either holds the build or saw it removed by a reaper, so a handful of
    // rounds bounds a pathological interleaving without depending on timing.
    for _ in 0..8 {
        if !directory.join(name).exists() {
            publish(uplifted, &root, &build, name)?;
        }
        if let Some(lock) = hold(&directory)
            && directory.join(name).exists()
        {
            HELD.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(lock);
            reap_earlier(&root, name, &build);
            return Some(directory.join(name));
        }
    }
    None
}

/// Locks this process holds until it exits: each keeps a build it runs on disk.
static HELD: std::sync::Mutex<Vec<File>> = std::sync::Mutex::new(Vec::new());

const IN_USE: &str = ".in-use";

/// Publishes `build` (a directory holding a hard link of `uplifted` and its
/// `.in-use` lock file) unless a concurrent process already has.
fn publish(uplifted: &Path, root: &Path, build: &str, name: &str) -> Option<()> {
    let staging = root.join(format!(".{build}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir(&staging).ok()?;
    File::create(staging.join(IN_USE)).ok()?;
    std::fs::hard_link(uplifted, staging.join(name)).ok()?;
    // Concurrent test processes may publish the same build; the first one wins.
    if std::fs::rename(&staging, root.join(build)).is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    Some(())
}

/// A shared lock on `directory`'s `.in-use` file, if that file is still the one
/// published there once locked (a reaper may have removed it in between).
fn hold(directory: &Path) -> Option<File> {
    let path = directory.join(IN_USE);
    let lock = File::open(&path).ok()?;
    lock.lock_shared().ok()?;
    still_published(&lock, &path).then_some(lock)
}

#[cfg(unix)]
fn still_published(lock: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (lock.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(current)) => held.dev() == current.dev() && held.ino() == current.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn still_published(_lock: &File, path: &Path) -> bool {
    // An open file cannot be removed with its directory here, so the published
    // file is the one held whenever it still exists.
    path.exists()
}

/// Removes earlier builds of `name` (links to them pin their bytes on disk) that
/// no process holds.
fn reap_earlier(root: &Path, name: &str, build: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let earlier = format!("{name}-");
    for entry in entries.flatten() {
        let other = entry.file_name();
        let other = other.to_string_lossy();
        // Only directories named like a published build (`<name>-<len>-<mtime>`):
        // tests keep scratch directories here too (`bmux-git-source-*`), which carry
        // no lock file and would otherwise look like unheld earlier builds.
        let is_build = other.strip_prefix(&earlier).is_some_and(|identity| {
            identity.split_once('-').is_some_and(|(len, modified)| {
                [len, modified]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            })
        });
        if !is_build || other == build {
            continue;
        }
        let directory = entry.path();
        let lock = match File::open(directory.join(IN_USE)) {
            Ok(lock) => match lock.try_lock() {
                Ok(()) => Some(lock),
                // Held: a process still runs this build.
                Err(_) => continue,
            },
            // Published before builds carried a lock file: nothing holds it.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => continue,
        };
        // Move it aside while still holding the exclusive lock, so a process that
        // opened the lock file meanwhile finds it unpublished once it gets its turn.
        let condemned = root.join(format!(".reaped-{other}-{}", std::process::id()));
        // Windows renames no directory in which a file is open, this lock included. That
        // also covers a process opening the lock file now: its handle stops the rename.
        #[cfg(windows)]
        drop(lock);
        if std::fs::rename(&directory, &condemned).is_ok() {
            #[cfg(not(windows))]
            drop(lock);
            let _ = std::fs::remove_dir_all(&condemned);
        }
    }
}
