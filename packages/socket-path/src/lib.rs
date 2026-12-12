#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Unix socket addresses for socket paths of any length.
//!
//! A Unix-domain socket is named by a pathname copied into `sockaddr_un.sun_path`, a fixed
//! array including the terminating NUL: 104 bytes on macOS and the BSDs, 108 on Linux,
//! Android and Windows (`AF_UNIX`). Binding or connecting to a longer pathname fails
//! (`InvalidInput`, "path must be shorter than `SUN_LEN`"), however reasonable its
//! directory: a deep checkout, a long `TMPDIR` or runtime directory, or macOS's
//! `~/Library/Application Support`.
//!
//! [`address`] answers "what do I pass to `bind` or `connect` for the socket at this
//! path". A path that fits is returned unchanged. A longer one is reached through an alias:
//! a symbolic link, in a private per-user directory with a short name, to the socket's own
//! directory. The kernel follows symbolic links while resolving a socket address, and only
//! the address string is bounded, so binding through the alias creates the socket at the
//! requested path itself. Everything else about the socket stays where the caller put it:
//! its existence, metadata, permissions, liveness probes, stale-name recovery and removal
//! all work on the requested path, and removing the socket's directory removes the socket.
//!
//! # The alias
//!
//! For a socket `<dir>/<name>` that does not fit, the address is `<root>/<key>/<name>`:
//!
//! * `<root>` is `/tmp/bmux-sock-<euid>`, or, when that is unusable (no `/tmp`, as on
//!   Android, or a directory there that fails the checks below), `bmux-sock-<euid>` in the
//!   platform temporary directory.
//! * `<key>` is 32 hex digits of the SHA-256 of `<dir>` made absolute (the current
//!   directory joined to a relative path, `.` components dropped; nothing is resolved, so
//!   binder and connector must name the socket the same way). It is a symbolic link to
//!   `<dir>`.
//!
//! The mapping is a pure function of the requested path and the effective user, so a binder
//! and its connectors reach the same socket without coordinating; both call [`address`],
//! which creates or repairs the link as needed. Sockets in one directory share one link.
//!
//! # Security
//!
//! The alias adds a second way to reach the socket's directory and must not let another
//! user redirect it. Before using a root, [`address`] requires:
//!
//! * every ancestor of the root to be owned by root or the effective user and not writable
//!   by group or others, except root-owned sticky directories such as `/tmp`; a symbolic
//!   link among the ancestors is followed only when root owns it (macOS's `/tmp` →
//!   `/private/tmp`);
//! * the root itself to be a real directory (never a symbolic link) owned by the effective
//!   user with mode `0700`. A root this call created is set to `0700`; an existing root is
//!   never repaired, because a directory others could write may already hold their links.
//!
//! Only the effective user can then create, change or remove links in the root. A link that
//! does not name the requested directory is replaced atomically (`rename`) before use. The
//! alias grants nothing beyond the socket's own directory: reaching the socket still
//! resolves every component of the requested path, and the socket's own permissions and
//! its owner's peer checks apply as before. Callers keep validating the requested
//! directory (ownership, mode, symbolic links) exactly as they would without an alias.
//!
//! # Cleanup
//!
//! The socket never lives in the root, so no socket leaks there and the stale-socket and
//! replacement logic of socket owners is unaffected. Only links remain, and a link whose
//! directory is gone is removed whenever a new link is created. A dangling link carries no
//! ownership (it is recreated with identical content on demand), so removing it is safe in
//! a way removing a socket name is not.

use std::io;
use std::path::{Path, PathBuf};

/// Size of `sockaddr_un.sun_path` on this platform, in bytes, including the terminating NUL.
pub const SUN_PATH_CAPACITY: usize = if cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)) {
    104
} else {
    108
};

/// Whether `path` fits a socket address as it is: its bytes plus the terminating NUL fit
/// [`SUN_PATH_CAPACITY`].
#[must_use]
pub fn fits(path: &Path) -> bool {
    path.as_os_str().len() < SUN_PATH_CAPACITY
}

/// The pathname to pass to `bind` or `connect` for the Unix socket at `path`.
///
/// `path` itself when it [`fits`]; otherwise a short alias reaching the same socket,
/// creating or repairing the alias's link first (see the [crate documentation](crate) for
/// the mapping and its security checks). Bind and connect through the returned pathname;
/// inspect, chmod and remove the socket at `path`.
///
/// # Errors
/// On Unix, when `path` has no file name or parent, its file name is too long even for an
/// alias, no alias root passes the security checks, or the link cannot be created. On
/// other platforms, whenever `path` does not fit (Windows `AF_UNIX` cannot follow an
/// alias).
pub fn address(path: &Path) -> io::Result<PathBuf> {
    if fits(path) {
        return Ok(path.to_path_buf());
    }
    #[cfg(unix)]
    {
        unix::alias(path, &unix::roots())
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Unix socket path {} is {} bytes; the platform allows {} including the NUL; choose a shorter directory",
                path.display(),
                path.as_os_str().len(),
                SUN_PATH_CAPACITY - 1
            ),
        ))
    }
}

#[cfg(unix)]
mod unix {
    use super::fits;
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Prefix of an alias root's name; the effective user id follows.
    const ROOT_PREFIX: &str = "bmux-sock-";
    /// Bytes of the directory digest kept in a link's name (32 hex digits).
    const KEY_BYTES: usize = 16;

    fn effective_uid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// The alias roots to try, in order.
    pub fn roots() -> Vec<PathBuf> {
        let name = format!("{ROOT_PREFIX}{}", effective_uid());
        let mut roots = vec![Path::new("/tmp").join(&name)];
        let temporary = std::env::temp_dir().join(&name);
        if temporary.is_absolute() && !roots.contains(&temporary) {
            roots.push(temporary);
        }
        roots
    }

    /// `path` made absolute without resolving anything.
    fn absolute(path: &Path) -> io::Result<PathBuf> {
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        Ok(joined
            .components()
            .filter(|component| !matches!(component, Component::CurDir))
            .collect())
    }

    /// The link name for socket directory `directory`.
    pub fn key(directory: &Path) -> String {
        let mut input = b"bmux-socket-alias-v1\0".to_vec();
        input.extend_from_slice(directory.as_os_str().as_encoded_bytes());
        switchy_digest::hex(&switchy_digest::sha256(input)[..KEY_BYTES])
    }

    /// The alias for the over-long socket `path`, through the first usable of `roots`.
    pub fn alias(path: &Path, roots: &[PathBuf]) -> io::Result<PathBuf> {
        let absolute = absolute(path)?;
        let (Some(directory), Some(name)) = (absolute.parent(), absolute.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unix socket path {} names no file", path.display()),
            ));
        };
        let key = key(directory);
        let mut failures = Vec::new();
        let mut kind = io::ErrorKind::InvalidInput;
        for root in roots {
            let address = root.join(&key).join(name);
            if !fits(&address) {
                failures.push(format!(
                    "{}: alias {} is too long",
                    root.display(),
                    address.display()
                ));
                continue;
            }
            match prepare_root(root).and_then(|()| link(root, &key, directory)) {
                Ok(()) => return Ok(address),
                Err(error) => {
                    kind = error.kind();
                    failures.push(format!("{}: {error}", root.display()));
                }
            }
        }
        Err(io::Error::new(
            kind,
            format!(
                "Unix socket path {} is {} bytes, over the platform's {}-byte limit, and no alias root is usable ({})",
                path.display(),
                path.as_os_str().len(),
                super::SUN_PATH_CAPACITY - 1,
                failures.join("; ")
            ),
        ))
    }

    fn denied(message: String) -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, message)
    }

    /// Whether a directory owned by `uid` with `mode` cannot be changed by another user.
    fn trusted(uid: u32, mode: u32) -> bool {
        (uid == 0 || uid == effective_uid())
            && (mode & 0o022 == 0 || (uid == 0 && mode & 0o1000 != 0))
    }

    /// Check that no other user can replace `directory` or an entry of it.
    fn trust_ancestors(directory: &Path) -> io::Result<()> {
        let mut current = PathBuf::new();
        for component in directory.components() {
            match component {
                Component::RootDir => current = PathBuf::from("/"),
                Component::Normal(name) => current.push(name),
                Component::CurDir => continue,
                Component::Prefix(_) | Component::ParentDir => {
                    return Err(denied(format!(
                        "alias root ancestor {} is not a plain absolute path",
                        directory.display()
                    )));
                }
            }
            let entry = fs::symlink_metadata(&current)?;
            let metadata = if entry.file_type().is_symlink() {
                if entry.uid() != 0 {
                    return Err(denied(format!(
                        "alias root ancestor {} is a symbolic link not owned by root",
                        current.display()
                    )));
                }
                fs::metadata(&current)?
            } else {
                entry
            };
            if !metadata.is_dir() || !trusted(metadata.uid(), metadata.mode()) {
                return Err(denied(format!(
                    "alias root ancestor {} (owner {}, mode {:04o}) could be replaced by another user",
                    current.display(),
                    metadata.uid(),
                    metadata.mode() & 0o7777
                )));
            }
        }
        Ok(())
    }

    /// Create `root` if missing and check that only the effective user controls it.
    pub fn prepare_root(root: &Path) -> io::Result<()> {
        let parent = root
            .parent()
            .ok_or_else(|| denied(format!("alias root {} has no parent", root.display())))?;
        trust_ancestors(parent)?;
        let created = match fs::DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error),
        };
        let mut metadata = fs::symlink_metadata(root)?;
        if !metadata.file_type().is_dir() {
            return Err(denied(format!(
                "alias root {} is not a directory (symbolic links are refused)",
                root.display()
            )));
        }
        if metadata.uid() != effective_uid() {
            return Err(denied(format!(
                "alias root {} is owned by uid {}, not the effective user",
                root.display(),
                metadata.uid()
            )));
        }
        // The umask may have narrowed a directory created just now; an existing one is
        // never repaired.
        if created && metadata.mode() & 0o777 != 0o700 {
            fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
            metadata = fs::symlink_metadata(root)?;
        }
        if metadata.mode() & 0o777 != 0o700 {
            return Err(denied(format!(
                "alias root {} has mode {:04o}, not 0700",
                root.display(),
                metadata.mode() & 0o7777
            )));
        }
        Ok(())
    }

    /// Make `root/key` a symbolic link to `directory`.
    pub fn link(root: &Path, key: &str, directory: &Path) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let link = root.join(key);
        match fs::read_link(&link) {
            Ok(existing) if existing == directory => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let temporary = root.join(format!(
            ".{key}.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // A process with a reused pid may have crashed between link and rename.
        let _ = fs::remove_file(&temporary);
        std::os::unix::fs::symlink(directory, &temporary)?;
        if let Err(error) = fs::rename(&temporary, &link) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        sweep(root, key);
        Ok(())
    }

    /// Remove links in `root`, other than `keep`, whose directory is gone.
    fn sweep(root: &Path, keep: &str) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == OsStr::new(keep) || !is_key(&name) {
                continue;
            }
            let path = entry.path();
            let is_link =
                fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink());
            let dangling = matches!(fs::metadata(&path), Err(error) if error.kind() == io::ErrorKind::NotFound);
            if is_link && dangling {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn is_key(name: &OsStr) -> bool {
        name.len() == KEY_BYTES * 2
            && name
                .as_encoded_bytes()
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{SUN_PATH_CAPACITY, address, fits, unix};
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fresh private directory under the test root, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        /// The longest test root these tests can work under: they build paths on both
        /// sides of the address limit, and alias roots inside the scratch directory.
        const MAX_ROOT: usize = 48;

        /// A scratch directory, or `None` (the test is skipped) when the test root is
        /// too long for these tests. Long roots are covered by the transport's tests.
        fn new() -> Option<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = bmux_test_tmp::root();
            if root.as_os_str().len() > Self::MAX_ROOT {
                eprintln!(
                    "skipped: test root {} is longer than {} bytes",
                    root.display(),
                    Self::MAX_ROOT
                );
                return None;
            }
            let path = root.join(format!(
                "bsp-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            Some(Self(path))
        }

        /// A directory below this one whose path is exactly `length` bytes.
        fn directory_of_length(&self, length: usize) -> PathBuf {
            assert!(
                length >= self.0.as_os_str().len() + 2,
                "scratch root too long for this test"
            );
            let mut path = self.0.clone();
            while path.as_os_str().len() < length {
                let room = length - path.as_os_str().len() - 1;
                // Components stay under NAME_MAX; never leave room for only a '/'.
                let part = if room > 60 { 60.min(room - 2) } else { room };
                path.push("d".repeat(part));
            }
            assert_eq!(path.as_os_str().len(), length);
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A socket path of exactly `length` bytes ending in `/s.sock`.
    fn socket_of_length(scratch: &Scratch, length: usize) -> PathBuf {
        scratch
            .directory_of_length(length - "/s.sock".len())
            .join("s.sock")
    }

    #[test]
    fn capacity_matches_the_platform() {
        let expected = if cfg!(target_os = "macos") { 104 } else { 108 };
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert_eq!(SUN_PATH_CAPACITY, expected);
        }
    }

    #[test]
    fn fitting_paths_are_returned_unchanged_up_to_the_boundary() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        for length in [SUN_PATH_CAPACITY - 2, SUN_PATH_CAPACITY - 1] {
            let path = socket_of_length(&scratch, length);
            assert!(fits(&path));
            assert_eq!(address(&path).unwrap(), path);
        }
        assert_eq!(
            address(Path::new("relative.sock")).unwrap(),
            Path::new("relative.sock")
        );
    }

    #[test]
    fn paths_at_and_over_the_boundary_are_aliased_and_work() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        for length in [SUN_PATH_CAPACITY, SUN_PATH_CAPACITY + 1, 400] {
            let path = socket_of_length(&scratch, length);
            assert!(!fits(&path));
            // The platform itself refuses the path.
            assert!(UnixListener::bind(&path).is_err());
            let alias = address(&path).unwrap();
            assert!(fits(&alias), "{}", alias.display());
            assert_eq!(alias.file_name(), path.file_name());
            let listener = UnixListener::bind(&alias).unwrap();
            // The socket lives at the requested path, not in the alias root.
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            assert!(std::os::unix::fs::FileTypeExt::is_socket(
                &metadata.file_type()
            ));
            let client = UnixStream::connect(address(&path).unwrap()).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            drop((client, accepted, listener));
            std::fs::remove_file(&path).unwrap();
            assert!(UnixStream::connect(address(&path).unwrap()).is_err());
        }
    }

    #[test]
    fn aliases_are_deterministic_and_shared_per_directory() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let directory = scratch.directory_of_length(SUN_PATH_CAPACITY + 20);
        let first = address(&directory.join("a.sock")).unwrap();
        assert_eq!(first, address(&directory.join("a.sock")).unwrap());
        // `.` components do not change the alias.
        assert_eq!(first, address(&directory.join(".").join("a.sock")).unwrap());
        let sibling = address(&directory.join("b.sock")).unwrap();
        assert_eq!(first.parent(), sibling.parent());
        let other = scratch.directory_of_length(SUN_PATH_CAPACITY + 21);
        assert_ne!(
            first.parent(),
            address(&other.join("a.sock")).unwrap().parent()
        );
        // The key depends only on the directory.
        assert_eq!(unix::key(&directory), unix::key(&directory));
        assert_eq!(unix::key(&directory).len(), 32);
    }

    #[test]
    fn alias_root_is_private_and_links_are_repaired() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let roots = [scratch.0.join("root")];
        let directory = scratch.directory_of_length(SUN_PATH_CAPACITY + 10);
        let path = directory.join("s.sock");
        let alias = unix::alias(&path, &roots).unwrap();
        assert_eq!(alias.parent().unwrap().parent().unwrap(), roots[0]);
        let metadata = std::fs::symlink_metadata(&roots[0]).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o700);
        let link = alias.parent().unwrap();
        assert_eq!(std::fs::read_link(link).unwrap(), directory);
        // A link naming another directory is replaced before use.
        std::fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink(&scratch.0, link).unwrap();
        assert_eq!(unix::alias(&path, &roots).unwrap(), alias);
        assert_eq!(std::fs::read_link(link).unwrap(), directory);
    }

    #[test]
    fn unsafe_roots_are_refused_and_the_next_root_is_used() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let directory = scratch.directory_of_length(SUN_PATH_CAPACITY + 10);
        let path = directory.join("s.sock");
        let good = scratch.0.join("good");

        // A symbolic link as the root, even to a private directory of ours.
        let target = scratch.0.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let symlinked = scratch.0.join("symlinked");
        std::os::unix::fs::symlink(&target, &symlinked).unwrap();
        assert!(unix::prepare_root(&symlinked).is_err());

        // An existing root others could read is never repaired.
        let open = scratch.0.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unix::prepare_root(&open).is_err());
        assert_eq!(
            std::fs::metadata(&open).unwrap().mode() & 0o777,
            0o755,
            "an existing root is never repaired"
        );

        // A root inside a directory others could write.
        let shared = scratch.0.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let under_shared = shared.join("root");
        assert!(unix::prepare_root(&under_shared).is_err());
        assert!(!under_shared.exists(), "nothing is created under it");

        // A file where the root belongs.
        let file = scratch.0.join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(unix::prepare_root(&file).is_err());

        let roots = [symlinked, open, under_shared, file, good.clone()];
        let alias = unix::alias(&path, &roots).unwrap();
        assert!(alias.starts_with(&good));
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());

        // With no usable root, the error names each refusal.
        let error = unix::alias(&path, &roots[..4]).unwrap_err();
        assert!(error.to_string().contains("not 0700"), "{error}");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn roots_too_long_for_an_alias_are_skipped() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let path = scratch
            .directory_of_length(SUN_PATH_CAPACITY + 10)
            .join("s.sock");
        let long_root = scratch.directory_of_length(SUN_PATH_CAPACITY - 20);
        let good = scratch.0.join("good");
        let alias = unix::alias(&path, &[long_root.join("root"), good.clone()]).unwrap();
        assert!(alias.starts_with(&good));
        // A file name too long for any alias is an error, not a truncation.
        let long_name = path.with_file_name("n".repeat(SUN_PATH_CAPACITY));
        assert!(unix::alias(&long_name, &[good]).is_err());
    }

    #[test]
    fn dangling_links_are_swept_when_a_link_is_created() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let roots = [scratch.0.join("root")];
        let gone = scratch.directory_of_length(SUN_PATH_CAPACITY + 10);
        let stale = unix::alias(&gone.join("s.sock"), &roots).unwrap();
        let stale_link = stale.parent().unwrap().to_path_buf();
        // A link whose directory still exists is kept.
        let kept = scratch.directory_of_length(SUN_PATH_CAPACITY + 11);
        let kept_link = unix::alias(&kept.join("s.sock"), &roots)
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::remove_dir_all(&gone).unwrap();
        assert!(std::fs::symlink_metadata(&stale_link).is_ok());
        let fresh = scratch.directory_of_length(SUN_PATH_CAPACITY + 12);
        unix::alias(&fresh.join("s.sock"), &roots).unwrap();
        assert!(std::fs::symlink_metadata(&stale_link).is_err());
        assert!(std::fs::symlink_metadata(&kept_link).is_ok());
    }

    #[test]
    fn relative_paths_are_aliased_by_their_absolute_directory() {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let directory = scratch.directory_of_length(SUN_PATH_CAPACITY + 10);
        let absolute = directory.join("s.sock");
        let cwd = std::env::current_dir().unwrap();
        let relative = pathdiff(&absolute, &cwd);
        if fits(&relative) {
            return;
        }
        // Another spelling of the directory gets its own link, reaching the same place.
        let alias = address(&relative).unwrap();
        assert_eq!(
            alias.parent().unwrap().canonicalize().unwrap(),
            directory.canonicalize().unwrap()
        );
        assert_eq!(alias, address(&relative).unwrap());
    }

    /// `path` relative to `base` through `..` components (both absolute).
    fn pathdiff(path: &Path, base: &Path) -> PathBuf {
        let path: Vec<_> = path.components().collect();
        let base: Vec<_> = base.components().collect();
        let common = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
        let mut relative = PathBuf::new();
        for _ in common..base.len() {
            relative.push("..");
        }
        for component in &path[common..] {
            relative.push(component);
        }
        relative
    }
}
