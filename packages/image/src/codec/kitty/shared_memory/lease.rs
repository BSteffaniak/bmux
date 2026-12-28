//! One shared memory object of the operating system, unlinked when dropped.

use std::io;
#[cfg(target_os = "linux")]
use std::io::Write;

#[derive(Debug)]
pub(super) struct Lease {
    #[cfg(target_os = "linux")]
    pub(super) path: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    identity: (u64, u64),
    #[cfg(target_os = "linux")]
    _file: std::fs::File,
    pub(super) name: String,
    pub(super) bytes: usize,
}

impl Lease {
    #[cfg(target_os = "linux")]
    pub(super) fn create(data: &[u8]) -> io::Result<Self> {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut random = [0u8; 24];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("/bmux-kitty-{suffix}");
        let path = std::path::Path::new("/dev/shm").join(&name[1..]);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let metadata = file.metadata()?;
        let mut lease = Self {
            path,
            identity: (metadata.dev(), metadata.ino()),
            _file: file,
            name,
            bytes: data.len(),
        };
        lease._file.write_all(data)?;
        Ok(lease)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn create(data: &[u8]) -> io::Result<Self> {
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // "/bmuxk" and 24 hex digits: 30 bytes, within macOS's 31 (PSHMNAMLEN)
        let mut random = [0u8; 12];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("/bmuxk{suffix}");
        let c_name = std::ffi::CString::new(name.clone()).map_err(io::Error::other)?;
        // SAFETY: c_name is a NUL-terminated name; the mode is passed as the
        // promoted unsigned int that the variadic `shm_open` reads.
        let fd = unsafe {
            libc::shm_open(
                c_name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                libc::c_uint::from(0o600_u16),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: shm_open returned a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // From here, dropping the lease unlinks the object
        let lease = Self {
            name,
            bytes: data.len(),
        };
        let length = libc::off_t::try_from(data.len()).map_err(io::Error::other)?;
        // SAFETY: fd is a live shared memory descriptor owned here.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), length) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if data.is_empty() {
            return Ok(lease);
        }
        // SAFETY: maps the object just sized to data.len() bytes, shared so the
        // terminal reads what is written; the result is checked before use.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                data.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: map is a writable mapping of data.len() bytes that doesn't
        // overlap data, and it is unmapped once and not used after.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), map.cast::<u8>(), data.len());
            libc::munmap(map, data.len());
        }
        Ok(lease)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn create(_data: &[u8]) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Kitty SHM requires Linux or macOS",
        ))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            // No namespace scan. Skip an observed replacement; this is not an
            // atomic identity/unlink operation (see the same-UID threat model).
            // A consumed object normally was already unlinked by the terminal.
            if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
                && metadata.is_file()
                && (metadata.dev(), metadata.ino()) == self.identity
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
        #[cfg(target_os = "macos")]
        {
            // The terminal normally unlinked it already, once read
            if let Ok(name) = std::ffi::CString::new(self.name.as_str()) {
                // SAFETY: name is a NUL-terminated object name.
                unsafe {
                    libc::shm_unlink(name.as_ptr());
                }
            }
        }
    }
}
