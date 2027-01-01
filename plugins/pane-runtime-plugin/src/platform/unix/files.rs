//! This process's files and executable, on Unix (through `switchy_fs`'s native backend).
use std::path::{Path, PathBuf};
use switchy_fs::sync::{File, OpenOptions, Permissions};

pub(crate) use super::native::{
    current_executable, process_id, retain_executable, retain_executable_snapshot,
};

/// `path`'s identity: device, inode, size, mode, and modification and status-change times
/// (which no unprivileged process can set back).
pub(crate) fn file_identity(path: &Path) -> Option<super::FileIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    // simulation-safe: native Unix backend only; simulated targets track no identity
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let signed = |value: i64| value.cast_unsigned();
    Some(super::FileIdentity([
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        u64::from(metadata.mode()),
        signed(metadata.mtime()),
        signed(metadata.mtime_nsec()),
        signed(metadata.ctime()),
        signed(metadata.ctime_nsec()),
    ]))
}

/// Whether this process's executable is identified by its mapped image (Linux), rather than by
/// a digest its launcher attests.
pub(crate) const EXECUTABLE_MAPPED: bool = cfg!(target_os = "linux");

/// The SHA-256 of the pinned mapped executable `file`, remembered across processes
/// while the file is unchanged, so each build is read once rather than by every server.
pub(crate) fn mapped_executable_sha256(file: File) -> Result<String, String> {
    bmux_plugin::opened_executable_sha256(&mut file.into_inner())
}

/// This process's mapped executable image, pinned for hashing (Linux).
pub(crate) fn open_mapped_executable() -> std::io::Result<File> {
    if EXECUTABLE_MAPPED {
        File::open("/proc/self/exe")
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no mapped executable image",
        ))
    }
}

/// Whether retained executable images of other builds are pruned: where `/proc` shows which
/// a live process may still use (see [`retained_images_in_use`]).
pub(crate) const PRUNES_RETAINED_IMAGES: bool = cfg!(target_os = "linux");

/// Which of the retained executable `images` (each an image file and the digest naming it) a
/// live process of this user may still use: it runs or maps the image, holds it open (a server
/// pins its own), names it in its environment or arguments (a pane shell's
/// `BMUX_SHELL_CALLBACK`), or runs an executable with the image's file name and digest (a
/// server of that build that pinned nothing). Read from `/proc` on Linux; `None` elsewhere,
/// which callers treat as every image in use.
///
/// The environment of a process without a terminal counts only until the image has been
/// unused for [`INHERITED_FOR`]. Only interactive shells call the image; daemons started from
/// a pane inherit its name, and may outlive every server. A shell that such a daemon (a tmux
/// server, an editor) starts does call it, so an image it still has a use for stays.
pub(crate) fn retained_images_in_use(images: &[(PathBuf, String)]) -> Option<Vec<bool>> {
    // simulation-safe: native Unix backend only
    images_in_use_at(images, std::time::SystemTime::now())
}

/// [`retained_images_in_use`] at the time `now`.
fn images_in_use_at(
    images: &[(PathBuf, String)],
    now: std::time::SystemTime,
) -> Option<Vec<bool>> {
    use std::os::unix::ffi::OsStrExt as _;
    if !cfg!(target_os = "linux") {
        return None;
    }
    // A directory's path names every file in it, including a mapped image the kernel shows
    // as "(deleted)".
    let needles: Vec<Vec<u8>> = images
        .iter()
        .map(|(image, _)| {
            image
                .parent()
                .unwrap_or(image)
                .as_os_str()
                .as_bytes()
                .to_vec()
        })
        .collect();
    let recent: Vec<bool> = images
        .iter()
        .map(|(image, _)| used_within(image, now, INHERITED_FOR))
        .collect();
    let mut used = vec![false; images.len()];
    let mut hashed = std::collections::BTreeMap::<(u64, u64), Option<String>>::new();
    // simulation-safe: native Unix backend only; the simulated target never prunes
    let processes = std::fs::read_dir("/proc").ok()?;
    for process in processes.flatten() {
        if !process
            .file_name()
            .as_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let directory = process.path();
        let mut seen: Vec<Vec<u8>> = Vec::new();
        // simulation-safe: native Unix backend only
        if let Ok(executable) = std::fs::read_link(directory.join("exe")) {
            seen.push(executable.as_os_str().as_bytes().to_vec());
            mark_executable(images, &directory, &executable, &mut hashed, &mut used);
        }
        // simulation-safe: native Unix backend only
        if let Ok(descriptors) = std::fs::read_dir(directory.join("fd")) {
            for descriptor in descriptors.flatten() {
                // simulation-safe: native Unix backend only
                if let Ok(target) = std::fs::read_link(descriptor.path()) {
                    seen.push(target.as_os_str().as_bytes().to_vec());
                }
            }
        }
        for file in ["maps", "cmdline"] {
            // simulation-safe: native Unix backend only
            if let Ok(bytes) = std::fs::read(directory.join(file)) {
                seen.push(bytes);
            }
        }
        // simulation-safe: native Unix backend only
        let environment = std::fs::read(directory.join("environ")).unwrap_or_default();
        let terminal = has_terminal(&directory);
        for (index, needle) in needles.iter().enumerate() {
            if !used[index]
                && (seen.iter().any(|bytes| contains(bytes, needle))
                    || (contains(&environment, needle) && (terminal || recent[index])))
            {
                used[index] = true;
            }
        }
        if used.iter().all(|used| *used) {
            break;
        }
    }
    Some(used)
}

/// How long an image nobody runs is kept for daemons that inherited its name.
const INHERITED_FOR: std::time::Duration = std::time::Duration::from_hours(14 * 24);

/// Whether `image` was made or used within `period` before `now`; also `true` when that cannot be told.
/// Running a program updates its access time (once a day, as Linux mounts file systems by
/// default); its status-change time is at least when it was linked here.
fn used_within(image: &Path, now: std::time::SystemTime, period: std::time::Duration) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // simulation-safe: native Unix backend only
    let Ok(metadata) = std::fs::symlink_metadata(image) else {
        return true;
    };
    let last = metadata
        .atime()
        .max(metadata.mtime())
        .max(metadata.ctime());
    now.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| now.checked_sub(period))
        .is_none_or(|oldest| last >= i64::try_from(oldest.as_secs()).unwrap_or(i64::MAX))
}

/// Whether the process at `/proc` directory `process` has a controlling terminal; also `true`
/// when that cannot be read.
fn has_terminal(process: &Path) -> bool {
    // simulation-safe: native Unix backend only
    let Ok(stat) = std::fs::read_to_string(process.join("stat")) else {
        return true;
    };
    stat_has_terminal(&stat)
}

/// [`has_terminal`] of the contents of a `/proc/<pid>/stat`: its seventh field, the
/// terminal's device number, is 0 without one.
fn stat_has_terminal(stat: &str) -> bool {
    // The second field, the program's name in parentheses, may contain anything.
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(4))
        .is_none_or(|terminal| terminal != "0")
}

/// Mark the images whose file name and digest are those of the executable `executable` that
/// the process at `/proc` directory `process` runs. Each distinct executable file is hashed
/// once (the digest cache remembers unchanged builds across processes).
fn mark_executable(
    images: &[(PathBuf, String)],
    process: &Path,
    executable: &Path,
    hashed: &mut std::collections::BTreeMap<(u64, u64), Option<String>>,
    used: &mut [bool],
) {
    use std::os::unix::fs::MetadataExt as _;
    let named = |image: &PathBuf| image.file_name() == executable.file_name();
    if !images
        .iter()
        .zip(used.iter())
        .any(|((image, _), used)| !*used && named(image))
    {
        return;
    }
    // simulation-safe: native Unix backend only
    let Ok(mut file) = std::fs::File::open(process.join("exe")) else {
        return;
    };
    let Ok(metadata) = file.metadata() else {
        return;
    };
    let digest = hashed
        .entry((metadata.dev(), metadata.ino()))
        .or_insert_with(|| bmux_plugin::opened_executable_sha256(&mut file).ok());
    let Some(digest) = digest.as_deref() else {
        return;
    };
    for ((image, image_digest), used) in images.iter().zip(used.iter_mut()) {
        if named(image) && image_digest == digest {
            *used = true;
        }
    }
}

/// Whether `needle` occurs in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// `path` as every program reads it: as it is.
pub(crate) fn path_for_programs(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Make `directory` private to this user.
///
/// # Errors
/// When its permissions cannot be set.
pub(crate) fn restrict_directory(directory: &Path) -> std::io::Result<()> {
    switchy_fs::sync::set_permissions(directory, Permissions::from_mode(0o700))
}

/// Files `options` creates are private to this user.
pub(crate) const fn private_file(options: OpenOptions) -> OpenOptions {
    options.mode(0o600)
}

/// As [`private_file`], and `options` refuses to open through a symbolic link.
pub(crate) const fn private_file_no_follow(options: OpenOptions) -> OpenOptions {
    options.mode(0o600).nofollow(true)
}

/// Durable whole-file replacement.
pub(crate) mod atomic {
    use std::path::Path;
    use switchy_fs::sync::File;

    /// Exclusively create the staging file `path`, private to this user.
    pub(crate) fn create(path: &Path) -> std::io::Result<File> {
        switchy_fs::sync::create_private_file(path)
    }

    /// Replace `path` with `temporary`, and make the replacement durable in `parent`.
    pub(crate) fn publish(temporary: &Path, path: &Path, parent: &Path) -> std::io::Result<()> {
        switchy_fs::sync::rename(temporary, path)?;
        sync_entries(parent)
    }

    /// Make the files created, renamed and removed in `directory` durable.
    pub(crate) fn sync_entries(directory: &Path) -> std::io::Result<()> {
        switchy_fs::sync::sync_directory(directory)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A daemon started from a pane keeps the pane's environment for as long as it runs, but
    /// the image named there only while that is used; one named in its arguments it may run.
    #[test]
    fn a_daemon_keeps_an_inherited_image_only_while_that_is_used() {
        use std::os::unix::process::CommandExt as _;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let image = |name: &str| {
            let path = root.path().join(name).join("bmux");
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            std::fs::write(&path, name).unwrap();
            (path, name.to_owned())
        };
        let (inherited, named) = (image("inherited"), image("named"));
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "read line"])
            .arg(&named.0)
            .env("BMUX_SHELL_CALLBACK", &inherited.0)
            .stdin(std::process::Stdio::piped());
        // SAFETY: `setsid` is async-signal-safe; it leaves the test's terminal, if it has one.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut daemon = command.spawn().unwrap();
        let images = [inherited, named];
        let after = |days: u64| {
            let later = std::time::Duration::from_hours(days * 24);
            images_in_use_at(&images, std::time::SystemTime::now() + later)
        };
        let (soon, late) = (after(13), after(15));
        drop(daemon.stdin.take());
        daemon.wait().unwrap();
        assert_eq!(soon, Some(vec![true, true]));
        assert_eq!(late, Some(vec![false, true]));
    }

    #[test]
    fn the_terminal_is_read_past_any_program_name() {
        let stat = |terminal| format!("12 (a) S 0 (b) R 1 12 12 {terminal} -1 4194304 0");
        assert!(stat_has_terminal(&stat("34816")));
        assert!(!stat_has_terminal(&stat("0")));
        assert!(stat_has_terminal("unreadable"));
    }
}
