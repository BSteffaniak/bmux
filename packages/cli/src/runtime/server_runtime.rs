use bmux_error::{Context, Result};
use std::path::PathBuf;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
use std::time::Duration;

#[cfg(any(
    all(test, any(target_os = "linux", target_os = "macos")),
    all(unix, not(any(target_os = "linux", target_os = "macos")))
))]
use switchy_process::Command as ProcessCommand;

use super::{
    ConnectionContext, SERVER_POLL_INTERVAL, SERVER_STATUS_TIMEOUT, connect_raw_with_context,
    remove_server_runtime_metadata_file,
};

pub(super) async fn server_is_running(connection_context: ConnectionContext<'_>) -> Result<bool> {
    probe_server_running(connection_context).await
}

pub(super) async fn probe_server_running(
    connection_context: ConnectionContext<'_>,
) -> Result<bool> {
    Ok(fetch_server_status(connection_context)
        .await?
        .is_some_and(|status| status.running))
}

pub(super) async fn fetch_server_status(
    connection_context: ConnectionContext<'_>,
) -> Result<Option<bmux_client::ServerStatusInfo>> {
    let connect = switchy_async::time::timeout(
        SERVER_STATUS_TIMEOUT,
        connect_raw_with_context("bmux-cli-status", connection_context),
    )
    .await;

    match connect {
        Ok(Ok(mut client)) => {
            match switchy_async::time::timeout(SERVER_STATUS_TIMEOUT, client.server_status()).await
            {
                Ok(Ok(status)) => Ok(Some(status)),
                Ok(Err(error)) => {
                    switchy_log::debug!(%error, "server status request failed");
                    Ok(None)
                }
                Err(error) => {
                    switchy_log::debug!(%error, "server status request timed out");
                    Ok(None)
                }
            }
        }
        Ok(Err(error)) => {
            switchy_log::debug!(%error, "server status connection failed");
            Ok(None)
        }
        Err(error) => {
            switchy_log::debug!(%error, "server status connection timed out");
            Ok(None)
        }
    }
}

/// Remote endpoint disappearance is evidence only of transport closure, not
/// process exit or successful cleanup. The caller must report that limitation.
pub(super) async fn wait_until_server_stopped(
    deadline: switchy_async::time::Instant,
    target: &crate::connection::StopTarget,
) -> Result<bool> {
    loop {
        match switchy_async::time::timeout_at(deadline, target.connect("bmux-cli-stop-check")).await
        {
            Ok(Err(_)) => return Ok(true),
            Err(_) => return Ok(false),
            Ok(Ok(_)) => {}
        }
        if switchy_async::time::Instant::now() >= deadline {
            return Ok(false);
        }
        switchy_async::time::sleep_until(
            deadline.min(switchy_async::time::Instant::now() + SERVER_POLL_INTERVAL),
        )
        .await;
    }
}

#[cfg_attr(
    feature = "simulator",
    path = "server_runtime/simulated_observation.rs"
)]
mod observation;
pub(super) use observation::ProcessObservation;

#[cfg(test)]
impl ProcessObservation {
    pub(super) async fn wait(&self, deadline: switchy_async::time::Instant) -> Result<bool> {
        loop {
            match process_wait_decision(
                self.exited()?,
                switchy_async::time::Instant::now() >= deadline,
            ) {
                ProcessWaitDecision::Exited => return Ok(true),
                ProcessWaitDecision::TimedOut => return Ok(false),
                ProcessWaitDecision::Wait => {}
            }
            switchy_async::time::sleep_until(
                deadline.min(switchy_async::time::Instant::now() + SERVER_POLL_INTERVAL),
            )
            .await;
        }
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProcessWaitDecision {
    Exited,
    TimedOut,
    Wait,
}

#[cfg(test)]
pub(super) const fn process_wait_decision(
    exited: bool,
    deadline_elapsed: bool,
) -> ProcessWaitDecision {
    if exited {
        ProcessWaitDecision::Exited
    } else if deadline_elapsed {
        ProcessWaitDecision::TimedOut
    } else {
        ProcessWaitDecision::Wait
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) async fn wait_for_process_exit_async(pid: u32, timeout: Duration) -> Result<bool> {
    ProcessObservation::open(pid)?
        .wait(switchy_async::time::Instant::now() + timeout)
        .await
}

pub(super) fn server_pid_file_path() -> PathBuf {
    bmux_config::ConfigPaths::default().server_pid_file()
}

pub(super) fn write_server_pid_file(pid: u32) -> Result<()> {
    let paths = bmux_config::ConfigPaths::default();
    paths
        .ensure_runtime_dir()
        .context("prepare runtime PID directory")?;
    let path = paths.server_pid_file();
    publish_server_pid_file(&path, pid)
}

fn publish_server_pid_file(path: &std::path::Path, pid: u32) -> Result<()> {
    // Readers reclaim malformed PID files. Publish only a complete value so a
    // concurrent readiness/stop probe cannot unlink a partially written PID.
    let temporary = path.with_extension(format!("{}.next", switchy_process::id()));
    switchy_fs::sync::write(&temporary, pid.to_string())
        .with_context(|| format!("failed staging pid file {}", temporary.display()))?;
    switchy_fs::sync::rename(&temporary, path)
        .with_context(|| format!("failed publishing pid file {}", path.display()))
}

pub(super) fn read_server_pid_file() -> Result<Option<u32>> {
    let path = server_pid_file_path();
    let content = match switchy_fs::sync::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed reading pid file {}", path.display()));
        }
    };

    parse_pid_content(&content).map_or_else(
        || {
            let _ = remove_server_pid_file();
            Ok(None)
        },
        |pid| Ok(Some(pid)),
    )
}

pub(super) fn remove_server_pid_file() -> Result<()> {
    let path = server_pid_file_path();
    let remove_pid_result = match switchy_fs::sync::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("failed removing pid file {}", path.display()))
        }
    };
    let remove_metadata_result = remove_server_runtime_metadata_file();
    remove_pid_result.and(remove_metadata_result)
}

pub fn is_pid_running(pid: u32) -> Result<bool> {
    if pid == 0 {
        return Ok(false);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        Ok(!ProcessObservation::open(pid)?.exited()?)
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let output = ProcessCommand::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .context("failed inspecting server process state")?;
        let state = String::from_utf8_lossy(&output.stdout);
        Ok(output.status.success()
            && !state.trim().is_empty()
            && !state.trim_start().starts_with('Z'))
    }
}

pub(super) async fn cleanup_stale_pid_file() -> Result<()> {
    let Some(pid) = read_server_pid_file()? else {
        return Ok(());
    };

    if !is_pid_running(pid)? && !probe_server_running(ConnectionContext::new(Some("local"))).await?
    {
        remove_server_pid_file()?;
    }

    Ok(())
}

pub(super) fn parse_pid_content(content: &str) -> Option<u32> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<u32>().ok().filter(|pid| *pid > 0)
}
#[cfg(test)]
mod tests {
    #[allow(clippy::wildcard_imports)]
    use super::*;
    use crate::runtime::attach::runtime::describe_timeout;
    use crate::runtime::server_commands::server_event_name;
    use bmux_config::ResolvedTimeout;

    #[test]
    fn pid_publication_never_exposes_partial_contents() {
        let root = switchy_env::temp_dir()
            .join(format!("bmux-pid-publish-{}", switchy_uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("server.pid");
        publish_server_pid_file(&path, 111).unwrap();
        switchy_thread::thread::scope(|scope| {
            let path = &path;
            scope.spawn(move || {
                for _ in 0..500 {
                    publish_server_pid_file(path, 222).unwrap();
                }
            });
            for _ in 0..500 {
                let content = std::fs::read_to_string(path).unwrap();
                assert!(matches!(parse_pid_content(&content), Some(111 | 222)));
            }
        });
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn describe_timeout_formats_resolved_timeout_states() {
        assert_eq!(describe_timeout(&ResolvedTimeout::Indefinite), "indefinite");
        assert_eq!(
            describe_timeout(&ResolvedTimeout::Exact(275)),
            "exact (275ms)"
        );
        assert_eq!(
            describe_timeout(&ResolvedTimeout::Profile {
                name: "traditional".to_string(),
                ms: 450,
            }),
            "profile:traditional (450ms)"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[switchy_async::test]
    async fn process_exit_wait_does_not_report_a_live_process_as_stopped() {
        // No IPC endpoint exists for this child. IPC failure alone must not
        // authorize reporting a completed local shutdown.
        let mut child = switchy_async::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        assert!(
            !wait_for_process_exit_async(pid, Duration::from_millis(20))
                .await
                .unwrap()
        );
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        assert!(
            wait_for_process_exit_async(pid, Duration::from_secs(1))
                .await
                .unwrap()
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[switchy_async::test]
    async fn process_exit_wait_accepts_an_unreaped_child() {
        let mut child = ProcessCommand::new("sleep").arg("0.1").spawn().unwrap();
        // Do not reap until after the wait, matching a foreground server whose
        // parent is synchronously waiting for the stop command to return.
        let exited = wait_for_process_exit_async(child.id(), Duration::from_secs(5)).await;
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(exited.unwrap());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[switchy_async::test]
    async fn process_exit_wait_waits_for_delayed_exit() {
        let mut child = switchy_async::process::Command::new("sleep")
            .arg("0.2")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let (exited, status) = switchy_async::join!(
            wait_for_process_exit_async(pid, Duration::from_secs(5)),
            child.wait(),
        );
        assert!(status.unwrap().success());
        assert!(exited.unwrap());
    }

    #[test]
    fn parse_pid_content_accepts_positive_pid() {
        assert_eq!(parse_pid_content("123\n"), Some(123));
    }

    #[test]
    fn parse_pid_content_rejects_invalid_values() {
        assert_eq!(parse_pid_content(""), None);
        assert_eq!(parse_pid_content("0"), None);
        assert_eq!(parse_pid_content("abc"), None);
    }

    #[test]
    fn server_event_name_maps_known_variants() {
        assert_eq!(
            server_event_name(&bmux_client::ServerEvent::ServerStarted),
            "server_started"
        );
        assert_eq!(
            server_event_name(&bmux_client::ServerEvent::ServerStopping),
            "server_stopping"
        );
    }
}
