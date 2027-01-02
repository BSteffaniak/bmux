//! A bundle's artifacts, opened and hashed once and held open so later checks need not read
//! them again.
//!
//! A held file is a verdict about bytes, never about a name: what is launched is the open
//! file itself (see [`HeldBundle::companion`]). Size and times are never evidence. That the
//! bytes are still the hashed ones is known only from the kernel: a read lease taken before
//! hashing is broken by any later open for writing, truncation or writable mapping, and such
//! an open waits until this process lets go. Where there is no such lease (another platform
//! or file system, or a file of another user) the bytes are hashed again when it matters.
//!
//! On Windows nobody can write, rename or replace a file while it is held here. So the
//! companion started by its path is the verified one for as long as the bundle is held.
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_error::{Context as _, Result, bail, ensure};
use switchy_digest::Sha256;

use super::{BundleArtifact, Pieces};

/// Debug executables exceed a gigabyte: large reads amortize system calls.
const READ_BYTES: usize = 1024 * 1024;
/// Enough for a release bundle to take less time than opening the window does.
const MOST_READERS: usize = 8;

/// One artifact, open since before it was hashed.
#[derive(Debug)]
pub(super) struct HeldArtifact {
    /// The resolved path it was opened at.
    path: PathBuf,
    sha256: String,
    /// What its bytes are verified against instead of `sha256`.
    pieces: Option<Pieces>,
    file: File,
    /// Whether a lease was taken before hashing.
    leased: bool,
    /// Whether the open file was read and holds the listed bytes.
    verified: bool,
    /// How often its bytes were read.
    #[cfg(test)]
    pub(super) reads: usize,
}

impl HeldArtifact {
    /// Open `artifact`'s regular file at the resolved `path`, not yet verified.
    pub(super) fn open(path: PathBuf, artifact: &BundleArtifact) -> Result<Self> {
        Self::open_as(path, artifact.sha256.clone(), artifact.pieces.clone())
    }

    fn open_as(path: PathBuf, sha256: String, pieces: Option<Pieces>) -> Result<Self> {
        // `path` was resolved: a link now is a replacement.
        #[cfg(windows)]
        let file = bmux_windows_launch::files::open_unchanging(&path);
        #[cfg(not(windows))]
        let file = {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                // A pipe must not block.
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            options.open(&path)
        };
        let file = file.context("open bundle artifact")?;
        ensure!(
            file.metadata()?.is_file(),
            "bundle artifact is not a regular file"
        );
        let leased = lease::take(&file);
        Ok(Self {
            path,
            sha256,
            pieces,
            file,
            leased,
            verified: false,
            #[cfg(test)]
            reads: 0,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    // Only Linux executes the open file.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) const fn file(&self) -> &File {
        &self.file
    }

    /// Whether the file was verified, and the kernel vouches that nothing could write it since.
    fn untouched(&self) -> bool {
        self.verified && self.leased && lease::holds(&self.file)
    }

    /// Whether the path still leads, without links, to the open file.
    fn in_place(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // An open file's inode number is not reused, so this compares identities.
            self.path
                .canonicalize()
                .is_ok_and(|resolved| resolved == self.path)
                && std::fs::symlink_metadata(&self.path)
                    .ok()
                    .zip(self.file.metadata().ok())
                    .is_some_and(|(named, open)| {
                        named.dev() == open.dev() && named.ino() == open.ino()
                    })
        }
        #[cfg(windows)]
        {
            self.path
                .canonicalize()
                .is_ok_and(|resolved| resolved == self.path)
                && bmux_windows_launch::files::names(&self.path, &self.file)
        }
        #[cfg(not(any(unix, windows)))]
        false
    }

    /// Open what the path names now, if that is another file than the open one.
    fn reopen(&mut self) -> Result<()> {
        if !self.in_place() {
            ensure!(
                self.path
                    .canonicalize()
                    .is_ok_and(|resolved| resolved == self.path),
                "bundle artifact moved: {}",
                self.path.display()
            );
            #[cfg(test)]
            let reads = self.reads;
            *self = Self::open_as(self.path.clone(), self.sha256.clone(), self.pieces.clone())?;
            #[cfg(test)]
            {
                self.reads = reads;
            }
        }
        Ok(())
    }

    /// Require that `other` holds the bytes listed for this artifact.
    pub(super) fn verify_other(&self, other: &File) -> Result<()> {
        read_all(self.reads_of(other)?)
    }

    /// What to read of `file` to know that it holds the bytes listed for this artifact.
    fn reads_of<'a>(&'a self, file: &'a File) -> Result<Vec<Read<'a>>> {
        let length = file.metadata().context("inspect bundle artifact")?.len();
        let read = |piece, length, sha256| Read {
            file,
            path: &self.path,
            piece,
            length,
            sha256,
        };
        let Some(pieces) = &self.pieces else {
            return Ok(vec![read(None, length, &self.sha256)]);
        };
        ensure!(
            length == pieces.length,
            "bundle artifact length mismatch: {}",
            self.path.display()
        );
        Ok(pieces
            .ranges()
            .map(|(offset, length, sha256)| read(Some(offset), length, sha256))
            .collect())
    }
}

/// One stretch of a file to hash.
struct Read<'a> {
    file: &'a File,
    path: &'a Path,
    /// Where the piece begins. Without, all of the file is read, to its end.
    piece: Option<u64>,
    length: u64,
    sha256: &'a str,
}

impl Read<'_> {
    fn verify(&self) -> Result<()> {
        let sha256 = match self.piece {
            Some(offset) => piece_sha256(self.file, offset, self.length)?,
            None => file_sha256(self.file)?,
        };
        ensure!(
            sha256 == self.sha256,
            "bundle artifact hash mismatch: {}",
            self.path.display()
        );
        Ok(())
    }
}

/// Read all of `artifacts` and require the listed bytes.
pub(super) fn hash_all<'a>(
    artifacts: impl IntoIterator<Item = &'a mut HeldArtifact>,
) -> Result<()> {
    let mut artifacts: Vec<_> = artifacts.into_iter().collect();
    let mut reads = Vec::new();
    for artifact in &mut artifacts {
        // Should any fail, none of them counts.
        artifact.verified = false;
        #[cfg(test)]
        {
            artifact.reads += 1;
        }
    }
    for artifact in &artifacts {
        reads.extend(artifact.reads_of(&artifact.file)?);
    }
    read_all(reads)?;
    for artifact in artifacts {
        artifact.verified = true;
    }
    Ok(())
}

/// Verify every one of `reads`, several at a time.
fn read_all(mut reads: Vec<Read>) -> Result<()> {
    let readers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MOST_READERS)
        .min(reads.len());
    // Largest first, so no reader is left alone with a large file at the end. The length
    // decides the order only.
    reads.sort_by_key(|read| std::cmp::Reverse(read.length));
    let next = AtomicUsize::new(0);
    let read = || {
        while let Some(read) = reads.get(next.fetch_add(1, Ordering::Relaxed)) {
            if let Err(error) = read.verify() {
                next.store(reads.len(), Ordering::Relaxed);
                return Err(error);
            }
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let others: Vec<_> = (1..readers)
            .map(|_| std::thread::Builder::new().spawn_scoped(scope, read))
            .collect();
        let mut result = read();
        // A reader that could not start leaves its share to the others.
        for other in others.into_iter().flatten() {
            let read = other
                .join()
                .unwrap_or_else(|_| bail!("bundle reader failed"));
            result = result.and(read);
        }
        result
    })
}

/// The files of a verified bundle, held open.
#[derive(Debug)]
pub(super) struct HeldBundle {
    pub(super) manifest: PathBuf,
    /// The digest of the manifest they were verified against.
    pub(super) artifact_set_sha256: String,
    pub(super) artifacts: Vec<HeldArtifact>,
    /// Which one is the companion.
    // Only Linux executes the open file.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) companion: usize,
}

impl HeldBundle {
    // Only Linux executes the open file.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn companion(&self) -> &HeldArtifact {
        &self.artifacts[self.companion]
    }

    /// Require that the manifest is unchanged and every artifact path still leads to bytes
    /// with their digest, reading only files that may have changed.
    pub(super) fn refresh(&mut self) -> Result<()> {
        ensure!(
            super::read_manifest(&self.manifest)?.1 == self.artifact_set_sha256,
            "companion bundle changed after it was verified"
        );
        for artifact in &mut self.artifacts {
            artifact.reopen()?;
        }
        hash_all(
            self.artifacts
                .iter_mut()
                .filter(|artifact| !artifact.untouched()),
        )
    }
}

/// Read from `offset`, whatever the file's one read position, which all readers share.
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buffer, offset);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buffer, offset);
}

/// The SHA-256 of `length` bytes of `file` from `offset`, or of what is left of it there.
fn piece_sha256(file: &File, mut offset: u64, mut length: u64) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; READ_BYTES];
    while length > 0 {
        let most = usize::try_from(length).map_or(READ_BYTES, |length| length.min(READ_BYTES));
        let count = match read_at(file, &mut buffer[..most], offset) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("hash executable/artifact"),
        };
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        offset += count as u64;
        length -= count as u64;
    }
    Ok(super::hex_digest(&digest.finalize()))
}

/// The SHA-256 of all of `file`'s bytes, whatever its read position.
pub(super) fn file_sha256(mut file: &File) -> Result<String> {
    use std::io::{Read as _, Seek as _};
    file.rewind().context("hash executable/artifact")?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; READ_BYTES];
    loop {
        let count = match file.read(&mut buffer) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("hash executable/artifact"),
        };
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(super::hex_digest(&digest.finalize()))
}

/// Read leases: the kernel's word that a file is open for writing nowhere.
#[cfg(target_os = "linux")]
mod lease {
    use std::fs::File;
    use std::os::fd::AsRawFd as _;

    /// `fcntl.h`: which signal reports a lease being broken.
    const F_SETSIG: libc::c_int = 10;
    /// File systems whose every write goes through this kernel's open files, by `statfs`
    /// magic: ext2 to ext4, btrfs, XFS, F2FS and tmpfs. Not network or stacked ones, whose
    /// files can change underneath.
    const LOCAL: [u32; 5] = [0xef53, 0x9123_683e, 0x5846_5342, 0xf2f5_2010, 0x0102_1994];

    fn local(file: &File) -> bool {
        let mut status = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: a borrowed open descriptor and writable storage of the right type, read
        // only after success.
        let magic = unsafe {
            if libc::fstatfs(file.as_raw_fd(), status.as_mut_ptr()) != 0 {
                return false;
            }
            status.assume_init().f_type
        };
        // The type's width and sign differ between targets; the magics are 32 bits.
        LOCAL
            .iter()
            .any(|local| i64::from(*local) == magic as i64 & 0xffff_ffff)
    }

    /// Take a read lease on `file`. It fails if the file is open for writing anywhere, and
    /// is held until every copy of the descriptor is closed.
    pub(super) fn take(file: &File) -> bool {
        let descriptor = file.as_raw_fd();
        // SAFETY: fcntl on a borrowed open descriptor with integer arguments. The default
        // signal, SIGIO, would end this process; SIGURG is ignored unless handled.
        local(file)
            && unsafe {
                libc::fcntl(descriptor, F_SETSIG, libc::SIGURG) == 0
                    && libc::fcntl(
                        descriptor,
                        libc::F_SETLEASE,
                        libc::c_int::from(libc::F_RDLCK),
                    ) == 0
            }
    }

    /// Whether the lease is intact: nobody opened the file for writing since [`take`], or is
    /// waiting to.
    pub(super) fn holds(file: &File) -> bool {
        // SAFETY: fcntl on a borrowed open descriptor, without a pointer.
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) == libc::c_int::from(libc::F_RDLCK)
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod lease {
    use std::fs::File;

    pub(super) const fn take(_: &File) -> bool {
        false
    }
    pub(super) const fn holds(_: &File) -> bool {
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
impl HeldArtifact {
    pub(super) fn leased(&self) -> bool {
        self.untouched()
    }
    /// As on a file system without leases.
    pub(super) fn forget_lease(&mut self) {
        use std::os::fd::AsRawFd as _;
        // SAFETY: fcntl on a borrowed open descriptor with integer arguments.
        unsafe {
            libc::fcntl(
                self.file.as_raw_fd(),
                libc::F_SETLEASE,
                libc::c_int::from(libc::F_UNLCK),
            );
        }
        self.leased = false;
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) mod tests;
