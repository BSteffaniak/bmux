//! What a host takes from the operating system.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // This is the way to it.

use std::ffi::OsStr;
use std::io::{self, IsTerminal as _, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bmux_js_resolve::FileKind;

/// An output stream of the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Out,
    /// Standard error.
    Err,
}

/// The operating system as a host sees it, so tests can capture output and control time.
pub trait System {
    /// Writes `bytes` to `stream` and flushes it.
    ///
    /// # Errors
    ///
    /// * The stream cannot be written to (its reader is gone, for one).
    fn write(&self, stream: Stream, bytes: &[u8]) -> io::Result<()>;

    /// The text of a file.
    ///
    /// # Errors
    ///
    /// * The file cannot be read or is not UTF-8.
    fn read(&self, path: &Path) -> io::Result<String>;

    /// The start of a file: all of it, or its first `limit` bytes.
    ///
    /// # Errors
    ///
    /// * The file cannot be read.
    fn read_start(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>>;

    /// What `path` leads to, with symbolic links followed; `None` if that is nothing.
    fn kind(&self, path: &Path) -> Option<FileKind>;

    /// The absolute path of an existing file, with symbolic links resolved.
    ///
    /// # Errors
    ///
    /// * The file does not exist or cannot be reached.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;

    /// What the symbolic link `path` holds; `None` if it is none.
    fn link(&self, path: &Path) -> Option<PathBuf>;

    /// Milliseconds since the Unix epoch (`Date.now()`).
    fn wall_ms(&self) -> f64;

    /// Time since the system object was made; never goes back.
    fn elapsed(&self) -> Duration;

    /// Waits for `duration`.
    fn sleep(&self, duration: Duration);

    /// Whether standard input (0), output (1) or error (2) is a terminal.
    fn is_terminal(&self, _number: i32) -> bool {
        false
    }

    /// Fills `bytes` with random ones, fit for keys.
    ///
    /// # Errors
    ///
    /// * The system has none.
    fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()> {
        crate::machine::os::fill_random(bytes)
    }

    /// Where `Math.random()` starts.
    fn random_seed(&self) -> u64;

    /// The IANA name of the local time zone, when it is known.
    fn time_zone(&self) -> Option<String>;
}

/// The process's own operating system.
#[derive(Debug)]
pub struct NativeSystem {
    start: Instant,
}

impl NativeSystem {
    /// A system whose clock starts now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for NativeSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl System for NativeSystem {
    fn write(&self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        fn all(mut to: impl Write, bytes: &[u8]) -> io::Result<()> {
            to.write_all(bytes)?;
            to.flush()
        }
        match stream {
            Stream::Out => all(io::stdout().lock(), bytes),
            Stream::Err => all(io::stderr().lock(), bytes),
        }
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn read_start(&self, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let limit = u64::try_from(limit).unwrap_or(u64::MAX);
        std::fs::File::open(path)?
            .take(limit)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn kind(&self, path: &Path) -> Option<FileKind> {
        let data = std::fs::metadata(path).ok()?;
        Some(if data.is_dir() {
            FileKind::Directory
        } else {
            FileKind::File
        })
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        real_path(path)
    }

    fn link(&self, path: &Path) -> Option<PathBuf> {
        std::fs::read_link(path).ok()
    }

    fn wall_ms(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor())
    }

    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn is_terminal(&self, number: i32) -> bool {
        match number {
            0 => io::stdin().is_terminal(),
            1 => io::stdout().is_terminal(),
            2 => io::stderr().is_terminal(),
            _ => false,
        }
    }

    fn random_seed(&self) -> u64 {
        use std::hash::{BuildHasher, Hasher};
        // Keyed by the operating system's entropy.
        std::hash::RandomState::new().build_hasher().finish()
    }

    fn time_zone(&self) -> Option<String> {
        if let Some(zone) = std::env::var("TZ").ok().filter(|z| !z.is_empty()) {
            return Some(zone.trim_start_matches(':').to_string());
        }
        // The file is a link into the zone database, whose paths are zone names.
        let path = std::fs::canonicalize("/etc/localtime").ok()?;
        let path = path.to_str()?;
        let (_, zone) = path.split_once("/zoneinfo/")?;
        Some(zone.to_string())
    }
}

/// [`System::canonicalize`] of the process's own system, from any thread.
pub fn real_path(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(usual_path)
}

/// `path` as people, URLs and Node write it: on Windows without `\\?\`, if that names the same. A
/// process can get such a path as its working directory from the one that started it.
#[must_use]
#[cfg_attr(not(windows), allow(clippy::missing_const_for_fn))] // There it changes nothing.
pub fn usual_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = path.to_str().and_then(as_usual) {
        return path.into();
    }
    path
}

/// The verbatim path of Windows (`\\?\C:\...`, `\\?\UNC\server\...`), which is what that calls the
/// real path, as people, URLs and Node write it. `None` if that would name another file.
#[cfg(any(windows, test))]
fn as_usual(path: &str) -> Option<String> {
    let path = path.strip_prefix(r"\\?\")?;
    let (start, names) = match path.strip_prefix(r"UNC\") {
        Some(share) => (r"\\", share),
        None if path.get(1..3) == Some(r":\") => path.split_at(3),
        None => return None,
    };
    // Nothing follows the last separator of `C:\`.
    let whole = names.strip_suffix('\\').unwrap_or(names);
    let mut each = whole.split('\\').map(OsStr::new);
    (whole.is_empty() || each.all(is_plain_name)).then(|| format!("{start}{names}"))
}

/// Whether Windows takes `name` for the name of a file as it stands, in every kind of path. In
/// verbatim paths, `a/../b`, `a.` and `nul` are names; elsewhere, they mean something else.
pub fn is_plain_name(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    let has_meaning = |byte: &u8| *byte < b' ' || br#"/\:*?"<>|"#.contains(byte);
    if matches!(name.last(), None | Some(b'.' | b' ')) || name.iter().any(has_meaning) {
        return false;
    }
    // Devices are found in every directory, with any extension.
    let device = name.split(|&byte| byte == b'.').next().unwrap_or(name);
    let device = device.trim_ascii_end().to_ascii_uppercase();
    let port = device.strip_prefix(b"COM");
    let is_port = match port.or_else(|| device.strip_prefix(b"LPT")) {
        // Also the digits `¹`, `²` and `³`.
        Some([digit]) => digit.is_ascii_digit(),
        Some(digit) => matches!(digit, [0xc2, 0xb2 | 0xb3 | 0xb9]),
        None => false,
    };
    let others: [&[u8]; 6] = [b"CON", b"PRN", b"AUX", b"NUL", b"CONIN$", b"CONOUT$"];
    !is_port && !others.contains(&&*device)
}

#[cfg(test)]
mod tests {
    use super::{as_usual, is_plain_name};

    #[test]
    fn verbatim_paths_are_written_as_usual_if_that_is_the_same() {
        for (path, usual) in [
            (r"\\?\C:\", Some(r"C:\")),
            (r"\\?\C:\a b\c.js", Some(r"C:\a b\c.js")),
            (r"\\?\UNC\server\share\a", Some(r"\\server\share\a")),
            (r"\\?\UNC\server\share\", Some(r"\\server\share\")),
            (r"\\?\C:\a.\b", None),
            (r"\\?\C:\a\b ", None),
            (r"\\?\C:\a\..\b", None),
            (r"\\?\C:\a/../b", None),
            (r"\\?\C:\a\nul", None),
            (r"\\?\UNC\.\C:\a", None),
            (r"\\?\UNC\?\C:\a", None),
            (r"\\?\Volume{1}\a", None),
            (r"\\.\C:\a", None),
            (r"C:\a", None),
        ] {
            assert_eq!(as_usual(path).as_deref(), usual, "{path}");
        }
    }

    #[test]
    fn names_that_windows_reads_otherwise_are_not_plain() {
        for name in [
            "a", ".a", "a b.c", "\u{e9}", "console", "com", "com10", "nul1", "a.nul",
        ] {
            assert!(is_plain_name(name.as_ref()), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            "...",
            "a.",
            "a ",
            ".. ",
            "a/b",
            r"a\b",
            "in/../out",
            "c:x",
            "a:b",
            "a?",
            "a\n",
            "nul",
            "NUL.txt",
            "nul .x",
            "Com1",
            "lpt9.a.b",
            "com\u{b9}",
            "aux",
            "conin$",
        ] {
            assert!(!is_plain_name(name.as_ref()), "{name:?}");
        }
    }
}
