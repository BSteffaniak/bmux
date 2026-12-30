use super::*;

/// The address to connect to for a host endpoint (`v1:<socket path>`).
fn address(endpoint: &str) -> std::path::PathBuf {
    bmux_socket_path::address(std::path::Path::new(endpoint.strip_prefix("v1:").unwrap())).unwrap()
}

fn connect(endpoint: &str, accept_restore: bool) -> BufReader<UnixStream> {
    let stream = UnixStream::connect(address(endpoint)).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut reader = BufReader::new(stream);
    send(reader.get_mut(), &serde_json::json!({"protocol":PROTOCOL,"application":"test","pid":std::process::id(),"accept_restore":accept_restore})).unwrap();
    reader
}

#[test]
fn socket_persists_restores_and_manual_launch_does_not_resume() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let endpoint = host.prepare(&key, false, false, false).unwrap();
    host.bind(&key, &endpoint, std::process::id()).unwrap();
    let mut reader = connect(&endpoint, true);
    let welcome: serde_json::Value = receive(&mut reader).unwrap();
    assert!(welcome["restore"].is_null());
    let descriptor = serde_json::json!({"application":"test","session":"first"});
    send(
        reader.get_mut(),
        &serde_json::json!({"operation":"selection","revision":1,"descriptor":descriptor}),
    )
    .unwrap();
    let ack: serde_json::Value = receive(&mut reader).unwrap();
    assert_eq!(ack["revision"], 1);
    let checkpoint: Checkpoint = serde_json::from_slice(
        &std::fs::read(directory.path().join(format!("{key}.json"))).unwrap(),
    )
    .unwrap();
    assert!(checkpoint.descriptor.is_some());
    host.close(&key, &endpoint).unwrap();
    let restored = host.prepare(&key, true, false, false).unwrap();
    host.bind(&key, &restored, std::process::id()).unwrap();
    let mut reader = connect(&restored, true);
    let welcome: serde_json::Value = receive(&mut reader).unwrap();
    assert_eq!(welcome["restore"], descriptor);
    host.close(&key, &restored).unwrap();
    let manual = host.prepare(&key, false, false, false).unwrap();
    host.bind(&key, &manual, std::process::id()).unwrap();
    let mut reader = connect(&manual, true);
    let welcome: serde_json::Value = receive(&mut reader).unwrap();
    assert!(welcome["restore"].is_null());
}

#[test]
fn shell_registration_waits_for_command_boundary_even_after_bind() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, true, false).unwrap();
    host.bind(&key, &endpoint, std::process::id()).unwrap();
    let entry = host.entry(&key, &endpoint).unwrap();
    assert!(!entry.state.lock().unwrap().registration_ready());
    host.boundary(&key, &endpoint, false).unwrap(); // startup hook
    assert!(!entry.state.lock().unwrap().registration_ready());
    host.boundary(&key, &endpoint, true).unwrap(); // initial prompt
    assert!(!entry.state.lock().unwrap().registration_ready());
    host.boundary(&key, &endpoint, false).unwrap(); // actual invocation
    assert!(entry.state.lock().unwrap().registration_ready());
    host.boundary(&key, &endpoint, true).unwrap(); // command completed
    assert!(!entry.state.lock().unwrap().registration_ready());
}

/// A handshake waits for its shell's command boundary however late it comes:
/// a nested shell's start callback is a process that must start first, and on a
/// loaded host it reached the host more than ten seconds after the
/// application's hello. The wait ends on the boundary, not on elapsed time.
#[test]
fn handshake_waits_for_a_late_command_boundary() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, true, false).unwrap();
    host.bind(&key, &endpoint, std::process::id()).unwrap();
    let entry = host.entry(&key, &endpoint).unwrap();
    let peer = crate::process::inspect(std::process::id())
        .unwrap()
        .identity;
    let waiter = {
        let entry = Arc::clone(&entry);
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + HANG_GUARD;
            wait_for_command_boundary(&entry, peer, deadline)?;
            registration_target(&entry, peer, deadline)
        })
    };
    host.boundary(&key, &endpoint, true).unwrap(); // initial prompt
    let invocation = host.boundary_identity(&key, &endpoint, false).unwrap(); // command
    let Ok((target, _, shell, _)) = waiter.join().unwrap() else {
        panic!("a late command boundary must not reject the handshake")
    };
    assert_eq!(target.to_string(), invocation);
    assert!(shell);
}

/// Waiting never outlives the peer: one that exits before its boundary arrives
/// is rejected at once, without waiting for any bound.
#[test]
fn handshake_wait_ends_when_the_peer_exits() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, true, false).unwrap();
    host.bind(&key, &endpoint, std::process::id()).unwrap();
    let entry = host.entry(&key, &endpoint).unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("300")
        .spawn()
        .unwrap();
    let peer = crate::process::inspect(child.id()).unwrap().identity;
    let waiter = {
        let entry = Arc::clone(&entry);
        std::thread::spawn(move || {
            wait_for_command_boundary(&entry, peer, std::time::Instant::now() + HANG_GUARD)
        })
    };
    child.kill().unwrap();
    child.wait().unwrap();
    let Err(Rejection(code, reason)) = waiter.join().unwrap() else {
        panic!("an exited peer can never own the command")
    };
    assert_eq!(code, "ownership_rejected");
    assert_eq!(reason, "peer exited while awaiting its command boundary");
    assert!(entry.state.lock().unwrap().claim.is_none());
}

#[test]
fn shell_replay_retains_only_initial_prompt_and_command() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, false, false).unwrap();
    let entry = host.entry(&key, &endpoint).unwrap();
    {
        let mut state = entry.state.lock().unwrap();
        let registration = state
            .execution
            .register(switchy_uuid::Uuid::new_v4())
            .unwrap();
        let checkpoint = state
            .execution
            .update(registration, 1, Some("{\"application\":\"test\"}".into()))
            .unwrap();
        save(&entry.file, &checkpoint).unwrap();
        state.execution.committed(checkpoint).unwrap();
    }
    let restored = host.prepare(&key, true, true, true).unwrap();
    host.boundary(&key, &restored, true).unwrap();
    host.boundary(&key, &restored, false).unwrap();
    let entry = host.entry(&key, &restored).unwrap();
    assert!(
        entry
            .state
            .lock()
            .unwrap()
            .execution
            .committed
            .descriptor
            .is_some()
    );
    host.boundary(&key, &restored, true).unwrap();
    assert!(
        entry
            .state
            .lock()
            .unwrap()
            .execution
            .committed
            .descriptor
            .is_none()
    );
    assert!(host.boundary(&key, &endpoint, false).is_err());
}

/// Nushell runs its prompt hooks again, without running a command, when the
/// terminal's cursor-position reply misses reedline's timeout. That repeated
/// prompt ends no command, so the replayed command still receives the offer.
#[test]
fn repeated_prompt_before_replayed_command_keeps_restoration_offer() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let descriptor = "{\"application\":\"test\"}";
    let endpoint = host.prepare(&key, false, false, false).unwrap();
    {
        let entry = host.entry(&key, &endpoint).unwrap();
        let mut state = entry.state.lock().unwrap();
        let registration = state
            .execution
            .register(switchy_uuid::Uuid::new_v4())
            .unwrap();
        let checkpoint = state
            .execution
            .update(registration, 1, Some(descriptor.into()))
            .unwrap();
        save(&entry.file, &checkpoint).unwrap();
        state.execution.committed(checkpoint).unwrap();
    }
    let restored = host.prepare(&key, true, true, true).unwrap();
    let entry = host.entry(&key, &restored).unwrap();
    // Initial prompt, then the same shell prompts again before reading the
    // replayed command.
    let invocation = host.boundary_identity(&key, &restored, true).unwrap();
    assert!(!host.boundary(&key, &restored, true).unwrap());
    assert_eq!(
        host.boundary_identity(&key, &restored, true).unwrap(),
        invocation
    );
    // The replayed command starts under the restored invocation.
    assert_eq!(
        host.boundary_identity(&key, &restored, false).unwrap(),
        invocation
    );
    let mut state = entry.state.lock().unwrap();
    assert!(state.command_phase == CommandPhase::Active);
    let registration = state
        .execution
        .register(switchy_uuid::Uuid::new_v4())
        .unwrap();
    assert_eq!(
        state.execution.offer(registration).unwrap(),
        Some(descriptor)
    );
}

#[test]
fn replacing_endpoint_drains_old_writer_and_stale_close_cannot_remove_successor() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Arc::new(Host::new(directory.path().to_owned()).unwrap());
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let old_endpoint = host.prepare(&key, false, false, false).unwrap();
    let old = host.entry(&key, &old_endpoint).unwrap();
    let mut writer = old.state.lock().unwrap();
    let owner = writer
        .execution
        .register(switchy_uuid::Uuid::new_v4())
        .unwrap();
    let candidate = writer
        .execution
        .update(owner, 1, Some("{\"session\":\"latest\"}".into()))
        .unwrap();
    let replacement_host = Arc::clone(&host);
    let replacement_key = key.clone();
    let replacement = std::thread::spawn(move || {
        replacement_host
            .prepare(&replacement_key, true, false, false)
            .unwrap()
    });
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while !old.stopped.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "replacement did not fence old writer"
        );
        std::thread::yield_now();
    }
    save(&old.file, &candidate).unwrap();
    writer.execution.committed(candidate).unwrap();
    drop(writer);
    let endpoint = replacement.join().unwrap();
    let current = host.entry(&key, &endpoint).unwrap();
    assert_eq!(
        current
            .state
            .lock()
            .unwrap()
            .execution
            .committed
            .descriptor
            .as_deref(),
        Some("{\"session\":\"latest\"}")
    );
    assert!(host.close(&key, &old_endpoint).is_err());
    assert!(host.entry(&key, &endpoint).is_ok());
}

#[test]
fn versioned_socket_reopens_latest_session_after_host_shutdown() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let launch = host
        .prepare_checked(&key, false, false, false, IdentityCheck::Expected(None))
        .unwrap();
    host.bind(&key, &launch.endpoint, std::process::id())
        .unwrap();
    let mut client = connect(&launch.endpoint, true);
    let welcome: serde_json::Value = receive(&mut client).unwrap();
    assert!(welcome["restore"].is_null());
    for (revision, session) in [(1, "first"), (2, "selected-at-shutdown")] {
        send(
            client.get_mut(),
            &serde_json::json!({"operation":"selection", "revision":revision,
            "descriptor":{"application":"test", "session":session}}),
        )
        .unwrap();
        let ack: serde_json::Value = receive(&mut client).unwrap();
        assert_eq!(ack["revision"], revision);
    }
    drop(host);
    drop(client);
    let restarted = Host::new(directory.path().to_owned()).unwrap();
    let restored = restarted
        .prepare_checked(
            &key,
            true,
            false,
            false,
            IdentityCheck::Expected(Some(&launch.invocation)),
        )
        .unwrap();
    restarted
        .bind(&key, &restored.endpoint, std::process::id())
        .unwrap();
    let mut client = connect(&restored.endpoint, true);
    let welcome: serde_json::Value = receive(&mut client).unwrap();
    assert_eq!(welcome["restore"]["session"], "selected-at-shutdown");
    assert_eq!(restored.invocation, launch.invocation);
    send(
        client.get_mut(),
        &serde_json::json!({"operation":"selection","revision":1,"descriptor":null}),
    )
    .unwrap();
    let ack: serde_json::Value = receive(&mut client).unwrap();
    assert_eq!(ack["revision"], 1);
    drop(restarted);
    drop(client);
    let restarted = Host::new(directory.path().to_owned()).unwrap();
    let restored = restarted
        .prepare_checked(
            &key,
            true,
            false,
            false,
            IdentityCheck::Expected(Some(&launch.invocation)),
        )
        .unwrap();
    restarted
        .bind(&key, &restored.endpoint, std::process::id())
        .unwrap();
    let mut client = connect(&restored.endpoint, true);
    let welcome: serde_json::Value = receive(&mut client).unwrap();
    assert!(
        welcome["restore"].is_null(),
        "cleared draft must not reopen previous session"
    );
}

/// The listener waits without waking up: a close has to end it.
#[test]
fn closing_an_endpoint_ends_its_listener() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let launch = host
        .prepare_checked(&key, false, true, false, IdentityCheck::Expected(None))
        .unwrap();
    let socket = address(&launch.endpoint);
    drop(UnixStream::connect(&socket).unwrap());
    host.close(&key, &launch.endpoint).unwrap();
    // The listener removes its socket when it ends.
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while UnixStream::connect(&socket).is_ok() {
        assert!(std::time::Instant::now() < deadline, "still listening");
        std::thread::yield_now();
    }
}

#[test]
fn closed_endpoint_cannot_replace_final_invocation() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let launch = host
        .prepare_checked(&key, false, true, false, IdentityCheck::Expected(None))
        .unwrap();
    host.boundary_identity(&key, &launch.endpoint, true)
        .unwrap();
    let invocation = host
        .boundary_identity(&key, &launch.endpoint, false)
        .unwrap();
    host.close(&key, &launch.endpoint).unwrap();
    let file = directory.path().join(format!("{key}.json"));
    let final_checkpoint = std::fs::read(&file).unwrap();
    assert!(
        host.boundary_identity(&key, &launch.endpoint, true)
            .is_err()
    );
    assert_eq!(std::fs::read(&file).unwrap(), final_checkpoint);
    let restored = host
        .prepare_checked(
            &key,
            true,
            true,
            true,
            IdentityCheck::Expected(Some(&invocation)),
        )
        .unwrap();
    assert_eq!(restored.invocation, invocation);
}

#[test]
fn versioned_prepare_rejects_checkpoint_from_another_invocation() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let launch = host
        .prepare_checked(&key, false, false, false, IdentityCheck::Expected(None))
        .unwrap();
    let file = directory.path().join(format!("{key}.json"));
    let original = std::fs::read(&file).unwrap();
    for expected in [Some("wrong-invocation"), None] {
        let error = host
            .prepare_checked(&key, true, false, false, IdentityCheck::Expected(expected))
            .unwrap_err();
        assert!(error.contains("does not match pane invocation"));
        assert!(error.contains(&key));
        assert!(error.contains(expected.unwrap_or("<missing>")));
        assert!(error.contains(&launch.invocation));
        assert!(error.contains("checkpoint preserved, resume refused"));
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }
    let restored = host
        .prepare_checked(
            &key,
            true,
            false,
            false,
            IdentityCheck::Expected(Some(&launch.invocation)),
        )
        .unwrap();
    assert_eq!(restored.invocation, launch.invocation);
}

#[test]
fn versioned_boundaries_return_identity_and_missing_references_fail() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    assert!(
        host.prepare_checked(
            &key,
            true,
            false,
            false,
            IdentityCheck::Expected(Some("missing"))
        )
        .is_err()
    );
    let launch = host
        .prepare_checked(&key, false, true, false, IdentityCheck::Expected(None))
        .unwrap();
    assert_eq!(
        host.boundary_identity(&key, &launch.endpoint, true)
            .unwrap(),
        launch.invocation
    );
    let next = host
        .boundary_identity(&key, &launch.endpoint, false)
        .unwrap();
    assert_ne!(next, launch.invocation);
    let restored = host
        .prepare_checked(&key, true, true, true, IdentityCheck::Expected(Some(&next)))
        .unwrap();
    assert_eq!(
        host.boundary_identity(&key, &restored.endpoint, true)
            .unwrap(),
        next
    );
    assert_eq!(
        host.boundary_identity(&key, &restored.endpoint, false)
            .unwrap(),
        next
    );
    assert_ne!(
        host.boundary_identity(&key, &restored.endpoint, true)
            .unwrap(),
        next
    );
}

#[test]
fn old_snapshot_cannot_adopt_or_overwrite_unassociated_checkpoint() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let launch = host
        .prepare_checked(&key, false, false, false, IdentityCheck::Expected(None))
        .unwrap();
    let file = directory.path().join(format!("{key}.json"));
    let original = std::fs::read(&file).unwrap();
    assert!(
        host.prepare_checked(&key, true, false, false, IdentityCheck::Expected(None))
            .is_err()
    );
    assert_eq!(std::fs::read(&file).unwrap(), original);
    let recovered = host
        .prepare_checked(
            &key,
            true,
            false,
            false,
            IdentityCheck::Expected(Some(&launch.invocation)),
        )
        .unwrap();
    assert_eq!(recovered.invocation, launch.invocation);
}

#[test]
fn old_snapshot_without_checkpoint_starts_without_a_restore_offer() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let launch = host
        .prepare_checked(&key, true, false, false, IdentityCheck::Expected(None))
        .unwrap();
    host.bind(&key, &launch.endpoint, std::process::id())
        .unwrap();
    let mut client = connect(&launch.endpoint, true);
    let welcome: serde_json::Value = receive(&mut client).unwrap();
    assert!(welcome["restore"].is_null());
}

#[test]
fn checkpoint_read_distinguishes_missing_from_unreadable_and_oversized() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    assert!(
        load_checkpoint(&directory.path().join("missing"))
            .unwrap()
            .is_none()
    );
    assert!(load_checkpoint(directory.path()).is_err());
    let large = directory.path().join("large");
    std::fs::write(&large, vec![b' '; 65_537]).unwrap();
    assert!(load_checkpoint(&large).is_err());
}

#[test]
fn corrupt_checkpoint_does_not_become_empty_installation() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    std::fs::write(directory.path().join(format!("{key}.json")), "corrupt").unwrap();
    assert!(host.prepare(&key, true, false, false).is_err());
}

#[test]
fn kernel_peer_credentials_identify_the_connecting_process() {
    let (client, server) = UnixStream::pair().unwrap();
    assert_eq!(peer_pid(&client).unwrap(), std::process::id());
    assert_eq!(peer_pid(&server).unwrap(), std::process::id());
}

#[test]
fn actual_peer_identity_rejects_forged_pid() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, false, false).unwrap();
    host.bind(&key, &endpoint, std::process::id()).unwrap();
    let stream = UnixStream::connect(address(&endpoint)).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut reader = BufReader::new(stream);
    send(reader.get_mut(), &serde_json::json!({"protocol":PROTOCOL,"application":"test","pid":1,"accept_restore":true})).unwrap();
    let rejection: serde_json::Value = receive(&mut reader).unwrap();
    assert_eq!(rejection["protocol"], PROTOCOL);
    assert_eq!(rejection["error"]["code"], "invalid_handshake");
    assert!(receive::<serde_json::Value>(&mut reader).is_err());
}

#[test]
fn ownership_rejection_is_structured_and_does_not_claim_the_launch() {
    // PID 1 is not inspectable by unprivileged processes on every platform.
    // Use an owned live child as the different launch root, with cleanup on panic.
    struct OwnedRoot(std::process::Child);
    impl Drop for OwnedRoot {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, false, false).unwrap();
    let root = OwnedRoot(
        std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap(),
    );
    host.bind(&key, &endpoint, root.0.id()).unwrap();
    let mut reader = connect(&endpoint, true);
    let rejection: serde_json::Value = receive(&mut reader).unwrap();
    assert_eq!(rejection["error"]["code"], "ownership_rejected");
    assert!(receive::<serde_json::Value>(&mut reader).is_err());
    let entry = host.entry(&key, &endpoint).unwrap();
    assert!(entry.state.lock().unwrap().claim.is_none());
}

#[test]
fn inspection_failure_returns_a_public_rejection_without_claiming_ownership() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let endpoint = host.prepare(&key, false, false, false).unwrap();
    host.bind(&key, &endpoint, std::process::id()).unwrap();
    let entry = host.entry(&key, &endpoint).unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    send(&mut client, &serde_json::json!({"protocol": PROTOCOL, "application": "test", "pid": std::process::id(), "accept_restore": true})).unwrap();
    let mut reader = BufReader::new(server);
    let result = accept_with_inspector(&entry, &mut reader, |_, _, _, _| {
        Err("private OS diagnostic".into())
    });
    let Err(Rejection(code, _)) = result else {
        panic!("inspection failure must reject the handshake")
    };
    assert_eq!(code, "ownership_verification_unavailable");
    assert!(entry.state.lock().unwrap().claim.is_none());
}

/// Killed between a command boundary and the pane's save: the record is another invocation's.
#[test]
fn only_a_sound_record_of_another_invocation_is_set_aside() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let key = switchy_uuid::Uuid::new_v4().to_string();
    let file = directory.path().join(format!("{key}.json"));
    let aside = directory.path().join(SET_ASIDE).join(format!("{key}.json"));
    let host = Host::new(directory.path().to_owned()).unwrap();
    assert!(!host.set_aside(&key, Some("missing")).unwrap());
    let launch = host
        .prepare_checked(&key, false, true, false, IdentityCheck::Expected(None))
        .unwrap();
    assert!(host.set_aside(&key, None).is_err(), "it runs");
    host.close(&key, &launch.endpoint).unwrap();
    assert!(!host.set_aside(&key, Some(&launch.invocation)).unwrap());
    assert!(!aside.exists());
    let mut record = load_checkpoint(&file).unwrap().unwrap();
    record.descriptor = Some("{\"session\":1}".into());
    save(&file, &record).unwrap();
    for expected in [Some("another"), None] {
        assert!(host.set_aside(&key, expected).unwrap());
        assert_eq!(load_checkpoint(&aside).unwrap().unwrap(), record);
        // Until the launch replaces it, a kill leaves the same state.
        assert_eq!(load_checkpoint(&file).unwrap().unwrap(), record);
    }
    // The shell that starts instead has a record of its own; killed again at once, that one
    // is another invocation's too, but holds nothing.
    let plain = host
        .prepare_checked(&key, true, true, false, IdentityCheck::Expected(None))
        .unwrap();
    assert_ne!(plain.invocation, launch.invocation);
    host.close(&key, &plain.endpoint).unwrap();
    assert!(host.set_aside(&key, Some("another")).unwrap());
    assert_eq!(load_checkpoint(&aside).unwrap().unwrap(), record);
    // A damaged record is refused as before, and left alone.
    std::fs::write(&file, "{").unwrap();
    assert!(host.set_aside(&key, Some("another")).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"{");
}

#[test]
fn few_records_are_kept_aside() {
    let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let host = Host::new(directory.path().to_owned()).unwrap();
    for _ in 0..SET_ASIDE_LIMIT + 3 {
        let key = switchy_uuid::Uuid::new_v4().to_string();
        let record = Execution::manual().committed;
        save(&directory.path().join(format!("{key}.json")), &record).unwrap();
        assert!(host.set_aside(&key, None).unwrap());
    }
    let kept = std::fs::read_dir(directory.path().join(SET_ASIDE)).unwrap();
    assert_eq!(kept.count(), SET_ASIDE_LIMIT);
}
