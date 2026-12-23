//! A bundle's artifacts, opened and hashed once and held open so later checks need not read
//! them again.
//!
//! A held file is a verdict about bytes, never about a name: what is launched is the open
//! file itself (see [`HeldBundle::companion`]). Size and times are never evidence. That the
//! bytes are still the hashed ones is known only from the kernel: a read lease taken before
//! hashing is broken by any later open for writing, truncation or writable mapping, and such
//! an open waits until this process lets go. Where there is no such lease (another platform
//! or file system, or a file of another user) the bytes are hashed again when it matters.
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_error::{Context as _, Result, bail, ensure};
use switchy_digest::Sha256;

/// Debug executables exceed a gigabyte: large reads amortize system calls.
const READ_BYTES: usize = 1024 * 1024;
/// More readers than this gain nothing: a bundle has two large files.
const MOST_READERS: usize = 4;

/// One artifact, open since before it was hashed.
#[derive(Debug)]
pub(super) struct HeldArtifact {
    /// The resolved path it was opened at.
    path: PathBuf,
    sha256: String,
    file: File,
    /// Whether a lease was taken before hashing.
    leased: bool,
    /// How often its bytes were read.
    #[cfg(test)]
    pub(super) reads: usize,
}

impl HeldArtifact {
    /// Open the regular file at the resolved `path`, not yet verified against `sha256`.
    pub(super) fn open(path: PathBuf, sha256: String) -> Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // `path` was resolved: a link now is a replacement. A pipe must not block.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(&path).context("open bundle artifact")?;
        ensure!(
            file.metadata()?.is_file(),
            "bundle artifact is not a regular file"
        );
        let leased = lease::take(&file);
        Ok(Self {
            path,
            sha256,
            file,
            leased,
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

    fn hash(&mut self) -> Result<()> {
        #[cfg(test)]
        {
            self.reads += 1;
        }
        ensure!(
            file_sha256(&self.file)? == self.sha256,
            "bundle artifact hash mismatch: {}",
            self.path.display()
        );
        Ok(())
    }

    /// Whether the kernel vouches that nothing could write the file since it was hashed.
    fn untouched(&self) -> bool {
        self.leased && lease::holds(&self.file)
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
        #[cfg(not(unix))]
        false
    }

    /// Leave this verified: as it is when the open file is in place and untouched, by
    /// opening and hashing what the path names now otherwise.
    fn refresh(&mut self) -> Result<()> {
        if !self.in_place() {
            ensure!(
                self.path
                    .canonicalize()
                    .is_ok_and(|resolved| resolved == self.path),
                "bundle artifact moved: {}",
                self.path.display()
            );
            let mut now = Self::open(self.path.clone(), self.sha256.clone())?;
            #[cfg(test)]
            {
                now.reads = self.reads;
            }
            now.hash()?;
            *self = now;
            return Ok(());
        }
        if self.untouched() {
            Ok(())
        } else {
            self.hash()
        }
    }
}

/// Hash every artifact against its digest, several files at a time.
pub(super) fn hash_all(artifacts: &mut [HeldArtifact]) -> Result<()> {
    each(artifacts, HeldArtifact::hash)
}

fn each(
    artifacts: &mut [HeldArtifact],
    check: impl Fn(&mut HeldArtifact) -> Result<()> + Sync,
) -> Result<()> {
    let readers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MOST_READERS)
        .min(artifacts.len());
    // Largest first, so no reader is left alone with a large file at the end. Size decides
    // the order only.
    let mut queue: Vec<_> = artifacts.iter_mut().collect();
    queue.sort_by_key(|artifact| {
        std::cmp::Reverse(
            artifact
                .file
                .metadata()
                .map_or(0, |metadata| metadata.len()),
        )
    });
    let queue: Vec<_> = queue.into_iter().map(std::sync::Mutex::new).collect();
    let next = AtomicUsize::new(0);
    let read = || {
        while let Some(artifact) = queue.get(next.fetch_add(1, Ordering::Relaxed)) {
            // Each is taken by one reader, once.
            let mut artifact = artifact
                .lock()
                .map_err(|_| bmux_error::err!("bundle reader failed"))?;
            if let Err(error) = check(&mut artifact) {
                next.store(queue.len(), Ordering::Relaxed);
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
        each(&mut self.artifacts, HeldArtifact::refresh)
    }
}

/// The SHA-256 of all of `file`'s bytes, whatever its read position.
pub(super) fn file_sha256(mut file: &File) -> Result<String> {
    use std::io::Seek as _;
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
