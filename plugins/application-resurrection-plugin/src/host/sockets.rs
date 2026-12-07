//! Where launch sockets live, and removal of the ones dead hosts left behind.
//!
//! Each launch binds `<base>/bmux-resume-XXXXXX/host`. The base is the server's
//! runtime directory when the socket path fits a Unix socket address there, else the
//! temporary directory, else `/tmp`. A host that exits normally removes its socket
//! directories; one that is killed cannot, so each activation removes the directories
//! of hosts that are gone. A directory records its host's process identity in `owner`
//! (pid and start time, so a reused pid is not mistaken for it); directories written
//! before owners were recorded are judged by whether their socket still accepts.
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Name prefix of a launch's socket directory.
const PREFIX: &str = "bmux-resume-";
/// The file in a socket directory naming the host process that owns it.
const OWNER: &str = "owner";
/// The launch socket's name in its directory.
pub(super) const SOCKET: &str = "host";
/// Random characters the temporary directory adds after [`PREFIX`].
const RANDOM: usize = 6;
/// The longest Unix socket path every supported platform accepts (macOS's
/// `sun_path` is 104 bytes, including the terminating NUL).
const MAX_SOCKET_PATH: usize = 103;
/// Directories younger than this are never removed: their host may be between
/// creating the directory and recording itself as owner.
pub(super) const SETTLE: Duration = Duration::from_secs(60);

/// Bytes a socket path adds below its base directory.
const fn below_base() -> usize {
    1 + PREFIX.len() + RANDOM + 1 + SOCKET.len()
}

/// The bases a host may use, in order of preference: `runtime` (the server's runtime
/// directory), the temporary directory, then `/tmp`.
pub(super) fn candidates(runtime: Option<&Path>) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    for base in runtime
        .map(Path::to_path_buf)
        .into_iter()
        .chain([std::env::temp_dir(), PathBuf::from("/tmp")])
    {
        if base.is_absolute() && !bases.contains(&base) {
            bases.push(base);
        }
    }
    bases
}

/// The first of `bases` that is an existing directory short enough for a launch
/// socket, or `/tmp` when none is.
pub(super) fn select(bases: &[PathBuf]) -> PathBuf {
    bases
        .iter()
        .find(|base| base.as_os_str().len() + below_base() <= MAX_SOCKET_PATH && base.is_dir())
        .cloned()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Create a private socket directory for one launch under `base`, owned by this
/// process. It is removed when the returned directory is dropped.
pub(super) fn create(base: &Path) -> Result<switchy_fs::standard::temp_dir::TempDir, String> {
    let directory =
        switchy_fs::standard::temp_dir::TempDir::with_prefix_in(PREFIX, base).map_err(|error| {
            format!(
                "create launch socket directory in {}: {error}",
                base.display()
            )
        })?;
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|error| error.to_string())?;
    // Without an identity, the socket's own liveness decides later removal.
    if let Some(identity) = crate::process::own() {
        std::fs::write(directory.path().join(OWNER), identity.encode())
            .map_err(|error| error.to_string())?;
    }
    Ok(directory)
}

/// Remove the socket directories in `bases` whose host is gone and which are at
/// least `settle` old; returns how many were removed. Only private directories of
/// this user are considered, never symbolic links, and never one whose owner is
/// still running or whose socket still accepts connections.
pub(super) fn sweep(bases: &[PathBuf], settle: Duration) -> usize {
    // SAFETY: geteuid has no arguments and only reads the process's identity.
    let user = unsafe { libc::geteuid() };
    let mut removed = 0;
    for base in bases {
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with(PREFIX) {
                continue;
            }
            let path = entry.path();
            // Not followed: a symbolic link is never a directory here.
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.is_dir() || metadata.uid() != user || metadata.mode() & 0o077 != 0 {
                continue;
            }
            let settled = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= settle);
            if settled && abandoned(&path) && std::fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Whether the host owning socket directory `path` is gone.
fn abandoned(path: &Path) -> bool {
    match std::fs::read_to_string(path.join(OWNER)) {
        Ok(owner) => crate::process::Identity::decode(&owner)
            .is_some_and(|identity| !crate::process::current(identity)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => !accepts(&path.join(SOCKET)),
        Err(_) => false,
    }
}

/// Whether a listener still accepts on `socket`. Only a refused connection or a
/// missing socket counts as no listener.
fn accepts(socket: &Path) -> bool {
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(_) => true,
        Err(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> switchy_fs::standard::temp_dir::TempDir {
        // Short and canonical: launch sockets are bound below it.
        switchy_fs::standard::temp_dir::Builder::new()
            .prefix("ar-")
            .tempdir_in(bmux_test_tmp::root())
            .unwrap()
    }

    fn socket_directory(base: &Path, name: &str) -> PathBuf {
        let path = base.join(format!("{PREFIX}{name}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn identities_round_trip_and_reject_malformed_text() {
        let own = crate::process::own().unwrap();
        assert_eq!(crate::process::Identity::decode(&own.encode()), Some(own));
        for text in ["", "1", "1 2", "1 2 3 4", "x 2 3", "99999999999 1 1"] {
            assert_eq!(crate::process::Identity::decode(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_runtime_directory_is_preferred_when_its_sockets_fit() {
        let base = base();
        let runtime = base.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        assert_eq!(select(&candidates(Some(&runtime))), runtime);
        let long = base.path().join("r".repeat(MAX_SOCKET_PATH));
        let bases = candidates(Some(&long));
        assert_eq!(bases[0], long);
        assert_ne!(select(&bases), long, "a socket must fit below the base");
        let missing = base.path().join("missing");
        assert_ne!(select(&candidates(Some(&missing))), missing);
        let exact = base
            .path()
            .join("e".repeat(MAX_SOCKET_PATH - below_base() - base.path().as_os_str().len() - 1));
        std::fs::create_dir(&exact).unwrap();
        assert_eq!(select(&candidates(Some(&exact))), exact);
        let directory = create(&exact).unwrap();
        let socket = directory.path().join(SOCKET);
        assert_eq!(socket.as_os_str().len(), MAX_SOCKET_PATH);
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    }

    #[test]
    fn created_directories_are_private_and_name_their_owner() {
        let base = base();
        let directory = create(base.path()).unwrap();
        let metadata = std::fs::metadata(directory.path()).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o700);
        let owner = std::fs::read_to_string(directory.path().join(OWNER)).unwrap();
        assert_eq!(
            crate::process::Identity::decode(&owner),
            crate::process::own()
        );
        // A live owner is never swept, however old its directory.
        assert_eq!(sweep(&[base.path().to_owned()], Duration::ZERO), 0);
        assert!(directory.path().exists());
        let path = directory.path().to_owned();
        drop(directory);
        assert!(!path.exists());
    }

    #[test]
    fn directories_of_dead_owners_are_removed_once_settled() {
        let base = base();
        let bases = [base.path().to_owned()];
        let dead = socket_directory(base.path(), "dead00");
        // This process's pid with another start time: a process that is gone.
        let own = crate::process::own().unwrap();
        let gone = crate::process::Identity::decode(&format!("{} 1 1", own.pid)).unwrap();
        assert_ne!(gone, own);
        std::fs::write(dead.join(OWNER), gone.encode()).unwrap();
        std::fs::write(dead.join(SOCKET), b"").unwrap();
        let unreadable = socket_directory(base.path(), "junk00");
        std::fs::write(unreadable.join(OWNER), b"not an identity").unwrap();
        assert_eq!(sweep(&bases, SETTLE), 0, "young directories are kept");
        assert_eq!(sweep(&bases, Duration::ZERO), 1);
        assert!(!dead.exists());
        assert!(
            unreadable.exists(),
            "an unreadable owner is never presumed gone"
        );
    }

    #[test]
    fn ownerless_directories_are_judged_by_their_socket() {
        let base = base();
        let bases = [base.path().to_owned()];
        let live = socket_directory(base.path(), "live00");
        let _listener = std::os::unix::net::UnixListener::bind(live.join(SOCKET)).unwrap();
        let closed = socket_directory(base.path(), "shut00");
        drop(std::os::unix::net::UnixListener::bind(closed.join(SOCKET)).unwrap());
        let empty = socket_directory(base.path(), "none00");
        assert_eq!(sweep(&bases, Duration::ZERO), 2);
        assert!(live.exists());
        assert!(!closed.exists());
        assert!(!empty.exists());
    }

    #[test]
    fn links_shared_and_unrelated_directories_are_never_removed() {
        let base = base();
        let bases = [base.path().to_owned()];
        let target = base.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, base.path().join(format!("{PREFIX}link00"))).unwrap();
        let shared = socket_directory(base.path(), "open00");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        let unrelated = base.path().join("bmux-other");
        std::fs::create_dir(&unrelated).unwrap();
        assert_eq!(sweep(&bases, Duration::ZERO), 0);
        assert!(target.exists());
        assert!(base.path().join(format!("{PREFIX}link00")).exists());
        assert!(shared.exists());
        assert!(unrelated.exists());
    }
}
