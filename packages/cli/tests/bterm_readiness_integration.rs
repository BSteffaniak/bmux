//! Fresh-server readiness registration must work before any terminal is spawned.
#[cfg(any(target_os = "macos", windows))]
#[path = "support/managed_image.rs"]
mod managed_image;
#[allow(dead_code)] // Shared fixture also supports gateway and log-inspection tests.
mod support;

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_companion_idle_watch_does_not_block_handshake_or_lose_host_origin() {
    use bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client;
    use std::time::{Duration, Instant};
    let server = support::ServerEnv::new("bterm-managed-readiness");
    #[cfg(not(any(target_os = "macos", windows)))]
    let marker = r#"{"selected":"managed-readiness-test"}"#;
    let log = server.root().join("managed-startup.log");
    let output = std::fs::File::create(&log).unwrap();
    let server_output = || std::fs::read_to_string(&log).unwrap_or_default();
    struct OwnedChild(std::process::Child);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // On macOS and Windows a companion proves which file it runs, by its bundle.
    #[cfg(any(target_os = "macos", windows))]
    let image = managed_image::Image::new(server.root());
    #[cfg(any(target_os = "macos", windows))]
    let marker = image.identity.as_str();
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = server.command(&["server", "start", "--foreground-internal"]);
    #[cfg(any(target_os = "macos", windows))]
    let mut command =
        server.command_with_binary(image.path(), &["server", "start", "--foreground-internal"]);
    #[cfg(any(target_os = "macos", windows))]
    command
        .env("BMUX_MANAGED_TARGET_IDENTITY", &image.identity)
        .env("BMUX_MANAGED_EXECUTABLE_SHA256", &image.sha256);
    #[cfg(not(any(target_os = "macos", windows)))]
    command.env("BMUX_MANAGED_TARGET_IDENTITY", marker);
    let mut child = OwnedChild(
        command
            .env("BMUX_MANAGED_TARGET_ID", "a".repeat(64))
            .env("BMUX_MANAGED_IDLE_GRACE_SECONDS", "0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(output)
            .spawn()
            .unwrap(),
    );
    let endpoint = server.endpoint();
    // Nobody can take its place while it runs.
    #[cfg(windows)]
    let nobody_replaces_it = || {
        let away = image.path().with_extension("away");
        std::fs::rename(image.path(), away).unwrap_err();
    };
    // Startup, policy verification and configuration finish on their own; the
    // deadline only bounds a hang, however slowly a loaded machine gets there.
    let deadline = Instant::now() + support::HANG_GUARD;
    let mut owner = loop {
        assert!(child.0.try_wait().unwrap().is_none(), "{}", server_output());
        assert!(
            Instant::now() < deadline,
            "managed handshake stalled: {}",
            server_output()
        );
        match bmux_client::BmuxClient::connect(
            &endpoint,
            support::HANDSHAKE_ATTEMPT,
            "managed-readiness-test",
        )
        .await
        {
            Ok(client) => break client,
            Err(_) => switchy_async::time::sleep(Duration::from_millis(50)).await,
        }
    };
    owner.require_service_contracts().unwrap();
    owner.set_request_timeout(support::REQUEST_DEADLINE);
    let ready = client::runtime_readiness(&mut owner).await.unwrap();
    assert_eq!(ready.managed_target_identity.as_deref(), Some(marker));
    #[cfg(windows)]
    {
        nobody_replaces_it();
        assert_eq!(
            ready.executable_sha256.as_deref(),
            Some(image.sha256.as_str())
        );
    }
    // An ordinary cargo test binary may have no packaged supervisor. The
    // watcher must reach policy verification, then fail closed (not time out
    // on a self-Hello or reject the host origin).
    if !ready.execution_ready {
        loop {
            let output = server_output();
            if output.contains("managed idle policy requires ready, unfenced execution service") {
                assert!(!output.contains("ipc.request.timeout"));
                client::runtime_readiness(&mut owner).await.unwrap();
                return;
            }
            assert!(
                Instant::now() < deadline,
                "watcher failed before policy verification: {output}"
            );
            switchy_async::time::sleep(Duration::from_millis(50)).await;
        }
    }
    loop {
        let status = client::managed_idle_status(&mut owner)
            .await
            .unwrap()
            .unwrap();
        if status.managed {
            assert_eq!(status.grace_seconds, 0);
            assert!(!status.fenced);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "idle watcher did not configure: {}",
            server_output()
        );
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
    // Both the host watcher and transport caller remain live after configuration.
    client::runtime_readiness(&mut owner).await.unwrap();
    assert!(
        !server_output().contains("idle watcher disabled"),
        "{}",
        server_output()
    );
}

/// A companion whose file is not the selected one, or whose bundle has another file in it,
/// ends before it serves anything.
#[cfg(windows)]
#[test]
fn a_companion_that_is_not_the_selected_one_ends() {
    let server = support::ServerEnv::new("bterm-managed-refused");
    let image = managed_image::Image::new(server.root());
    let start = |sha256: &str, identity: &str| {
        let output = server
            .command_with_binary(image.path(), &["server", "start", "--foreground-internal"])
            .env("BMUX_MANAGED_TARGET_IDENTITY", identity)
            .env("BMUX_MANAGED_EXECUTABLE_SHA256", sha256)
            .env("BMUX_MANAGED_TARGET_ID", "a".repeat(64))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let other = "b".repeat(64);
    let said = start(&other, &image.identity);
    assert!(said.contains("differs from selected target"), "{said}");
    let said = start(&other, &image.identity.replace(&image.sha256, &other));
    assert!(said.contains("digest differs"), "{said}");
    std::fs::write(image.path().with_file_name("frontend"), b"another one").unwrap();
    let said = start(&image.sha256, &image.identity);
    assert!(said.contains("artifact digest mismatch"), "{said}");
}

#[switchy_async::test]
async fn fresh_companion_exposes_authoritative_readiness() {
    let mut server = support::ServerEnv::new("bterm-readiness");
    server.start();
    let endpoint = server.endpoint();
    // Activation verifies identity before serving readiness requests.
    let mut client =
        bmux_client::BmuxClient::connect(&endpoint, support::HANG_GUARD, "bterm-readiness-test")
            .await
            .unwrap();
    client.require_service_contracts().unwrap();
    let readiness =
        bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(
            &mut client,
        )
        .await
        .expect("fresh companion must register readiness service");
    assert_eq!(readiness.runtime_dir, server.runtime_dir.to_string_lossy());
    assert!(!readiness.fenced);
    assert!(
        readiness.managed_target_identity.is_none(),
        "ordinary test server is not a managed bundle launch"
    );
    #[cfg(target_os = "linux")]
    assert!(
        readiness.executable_sha256.is_some(),
        "Linux has mapped-image proof through /proc/self/exe"
    );
    #[cfg(not(target_os = "linux"))]
    assert!(
        readiness.executable_sha256.is_none(),
        "ordinary server has no immutable-bundle startup attestation; do not report a mutable pathname hash as mapped-image proof"
    );
    #[cfg(target_os = "linux")]
    {
        let digest = readiness
            .executable_sha256
            .as_ref()
            .expect("full executable identity");
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    assert!(readiness.execution_ready || readiness.execution_error.is_some());
    // Repeated readiness requests retain the same activation identity.
    let mut warm_client = bmux_client::BmuxClient::connect(
        &endpoint,
        support::HANG_GUARD,
        "bterm-readiness-cached-test",
    )
    .await
    .unwrap();
    warm_client.require_service_contracts().unwrap();
    let cached =
        bmux_pane_runtime_plugin_api::pane_runtime_readiness_v1::client::runtime_readiness(
            &mut warm_client,
        )
        .await
        .expect("cached readiness must not repeat cold executable hashing");
    assert_eq!(cached.runtime_dir, readiness.runtime_dir);
    assert_eq!(cached.instance, readiness.instance);
    assert_eq!(cached.executable_sha256, readiness.executable_sha256);
    assert!(!cached.fenced);
    server.finish();
}
