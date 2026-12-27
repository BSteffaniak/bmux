//! Loading the bytes of a Kitty transmission a pane's program sent.
//!
//! A transmission's bytes are in its payload (`t=d`), or in a file (`t=f`), temporary file
//! (`t=t`) or shared memory object (`t=s`) the payload names, and may be zlib-compressed
//! (`o=z`). Named media are read the way Kitty reads them: only regular files, never under
//! `/proc`, `/sys` or `/dev`; a temporary file only from a temporary directory and only when its
//! name says it is one (`tty-graphics-protocol`), deleted once read; a shared memory object
//! unlinked once read. Everything is bounded by the caller's byte limit.
//!
//! A file (`t=f`) must hold a PNG: a pane's output can name any file the user can read, and
//! raw pixels would turn a key or token into an image every viewer receives. Every named
//! medium that cannot be used gets the same reply ([`NAMED_MEDIUM_ERROR`]), so the replies do
//! not say whether a path exists, how large it is or whether it is readable.
//!
//! Errors are the reply text Kitty sends for them (`ECODE: message`).

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::model::{KittyMedium, KittyTransmitDetails};

/// The one reply for a named medium (file, temporary file, shared memory) that cannot be used.
pub(crate) const NAMED_MEDIUM_ERROR: &str = "EBADF: cannot read file";

/// The reply for pixels that are not as many as their transmission said.
pub(crate) const SIZE_MISMATCH: &str = "EINVAL: image data does not match its size";

/// The PNG file signature a `t=f` file must start with.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The bytes `data` and `details` describe, decompressed, at most `limit` of them. Compressed
/// data is unpacked no further than `size`, what the pixels it was announced as take, if that is
/// known.
///
/// # Errors
/// Returns the Kitty error reply for a medium that cannot be read, is not allowed, holds more
/// than `limit` bytes, does not decompress, or decompresses to more than `size`.
pub(crate) fn load(
    data: Vec<u8>,
    details: &KittyTransmitDetails,
    limit: usize,
    size: Option<u64>,
) -> Result<Vec<u8>, &'static str> {
    let named = |bytes: Result<Vec<u8>, &'static str>| bytes.map_err(|_| NAMED_MEDIUM_ERROR);
    let bytes = match details.medium {
        KittyMedium::Direct => data,
        KittyMedium::File => {
            named(named_path(&data).and_then(|path| read_file(&path, details, limit, false)))?
        }
        KittyMedium::TempFile => {
            named(named_path(&data).and_then(|path| read_file(&path, details, limit, true)))?
        }
        KittyMedium::SharedMemory => named(read_shared_memory(&data, details, limit))?,
    };
    if details.compressed {
        let size = size.and_then(|size| usize::try_from(size).ok());
        return match size.filter(|size| *size < limit) {
            Some(size) => inflate(&bytes, size, SIZE_MISMATCH),
            None => inflate(&bytes, limit, "EFBIG: image data too large"),
        };
    }
    if bytes.len() > limit {
        return Err("EFBIG: image data too large");
    }
    Ok(bytes)
}

/// The absolute path a payload names.
fn named_path(data: &[u8]) -> Result<PathBuf, &'static str> {
    let path = std::str::from_utf8(data).map_err(|_| "EINVAL: path is not UTF-8")?;
    let path = Path::new(path);
    // simulation-safe: no simulated program names a file
    if !path.is_absolute() {
        return Err("EINVAL: path is not absolute");
    }
    Ok(path.to_path_buf())
}

/// Whether `path` (resolved) is under a directory Kitty never reads from.
fn forbidden(path: &Path) -> bool {
    ["/proc", "/sys", "/dev"]
        .iter()
        .any(|root| path.starts_with(root))
}

/// Whether `path` (resolved) is in a temporary directory.
fn in_temporary_directory(path: &Path) -> bool {
    // simulation-safe: no simulated program names a file
    let mut roots = vec![std::env::temp_dir(), PathBuf::from("/tmp")];
    if cfg!(target_os = "linux") {
        roots.push(PathBuf::from("/dev/shm"));
    }
    roots
        .into_iter()
        // simulation-safe: no simulated program names a file
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| path.starts_with(root))
}

fn read_file(
    path: &Path,
    details: &KittyTransmitDetails,
    limit: usize,
    temporary: bool,
) -> Result<Vec<u8>, &'static str> {
    // simulation-safe: no simulated program names a file
    let resolved = path.canonicalize().map_err(|_| "ENOENT: no such file")?;
    if temporary {
        let named_temporary = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains("tty-graphics-protocol"));
        if !named_temporary || !in_temporary_directory(&resolved) {
            return Err("EPERM: not a temporary file");
        }
    } else if forbidden(&resolved) {
        return Err("EPERM: file not allowed");
    }
    // Only a temporary file may hold raw pixels: it is a handoff the program made for this.
    let bytes = read_regular(&resolved, details, limit, !temporary);
    if temporary && bytes.is_ok() {
        // A temporary file is the program's handoff: it is gone once read.
        // simulation-safe: no simulated program names a file
        let _ = std::fs::remove_file(&resolved);
    }
    bytes
}

/// Read a regular file at `path` from `details.offset`, `details.size` bytes (or to its end),
/// at most `limit` bytes; with `require_png`, only when they start with the PNG signature.
fn read_regular(
    path: &Path,
    details: &KittyTransmitDetails,
    limit: usize,
    require_png: bool,
) -> Result<Vec<u8>, &'static str> {
    // Never open anything but a regular file: opening a FIFO would wait for a writer.
    // simulation-safe: no simulated program names a file
    if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err("EINVAL: not a regular file");
    }
    // simulation-safe: no simulated program names a file
    let mut file = std::fs::File::open(path).map_err(|_| "ENOENT: cannot open file")?;
    let metadata = file.metadata().map_err(|_| "EBADF: cannot inspect file")?;
    if !metadata.is_file() {
        return Err("EINVAL: not a regular file");
    }
    if details.offset > 0 {
        file.seek(SeekFrom::Start(details.offset))
            .map_err(|_| "EINVAL: offset beyond the file")?;
    }
    let wanted = details.size.unwrap_or(u64::MAX);
    if wanted > u64::try_from(limit).unwrap_or(u64::MAX) && details.size.is_some() {
        return Err("EFBIG: image data too large");
    }
    let mut bytes = Vec::new();
    file.take(wanted.min(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1)))
        .read_to_end(&mut bytes)
        .map_err(|_| "EBADF: cannot read file")?;
    if bytes.len() > limit {
        return Err("EFBIG: image data too large");
    }
    if require_png && !bytes.starts_with(PNG_SIGNATURE) {
        return Err("EINVAL: not a PNG file");
    }
    if details
        .size
        .is_some_and(|size| u64::try_from(bytes.len()).ok() != Some(size))
    {
        return Err("EINVAL: file shorter than its size");
    }
    Ok(bytes)
}

/// Read and unlink the POSIX shared memory object a payload names. On Linux shared memory
/// objects are files under `/dev/shm`; elsewhere this build does not read them, and a program
/// falls back to another medium.
fn read_shared_memory(
    data: &[u8],
    details: &KittyTransmitDetails,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let name = std::str::from_utf8(data).map_err(|_| "EINVAL: name is not UTF-8")?;
    let name = name.strip_prefix('/').unwrap_or(name);
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err("EINVAL: bad shared memory name");
    }
    if !cfg!(target_os = "linux") {
        return Err("EINVAL: shared memory transmission is not supported");
    }
    let path = Path::new("/dev/shm").join(name);
    let bytes = read_regular(&path, details, limit, false)?;
    // The object is the program's handoff, consumed once read. One that could not be read is
    // left alone: the name may be another program's object.
    // simulation-safe: no simulated program names a file
    let _ = std::fs::remove_file(&path);
    Ok(bytes)
}

/// Decompress zlib `bytes`, at most `limit` bytes of output: `more` is the error for more.
fn inflate(bytes: &[u8], limit: usize, more: &'static str) -> Result<Vec<u8>, &'static str> {
    switchy_deflate::decompress(switchy_deflate::Format::Zlib, bytes, limit).map_err(|error| {
        match error {
            switchy_deflate::InflateError::Limit => more,
            _ => "EINVAL: bad zlib data",
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{NAMED_MEDIUM_ERROR, PNG_SIGNATURE, SIZE_MISMATCH};
    use crate::model::{KittyMedium, KittyTransmitDetails};

    /// Data of no announced size.
    fn load(
        data: Vec<u8>,
        details: &KittyTransmitDetails,
        limit: usize,
    ) -> Result<Vec<u8>, &'static str> {
        super::load(data, details, limit, None)
    }

    fn details(medium: KittyMedium) -> KittyTransmitDetails {
        KittyTransmitDetails {
            medium,
            ..KittyTransmitDetails::default()
        }
    }

    fn temporary(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("{name}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn direct_and_compressed_payloads_load_within_the_limit() {
        assert_eq!(
            load(b"abc".to_vec(), &details(KittyMedium::Direct), 3),
            Ok(b"abc".to_vec())
        );
        assert!(load(b"abcd".to_vec(), &details(KittyMedium::Direct), 3).is_err());
        let compressed = switchy_deflate::compress(
            switchy_deflate::Format::Zlib,
            switchy_deflate::Level::Balanced,
            &[7; 100],
        );
        let zlib = KittyTransmitDetails {
            compressed: true,
            ..details(KittyMedium::Direct)
        };
        assert_eq!(load(compressed.clone(), &zlib, 100), Ok(vec![7; 100]));
        assert_eq!(
            load(compressed.clone(), &zlib, 99),
            Err("EFBIG: image data too large")
        );
        let sized = |size| super::load(compressed.clone(), &zlib, 100, Some(size));
        assert_eq!(sized(100), Ok(vec![7; 100]));
        assert_eq!(sized(99), Err(SIZE_MISMATCH));
        assert_eq!(sized(0), Err(SIZE_MISMATCH));
        assert_eq!(
            super::load(compressed.clone(), &zlib, 99, Some(100)),
            Err("EFBIG: image data too large"),
            "the limit comes first"
        );
        assert_eq!(
            load(b"not zlib".to_vec(), &zlib, 100),
            Err("EINVAL: bad zlib data")
        );
    }

    #[test]
    fn files_are_read_from_their_offset_and_temporary_files_are_consumed() {
        let png = [PNG_SIGNATURE, b"0123456789"].concat();
        let file = temporary("bmux-kitty-file", &png);
        let path = file.to_str().unwrap().as_bytes().to_vec();
        assert_eq!(
            load(path.clone(), &details(KittyMedium::File), 64),
            Ok(png.clone())
        );
        let ranged = KittyTransmitDetails {
            size: Some(12),
            offset: 0,
            ..details(KittyMedium::File)
        };
        assert_eq!(load(path.clone(), &ranged, 64), Ok(png[..12].to_vec()));
        assert!(file.exists(), "a file is the program's own");
        assert_eq!(
            load(path.clone(), &details(KittyMedium::TempFile), 64),
            Err(NAMED_MEDIUM_ERROR),
            "a temporary file must say it is one"
        );
        std::fs::remove_file(&file).unwrap();

        let handoff = temporary("bmux-tty-graphics-protocol", b"pixels");
        let path = handoff.to_str().unwrap().as_bytes().to_vec();
        assert_eq!(
            load(path, &details(KittyMedium::TempFile), 64),
            Ok(b"pixels".to_vec())
        );
        assert!(!handoff.exists(), "a temporary file is deleted once read");
    }

    #[test]
    fn named_media_outside_what_kitty_reads_are_refused_alike() {
        let file = details(KittyMedium::File);
        // A file that is not a PNG is refused whatever its size, before `S` is compared:
        // replies never tell an existing, sized or readable file from a missing one.
        let secret = temporary("bmux-kitty-secret", b"-----BEGIN OPENSSH PRIVATE KEY-----");
        let secret_path = secret.to_str().unwrap().as_bytes().to_vec();
        let sized = KittyTransmitDetails {
            size: Some(35),
            ..details(KittyMedium::File)
        };
        let directory = std::env::temp_dir().canonicalize().unwrap();
        for (path, details) in [
            (secret_path.clone(), &file),
            (secret_path, &sized),
            (b"relative/path".to_vec(), &file),
            (b"/nonexistent/bmux-kitty".to_vec(), &file),
            (b"/dev/null".to_vec(), &file),
            (directory.to_str().unwrap().as_bytes().to_vec(), &file),
            (b"/a/b".to_vec(), &details(KittyMedium::SharedMemory)),
        ] {
            assert_eq!(load(path, details, 64), Err(NAMED_MEDIUM_ERROR));
        }
        std::fs::remove_file(&secret).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let fifo = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("bmux-kitty-fifo-{}", std::process::id()));
        let _ = std::fs::remove_file(&fifo);
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .is_ok_and(|status| status.success())
        );
        assert_eq!(
            load(
                fifo.to_str().unwrap().as_bytes().to_vec(),
                &details(KittyMedium::File),
                64
            ),
            Err(NAMED_MEDIUM_ERROR)
        );
        std::fs::remove_file(&fifo).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_memory_objects_are_read_and_unlinked() {
        let name = format!("bmux-kitty-intake-{}", std::process::id());
        let path = std::path::Path::new("/dev/shm").join(&name);
        std::fs::write(&path, b"shared").unwrap();
        assert_eq!(
            load(
                format!("/{name}").into_bytes(),
                &details(KittyMedium::SharedMemory),
                64
            ),
            Ok(b"shared".to_vec())
        );
        assert!(!path.exists());
    }
}
