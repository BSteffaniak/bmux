//! Remembered executable digests, so one build is read once rather than by every
//! process that needs its identity.
//!
//! An entry maps a file's identity (device, inode, size, mode, owner, and the
//! modification and status-change times) to the SHA-256 of its bytes. Any write,
//! truncation, `chmod`, `chown` or replacement changes the status-change time, which
//! no unprivileged process can set back, so an entry whose identity still matches
//! names the same bytes it was computed from. Silent media corruption that leaves
//! every one of these unchanged is the one change an entry does not notice.
//!
//! Timestamps are coarse (a scheduler tick, or a second on some file systems), so a
//! write landing in the same tick as the change that set the recorded time would
//! leave it unchanged. Like Git's racily clean index entries, an entry recorded too
//! soon after its file's status-change time is not trusted: the next reader hashes
//! the file again and records an entry that is.
//!
//! The cache also remembers where verified retained images of each digest were
//! published, so a process retaining the same bytes elsewhere on the same file
//! system can hard-link an existing image instead of copying the executable again.
//! Images are read-only files in private directories, never mutable build output,
//! so a link shares bytes nobody writes. An image's identity leaves out the
//! status-change time, which every link and unlink of the shared inode moves (so
//! removing one directory's image would otherwise make every other link read the
//! bytes again): a read-only file this user created can only change in place if the
//! same user deliberately makes it writable, writes it and restores its modification
//! time. Any other change to an image is verified again. The cache keeps its own link of
//! each owner's images of the few most recent digests (an anchor), so they remain linkable
//! after the directories they were first published in are removed. Owners are counted apart:
//! a host loading many dynamic plugins would otherwise push out the anchor of its own
//! executable, by far the most expensive image to copy again.
//!
//! Entries live in a private, user-owned directory: `BMUX_EXECUTABLE_DIGEST_CACHE`
//! when set to an absolute path, otherwise the user's cache directory (found from the
//! account database, so processes given an isolated `HOME` still share it). Without
//! a usable directory every digest is computed, as before.
use std::fs::File;
use std::path::{Path, PathBuf};

/// How long after a file's status-change time an entry must have started hashing
/// for its recorded identity to rule out a later, same-tick write.
#[cfg(unix)]
const RACY_NANOS: i128 = 2_000_000_000;

/// The environment variable naming an explicit cache directory.
pub const DIGEST_CACHE_ENV: &str = "BMUX_EXECUTABLE_DIGEST_CACHE";

/// The SHA-256 of the open `file`'s bytes, from the cache when its identity is
/// unchanged since an entry was recorded, otherwise from `compute` (which is
/// recorded for the next reader).
///
/// `compute` reads `file` from wherever it chooses and must fail if the file
/// changes while it reads; the identity is taken before it runs, and an entry is
/// recorded only if the identity is unchanged afterwards.
pub(super) fn digest(
    file: &mut File,
    compute: impl FnOnce(&mut File) -> Result<String, String>,
) -> Result<String, String> {
    #[cfg(unix)]
    {
        let Some(directory) = directory() else {
            return compute(file);
        };
        digest_in(&directory, file, Identity::of, compute)
    }
    #[cfg(not(unix))]
    compute(file)
}

/// As [`digest`], for a retained image: read-only and private to this user, so
/// identified without its status-change time (see the module documentation).
pub(super) fn image_digest(
    file: &mut File,
    compute: impl FnOnce(&mut File) -> Result<String, String>,
) -> Result<String, String> {
    #[cfg(unix)]
    {
        let Some(directory) = directory() else {
            return compute(file);
        };
        digest_in(&directory, file, Identity::image_of, compute)
    }
    #[cfg(not(unix))]
    compute(file)
}

/// The recorded digest of the open `file`, if its identity still matches an entry.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))] // Trivial without a cache.
pub(super) fn recorded(file: &File) -> Option<String> {
    #[cfg(unix)]
    {
        let identity = Identity::of(file).ok()?;
        lookup(&directory()?, &identity)
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        None
    }
}

/// The digest `compute` returns for the open `file`, always computed (for callers
/// that also need the bytes it reads, such as a copy), and recorded for the next
/// reader if the file's identity is unchanged across it.
pub(super) fn computed(
    file: &mut File,
    compute: impl FnOnce(&mut File) -> Result<String, String>,
) -> Result<String, String> {
    #[cfg(unix)]
    {
        let before = Identity::of(file).ok();
        let started = std::time::SystemTime::now();
        let sha256 = compute(file)?;
        if let (Some(directory), Some(before)) = (directory(), before)
            && Identity::of(file).is_ok_and(|after| after == before)
        {
            store(&directory, &before, started, &sha256);
        }
        Ok(sha256)
    }
    #[cfg(not(unix))]
    compute(file)
}

/// Hard-link `candidate` (an open retained image) with `link`, if its image
/// identity still matches an entry for `sha256`. Linking moves only the shared
/// inode's status-change time, which an image's identity leaves out, so the entry
/// stays valid for every link. Returns whether it linked.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))] // Never links without a cache.
pub(super) fn link_verified(
    candidate: &File,
    sha256: &str,
    link: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        let Some(directory) = directory() else {
            return Ok(false);
        };
        let identity = Identity::image_of(candidate)?;
        if lookup(&directory, &identity).as_deref() != Some(sha256) {
            return Ok(false);
        }
        link()?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = (candidate, sha256, link);
        Ok(false)
    }
}

/// Record the digest of `file`, an image this process just published read-only in
/// a private, user-owned directory from bytes it wrote and hashed itself.
///
/// Such a file has no other writer to race (only the same user, deliberately), so
/// the entry is trusted at once rather than after the racy window: the next server
/// of the same build need not read it again.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))] // Trivial without a cache.
pub(super) fn record_published(file: &File, sha256: &str) {
    #[cfg(unix)]
    if let Some(directory) = directory() {
        // Both as an executable (a process may run from it) and as an image.
        for identity in [Identity::of(file), Identity::image_of(file)]
            .into_iter()
            .flatten()
        {
            store_trusted(&directory, &identity, sha256);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, sha256);
    }
}

/// Verified images of `sha256` published earlier: the cache's anchor, then the
/// newest first. Each may since have been removed or changed: callers open and
/// check them.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))] // Trivial without a cache.
pub(super) fn known_images(sha256: &str) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        let Some(directory) = directory() else {
            return Vec::new();
        };
        // The same bytes serve every owner, whoever's anchor keeps them.
        let mut images: Vec<PathBuf> = std::fs::read_dir(directory.join(ANCHORS))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| anchor_digest(name) == sha256)
            })
            .map(|entry| entry.path())
            .collect();
        images.extend(
            read_entry(&directory.join(image_entry(sha256)))
                .iter()
                .flat_map(|text| text.lines())
                .map(PathBuf::from)
                .filter(|path| path.is_absolute()),
        );
        images
    }
    #[cfg(not(unix))]
    {
        let _ = sha256;
        Vec::new()
    }
}

/// How long to wait for another process copying the same executable. Past this (a stalled
/// disk, a stopped process) the caller makes a copy of its own.
#[cfg(unix)]
const COPYING_TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// This process's turn to copy the executable of `sha256` into an image, held until dropped
/// (or the process ends). Whoever waited should look for an image again before copying.
/// `None` when turns cannot be taken (no cache, or the wait ran out): copy anyway.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))] // Trivial without a cache.
pub(super) fn copying_turn(sha256: &str) -> Option<File> {
    #[cfg(unix)]
    {
        copying_turn_in(&directory()?, sha256, COPYING_TURN_TIMEOUT)
    }
    #[cfg(not(unix))]
    {
        let _ = sha256;
        None
    }
}

#[cfg(unix)]
fn copying_turn_in(directory: &Path, sha256: &str, timeout: std::time::Duration) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // A few permanent files shared by all digests, never removed: unlinking a lock others
    // hold open would let two processes own the turn.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(format!("{COPYING}-{}", sha256.get(..1)?)))
        .ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match lock.try_lock() {
            Ok(()) => return Some(lock),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// The cache's lock files (see [`copying_turn`]), one per first hexadecimal digit of a digest.
#[cfg(unix)]
const COPYING: &str = "copying";

/// Remember `image`, a verified image of `sha256`, for later [`known_images`].
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))] // Trivial without a cache.
pub(super) fn remember_image(sha256: &str, image: &Path) {
    #[cfg(unix)]
    {
        let Some(directory) = directory() else {
            return;
        };
        // Entries are lines of UTF-8 paths; other images are simply not remembered.
        let Some(text) = image.to_str().filter(|text| !text.contains('\n')) else {
            return;
        };
        let mut images = vec![text.to_owned()];
        if let Some(known) = read_entry(&directory.join(image_entry(sha256))) {
            images.extend(
                known
                    .lines()
                    .filter(|line| *line != text && Path::new(line).exists())
                    .map(str::to_owned),
            );
        }
        images.truncate(IMAGES_KEPT);
        write_entry(
            &directory,
            &image_entry(sha256),
            &(images.join("\n") + "\n"),
        );
    }
    #[cfg(not(unix))]
    {
        let _ = (sha256, image);
    }
}

/// Keep the cache's own link of `image` (open as `file`), a verified image of
/// `sha256` retained for `owner` (its directory's name), so later processes can link
/// it after `image` itself is removed. All but the owner's most recent few anchors
/// are removed.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))] // Trivial without a cache.
pub(super) fn anchor(file: &File, image: &Path, owner: &str, sha256: &str) {
    #[cfg(unix)]
    {
        let Some(directory) = directory() else {
            return;
        };
        let anchors = directory.join(ANCHORS);
        if super::retained::private_directory(&anchors).is_err() {
            return;
        }
        let anchor = anchors.join(format!("{sha256}.{owner}"));
        let linkable = |anchor: &File| {
            Identity::image_of(anchor)
                .is_ok_and(|identity| lookup(&directory, &identity).as_deref() == Some(sha256))
        };
        if File::open(&anchor).is_ok_and(|anchor| linkable(&anchor)) {
            return;
        }
        // One that was changed, or whose entry is gone, would never be linked again, and
        // every process would copy the image.
        let _ = std::fs::remove_file(&anchor);
        let _ = link_verified(file, sha256, || std::fs::hard_link(image, &anchor));
        prune_anchors(&anchors);
    }
    #[cfg(not(unix))]
    {
        let _ = (file, image, owner, sha256);
    }
}

/// Where processes keep the images they load, in directories of their own: beside the
/// anchors, so that those can be linked there.
#[cfg(unix)]
pub(super) fn loaded_images() -> Option<PathBuf> {
    Some(directory()?.join("loaded"))
}

/// The cache subdirectory holding anchors.
#[cfg(unix)]
const ANCHORS: &str = "anchors";

/// How many digests' anchors are kept for each owner: a few recent builds.
#[cfg(unix)]
const ANCHORS_KEPT: usize = 3;

/// How long an anchor is kept after it was last linked: nothing else removes the last
/// ones of an owner that is gone, such as a plugin no longer installed.
#[cfg(unix)]
const ANCHOR_SECONDS: u64 = 30 * 24 * 60 * 60;

/// The same for an anchor without an owner, which older builds make: those builds may
/// still be in use.
#[cfg(unix)]
const UNOWNED_ANCHOR_SECONDS: u64 = 7 * 24 * 60 * 60;

/// The digest an anchor named `<digest>.<owner>` (or just `<digest>`) links.
#[cfg(unix)]
fn anchor_digest(name: &str) -> &str {
    name.split_once('.').map_or(name, |(digest, _)| digest)
}

/// Remove all but each owner's [`ANCHORS_KEPT`] most recently linked anchors, and those not
/// linked for long (linking an image updates its status-change time).
#[cfg(unix)]
fn prune_anchors(anchors: &Path) {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(listing) = std::fs::read_dir(anchors) else {
        return;
    };
    let mut owners = std::collections::BTreeMap::<String, Vec<_>>::new();
    for entry in listing.flatten() {
        let (Ok(metadata), Ok(name)) = (entry.metadata(), entry.file_name().into_string()) else {
            continue;
        };
        let owner = name.split_once('.').map_or("", |(_, owner)| owner);
        owners
            .entry(owner.to_owned())
            .or_default()
            .push(((metadata.ctime(), metadata.ctime_nsec()), entry.path()));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_secs());
    for (owner, mut entries) in owners {
        entries.sort();
        let kept = if owner.is_empty() {
            UNOWNED_ANCHOR_SECONDS
        } else {
            ANCHOR_SECONDS
        };
        let expired = i64::try_from(now.saturating_sub(kept)).ok();
        let surplus = entries.len().saturating_sub(ANCHORS_KEPT);
        for (index, ((linked, _), path)) in entries.iter().enumerate() {
            let expired = expired.is_some_and(|expired| *linked < expired);
            if index < surplus || expired {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// How many published images of one digest are remembered.
#[cfg(unix)]
const IMAGES_KEPT: usize = 8;

#[cfg(unix)]
fn image_entry(sha256: &str) -> String {
    format!("image-{sha256}")
}

#[cfg(unix)]
fn digest_in(
    directory: &Path,
    file: &mut File,
    identify: fn(&File) -> std::io::Result<Identity>,
    compute: impl FnOnce(&mut File) -> Result<String, String>,
) -> Result<String, String> {
    let Ok(before) = identify(file) else {
        return compute(file);
    };
    if let Some(sha256) = lookup(directory, &before) {
        return Ok(sha256);
    }
    let started = std::time::SystemTime::now();
    let sha256 = compute(file)?;
    if identify(file).is_ok_and(|after| after == before) {
        store(directory, &before, started, &sha256);
    }
    Ok(sha256)
}

/// A file's identity as one `fstat` reports it.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    mode: u32,
    owner: u32,
    modified: i128,
    /// Zero in an image's identity, which leaves it out.
    changed: i128,
    /// Whether this is an image's identity (see [`Identity::image_of`]).
    image: bool,
}

#[cfg(unix)]
impl Identity {
    fn of(file: &File) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let nanos =
            |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            mode: metadata.mode(),
            owner: metadata.uid(),
            modified: nanos(metadata.mtime(), metadata.mtime_nsec()),
            changed: nanos(metadata.ctime(), metadata.ctime_nsec()),
            image: false,
        })
    }

    /// A retained image's identity: without the status-change time, which links
    /// and unlinks of the shared inode move.
    fn image_of(file: &File) -> std::io::Result<Self> {
        Ok(Self {
            changed: 0,
            image: true,
            ..Self::of(file)?
        })
    }

    /// The time the racy window is measured from: the last change this identity
    /// can see.
    const fn last_change(&self) -> i128 {
        if self.image {
            self.modified
        } else {
            self.changed
        }
    }

    /// The entry's file name: one entry per file (and kind), replaced when the
    /// file changes.
    fn entry_name(&self) -> String {
        let kind = if self.image { "image-identity-" } else { "" };
        format!("{kind}{:x}-{:x}", self.device, self.inode)
    }

    fn line(&self, started: i128, sha256: &str) -> String {
        format!(
            "{VERSION} {} {:o} {} {} {} {started} {sha256}\n",
            self.size, self.mode, self.owner, self.modified, self.changed
        )
    }
}

#[cfg(unix)]
const VERSION: &str = "bmux-executable-digest-v1";

/// Entries are a few short lines; anything larger is not an entry.
#[cfg(unix)]
const ENTRY_LIMIT: u64 = 8 * 1024;

/// An entry's text, if it is a small regular file only this user can have written.
#[cfg(unix)]
fn read_entry(path: &Path) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let mut entry = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = entry.metadata().ok()?;
    // SAFETY: geteuid only reads the effective user identity.
    let user = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.uid() != user
        || metadata.mode() & 0o022 != 0
        || metadata.len() > ENTRY_LIMIT
    {
        return None;
    }
    let mut text = String::new();
    entry.read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(unix)]
fn lookup(directory: &Path, identity: &Identity) -> Option<String> {
    let text = read_entry(&directory.join(identity.entry_name()))?;
    let mut fields = text.trim_end_matches('\n').split(' ');
    let expected = identity.line(0, "");
    let mut wanted = expected.trim_end().split(' ');
    // Version, size, mode, owner, modified and changed must all match.
    for _ in 0..6 {
        if fields.next()? != wanted.next()? {
            return None;
        }
    }
    let started: i128 = fields.next()?.parse().ok()?;
    let sha256 = fields.next()?;
    if fields.next().is_some()
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        || started - identity.last_change() <= RACY_NANOS
    {
        return None;
    }
    Some(sha256.to_owned())
}

#[cfg(unix)]
fn store(directory: &Path, identity: &Identity, started: std::time::SystemTime, sha256: &str) {
    let Ok(since_epoch) = started.duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    let started = i128::try_from(since_epoch.as_nanos()).unwrap_or(i128::MAX);
    write_entry(
        directory,
        &identity.entry_name(),
        &identity.line(started, sha256),
    );
}

/// Record an entry that is trusted at once (see [`record_published`]).
#[cfg(unix)]
fn store_trusted(directory: &Path, identity: &Identity, sha256: &str) {
    let started = identity.last_change() + RACY_NANOS + 1;
    write_entry(
        directory,
        &identity.entry_name(),
        &identity.line(started, sha256),
    );
}

/// Replace entry `name` with `text`. A best-effort cache: a failed or torn write
/// only costs the next reader a hash (a torn entry does not parse), so entries are
/// never synced.
#[cfg(unix)]
fn write_entry(directory: &Path, name: &str, text: &str) {
    let _ = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut staging = switchy_fs::standard::temp_dir::Builder::new()
            .prefix(".entry")
            .tempfile_in(directory)?;
        staging.write_all(text.as_bytes())?;
        staging.persist(directory.join(name))?;
        Ok(())
    })();
    prune(directory);
}

/// Most entries a cache directory keeps; past this, the oldest are removed.
#[cfg(unix)]
const ENTRIES_KEPT: usize = 4096;

/// Remove the oldest entries once the directory holds more than [`ENTRIES_KEPT`]
/// (entries of removed files are never looked up again), leaving half.
#[cfg(unix)]
fn prune(directory: &Path) {
    let Ok(listing) = std::fs::read_dir(directory) else {
        return;
    };
    let listing: Vec<_> = listing.flatten().collect();
    // Every write comes here: read no entry's times until there are too many.
    if listing.len() <= ENTRIES_KEPT {
        return;
    }
    let mut entries: Vec<_> = listing
        .iter()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with(COPYING))
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .collect();
    if entries.len() <= ENTRIES_KEPT {
        return;
    }
    entries.sort();
    for (_, path) in &entries[..entries.len() - ENTRIES_KEPT / 2] {
        let _ = std::fs::remove_file(path);
    }
}

/// The cache directory, created private to this user, if one is usable.
#[cfg(unix)]
#[cfg_attr(test, allow(clippy::unnecessary_wraps))] // Always available to unit tests.
fn directory() -> Option<PathBuf> {
    // This crate's unit tests record in a private directory, never the user's cache.
    #[cfg(test)]
    {
        Some(tests::isolate())
    }
    #[cfg(not(test))]
    configured()
}

#[cfg(unix)]
#[cfg_attr(test, allow(dead_code))] // Unit tests use their private directory instead.
fn configured() -> Option<PathBuf> {
    let directory = std::env::var_os(DIGEST_CACHE_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(default_directory)?;
    if let Some(parent) = directory.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    super::retained::private_directory(&directory).ok()?;
    Some(directory)
}

/// The user's cache directory, found from the account database rather than `HOME`.
#[cfg(unix)]
fn default_directory() -> Option<PathBuf> {
    let home = account_home()?;
    #[cfg(target_os = "macos")]
    let cache = home.join("Library").join("Caches");
    #[cfg(not(target_os = "macos"))]
    let cache = home.join(".cache");
    Some(cache.join("bmux").join("executable-digests"))
}

#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt as _;
    let mut buffer = vec![0_u8; 16 * 1024];
    // SAFETY: an all-zero passwd is a valid out-parameter for getpwuid_r.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result = std::ptr::null_mut();
    // SAFETY: every pointer refers to live, writable storage of the stated size,
    // and geteuid only reads the effective user identity.
    let status = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &raw mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &raw mut result,
        )
    };
    if status != 0 || result.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r succeeded, so pw_dir is a NUL-terminated string in `buffer`.
    let home = unsafe { CStr::from_ptr(entry.pw_dir) };
    let home = PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes()));
    home.is_absolute().then_some(home)
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;

    thread_local! {
        static ROOT: (switchy_fs::standard::temp_dir::TempDir, PathBuf) = {
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let directory = root.path().join("digests");
            super::super::retained::private_directory(&directory).unwrap();
            (root, directory)
        };
    }

    /// This thread's private cache directory. Per thread, not per process: libtest
    /// (`cargo test`, so `cargo llvm-cov test`) runs every test of a binary in one
    /// process, one thread each, and tests that corrupt an image or count anchors must
    /// not see another test's entries or links.
    pub(in super::super) fn isolate() -> PathBuf {
        ROOT.with(|root| root.1.clone())
    }

    /// Copies of one executable take turns; other executables do not wait for them, and a
    /// holder that never finishes only delays the rest.
    #[test]
    fn copies_of_one_executable_take_turns() {
        use std::time::Duration;
        let directory = isolate();
        let turn = |digest: &str, wait| copying_turn_in(&directory, digest, wait);
        let held = turn("a1", Duration::ZERO).unwrap();
        assert!(turn("a1", Duration::from_millis(30)).is_none());
        assert!(turn("b2", Duration::ZERO).is_some());
        std::thread::scope(|scope| {
            let waiting =
                scope.spawn(|| copying_turn_in(&directory, "a1", Duration::from_secs(60)));
            drop(held);
            assert!(waiting.join().unwrap().is_some());
        });
    }

    fn file(bytes: &[u8]) -> (switchy_fs::standard::temp_dir::TempDir, PathBuf) {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, bytes).unwrap();
        (root, path)
    }

    fn counted(path: &Path, calls: &std::cell::Cell<u32>) -> Result<String, String> {
        let directory = isolate();
        let mut file = File::open(path).unwrap();
        digest_in(&directory, &mut file, Identity::of, |_| {
            calls.set(calls.get() + 1);
            Ok(super::super::retained::hex(&switchy_digest::sha256(
                std::fs::read(path).unwrap(),
            )))
        })
    }

    /// Record an entry as if its hash had started well after the file's last
    /// change, then let the coarse timestamp clock move on, so a following change
    /// gets a new status-change time (as the racy rule guarantees in real use).
    pub(in super::super) fn record_later(path: &Path, sha256: &str) {
        let file = File::open(path).unwrap();
        let identity = Identity::of(&file).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        store(&isolate(), &identity, later, sha256);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    #[test]
    fn unchanged_files_are_read_once() {
        let (_root, path) = file(b"one build");
        let calls = std::cell::Cell::new(0);
        let first = counted(&path, &calls).unwrap();
        record_later(&path, &first);
        assert_eq!(counted(&path, &calls).unwrap(), first);
        assert_eq!(counted(&path, &calls).unwrap(), first);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn racily_recorded_entries_are_hashed_again() {
        let (_root, path) = file(b"fresh");
        let calls = std::cell::Cell::new(0);
        // Hashed within the racy window of its own creation: not yet trusted.
        counted(&path, &calls).unwrap();
        counted(&path, &calls).unwrap();
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn writes_permission_changes_and_replacement_invalidate_entries() {
        use std::os::unix::fs::PermissionsExt as _;
        let (root, path) = file(b"original");
        let calls = std::cell::Cell::new(0);
        let original = counted(&path, &calls).unwrap();
        record_later(&path, &original);

        // Same length, rewritten in place.
        std::fs::write(&path, b"modified").unwrap();
        let modified = counted(&path, &calls).unwrap();
        assert_ne!(modified, original);
        assert_eq!(calls.get(), 2);
        record_later(&path, &modified);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(counted(&path, &calls).unwrap(), modified);
        assert_eq!(calls.get(), 3);

        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"replaced").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_ne!(counted(&path, &calls).unwrap(), modified);
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn forged_and_foreign_entries_are_ignored() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_root, path) = file(b"bytes");
        let calls = std::cell::Cell::new(0);
        let sha256 = counted(&path, &calls).unwrap();
        record_later(&path, &sha256);
        let identity = Identity::of(&File::open(&path).unwrap()).unwrap();
        let entry = isolate().join(identity.entry_name());

        // A world-writable entry could have been written by anyone.
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o666)).unwrap();
        counted(&path, &calls).unwrap();
        assert_eq!(calls.get(), 2);

        for forged in [
            "garbage\n".to_owned(),
            identity.line(i128::MAX, "zz"),
            identity.line(i128::MAX, &"a".repeat(65)),
            format!("{} extra", identity.line(i128::MAX, &sha256).trim_end()),
        ] {
            std::fs::remove_file(&entry).ok();
            std::fs::write(&entry, forged).unwrap();
            std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o600)).unwrap();
            counted(&path, &calls).unwrap();
        }
        assert_eq!(calls.get(), 6);

        std::fs::remove_file(&entry).unwrap();
        std::os::unix::fs::symlink(&path, &entry).unwrap();
        counted(&path, &calls).unwrap();
        assert_eq!(calls.get(), 7);
    }

    #[test]
    fn the_default_directory_is_under_the_account_home() {
        let directory = default_directory().unwrap();
        assert!(directory.is_absolute());
        assert!(directory.ends_with("bmux/executable-digests"));
        assert!(directory.starts_with(account_home().unwrap()));
    }

    #[test]
    fn failures_are_not_recorded() {
        let (_root, path) = file(b"bytes");
        let directory = isolate();
        let mut file = File::open(&path).unwrap();
        assert!(
            digest_in(&directory, &mut file, Identity::of, |_| Err(
                "read failed".into()
            ))
            .is_err()
        );
        let identity = Identity::of(&file).unwrap();
        assert!(!directory.join(identity.entry_name()).exists());
    }
}
