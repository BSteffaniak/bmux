use super::super::server_runtime::{
    ProcessObservation, ProcessWaitDecision, process_wait_decision,
};
use super::*;

fn metadata() -> ServerRuntimeMetadata {
    ServerRuntimeMetadata {
        pid: 42,
        version: String::new(),
        build_id: String::new(),
        executable_path: String::new(),
        started_at_epoch_ms: 100,
        slot_name: None,
    }
}

#[test]
fn completion_requires_both_identity_fields() {
    let metadata = metadata();
    for (pid, started_at_epoch_ms, expected) in [
        (42, 100, CleanupProof::Complete),
        (43, 100, CleanupProof::Unavailable),
        (42, 101, CleanupProof::Unavailable),
    ] {
        let receipt = ShutdownReceipt {
            pid,
            started_at_epoch_ms,
            error: None,
            saved: false,
        };
        assert_eq!(cleanup_proof(Some(&metadata), Some(&receipt)), expected);
    }
}

#[test]
fn missing_legacy_record_or_metadata_never_proves_cleanup() {
    let receipt = ShutdownReceipt {
        pid: 42,
        started_at_epoch_ms: 100,
        error: None,
        saved: false,
    };
    assert_eq!(
        cleanup_proof(Some(&metadata()), None),
        CleanupProof::Unavailable
    );
    assert_eq!(
        cleanup_proof(None, Some(&receipt)),
        CleanupProof::Unavailable
    );
    assert_eq!(cleanup_proof(None, None), CleanupProof::Unavailable);
    assert_eq!(report_local_stop(CleanupProof::Unavailable).unwrap(), 0);
}

#[test]
fn cleanup_failure_is_not_reported_as_success() {
    let receipt = ShutdownReceipt {
        pid: 42,
        started_at_epoch_ms: 100,
        error: Some("owned cleanup failed".into()),
        saved: false,
    };
    let proof = cleanup_proof(Some(&metadata()), Some(&receipt));
    assert_eq!(proof, CleanupProof::Failed("owned cleanup failed".into()));
    assert!(
        report_local_stop(proof)
            .unwrap_err()
            .to_string()
            .contains("owned cleanup failed")
    );
}

/// Everything was saved and the server is gone: the stop did what was asked,
/// and what a plugin left behind is only told.
#[test]
fn a_plugin_left_behind_after_everything_was_saved_is_no_failed_stop() {
    let receipt: ShutdownReceipt = serde_json::from_slice(
        br#"{"pid":42,"started_at_epoch_ms":100,"error":"plugin left behind","saved":true}"#,
    )
    .unwrap();
    let proof = cleanup_proof(Some(&metadata()), Some(&receipt));
    assert_eq!(proof, CleanupProof::Saved("plugin left behind".into()));
    assert_eq!(report_local_stop(proof).unwrap(), 0);
    assert_eq!(report_previous_shutdown(&receipt).unwrap(), 0);
}

#[test]
fn stale_failure_does_not_contaminate_another_generation() {
    let receipt = ShutdownReceipt {
        pid: 42,
        started_at_epoch_ms: 99,
        error: Some("previous generation".into()),
        saved: false,
    };
    assert_eq!(
        cleanup_proof(Some(&metadata()), Some(&receipt)),
        CleanupProof::Unavailable
    );
}

#[cfg(unix)]
#[switchy_async::test]
async fn cancelling_shutdown_observation_keeps_process_and_allows_rejoin() {
    use switchy_process::Stdio;
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let mut child = switchy_async::process::Command::new("/bin/sh")
        .args(["-c", "read line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let process = ProcessObservation::open(child.id().unwrap()).unwrap();
    let path = root.path().join("shutdown-progress.json");
    assert!(
        switchy_async::time::timeout(
            std::time::Duration::from_millis(120),
            wait_for_shutdown_progress(
                &process,
                None,
                &path,
                OWNED_STOP_TIMEOUT,
                OWNED_STOP_EXIT_BOUND
            )
        )
        .await
        .is_err()
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "detaching must not signal the process"
    );
    drop(child.stdin.take());
    child.wait().await.unwrap();
    switchy_async::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_shutdown_progress(
            &process,
            None,
            &path,
            OWNED_STOP_TIMEOUT,
            OWNED_STOP_EXIT_BOUND,
        ),
    )
    .await
    .unwrap()
    .unwrap();
}

#[cfg(unix)]
#[switchy_async::test]
async fn quiet_explicit_shutdown_waits_past_former_idle_deadline() {
    use switchy_process::Stdio;
    // A quiet server outlives the idle deadline (scaled down from
    // OWNED_STOP_TIMEOUT) and is still awaited until it exits within the bound.
    let idle = std::time::Duration::from_millis(200);
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let mut child = switchy_async::process::Command::new("sleep")
        .arg("1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let process = ProcessObservation::open(child.id().unwrap()).unwrap();
    let path = root.path().join("shutdown-progress.json");
    let started = switchy_time::Instant::now();
    let (observed, exited) = switchy_async::join!(
        switchy_async::time::timeout(
            bmux_test_support::wait::HANG_GUARD,
            wait_for_shutdown_progress(&process, None, &path, idle, OWNED_STOP_EXIT_BOUND)
        ),
        child.wait()
    );
    observed.unwrap().unwrap();
    assert!(started.elapsed() > idle * 2);
    assert!(exited.unwrap().success());
}

#[cfg(unix)]
#[switchy_async::test]
async fn stuck_server_exit_is_bounded_and_unsignalled() {
    use switchy_process::Stdio;
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let mut child = switchy_async::process::Command::new("/bin/sh")
        .args(["-c", "read line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let process = ProcessObservation::open(child.id().unwrap()).unwrap();
    let path = root.path().join("shutdown-progress.json");
    let started = switchy_time::Instant::now();
    let error = wait_for_shutdown_progress(
        &process,
        None,
        &path,
        OWNED_STOP_TIMEOUT,
        std::time::Duration::from_millis(200),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        started.elapsed() < bmux_test_support::wait::HANG_GUARD,
        "the bounded observation outlived its bound"
    );
    assert!(error.contains("did not exit"), "{error}");
    assert!(error.contains("no termination signal was sent"), "{error}");
    assert!(
        child.try_wait().unwrap().is_none(),
        "a bounded observation must not signal the process"
    );
    drop(child.stdin.take());
    child.wait().await.unwrap();
}

#[test]
fn historical_shutdown_failures_remain_failures() {
    let receipt = ShutdownReceipt {
        pid: 42,
        started_at_epoch_ms: 99,
        error: Some("capture failed".into()),
        saved: false,
    };
    assert!(
        report_previous_shutdown(&receipt)
            .unwrap_err()
            .to_string()
            .contains("capture failed")
    );
    assert_eq!(
        cleanup_proof(None, Some(&receipt)),
        CleanupProof::Unavailable
    );
}

#[test]
fn corrupt_receipt_is_an_error() {
    assert!(serde_json::from_slice::<ShutdownReceipt>(b"not JSON").is_err());
    assert!(serde_json::from_slice::<ShutdownReceipt>(br#"{"pid":42}"#).is_err());
}

#[test]
fn deadline_decisions_never_infer_exit_from_elapsed_time() {
    assert_eq!(
        process_wait_decision(false, false),
        ProcessWaitDecision::Wait
    );
    assert_eq!(
        process_wait_decision(false, true),
        ProcessWaitDecision::TimedOut
    );
    assert_eq!(
        process_wait_decision(true, false),
        ProcessWaitDecision::Exited
    );
    assert_eq!(
        process_wait_decision(true, true),
        ProcessWaitDecision::Exited
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[switchy_async::test]
async fn live_process_at_expired_deadline_is_not_success() {
    let process = ProcessObservation::open(switchy_process::id()).unwrap();
    assert!(!process.exited().unwrap());
    assert!(
        !process
            .wait(switchy_async::time::Instant::now())
            .await
            .unwrap()
    );
    assert!(!process.exited().unwrap());
}

#[test]
fn invalid_pid_is_rejected_without_signaling() {
    assert!(ProcessObservation::open(0).is_err());
}

#[test]
fn timeout_recovery_message_does_not_offer_unsafe_pid_kill() {
    assert_eq!(OWNED_STOP_TIMEOUT, std::time::Duration::from_secs(30));
    assert!(STOP_TIMEOUT_MESSAGE.contains("no termination signal was sent"));
    assert!(STOP_TIMEOUT_MESSAGE.contains("retry `server stop`"));
    assert!(STOP_TIMEOUT_MESSAGE.contains("stale PID file"));
}

#[test]
fn remote_transport_loss_is_not_successful_completion() {
    let error = report_remote_completion().unwrap_err().to_string();
    assert!(error.contains("cannot be proved"));
    assert!(error.contains("no shutdown completion record"));
    assert!(error.contains("no local fallback"));
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[switchy_async::test]
async fn owned_process_exit_remains_observed_after_reaping() {
    // Run only the test harness help, not a server or user runtime.
    let mut child = switchy_process::Command::new(switchy_env::current_exe().unwrap())
        .arg("--help")
        .stdout(switchy_process::Stdio::null())
        .stderr(switchy_process::Stdio::null())
        .spawn()
        .unwrap();
    let observation = ProcessObservation::open(child.id()).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(
        observation
            .wait(switchy_async::time::Instant::now() + std::time::Duration::from_secs(5))
            .await
            .unwrap()
    );
    // kqueue events may be consumed, but completion must remain latched.
    assert!(observation.exited().unwrap());
    assert!(observation.exited().unwrap());
}

/// A server reaped while its process is opened has exited; that is not a failure to observe it.
#[cfg(target_os = "linux")]
#[test]
fn a_process_reaped_while_it_is_opened_counts_as_exited() {
    use switchy_thread::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    let (target, done) = (AtomicU32::new(0), AtomicBool::new(false));
    switchy_thread::thread::scope(|scope| {
        let observers: [_; 4] = std::array::from_fn(|_| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let pid = target.load(Ordering::Relaxed);
                    if pid != 0 {
                        ProcessObservation::open(pid)?;
                    }
                }
                Ok::<_, bmux_error::Error>(())
            })
        });
        for _ in 0..300 {
            let mut child = switchy_process::Command::new("true").spawn().unwrap();
            target.store(child.id(), Ordering::Relaxed);
            child.wait().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        for observer in observers {
            observer.join().unwrap().unwrap();
        }
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_observation_retains_owned_kqueue() {
    let observation = ProcessObservation::open(switchy_process::id()).unwrap();
    assert!(!observation.exited().unwrap());
    assert!(!observation.exited().unwrap());
}

#[cfg(windows)]
#[test]
fn windows_observation_retains_owned_process_handle() {
    let observation = ProcessObservation::open(switchy_process::id()).unwrap();
    assert!(!observation.exited().unwrap());
    assert!(!observation.exited().unwrap());
}
