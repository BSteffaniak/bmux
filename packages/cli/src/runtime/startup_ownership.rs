//! Process-owned startup exclusion for the CLI entry point.
//!
//! The foreground process owns the claim before inspecting endpoints or loading
//! plugins. The launcher owns no claim. The file is never unlinked and survives
//! crashes; the OS releases its lock. Unix socket reclamation requires both a
//! matching persisted bind receipt and a definitive refused connection while
//! holding the claim. Unknown, replaced, live and non-socket names are preserved.
//! This is a cooperating CLI lifecycle protocol, not protection from an actor
//! with write access deliberately bypassing that protocol.

#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::path::PathBuf;
use switchy_fs::sync::{File, OpenOptions};
use switchy_thread::sync::Mutex;

use bmux_config::ConfigPaths;
#[cfg(unix)]
use bmux_error::bail;
use bmux_error::{Context, Result, ensure};

const CLAIM_NAME: &str = "server-lifetime.lock";

pub(super) struct StartupOwnership {
    claim_file: Mutex<File>,
    owner_process: u32,
    #[cfg(unix)]
    socket: PathBuf,
    #[cfg(windows)]
    pipe_name: String,
}

impl Drop for StartupOwnership {
    fn drop(&mut self) {
        if switchy_process::id() != self.owner_process {
            return;
        }
        // flock belongs to the open file description, which a concurrent fork
        // can briefly inherit even with CLOEXEC. Release explicitly when this
        // owner ends, rather than waiting for every inherited descriptor to close.
        // No claim is ever handed to a child as ownership authority.
        let file = self
            .claim_file
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = file.unlock() {
            switchy_log::warn!(%error, "failed releasing runtime lifetime claim");
        }
    }
}

pub(super) fn inherit_companion_startup_fence(
    paths: &bmux_config::ConfigPaths,
    foreground_internal: bool,
    // simulation-safe: only held; no simulated launch passes one
) -> bmux_error::Result<Option<std::fs::File>> {
    use bmux_error::{Context as _, ensure};
    let protocol = switchy_env::var_os("BMUX_COMPANION_STARTUP_LOCK_PROTOCOL");
    let selected = switchy_env::var_os("BMUX_COMPANION_STARTUP_LOCK");
    if protocol.is_none() && selected.is_none() {
        return Ok(None);
    }
    ensure!(
        foreground_internal,
        "companion startup fence requires foreground server"
    );
    ensure!(
        protocol.as_deref() == Some(std::ffi::OsStr::new("v1")),
        "unsupported companion startup fence protocol"
    );
    let path = std::path::PathBuf::from(selected.context("missing companion startup fence path")?);
    ensure!(
        switchy_fs::is_absolute(&path) && path == paths.runtime_dir.join("companion-startup.lock"),
        "companion startup fence selects different runtime"
    );
    #[cfg(all(unix, not(feature = "simulator")))]
    {
        use std::os::fd::AsFd as _;
        use std::os::unix::fs::MetadataExt as _;
        // Descriptor cloning retains the inherited open-file description and
        // sets CLOEXEC, so future execution children cannot prolong the fence.
        let descriptor = switchy_process::stdin()
            .as_fd()
            .try_clone_to_owned()
            .context("cannot retain companion startup fence")?;
        // Native only: no simulated launch passes a fence.
        let file = std::fs::File::from(descriptor);
        let named = std::fs::symlink_metadata(&path)?;
        let opened = file.metadata()?;
        ensure!(
            named.is_file()
                && opened.is_file()
                && named.dev() == opened.dev()
                && named.ino() == opened.ino(),
            "companion startup fence descriptor does not match selected file"
        );
        // The original stdin also shares the fence; CLOEXEC on the duplicate
        // alone would still let execution children retain the original forever.
        // SAFETY: fcntl only changes descriptor flags on this process's stdin.
        let flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) };
        ensure!(
            flags >= 0
                && unsafe {
                    libc::fcntl(libc::STDIN_FILENO, libc::F_SETFD, flags | libc::FD_CLOEXEC)
                } >= 0,
            "cannot protect companion startup fence from child inheritance: {}",
            std::io::Error::last_os_error()
        );
        Ok(Some(file))
    }
    #[cfg(any(not(unix), feature = "simulator"))]
    bmux_error::bail!("inherited companion startup fences are unsupported on this platform")
}

/// Verify inherited digest claims before any plugin may advertise them. Keep
/// the opened image alive for the server lifetime. No environment mutation is
/// safe here: bootstrap already runs inside a multithreaded Tokio runtime.
pub(super) fn attest_managed_executable(
    foreground_internal: bool,
    // simulation-safe: only held; no simulated launch is managed
) -> Result<Option<std::fs::File>> {
    if switchy_env::var_os("BMUX_MANAGED_TARGET_IDENTITY").is_none() {
        ensure!(
            switchy_env::var_os("BMUX_MANAGED_EXECUTABLE_SHA256").is_none(),
            "executable attestation requires explicit managed launch"
        );
        return Ok(None);
    }
    ensure!(
        foreground_internal,
        "managed executable attestation requires foreground launch"
    );
    #[cfg(all(target_os = "macos", not(feature = "simulator")))]
    {
        macos_attestation::verify().map(Some)
    }
    // Linux readiness hashes the kernel's /proc/self/exe handle directly.
    #[cfg(all(target_os = "linux", not(feature = "simulator")))]
    {
        restore_process_name();
        Ok(None)
    }
    #[cfg(any(
        feature = "simulator",
        not(any(target_os = "linux", target_os = "macos"))
    ))]
    bmux_error::bail!("managed executing-image attestation is unsupported on this platform")
}

/// Name this process after the program it was started as.
///
/// A launcher that executes its verified open file (`/proc/self/fd/N`) leaves
/// the kernel's process name as that descriptor's number, which `ps`, `top` and
/// `pkill` would show. `argv[0]` still holds the companion's path. The name is
/// only for people to read, so failing to set it never fails the start.
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
fn restore_process_name() {
    use std::os::unix::ffi::OsStrExt as _;

    let Some(program) = switchy_env::args_os().next() else {
        return;
    };
    if let Some(name) = std::path::Path::new(&program).file_name() {
        // Unlike prctl, this names the main thread (the process) from any
        // thread. The kernel keeps the first 15 bytes.
        let _ = switchy_fs::sync::write("/proc/self/comm", name.as_bytes());
    }
}

#[cfg(all(target_os = "macos", not(feature = "simulator")))]
mod macos_attestation {
    use bmux_error::{Context as _, Result, ensure};
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeSet;
    // Native only, as is what it asks the kernel: no simulated launch is managed.
    use std::fs::{File, OpenOptions};
    use std::os::darwin::fs::MetadataExt as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::{Component, Path, PathBuf};

    // Darwin proc_info.h PROC_PIDREGIONPATHINFO layout. libc exposes the
    // vnode portion, but not this enclosing VM region structure.
    #[repr(C)]
    struct RegionInfo {
        protection: [u32; 4],
        offset: u64,
        accounting: [u32; 14],
        address: u64,
        size: u64,
    }
    #[repr(C)]
    struct RegionPath {
        region: RegionInfo,
        vnode: libc::vnode_info_path,
    }
    unsafe extern "C" {
        fn _dyld_get_image_header(index: u32) -> *const libc::c_void;
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Manifest {
        schema_version: u32,
        compatibility_id: String,
        target: String,
        artifacts: Vec<Artifact>,
    }
    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Artifact {
        role: String,
        path: PathBuf,
        sha256: String,
        /// What lets Bterm read a large file faster (schema 2). Here every file is hashed as
        /// a whole, and this only carried into the manifest's digest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pieces: Option<Pieces>,
    }
    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Pieces {
        bytes: u64,
        count: u64,
        length: u64,
        sha256: Vec<String>,
    }

    fn hex_digest(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut result = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            write!(&mut result, "{byte:02x}").expect("writing into String cannot fail");
        }
        result
    }

    /// The digest of `file`'s bytes, read once per build rather than on every managed start.
    ///
    /// The remembered digest is keyed on the file's full identity (device, inode, size, mode,
    /// owner, modification and status-change times) in a directory only this user can write,
    /// and any difference reads the file again. Every caller still compares it with the
    /// digest it expects, so a remembered answer attests the same bytes a fresh one would.
    fn hash(mut file: File) -> Result<String> {
        bmux_plugin::opened_executable_sha256(&mut file).map_err(bmux_error::Error::msg)
    }

    fn open(path: &Path) -> Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .context("open selected managed artifact without following symlinks")
    }

    fn mapped_identity() -> Result<(u64, u64)> {
        // SAFETY: image zero is the process's main Mach-O image. Its address is
        // used only as a kernel query key; no image memory is dereferenced.
        let header = unsafe { _dyld_get_image_header(0) };
        ensure!(!header.is_null(), "main Mach-O image is unavailable");
        let mut output = std::mem::MaybeUninit::<RegionPath>::zeroed();
        let size = i32::try_from(std::mem::size_of::<RegionPath>())?;
        // SAFETY: output is writable storage of exactly the advertised size;
        // PROC_PIDREGIONPATHINFO=8 queries this process's mapped backing vnode.
        let count = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                8,
                header as u64,
                output.as_mut_ptr().cast(),
                size,
            )
        };
        ensure!(
            count == size,
            "kernel cannot attest the executing Mach-O backing vnode: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: the complete structure was initialized by the successful query.
        let output = unsafe { output.assume_init() };
        let address = header as u64;
        ensure!(
            output.region.address <= address
                && address - output.region.address < output.region.size,
            "kernel image evidence does not contain the main Mach-O header"
        );
        let stat = output.vnode.vip_vi.vi_stat;
        ensure!(
            stat.vst_ino != 0,
            "executing image has no file-backed vnode evidence"
        );
        Ok((u64::from(stat.vst_dev), stat.vst_ino))
    }

    fn verify_image_evidence(selected: (u64, u64), mapped: (u64, u64), flags: u32) -> Result<()> {
        ensure!(
            selected == mapped,
            "selected pathname is not the executing Mach-O image; preserve the original immutable bundle"
        );
        ensure!(
            flags & (libc::UF_IMMUTABLE | libc::SF_IMMUTABLE) != 0,
            "managed macOS companion image must be immutable (UF_IMMUTABLE or SF_IMMUTABLE) before exec"
        );
        Ok(())
    }

    pub(super) fn verify() -> Result<File> {
        let claimed = switchy_env::var("BMUX_MANAGED_EXECUTABLE_SHA256")
            .context("managed macOS launch requires verified executable SHA-256 evidence")?;
        let identity: serde_json::Value =
            serde_json::from_str(&switchy_env::var("BMUX_MANAGED_TARGET_IDENTITY")?)?;
        ensure!(
            identity["companion_sha256"].as_str() == Some(claimed.as_str()),
            "managed executable claim differs from selected target"
        );
        let executable = switchy_env::current_exe().context("locate candidate managed image")?;
        let image = open(&executable)?;
        let metadata = image.metadata()?;
        ensure!(metadata.is_file(), "managed image is not a regular file");
        verify_image_evidence(
            (metadata.dev(), metadata.ino()),
            mapped_identity()?,
            metadata.st_flags(),
        )?;
        ensure!(
            hash(image.try_clone()?)? == claimed,
            "executing immutable companion digest differs from selected target"
        );
        let root = executable
            .parent()
            .context("managed image has no bundle root")?
            .canonicalize()?;
        let manifest: Manifest = serde_json::from_reader(open(&root.join("bterm-bundle.json"))?)?;
        ensure!(
            matches!(manifest.schema_version, 1 | 2)
                && manifest.compatibility_id == "bterm-bmux-v1"
                && manifest.target == format!("{}-apple-darwin", std::env::consts::ARCH),
            "unsupported managed bundle contract"
        );
        let artifact_set = hex_digest(&switchy_digest::sha256(serde_json::to_vec(&manifest)?));
        ensure!(
            identity["artifact_set_sha256"].as_str() == Some(artifact_set.as_str()),
            "managed bundle manifest differs from selected target"
        );
        let mut paths = BTreeSet::new();
        let mut companions = 0;
        let mut frontends = 0;
        for artifact in &manifest.artifacts {
            ensure!(
                !artifact.path.as_os_str().is_empty()
                    && artifact
                        .path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                    && paths.insert(&artifact.path),
                "invalid or duplicate managed bundle artifact path"
            );
            let path = switchy_fs::sync::canonicalize(root.join(&artifact.path))?;
            ensure!(
                path.starts_with(&root),
                "managed bundle artifact escapes its root"
            );
            let file = open(&path)?;
            ensure!(
                hash(file.try_clone()?)? == artifact.sha256,
                "managed bundle artifact digest mismatch"
            );
            if artifact.role == "companion" {
                companions += 1;
                let selected = file.metadata()?;
                ensure!(
                    (selected.dev(), selected.ino()) == (metadata.dev(), metadata.ino())
                        && artifact.sha256 == claimed,
                    "manifest companion is not the executing immutable image"
                );
            }
            if artifact.role == "frontend" {
                frontends += 1;
            }
        }
        ensure!(
            companions == 1 && frontends == 1,
            "managed bundle requires exactly one companion and frontend"
        );
        let final_metadata = image.metadata()?;
        verify_image_evidence(
            (final_metadata.dev(), final_metadata.ino()),
            mapped_identity()?,
            final_metadata.st_flags(),
        )?;
        Ok(image)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sha256_encoding_is_lowercase_full_width() {
            assert_eq!(hex_digest(&[0, 15, 16, 255]), "000f10ff");
            assert_eq!(
                hex_digest(&switchy_digest::sha256(b"abc")),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            );
        }

        #[test]
        fn pathname_replacement_never_attests_old_running_image() {
            assert!(verify_image_evidence((1, 20), (1, 10), libc::UF_IMMUTABLE).is_err());
            assert!(verify_image_evidence((2, 10), (1, 10), libc::UF_IMMUTABLE).is_err());
        }

        #[test]
        fn mutable_same_inode_is_not_executing_byte_proof() {
            assert!(verify_image_evidence((1, 10), (1, 10), 0).is_err());
            verify_image_evidence((1, 10), (1, 10), libc::UF_IMMUTABLE).unwrap();
            verify_image_evidence((1, 10), (1, 10), libc::SF_IMMUTABLE).unwrap();
        }

        #[test]
        fn darwin_region_query_layout_matches_sdk_contract() {
            assert_eq!(std::mem::size_of::<RegionInfo>(), 96);
            assert_eq!(std::mem::offset_of!(RegionPath, vnode), 96);
            assert!(mapped_identity().is_ok());
        }
    }
}

impl StartupOwnership {
    /// Nonblocking exclusion: a starting owner is not a stopped runtime.
    /// Acquired only in the real server process, never its daemon launcher.
    pub(super) fn acquire(paths: &ConfigPaths) -> Result<Self> {
        paths
            .ensure_runtime_dir()
            .context("prepare runtime claim directory")?;
        let path = paths.runtime_dir.join(CLAIM_NAME);
        if let Ok(metadata) = switchy_fs::sync::symlink_metadata(&path) {
            ensure!(
                metadata.is_file(),
                "runtime lifetime claim is not a regular file"
            );
        }
        #[cfg(unix)]
        let file = {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .nofollow(true)
                .nonblocking(true)
                .open(&path)
        };
        #[cfg(not(unix))]
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path);
        let file = file.context("open runtime lifetime claim")?;
        file.try_lock()
            .context("runtime already owns lifetime claim (running or starting)")?;
        ensure!(
            file.metadata()?.is_file(),
            "runtime lifetime claim is not a regular file"
        );
        #[cfg(windows)]
        ensure!(
            file.metadata()?.is_empty(),
            "unsupported Windows lifetime claim contents"
        );
        #[cfg(unix)]
        {
            let named = switchy_fs::sync::symlink_metadata(&path)?;
            let opened = file.metadata()?;
            ensure!(
                named.is_file() && named.is_same_file(&opened),
                "runtime lifetime claim was replaced"
            );
        }
        Ok(Self {
            claim_file: Mutex::new(file),
            owner_process: switchy_process::id(),
            #[cfg(unix)]
            socket: paths.server_socket(),
            #[cfg(windows)]
            pipe_name: paths.server_named_pipe(),
        })
    }

    /// Reclaim only a refused socket previously recorded by a cooperating owner.
    /// Never infer ownership from refusal, PID liveness, executable name or mtime.
    #[cfg(unix)]
    pub(super) async fn prepare_endpoint(&self) -> Result<()> {
        {
            let mut receipt = String::new();
            {
                let mut file = self
                    .claim_file
                    .lock()
                    .map_err(|_| bmux_error::err!("lifetime claim poisoned"))?;
                ensure!(
                    file.metadata()?.len() <= 128,
                    "oversized endpoint ownership receipt"
                );
                file.seek(SeekFrom::Start(0))?;
                file.read_to_string(&mut receipt)?;
            }
            validate_receipt(&receipt)?;
            let metadata = match switchy_fs::sync::symlink_metadata(&self.socket) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error).context("inspect claimed endpoint"),
            };
            ensure!(
                metadata.is_socket(),
                "selected endpoint is not a socket; refusing reclamation"
            );
            let expected = endpoint_receipt(&metadata)?;
            ensure!(
                receipt == expected,
                "selected endpoint {} has no matching ownership receipt (recorded: {:?}, observed: {:?}); refusing reclamation; verify the selected runtime is stopped before explicitly removing this socket",
                self.socket.display(),
                receipt.trim_end(),
                expected.trim_end(),
            );
            let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(self.socket.clone());
            let probe = bmux_ipc::transport::LocalIpcStream::connect(&endpoint);
            match switchy_async::time::timeout(std::time::Duration::from_millis(500), probe).await {
                Ok(Err(bmux_ipc::transport::IpcTransportError::Io(error)))
                    if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Ok(Err(error)) => {
                    return Err(error).context("endpoint state uncertain; refusing reclamation");
                }
                Ok(Ok(_)) => bail!("selected endpoint is live; refusing replacement"),
                Err(_) => bail!("selected endpoint probe timed out; refusing replacement"),
            }
            // Cooperating binders/removers hold this same lifetime claim. Recheck
            // identity to preserve a replacement installed before this operation.
            let current = switchy_fs::sync::symlink_metadata(&self.socket)?;
            ensure!(
                current.is_socket() && current.is_same_file(&metadata),
                "selected endpoint was replaced; refusing reclamation"
            );
            switchy_fs::sync::remove_file(&self.socket)
                .context("reclaim stopped owned endpoint")?;
        }
        Ok(())
    }

    /// Pipes are kernel-owned: never reclaim a filesystem name for them.
    /// Offload the synchronous pipe-open probe rather than blocking the executor.
    #[cfg(windows)]
    pub(super) async fn prepare_endpoint(&self) -> Result<()> {
        self.validate_windows_claim()?;
        let pipe_name = self.pipe_name.clone();
        switchy_async::task::spawn_blocking(move || -> Result<()> {
            match switchy_async::net::windows::named_pipe::ClientOptions::new().open(&pipe_name) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => {
                    Err(error).context("named pipe is busy or uncertain; refusing replacement")
                }
                Ok(_) => bmux_error::bail!("selected named pipe is live; refusing replacement"),
            }
        })
        .await
        .context("join endpoint ownership probe")?
    }

    /// The OS file lock acquired above remains the startup authority; pipe
    /// lifetime needs no on-disk bind receipt because the kernel removes the
    /// endpoint with its final handle. Reject corrupt claims and inherited use.
    #[cfg(windows)]
    fn validate_windows_claim(&self) -> Result<()> {
        ensure!(
            self.owner_process == switchy_process::id(),
            "inherited runtime lifetime claim"
        );
        let file = self
            .claim_file
            .lock()
            .map_err(|_| bmux_error::err!("lifetime claim poisoned"))?;
        let metadata = file.metadata().context("inspect runtime lifetime claim")?;
        drop(file);
        ensure!(
            metadata.is_file() && metadata.is_empty(),
            "unsupported Windows lifetime claim contents"
        );
        Ok(())
    }

    /// Bind and persist ownership before any server initialization can run.
    pub(super) fn bind_endpoint(
        &self,
        endpoint: &bmux_ipc::IpcEndpoint,
    ) -> Result<bmux_ipc::transport::LocalIpcListener> {
        #[cfg(unix)]
        ensure!(
            endpoint == &bmux_ipc::IpcEndpoint::UnixSocket(self.socket.clone()),
            "listener endpoint does not match startup claim"
        );
        #[cfg(windows)]
        ensure!(
            endpoint == &bmux_ipc::IpcEndpoint::WindowsNamedPipe(self.pipe_name.clone()),
            "listener endpoint does not match startup claim"
        );
        let listener = bmux_ipc::transport::LocalIpcListener::bind_with_policy(
            endpoint,
            ConfigPaths::local_ipc_policy(),
        )
        .with_context(|| format!("failed binding server endpoint {endpoint:?}"))?;
        self.record_bound_endpoint()?;
        Ok(listener)
    }

    /// Persist the identity immediately after a successful bind.
    #[cfg(unix)]
    pub(super) fn record_bound_endpoint(&self) -> Result<()> {
        {
            let metadata = switchy_fs::sync::symlink_metadata(&self.socket)
                .context("capture bound endpoint receipt")?;
            ensure!(
                metadata.is_socket(),
                "bound endpoint replaced by non-socket"
            );
            let receipt = endpoint_receipt(&metadata)?;
            let mut file = self
                .claim_file
                .lock()
                .map_err(|_| bmux_error::err!("lifetime claim poisoned"))?;
            file.seek(SeekFrom::Start(0))?;
            file.set_len(0)?;
            file.write_all(receipt.as_bytes())?;
            file.sync_data()?;
            drop(file);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn record_bound_endpoint(&self) -> Result<()> {
        self.validate_windows_claim()
    }
}

/// What the owner of the endpoint with `metadata` records.
#[cfg(unix)]
fn endpoint_receipt(metadata: &switchy_fs::Metadata) -> Result<String> {
    let id = metadata.file_id().context("endpoint has no identity")?;
    Ok(format!("bmux-endpoint-v1 {} {}\n", id.dev, id.ino))
}

#[cfg(unix)]
fn validate_receipt(receipt: &str) -> Result<()> {
    if receipt.is_empty() {
        return Ok(());
    }
    let mut parts = receipt.split_whitespace();
    ensure!(
        parts.next() == Some("bmux-endpoint-v1"),
        "unsupported endpoint ownership receipt"
    );
    let device = parts
        .next()
        .context("corrupt endpoint ownership receipt")?
        .parse::<u64>()?;
    let inode = parts
        .next()
        .context("corrupt endpoint ownership receipt")?
        .parse::<u64>()?;
    ensure!(
        parts.next().is_none() && receipt == format!("bmux-endpoint-v1 {device} {inode}\n"),
        "corrupt endpoint ownership receipt"
    );
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_claim_tests {
    use super::*;

    #[test]
    fn bind_poll_rejects_corrupt_claim_without_releasing_exclusion() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let paths = ConfigPaths::new(
            root.path().join("config"),
            root.path().join("runtime"),
            root.path().join("data"),
            root.path().join("state"),
        );
        let claim = StartupOwnership::acquire(&paths).unwrap();
        claim.record_bound_endpoint().unwrap();
        claim.claim_file.lock().unwrap().set_len(1).unwrap();
        assert!(claim.record_bound_endpoint().is_err());
        assert!(StartupOwnership::acquire(&paths).is_err());
        claim.claim_file.lock().unwrap().set_len(0).unwrap();
        claim.record_bound_endpoint().unwrap();
        drop(claim);
        assert!(StartupOwnership::acquire(&paths).is_ok());
    }
}

#[cfg(test)]
mod tests;
