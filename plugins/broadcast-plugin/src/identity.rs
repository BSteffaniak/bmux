//! Identity of the executable actually running this command, never PATH discovery.
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::rt::{
    self,
    process::{Command, Stdio},
};
use std::{
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use switchy_async::io::AsyncReadExt;
use switchy_digest::Sha256;

/// The most `--version` output a runtime may print.
const VERSION_LIMIT: usize = 256;

/// How often a probe looks at its caller's cancellation flag, which has no
/// waker. Each look also lets the host see that the caller's deadline passed
/// and raise the flag.
const CANCELLATION_POLL: Duration = Duration::from_millis(50);

/// What `executable --version` printed, trimmed.
///
/// The probe has no deadline of its own: how fast a runtime starts says
/// nothing about whether it is the right one (the digest and this output
/// decide that), and on a loaded machine any fixed bound is a guess. It ends
/// when the runtime exits, when it prints more than [`VERSION_LIMIT`] bytes,
/// or when `abandoned` completes because whoever waits for it stopped
/// waiting. Every way out drops the child, which kills it, so a hung or
/// hostile runtime costs only its own caller's wait and never more than
/// [`VERSION_LIMIT`] bytes of memory.
pub(crate) async fn report_version(
    executable: &Path,
    abandoned: impl Future<Output = ()>,
) -> Result<String, &'static str> {
    let probe = async {
        let mut child = Command::new(executable)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "runtime_unavailable")?;
        let stdout = child.stdout.take().ok_or("runtime_unavailable")?;
        let mut output = Vec::with_capacity(VERSION_LIMIT + 1);
        // One byte past the limit tells an oversized report from a full one.
        stdout
            .take(VERSION_LIMIT as u64 + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| "runtime_unavailable")?;
        if output.len() > VERSION_LIMIT {
            return Err("runtime_version");
        }
        let status = child.wait().await.map_err(|_| "runtime_unavailable")?;
        if !status.success() {
            return Err("runtime_version");
        }
        String::from_utf8(output)
            .map(|version| version.trim().to_owned())
            .map_err(|_| "runtime_version")
    };
    switchy_async::select! {
        result = probe => result,
        () = abandoned => Err("runtime_cancelled"),
    }
}

/// Completes once `cancellation` is raised; never without one.
pub(crate) async fn cancelled(cancellation: Option<ServiceCancellation>) {
    let Some(cancellation) = cancellation else {
        return std::future::pending().await;
    };
    while !cancellation.is_cancelled() {
        rt::time::sleep(CANCELLATION_POLL).await;
    }
}
pub(crate) async fn installed(
    explicit: Option<&str>,
) -> Result<(PathBuf, String, String), &'static str> {
    let executable = match explicit {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe().map_err(|_| "installed_executable_unavailable")?,
    };
    if !executable.is_absolute() {
        return Err("absolute_executable_required");
    }
    // Hashing the whole executable is blocking file work.
    let hashed = executable.clone();
    let digest = rt::spawn_blocking_named("broadcast-installed-digest", move || {
        let mut file =
            std::fs::File::open(&hashed).map_err(|_| "installed_executable_unavailable")?;
        let mut hash = Sha256::new();
        let mut buffer = [0_u8; 65536];
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|_| "installed_executable_unavailable")?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        Ok::<String, &'static str>(switchy_digest::hex(&hash.finalize()))
    })
    .await
    .map_err(|_| "installed_executable_unavailable")??;
    // The command's own user waits on this probe and can interrupt it; it
    // holds nothing anyone else needs, so it has no deadline of its own.
    let version = report_version(&executable, std::future::pending()).await?;
    if !version.starts_with("bmux ") {
        return Err("runtime_version");
    }
    Ok((executable, digest, version))
}
