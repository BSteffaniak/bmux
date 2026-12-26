use super::*;

#[tokio::test]
async fn negotiation_reconstructs_delta_before_latest_coalescing() {
    let (mut source, reader) = tokio::io::duplex(16384);
    let target = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let generation = format!("{epoch}:{target}");
    let scene =
        bmux_tui::presentation::PresentationState::new(bmux_tui::geometry::Rect::new(0, 0, 4, 1));
    let prepared = scene
        .prepare(bmux_tui::damage::Damage::Full, |_| {})
        .unwrap();
    let first =
        bmux_web_renderer::BrowserFrame::from_prepared_in_generation(&generation, 1, &prepared)
            .unwrap();
    let mut value = serde_json::to_value(&first).unwrap();
    value["revision"] = 2.into();
    value["buffer"]["cells"][1]["symbol"] = "2".into();
    let second = serde_json::from_value(value).unwrap();
    let full = bmux_web_renderer::encode_binary(&first).unwrap();
    let delta = bmux_web_renderer::encode_delta(&second, &first).unwrap();
    let (sender, receiver) = watch::channel(None);
    let read = read_output(reader, target, &sender);
    let write = async {
        let mut request = [0; 8];
        source.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..6], b"BMAQ\x02\x02");
        assert!((1..=60).contains(&request[6]));
        assert_eq!(request[7], 0);
        source.write_all(b"BMAO\x02").await.unwrap();
        source.write_all(epoch.as_bytes()).await.unwrap();
        source.write_all(target.as_bytes()).await.unwrap();
        source.write_all(&request[6..7]).await.unwrap();
        for bytes in [full, delta] {
            source
                .write_u32(u32::try_from(bytes.len()).unwrap())
                .await
                .unwrap();
            source.write_all(&bytes).await.unwrap();
        }
        source.shutdown().await.unwrap();
    };
    let (result, ()) = tokio::join!(read, write);
    assert_eq!(result, Err("observer_closed"));
    let latest = receiver.borrow().clone().unwrap();
    assert_eq!(
        bmux_web_renderer::decode_binary(&latest, None).unwrap(),
        second
    );
}

#[cfg(unix)]
#[tokio::test]
async fn observer_child_exit_is_reported_without_waiting_for_socket_timeout() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let executable = root.path().join("observer-fixture");
    let bytes = b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo fixture; exit 0; fi\nexit 7\n";
    write_executable(&executable, bytes);
    let sha256 = switchy_digest::sha256_hex(bytes);
    let long_runtime = root.path().join("runtime".repeat(30));
    let selection = RuntimeSelection {
        executable,
        sha256,
        version: "fixture".into(),
        paths: bmux_config::ConfigPaths::new(
            root.path().join("config"),
            long_runtime,
            root.path().join("data"),
            root.path().join("state"),
        ),
    };
    let (frames, _) = watch::channel(None);
    let (_stop, stopped) = watch::channel(false);
    // The error, not a bound on elapsed time, shows the exit was reported
    // instead of the accept deadline ("observer_timeout"). That deadline is the
    // hang guard here, so a fixture slow to start cannot reach it first.
    let result = crate::host_io_scope(tokio::time::timeout(
        bmux_test_support::wait::HANG_GUARD,
        observe_within(
            selection,
            Uuid::new_v4(),
            (80, 24),
            frames,
            stopped,
            bmux_test_support::wait::HANG_GUARD,
        ),
    ))
    .await
    .unwrap();
    assert_eq!(result, Err("observer_exited"));
}

/// Writes the script `path` in another process. A file this one had open for writing could
/// not be run while a child that another test is starting still has a copy of the open file.
#[cfg(unix)]
fn write_executable(path: &std::path::Path, script: &[u8]) {
    use std::io::Write as _;
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "umask 077 && cat > \"$0\" && chmod 700 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    writer.stdin.take().unwrap().write_all(script).unwrap();
    assert!(writer.wait().unwrap().success());
}

/// A selection of `script`, digest and version matching.
#[cfg(unix)]
fn scripted_runtime(root: &std::path::Path, script: &[u8]) -> RuntimeSelection {
    let executable = root.join("runtime-fixture");
    write_executable(&executable, script);
    RuntimeSelection {
        executable,
        sha256: switchy_digest::sha256_hex(script),
        version: "fixture".into(),
        paths: bmux_config::ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        ),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_that_never_answers_ends_when_its_caller_cancels() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    // Never prints, never exits: only the caller giving up ends the probe.
    let selection = scripted_runtime(root.path(), b"#!/bin/sh\nexec sleep 1000\n");
    let cancellation = bmux_plugin_sdk::ServiceCancellation::new();
    let raise = cancellation.clone();
    let result = crate::host_io_scope(tokio::time::timeout(
        bmux_test_support::wait::HANG_GUARD,
        async {
            tokio::join!(
                selection.verify(crate::identity::cancelled(Some(cancellation))),
                async move {
                    // Raised while the probe waits, as the host does when the
                    // caller's deadline passes.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    raise.cancel();
                }
            )
            .0
        },
    ))
    .await
    .unwrap();
    assert_eq!(result, Err("runtime_cancelled"));
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_flooding_its_version_report_is_refused_without_waiting_for_exit() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    // Prints without end and never exits on its own; nothing cancels.
    let selection = scripted_runtime(root.path(), b"#!/bin/sh\nexec yes fixture\n");
    let result = crate::host_io_scope(tokio::time::timeout(
        bmux_test_support::wait::HANG_GUARD,
        selection.verify(std::future::pending()),
    ))
    .await
    .unwrap();
    assert_eq!(result, Err("runtime_version"));
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_reporting_another_version_is_refused() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let selection = scripted_runtime(root.path(), b"#!/bin/sh\necho other\n");
    let result = crate::host_io_scope(selection.verify(std::future::pending())).await;
    assert_eq!(result, Err("runtime_version"));
    let selection = scripted_runtime(root.path(), b"#!/bin/sh\necho fixture\n");
    let result = crate::host_io_scope(selection.verify(std::future::pending())).await;
    assert_eq!(result, Ok(()));
}
