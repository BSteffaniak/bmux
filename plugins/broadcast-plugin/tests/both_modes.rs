//! The broadcast plugin's generated providers, run in both packaging modes by
//! `TestHost` against a fixture relay on loopback HTTP: a connected client
//! proves local authority, registers a source, starts a publication whose
//! relay requests and publisher WebSocket run on plug-rt sockets, publishes a
//! frame the relay acknowledges, pauses, resumes and stops it, observes a
//! terminal through a real child process and private rendezvous, and
//! finally retires the instance with a publication still live, which tells
//! the relay it stopped.
//!
//! Unix only, for its fixtures rather than the plugin: the owner-private
//! directories and credential are made private by POSIX mode bits, and the
//! observer runtime is a `/bin/sh` script. The plugin runs on Windows too (a
//! named-pipe rendezvous and owner-only ACLs, which `platform::windows`'s own
//! tests cover); a Windows run of this test needs owner-only ACL fixtures
//! created as the plugin creates its own files, and a native observer.
#![cfg(unix)]
use bmux_broadcast_plugin_api::{
    broadcast_control_v1, broadcast_diagnostics_v1, broadcast_output_v1, broadcast_turnkey_v1,
};
use bmux_plugin_test::{TestHost, both_modes};
use bmux_test_support::wait::HANG_GUARD;
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use switchy_uuid::Uuid;

/// One complete browser frame of `generation` at `revision`.
fn frame(generation: &str, revision: u64) -> Vec<u8> {
    let scene =
        bmux_tui::presentation::PresentationState::new(bmux_tui::geometry::Rect::new(0, 0, 2, 1));
    let prepared = scene
        .prepare(bmux_tui::damage::Damage::Full, |_| {})
        .unwrap();
    let frame = bmux_web_renderer::BrowserFrame::from_prepared_in_generation(
        generation, revision, &prepared,
    )
    .unwrap();
    bmux_web_renderer::encode_binary(&frame).unwrap()
}

/// A loopback relay: HTTP authority routes answer with a fenced state, and
/// the publisher WebSocket acknowledges every frame. Each request is reported
/// as `(route, payload)`.
struct Relay {
    endpoint: String,
    events: mpsc::Receiver<(String, Vec<u8>)>,
    stopped: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Relay {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (events_tx, events) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let worker = std::thread::spawn(move || {
            let epoch = Uuid::new_v4();
            let mut fence = 1_u64;
            while !stop.load(Ordering::SeqCst) {
                let (stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
                let (head, body, mut stream) = read_request(stream);
                let target = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_owned();
                let route = target.rsplit('/').next().unwrap().to_owned();
                if route == "ws" {
                    let events = events_tx.clone();
                    let stop = stop.clone();
                    std::thread::spawn(move || publisher(&head, stream, &events, &stop));
                    continue;
                }
                if matches!(route.as_str(), "pause" | "resume" | "stop") {
                    fence += 1;
                }
                let state = match route.as_str() {
                    "pause" => "paused",
                    "stop" => "offline",
                    _ => "live",
                };
                let epoch = (route != "stop").then_some(epoch);
                let reply = if route == "health" {
                    serde_json::json!({
                        "status": "ok",
                        "renderer": format!("bmwp-{}", bmux_web_renderer::BINARY_WIRE_VERSION),
                    })
                } else {
                    serde_json::json!({
                        "epoch": epoch, "fence": fence.to_string(), "state": state,
                    })
                }
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
                let _ = events_tx.send((route, body));
            }
        });
        Self {
            endpoint,
            events,
            stopped,
            worker: Some(worker),
        }
    }

    /// The next request for `route`, skipping heartbeats.
    fn event(&self, route: &str) -> Vec<u8> {
        loop {
            let (event, payload) = self
                .events
                .recv_timeout(HANG_GUARD)
                .unwrap_or_else(|_| panic!("relay saw no {route}"));
            if event == route {
                return payload;
            }
            assert!(
                matches!(event.as_str(), "heartbeat" | "frame" | "status"),
                "unexpected relay request {event} while waiting for {route}"
            );
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Read one request head and its `Content-Length` body.
fn read_request(mut stream: std::net::TcpStream) -> (String, Vec<u8>, std::net::TcpStream) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")
                .map(|value| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    (head, body, stream)
}

/// Accept the publisher WebSocket whose request head was read, and
/// acknowledge every frame it sends.
fn publisher(
    head: &str,
    mut stream: std::net::TcpStream,
    events: &mpsc::Sender<(String, Vec<u8>)>,
    stop: &AtomicBool,
) {
    use switchy_http::ws::Message;
    use switchy_http_wire::{Limits, Parsed, parse_request, ws};
    let Ok(Parsed::Complete(request, _)) = parse_request(head.as_bytes(), &Limits::DEFAULT) else {
        panic!("malformed publisher upgrade");
    };
    assert_eq!(
        request.headers.get("authorization"),
        Some(format!("Bearer {}", "k".repeat(40)).as_str())
    );
    let mut response = Vec::new();
    ws::Upgrade::from_request(&request)
        .unwrap()
        .accept(None)
        .encode(&mut response);
    stream.write_all(&response).unwrap();
    let mut decoder = ws::Decoder::new(ws::Role::Server, 8 << 20, 8 << 20);
    let mut buffer = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        let message = loop {
            let Ok((message, used)) = decoder.decode(&buffer) else {
                break None;
            };
            buffer.drain(..used);
            if message.is_some() {
                break message;
            }
            let mut chunk = [0; 16384];
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break None,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            }
        };
        let Some(message) = message else {
            return;
        };
        let Message::Binary(bytes) = message else {
            continue;
        };
        let frame = bmux_web_renderer::decode_binary(&bytes, None).unwrap();
        let ack = serde_json::json!({
            "type": "ack",
            "generation": frame.generation(),
            "revision": frame.revision().to_string(),
        });
        let mut encoded = Vec::new();
        ws::encode(&Message::Text(ack.to_string()), None, &mut encoded);
        stream.write_all(&encoded).unwrap();
        let _ = events.send(("frame".into(), bytes.to_vec()));
    }
}

/// Create `dir` owner-private.
fn private_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// An owner-private directory and a credential file in it.
fn private_credential(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    private_dir(root);
    let path = root.join("credential");
    std::fs::write(&path, "k".repeat(40)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

/// Wait until `check` holds, polling a status.
async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while !check().await {
        assert!(
            std::time::Instant::now() < deadline,
            "hung waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_lifecycle_runs_on_plug_rt_in_both_modes() {
    both_modes(|mode| async move {
        let host = TestHost::new(mode)
            .load(bmux_broadcast_plugin::plugin_crate())
            .await?;
        let connection = host.connection();
        // A real host's runtime, configuration and state directories exist
        // and are owner-private; the test host leaves them to the plugin.
        let runtime_dir = PathBuf::from(&connection.runtime_dir);
        for dir in [
            &connection.runtime_dir,
            &connection.config_dir,
            &connection.state_dir,
        ] {
            private_dir(Path::new(dir));
        }
        let credential = private_credential(&PathBuf::from(&connection.data_dir).join("keys"));
        let relay = Relay::start();
        let caller = Uuid::new_v4();
        let control = host.remote_as_client::<broadcast_control_v1::v1::Client>(caller);
        let output = host.remote_as_client::<broadcast_output_v1::v1::Client>(caller);
        let diagnostics = host.remote_as_client::<broadcast_diagnostics_v1::v1::Client>(caller);
        let source = Uuid::new_v4().to_string();

        // Without local proof nothing is admitted, and the credential path is
        // never read first.
        let refused = control
            .start_publication(
                relay.endpoint.clone(),
                "main".into(),
                "/nonexistent/private-file-must-not-be-read".into(),
                source.clone(),
            )
            .await
            .expect_err("unproven callers are refused");
        assert!(
            refused.to_string().contains("local_authorization_required"),
            "{mode:?}: {refused}"
        );
        let anonymous = host
            .remote::<broadcast_control_v1::v1::Client>()
            .prepare_local()
            .await
            .expect_err("anonymous callers are refused");
        assert!(anonymous.to_string().contains("authentication_required"));

        assert!(control.prepare_local().await?);
        let proof = std::fs::read(runtime_dir.join("broadcast-local-proof")).unwrap();
        assert!(control.authorize(proof).await?);

        // Guided commands run on plug-rt too: setup checks the relay's health
        // and saves a profile, and the doctor checks it again.
        let credential_arg = credential.display().to_string();
        let setup = [
            "--profile",
            "work",
            "--endpoint",
            relay.endpoint.as_str(),
            "--credential-file",
            credential_arg.as_str(),
            "--default",
        ];
        assert_eq!(
            host.command("bmux.broadcast", "broadcast-setup", &setup)
                .await?,
            0
        );
        relay.event("health");
        assert_eq!(
            host.command(
                "bmux.broadcast",
                "broadcast",
                &["doctor", "--profile", "work"]
            )
            .await?,
            0
        );
        relay.event("health");

        let registered = output.register(source.clone()).await?;
        assert!(!registered.selected);
        let started = control
            .start_publication(
                relay.endpoint.clone(),
                "main".into(),
                credential.display().to_string(),
                source.clone(),
            )
            .await?;
        assert_eq!(started.local, "running", "{mode:?}");
        assert_eq!(started.source_id.as_deref(), Some(source.as_str()));
        relay.event("start");

        let state = output.poll(source.clone()).await?;
        assert!(state.selected);
        let first = frame("both-modes", 1);
        assert!(
            output
                .publish(source.clone(), state.refresh, first.clone())
                .await?
        );
        assert_eq!(relay.event("frame"), first, "{mode:?}: the full frame");
        until("the acknowledged frame", || async {
            control
                .status()
                .await
                .is_ok_and(|status| status.remote == "live")
        })
        .await;
        let snapshot = diagnostics.status().await?;
        assert!(snapshot.acknowledgements >= 1, "{mode:?}: {snapshot:?}");
        assert!(snapshot.full_frames >= 1);

        assert_eq!(control.pause_publication().await?.local, "paused");
        relay.event("pause");
        // Resuming re-fences the relay: pause, then resume.
        assert_eq!(control.resume_publication().await?.local, "running");
        relay.event("pause");
        relay.event("resume");
        let stopped = control.stop_publication().await?;
        assert_eq!(
            (stopped.local.as_str(), stopped.remote.as_str()),
            ("stopped", "offline")
        );
        relay.event("stop");

        // A profile start owned by this client, and its scoped stop.
        let turnkey = host.remote_as_client::<broadcast_turnkey_v1::v1::Client>(caller);
        output.poll(source.clone()).await?;
        let publication = turnkey
            .start_profile(Some("work".into()), source.clone())
            .await?;
        assert_eq!(publication.local, "running", "{mode:?}");
        assert!(
            publication
                .viewer_url
                .as_deref()
                .is_some_and(|url| url.ends_with("/live?channel=main"))
        );
        relay.event("start");
        assert!(!turnkey.stop_owned("not-the-token".into()).await?);
        assert!(turnkey.stop_owned(publication.token).await?);
        relay.event("stop");

        // A terminal observer: its runtime is verified by digest and
        // version, then launched with a private rendezvous; it exits at once,
        // which retires its source.
        let fixture = PathBuf::from(&connection.data_dir).join("observer-fixture");
        let script =
            b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo fixture; exit 0; fi\nexit 7\n";
        std::fs::write(&fixture, script).unwrap();
        std::fs::set_permissions(&fixture, {
            use std::os::unix::fs::PermissionsExt;
            std::fs::Permissions::from_mode(0o700)
        })
        .unwrap();
        // Run the new fixture once outside any deadline: macOS checks an
        // executable on its first launch, and while a full test suite is
        // launching hundreds of fresh binaries that check can outlast the
        // runtime probe's deadline.
        let warmed = std::process::Command::new(&fixture)
            .arg("--version")
            .output()
            .unwrap();
        assert!(warmed.status.success(), "{warmed:?}");
        let observed = Uuid::new_v4().to_string();
        control
            .terminal(
                observed.clone(),
                Uuid::new_v4().to_string(),
                fixture.display().to_string(),
                switchy_digest::sha256_hex(script),
                "fixture".into(),
                80,
                24,
            )
            .await?;
        until("the exited observer's source to retire", || async {
            turnkey.sources().await.is_ok_and(|sources| {
                sources
                    .iter()
                    .all(|described| described.source_id != observed)
            })
        })
        .await;
        let wrong_digest = control
            .terminal(
                Uuid::new_v4().to_string(),
                Uuid::new_v4().to_string(),
                fixture.display().to_string(),
                "0".repeat(64),
                "fixture".into(),
                80,
                24,
            )
            .await
            .expect_err("a runtime whose digest differs is refused");
        assert!(wrong_digest.to_string().contains("runtime_identity"));

        // Retiring the instance while live tells the relay it stopped.
        output.register(source.clone()).await?;
        control
            .start_publication(
                relay.endpoint.clone(),
                "main".into(),
                credential.display().to_string(),
                source.clone(),
            )
            .await?;
        relay.event("start");
        host.shutdown().await?;
        relay.event("stop");
        Ok(())
    })
    .await
    .unwrap();
}
