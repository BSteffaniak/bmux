//! Files nobody else can take or change while they are open, and which file is which.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, HANDLE, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, VOLUME_NAME_NT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// How long a file somebody else has open is asked for again: a virus scanner holds new
/// files for a moment.
const PATIENCE: Duration = Duration::from_secs(2);
const PAUSE: Duration = Duration::from_millis(20);

/// Whether an open failed only because somebody else has the file open.
#[must_use]
pub fn is_in_use(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.cast_signed())
}

/// Open `path`, creating it if it is missing, as the only one who has it open. `None` if
/// anybody else has.
///
/// It stays taken until the last copy of the handle is closed, in whatever process that is:
/// a program that inherits one keeps the file taken after its starter has ended. (A lock on
/// a file, in contrast, belongs to the process that took it and is not inherited.)
///
/// # Errors
/// Whatever else keeps the file from being opened.
pub fn take(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        // A link is opened itself rather than followed.
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if is_in_use(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Open `path` for reading so that, while it is open, nobody can write, rename, replace or
/// delete it. It fails if somebody has it open for one of these, after trying for a moment.
///
/// # Errors
/// The file is missing, is a link, or is in use by a writer.
pub fn open_unchanging(path: &Path) -> io::Result<File> {
    let started = Instant::now();
    loop {
        let opened = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path);
        match opened {
            Err(error) if is_in_use(&error) && started.elapsed() < PATIENCE => {
                std::thread::sleep(PAUSE);
            }
            opened => {
                let file = opened?;
                if !file.metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a regular file",
                    ));
                }
                return Ok(file);
            }
        }
    }
}

/// What tells an open file from every other on this computer, for as long as it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    volume: u32,
    index: u64,
}

/// The identity of the open `file`.
///
/// # Errors
/// The file system does not tell.
pub fn identity(file: &File) -> io::Result<Identity> {
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open and the output writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Identity {
        volume: information.dwVolumeSerialNumber,
        index: (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow),
    })
}

/// Whether `path` names, without following a link, the open `file`.
#[must_use]
pub fn names(path: &Path, file: &File) -> bool {
    // Without any access wanted this conflicts with nobody, even with `take`.
    OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .and_then(|named| Ok(identity(&named)? == identity(file)?))
        .unwrap_or(false)
}

/// Whether the open `file` is the one this process's program was loaded from, by the name
/// the kernel has for each now. A program that was renamed away for another to take its
/// name is not that other file.
///
/// # Errors
/// The kernel does not tell one of the names.
pub fn is_running_program(file: &File) -> io::Result<bool> {
    // SAFETY: a null name means this process's program; the handle needs no release.
    let program = unsafe { GetModuleHandleW(null()) };
    let running = name(|buffer, length| {
        // SAFETY: `program` is an address in this process, and `buffer` holds `length`
        // writable units.
        unsafe { K32GetMappedFileNameW(GetCurrentProcess(), program.cast_const(), buffer, length) }
    })?;
    let handle: HANDLE = file.as_raw_handle();
    let opened = name(|buffer, length| {
        // SAFETY: the handle is open, and `buffer` holds `length` writable units.
        unsafe { GetFinalPathNameByHandleW(handle, buffer, length, VOLUME_NAME_NT) }
    })?;
    Ok(running == opened)
}

/// What `ask` writes into a buffer: it returns the length, which is the buffer's or more if
/// that was too small.
fn name(ask: impl Fn(*mut u16, u32) -> u32) -> io::Result<Vec<u16>> {
    let mut length = MAX_PATH;
    loop {
        let mut buffer = vec![0_u16; length as usize];
        let written = ask(buffer.as_mut_ptr(), length);
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        // The one call says how much it needs, the other cuts the name off, with or without
        // its end.
        if written < length - 1 {
            buffer.truncate(written as usize);
            return Ok(buffer);
        }
        if length > 64 * 1024 {
            return Err(io::Error::other("a file's name is too long"));
        }
        length = length.max(written).saturating_mul(2);
    }
}

/// `path` as every program reads it: `C:\...` rather than the `\\?\C:\...` that
/// `canonicalize` gives, which many programs do not understand. A path that would name
/// another file, or none, without that prefix stays as it is.
#[must_use]
pub fn path_for_programs(path: &Path) -> PathBuf {
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    path.to_str()
        .and_then(|path| path.strip_prefix(r"\\?\"))
        .filter(|path| path.get(1..3) == Some(r":\"))
        .map(PathBuf::from)
        .filter(|usual| real(usual).is_some_and(|usual| Some(usual) == real(path)))
        .unwrap_or_else(|| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_file_is_nobody_elses_until_its_last_copy_closes() {
        let root = bmux_test_tmp::FixtureDir::create("launch-take").unwrap();
        let path = root.path().join("claim");
        let first = take(&path).unwrap().expect("free");
        assert!(take(&path).unwrap().is_none());
        assert!(is_in_use(&File::open(&path).unwrap_err()));
        // It can be looked at, though.
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert!(names(&path, &first));
        let copy = first.try_clone().unwrap();
        drop(first);
        assert!(take(&path).unwrap().is_none());
        drop(copy);
        assert!(take(&path).unwrap().is_some());
    }

    #[test]
    fn a_file_opened_unchanging_cannot_be_written_renamed_or_deleted() {
        let root = bmux_test_tmp::FixtureDir::create("launch-unchanging").unwrap();
        let path = root.path().join("program");
        std::fs::write(&path, b"bytes").unwrap();
        let held = open_unchanging(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"bytes");
        assert!(std::fs::write(&path, b"other").is_err());
        assert!(std::fs::rename(&path, root.path().join("away")).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        let other = root.path().join("other");
        std::fs::write(&other, b"other").unwrap();
        assert!(std::fs::rename(&other, &path).is_err());
        assert!(names(&path, &held));
        assert!(!names(&other, &held));
        drop(held);
        // Nor is it opened while somebody writes it.
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(is_in_use(&open_unchanging(&path).unwrap_err()));
        drop(writer);
        open_unchanging(&path).unwrap();
    }

    #[test]
    fn paths_lose_the_prefix_only_where_they_stay_the_same() {
        let root = bmux_test_tmp::FixtureDir::create("launch-paths").unwrap();
        let real = root.path().canonicalize().unwrap();
        let usual = path_for_programs(&real);
        assert!(!usual.to_str().unwrap().starts_with(r"\\?\"), "{usual:?}");
        assert_eq!(usual.canonicalize().unwrap(), real);
        let missing = real.join("missing");
        assert_eq!(path_for_programs(&missing), missing);
        // Only the long form names it.
        let dotted = real.join("dotted.");
        std::fs::create_dir(&dotted).unwrap();
        assert_eq!(path_for_programs(&dotted), dotted);
        std::fs::remove_dir(&dotted).unwrap();
    }

    /// Runs in a copy of this program, which the test below starts.
    #[test]
    fn child_says_which_file_it_runs() {
        let Some(path) = std::env::var_os("BMUX_LAUNCH_TEST_PROGRAM") else {
            return;
        };
        let path = PathBuf::from(path);
        let own = open_unchanging(&path).unwrap();
        assert!(is_running_program(&own).unwrap());
        drop(own);
        // A running program can be renamed, and another file can take its name.
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        std::fs::copy(path.with_extension("old"), &path).unwrap();
        let impostor = open_unchanging(&path).unwrap();
        assert!(!is_running_program(&impostor).unwrap());
        println!("the child checked");
    }

    #[test]
    fn a_program_that_took_the_running_ones_name_is_told_apart() {
        let root = bmux_test_tmp::FixtureDir::create("launch-program").unwrap();
        let program = root.path().join("program.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        let output = std::process::Command::new(&program)
            .args([
                "--exact",
                "--nocapture",
                "files::tests::child_says_which_file_it_runs",
            ])
            .env("BMUX_LAUNCH_TEST_PROGRAM", &program)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(said.contains("the child checked"), "{said}");
    }
}
