//! Private retained terminal adapter. Never invokes PATH or creates an input surface.
#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;
use bmux_plugin_sdk::rt::{
    self,
    process::{Command, Stdio},
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};
use switchy_digest::Sha256;
use switchy_uuid::Uuid;
use tokio::sync::watch;

/// Explicit selected runtime, verified by artifact digest and version before launch.
/// This adapter preserves all selected ConfigPaths; it never discovers a default runtime.
pub struct RuntimeSelection {
    pub executable: PathBuf,
    pub sha256: String,
    pub version: String,
    pub paths: bmux_config::ConfigPaths,
}
impl RuntimeSelection {
    pub(crate) async fn verify(&self) -> Result<(), &'static str> {
        if !self.executable.is_absolute() || self.sha256.len() != 64 {
            return Err("runtime_identity");
        }
        // Hashing a whole runtime executable is blocking file work.
        let executable = self.executable.clone();
        let digest = rt::spawn_blocking_named("broadcast-runtime-digest", move || {
            let mut file = std::fs::File::open(&executable).map_err(|_| "runtime_unavailable")?;
            let mut hash = Sha256::new();
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let count = std::io::Read::read(&mut file, &mut buffer)
                    .map_err(|_| "runtime_unavailable")?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            Ok::<String, &'static str>(switchy_digest::hex(&hash.finalize()))
        })
        .await
        .map_err(|_| "executor_unavailable")??;
        if digest != self.sha256 {
            return Err("runtime_identity");
        }
        let output = rt::time::timeout(
            RUNTIME_PROBE_DEADLINE,
            Command::new(&self.executable)
                .arg("--version")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| "runtime_timeout")?
        .map_err(|_| "runtime_unavailable")?;
        if !output.status.success()
            || output.stdout.len() > 256
            || String::from_utf8_lossy(&output.stdout).trim() != self.version
        {
            return Err("runtime_version");
        }
        Ok(())
    }
}

/// How long a runtime's `--version` probe may take before it counts as hung.
///
/// It guards against a runtime that never answers, not a slow one: spawning
/// even a tiny executable can take seconds on a loaded machine, so the
/// deadline leaves room for that and still bounds a hang.
pub(crate) const RUNTIME_PROBE_DEADLINE: Duration = Duration::from_secs(15);

/// How long a launched observer may take to connect to its rendezvous socket.
const OBSERVER_ACCEPT_DEADLINE: Duration = Duration::from_secs(5);

/// Latest complete self-contained retained output; EOF invalidates the channel.
/// Parent explicitly selects the target and admits exactly one worker's BMAO1 epoch.
pub async fn observe(
    selection: RuntimeSelection,
    target: Uuid,
    cols: u16,
    rows: u16,
    sender: watch::Sender<Option<Arc<[u8]>>>,
    stop: watch::Receiver<bool>,
) -> Result<(), &'static str> {
    observe_within(
        selection,
        target,
        (cols, rows),
        sender,
        stop,
        OBSERVER_ACCEPT_DEADLINE,
    )
    .await
}

/// [`observe`] with the observer's accept deadline given, so a test of what
/// ends the wait is not raced by that deadline on a loaded machine.
async fn observe_within(
    selection: RuntimeSelection,
    target: Uuid,
    (cols, rows): (u16, u16),
    sender: watch::Sender<Option<Arc<[u8]>>>,
    mut stop: watch::Receiver<bool>,
    accept_deadline: Duration,
) -> Result<(), &'static str> {
    selection.verify().await?;
    if *stop.borrow() {
        sender.send_replace(None);
        return Ok(());
    }
    if cols == 0 || rows == 0 || usize::from(cols) * usize::from(rows) > 262_144 {
        return Err("viewport_bound");
    }
    // sockaddr_un is only 104 bytes on macOS. Runtime roots (especially
    // Library/Application Support paths) plus a UUID can exceed that limit.
    // This is only a private output rendezvous; the observer still connects to
    // the explicitly selected daemon through the unchanged ConfigPaths.
    let mut listener = crate::platform::ObserverListener::bind().map_err(|_| "observer_socket")?;
    let socket = listener.endpoint().to_path_buf();
    let result = async {
        let mut command = Command::new(&selection.executable);
        command.env_clear();
        for name in ["HOME", "USER", "SHELL", "LANG", "TERM", "SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command
            .env("BMUX_OBSERVER_PARENT_PID", std::process::id().to_string())
            .env("BMUX_CONFIG_DIR", &selection.paths.config_dir)
            .env("BMUX_RUNTIME_DIR", &selection.paths.runtime_dir)
            .env("BMUX_DATA_DIR", &selection.paths.data_dir)
            .env("BMUX_STATE_DIR", &selection.paths.state_dir)
            .args(["attach", &target.to_string(), "--observer-socket"])
            .arg(&socket)
            .args([
                "--observer-cols",
                &cols.to_string(),
                "--observer-rows",
                &rows.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "observer_launch")?;
        let result = async {
            let stream = switchy_async::select! {
                accepted = rt::time::timeout(accept_deadline, listener.accept(child.id().ok_or("observer_exited")?)) => {
                    accepted.map_err(|_| "observer_timeout")?.map_err(|_| "observer_connect")?
                }
                status = child.wait() => {
                    return Err(if status.is_ok() { "observer_exited" } else { "observer_wait" });
                }
                _ = stop.changed() => return Ok(()),
            };
            switchy_async::select! {
                result = read_output(stream, target, &sender) => result,
                _ = stop.changed() => Ok(()),
            }
        }
        .await;
        let _ = child.kill().await;
        let _ = child.wait().await;
        result
    }
    .await;
    sender.send_replace(None);
    result
}

async fn read_output(
    mut stream: impl switchy_async::io::AsyncRead + switchy_async::io::AsyncWrite + Unpin,
    target: Uuid,
    sender: &watch::Sender<Option<Arc<[u8]>>>,
) -> Result<(), &'static str> {
    let fps = std::env::var("BMUX_BROADCAST_MAX_FPS")
        .ok()
        .and_then(|value| value.parse::<u8>().ok())
        .filter(|fps| (1..=60).contains(fps))
        .unwrap_or(60);
    rt::time::timeout(
        Duration::from_secs(2),
        stream.write_all(&[b'B', b'M', b'A', b'Q', 2, 2, fps, 0]),
    )
    .await
    .map_err(|_| "observer_timeout")?
    .map_err(|_| "observer_closed")?;
    let mut header = [0_u8; 38];
    rt::time::timeout(Duration::from_secs(2), stream.read_exact(&mut header))
        .await
        .map_err(|_| "observer_timeout")?
        .map_err(|_| "observer_closed")?;
    if &header[..5] != b"BMAO\x02"
        || &header[21..37] != target.as_bytes()
        || header[37] == 0
        || header[37] > fps
    {
        return Err("observer_protocol");
    }
    let epoch = Uuid::from_slice(&header[5..21]).map_err(|_| "observer_protocol")?;
    let generation = format!("{epoch}:{target}");
    let mut revision = 0;
    let mut baseline = None;
    loop {
        let length = stream.read_u32().await.map_err(|_| "observer_closed")? as usize;
        if length == 0 || length > crate::relay::MAX_FRAME_BYTES {
            return Err("frame_bound");
        }
        let mut bytes = vec![0_u8; length];
        rt::time::timeout(Duration::from_secs(2), stream.read_exact(&mut bytes))
            .await
            .map_err(|_| "observer_timeout")?
            .map_err(|_| "observer_closed")?;
        let frame = bmux_web_renderer::decode_binary(&bytes, baseline.as_ref())
            .map_err(|_| "invalid_frame")?;
        if frame.generation() != generation || frame.revision() <= revision {
            return Err("observer_protocol");
        }
        revision = frame.revision();
        // Reconstruct before the latest-value channel: no coalesced delta chain
        // can lose an intermediate base. The controller retains one full repair.
        let full = bmux_web_renderer::encode_binary(&frame).map_err(|_| "invalid_frame")?;
        baseline = Some(frame);
        sender.send_replace(Some(full.into()));
    }
}
