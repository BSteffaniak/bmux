//! Isolated lifecycle protocol tests. Never select an installed runtime.
use super::*;
use bmux_test_support::wait::until;

fn paths(root: &switchy_fs::standard::temp_dir::TempDir) -> ConfigPaths {
    ConfigPaths::new(
        root.path().join("config"),
        root.path().join("runtime"),
        root.path().join("data"),
        root.path().join("state"),
    )
}

#[cfg(unix)]
#[test]
fn shared_ancestor_preserves_lifetime_exclusion_and_rejects_claim_symlinks() {
    use std::os::unix::fs::symlink;
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    switchy_fs::sync::set_permissions(root.path(), switchy_fs::sync::Permissions::from_mode(0o777))
        .unwrap();
    let paths = paths(&root);
    let claim = StartupOwnership::acquire(&paths).unwrap();
    assert!(StartupOwnership::acquire(&paths).is_err());
    assert_eq!(
        switchy_fs::sync::metadata(root.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o777
    );
    drop(claim);
    let lock = paths.runtime_dir.join(CLAIM_NAME);
    switchy_fs::sync::remove_file(&lock).unwrap();
    let target = root.path().join("untouched");
    switchy_fs::sync::write(&target, b"unchanged").unwrap();
    symlink(&target, &lock).unwrap();
    assert!(StartupOwnership::acquire(&paths).is_err());
    assert_eq!(switchy_fs::sync::read(&target).unwrap(), b"unchanged");
}

#[test]
fn clean_release_is_not_extended_by_an_inherited_open_description() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let first = StartupOwnership::acquire(&paths).unwrap();
    // try_clone shares the same open file description as a descriptor inherited
    // by fork, without racing another thread or relying on exec timing.
    let inherited = first
        .claim_file
        .lock()
        .unwrap()
        .inner()
        .try_clone()
        .unwrap();
    assert!(StartupOwnership::acquire(&paths).is_err());
    drop(first);
    let replacement = StartupOwnership::acquire(&paths).unwrap();
    drop(inherited);
    // Closing the old description must not unlock the replacement's claim.
    assert!(StartupOwnership::acquire(&paths).is_err());
    drop(replacement);
    assert!(StartupOwnership::acquire(&paths).is_ok());
}

#[test]
fn lifetime_exclusion_includes_before_readiness_and_releases_on_exit() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let claim = StartupOwnership::acquire(&paths).unwrap();
    // No socket or PID exists: the server is starting, not absent.
    assert!(!paths.server_socket().exists());
    assert!(StartupOwnership::acquire(&paths).is_err());
    drop(claim);
    assert!(StartupOwnership::acquire(&paths).is_ok());
}

#[test]
fn simultaneous_server_starts_have_one_lifetime_owner() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let barrier = std::sync::Barrier::new(3);
    switchy_thread::thread::scope(|scope| {
        let enter = || {
            barrier.wait();
            StartupOwnership::acquire(&paths)
        };
        let left = scope.spawn(enter);
        let right = scope.spawn(enter);
        barrier.wait();
        let left = left.join().unwrap();
        let right = right.join().unwrap();
        assert_ne!(left.is_ok(), right.is_ok());
    });
}

#[cfg(unix)]
#[test]
fn clean_stop_socket_owner_fixture() {
    let Some(root) = switchy_env::var_os("BMUX_CLEAN_STOP_FIXTURE_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let paths = ConfigPaths::new(
        root.join("config"),
        root.join("runtime"),
        root.join("data"),
        root.join("state"),
    );
    let runtime = switchy_async::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let claim = StartupOwnership::acquire(&paths).unwrap();
    let endpoint = bmux_ipc::IpcEndpoint::UnixSocket(paths.server_socket());
    let listener = claim.bind_endpoint(&endpoint).unwrap();
    // Even an immediately failing initialization cannot skip the persisted bind receipt.
    let initialized: Result<()> =
        runtime.block_on(async { bmux_error::bail!("initialization failed") });
    assert!(initialized.is_err());
    let metadata = switchy_fs::sync::symlink_metadata(paths.server_socket()).unwrap();
    assert_eq!(
        switchy_fs::sync::read_to_string(paths.runtime_dir.join(CLAIM_NAME)).unwrap(),
        endpoint_receipt(&metadata).unwrap()
    );
    drop(listener);
    drop(claim);
}

#[cfg(unix)]
#[switchy_async::test]
async fn clean_stop_then_restart_reclaims_only_recorded_socket() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    // The listener must never exist in the parallel test runner: unrelated
    // concurrent forks can inherit it until exec, correctly making it look live.
    // An isolated owner has no sibling threads forking; waiting for exit is the
    // deterministic close fence, not a refusal retry or relaxed ownership check.
    let output = switchy_process::Command::new(switchy_env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::startup_ownership::tests::clean_stop_socket_owner_fixture",
            "--nocapture",
        ])
        .env("BMUX_CLEAN_STOP_FIXTURE_ROOT", root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "socket owner fixture failed: {output:?}"
    );
    let second = StartupOwnership::acquire(&paths).unwrap();
    second.prepare_endpoint().await.unwrap();
    assert!(!paths.server_socket().exists());
    let socket = switchy_async::net::UnixListener::bind(
        bmux_socket_path::address(&paths.server_socket()).unwrap(),
    )
    .unwrap();
    second.record_bound_endpoint().unwrap();
    assert!(
        switchy_async::net::UnixStream::connect(
            bmux_socket_path::address(&paths.server_socket()).unwrap(),
        )
        .await
        .is_ok()
    );
    drop(socket);
}

#[cfg(unix)]
#[switchy_async::test]
async fn live_and_replacement_and_unknown_endpoints_are_preserved() {
    use std::os::unix::fs::symlink;
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let first = StartupOwnership::acquire(&paths).unwrap();
    let original = switchy_async::net::UnixListener::bind(
        bmux_socket_path::address(&paths.server_socket()).unwrap(),
    )
    .unwrap();
    first.record_bound_endpoint().unwrap();
    drop(first);
    let next = StartupOwnership::acquire(&paths).unwrap();
    assert!(next.prepare_endpoint().await.is_err()); // live even with receipt
    switchy_fs::sync::remove_file(paths.server_socket()).unwrap();
    let replacement = switchy_async::net::UnixListener::bind(
        bmux_socket_path::address(&paths.server_socket()).unwrap(),
    )
    .unwrap();
    assert!(next.prepare_endpoint().await.is_err()); // new inode, not old receipt
    drop(replacement);
    assert!(next.prepare_endpoint().await.is_err()); // refused is not ownership
    switchy_fs::sync::remove_file(paths.server_socket()).unwrap();
    switchy_fs::sync::write(paths.server_socket(), b"preserve").unwrap();
    assert!(next.prepare_endpoint().await.is_err());
    assert_eq!(
        switchy_fs::sync::read(paths.server_socket()).unwrap(),
        b"preserve"
    );
    switchy_fs::sync::remove_file(paths.server_socket()).unwrap();
    symlink(root.path().join("missing"), paths.server_socket()).unwrap();
    assert!(next.prepare_endpoint().await.is_err());
    assert!(
        switchy_fs::sync::symlink_metadata(paths.server_socket())
            .unwrap()
            .is_symlink()
    );
    drop(original);
}

#[test]
fn lifecycle_child_before_readiness() {
    let Some(root) = switchy_env::var_os("BMUX_LIFETIME_TEST_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let paths = ConfigPaths::new(
        root.join("config"),
        root.join("runtime"),
        root.join("data"),
        root.join("state"),
    );
    let claim = StartupOwnership::acquire(&paths).unwrap();
    switchy_fs::sync::write(root.join("child-claimed"), b"").unwrap();
    // This is an isolated fixture, not a production wait. The test parent kills
    // exactly its own child to prove the kernel releases ownership on crash,
    // or releases it on purpose; the claim is held until then.
    until("the parent to release the child", || {
        root.join("release-child").exists()
    });
    drop(claim);
    switchy_fs::sync::write(root.join("child-released"), b"").unwrap();
}

#[test]
fn lifecycle_frontend_before_readiness() {
    let Some(root) = switchy_env::var_os("BMUX_LIFETIME_FRONTEND_TEST_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let mut child = switchy_process::Command::new(switchy_env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::startup_ownership::tests::lifecycle_child_before_readiness",
            "--nocapture",
        ])
        .env("BMUX_LIFETIME_TEST_ROOT", &root)
        .env_remove("BMUX_LIFETIME_FRONTEND_TEST_ROOT")
        .stdin(switchy_process::Stdio::null())
        .stdout(switchy_process::Stdio::null())
        .stderr(switchy_process::Stdio::null())
        .spawn()
        .unwrap();
    // The test parent crashes this frontend. Child retains its independent claim.
    let status = child.wait().unwrap();
    panic!("server fixture exited: {status}");
}

#[test]
fn real_frontend_process_crash_before_readiness_keeps_server_owned() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let mut frontend = switchy_process::Command::new(switchy_env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::startup_ownership::tests::lifecycle_frontend_before_readiness",
            "--nocapture",
        ])
        .env("BMUX_LIFETIME_FRONTEND_TEST_ROOT", root.path())
        .env_remove("BMUX_LIFETIME_TEST_ROOT")
        .stdin(switchy_process::Stdio::null())
        .stdout(switchy_process::Stdio::null())
        .stderr(switchy_process::Stdio::null())
        .spawn()
        .unwrap();
    until("the server fixture to claim", || {
        root.path().join("child-claimed").exists()
    });
    frontend.kill().unwrap();
    frontend.wait().unwrap();
    let excluded_after_frontend_crash = StartupOwnership::acquire(&paths).is_err();
    // Release only this fixture's detached child; never signal an inferred PID.
    switchy_fs::sync::write(root.path().join("release-child"), b"").unwrap();
    until("the server fixture to release", || {
        root.path().join("child-released").exists()
    });
    assert!(excluded_after_frontend_crash);
    assert!(StartupOwnership::acquire(&paths).is_ok());
}

#[test]
fn frontend_loss_does_not_release_child_claim_and_server_crash_does() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let launch_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.path().join("frontend.lock"))
        .unwrap();
    launch_lock.lock().unwrap();
    let mut child = switchy_process::Command::new(switchy_env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::startup_ownership::tests::lifecycle_child_before_readiness",
            "--nocapture",
        ])
        .env("BMUX_LIFETIME_TEST_ROOT", root.path())
        .stdin(switchy_process::Stdio::null())
        .stdout(switchy_process::Stdio::null())
        .stderr(switchy_process::Stdio::null())
        .spawn()
        .unwrap();
    let mut exited = None;
    until("the fixture to claim", || {
        if root.path().join("child-claimed").exists() {
            return true;
        }
        exited = child.try_wait().unwrap();
        exited.is_some()
    });
    if let Some(status) = exited {
        panic!("fixture exited before claim: {status}");
    }
    drop(launch_lock); // all frontend-owned startup authority is now gone
    let before_readiness = !paths.server_socket().exists();
    let child_still_owns = StartupOwnership::acquire(&paths).is_err();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(before_readiness);
    assert!(child_still_owns);
    assert!(StartupOwnership::acquire(&paths).is_ok());
}

#[cfg(unix)]
#[test]
fn corrupt_and_future_receipts_fail_even_without_an_endpoint() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    paths.ensure_runtime_dir().unwrap();
    for receipt in [
        "future-claim-v2\n",
        "bmux-endpoint-v1 1 broken\n",
        "bmux-endpoint-v1 1 2 extra\n",
    ] {
        switchy_fs::sync::write(paths.runtime_dir.join(CLAIM_NAME), receipt).unwrap();
        let claim = StartupOwnership::acquire(&paths).unwrap();
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(runtime.block_on(claim.prepare_endpoint()).is_err());
    }
}

#[cfg(windows)]
#[switchy_async::test]
async fn windows_lifetime_claim_prevents_startup_and_pipe_name_remains_exclusive() {
    use switchy_async::net::windows::named_pipe::ServerOptions;
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    let claim = StartupOwnership::acquire(&paths).unwrap();
    assert!(StartupOwnership::acquire(&paths).is_err());
    claim.prepare_endpoint().await.unwrap();
    let pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .create(paths.server_named_pipe())
        .unwrap();
    assert!(claim.prepare_endpoint().await.is_err());
    assert!(
        ServerOptions::new()
            .first_pipe_instance(true)
            .create(paths.server_named_pipe())
            .is_err()
    );
    drop(pipe);
    drop(claim);
    let restarted = StartupOwnership::acquire(&paths).unwrap();
    restarted.prepare_endpoint().await.unwrap();
}

#[test]
fn claim_path_must_not_be_symlink_or_directory() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let paths = paths(&root);
    switchy_fs::sync::create_dir_all(paths.runtime_dir.join(CLAIM_NAME)).unwrap();
    assert!(StartupOwnership::acquire(&paths).is_err());
    #[cfg(unix)]
    {
        switchy_fs::sync::remove_dir(paths.runtime_dir.join(CLAIM_NAME)).unwrap();
        std::os::unix::fs::symlink(
            root.path().join("missing"),
            paths.runtime_dir.join(CLAIM_NAME),
        )
        .unwrap();
        assert!(StartupOwnership::acquire(&paths).is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn process_name_fixture() {
    if switchy_env::var_os("BMUX_PROCESS_NAME_TEST").is_none() {
        return;
    }
    let name = || switchy_fs::sync::read_to_string("/proc/self/comm").unwrap();
    // Started through a descriptor: the kernel's name is not the program's.
    assert_ne!(name(), "bmux-companion-\n");
    // This runs on a test thread, as bootstrap may run on a runtime's.
    restore_process_name();
    assert_eq!(name(), "bmux-companion-\n");
}

/// A companion executed through an open file is still named after its program,
/// cut to the kernel's 15 bytes.
#[cfg(target_os = "linux")]
#[test]
fn companion_started_through_a_descriptor_keeps_its_process_name() {
    use std::os::{fd::AsRawFd as _, unix::process::CommandExt as _};

    let image = File::open(switchy_env::current_exe().unwrap()).unwrap();
    // The child resolves this in its own table, before close-on-exec applies.
    let output =
        switchy_process::Command::new(format!("/proc/self/fd/{}", image.inner().as_raw_fd()))
            .arg0("/opt/bmux/bmux-companion-name")
            .args([
                "--exact",
                "runtime::startup_ownership::tests::process_name_fixture",
            ])
            .env("BMUX_PROCESS_NAME_TEST", "1")
            .stdin(switchy_process::Stdio::null())
            .output()
            .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}
