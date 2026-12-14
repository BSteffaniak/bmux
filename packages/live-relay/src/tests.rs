use super::*;
include!("observability_tests.rs");
use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};
use bmux_web_renderer::{BrowserFrame, decode_binary, encode_binary, encode_delta};
use switchy_http::ws::Message as ClientMessage;
use switchy_http_wire::Url;

type Client = switchy_http::ws::WebSocket<switchy_http::native::Transport>;
type Connected = std::result::Result<
    (Client, switchy_http_wire::Response),
    switchy_http::native::WsConnectError,
>;
/// Open a WebSocket to the fixture with these request fields and offered subprotocols.
async fn connect_async_with(url: &str, fields: &[(&str, String)], protocols: &[&str]) -> Connected {
    let mut headers = HeaderMap::new();
    for (name, value) in fields {
        headers.append(name, value).unwrap();
    }
    switchy_http::native::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .websocket(
            &Url::parse(url).unwrap(),
            protocols,
            &headers,
            MAX_BYTES,
            MAX_BYTES,
        )
        .await
}
async fn connect_async(url: String) -> Connected {
    connect_async_with(&url, &[], &[]).await
}
trait IntoText {
    fn into_text(self) -> std::result::Result<String, ClientMessage>;
}
impl IntoText for ClientMessage {
    fn into_text(self) -> std::result::Result<String, ClientMessage> {
        match self {
            ClientMessage::Text(text) => Ok(text),
            other => Err(other),
        }
    }
}
fn frame(revision: u64) -> BrowserFrame {
    let state = PresentationState::new(Rect::new(0, 0, 8, 2));
    let prepared = state.prepare(Damage::Full, |_| {}).unwrap();
    BrowserFrame::from_prepared_in_generation("ws-test", revision, &prepared).unwrap()
}
async fn message(client: &mut Client) -> ClientMessage {
    loop {
        let value = timeout(bmux_test_support::wait::HANG_GUARD, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let ClientMessage::Ping(bytes) = value {
            client.send(ClientMessage::Pong(bytes)).await.unwrap();
        } else {
            return value;
        }
    }
}
async fn binary(client: &mut Client) -> Vec<u8> {
    loop {
        if let ClientMessage::Binary(bytes) = message(client).await {
            return bytes;
        }
    }
}
async fn ack(client: &mut Client, revision: u64) {
    client
        .send(ClientMessage::Text(
            json!({"type":"ack", "generation":"ws-test", "revision":revision.to_string()})
                .to_string(),
        ))
        .await
        .unwrap();
}
struct Fixture {
    app: App,
    url: String,
    task: tokio::task::JoinHandle<()>,
    directory: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
impl Fixture {
    async fn new() -> Self {
        Self::with_egress(16 * 1024 * 1024, 64 * 1024 * 1024).await
    }
    async fn with_egress(viewer_egress_sec: u64, aggregate_egress_sec: u64) -> Self {
        let directory = env::temp_dir().join(format!("bmux-relay-ws-test-{}", Uuid::new_v4()));
        let mut relay = Relay::open(directory.join("authority.json"), now()).unwrap();
        relay.start(Uuid::new_v4(), now()).unwrap();
        let (updates, _) = watch::channel(relay.view());
        let app = App {
            telemetry: Arc::new(Observability::default()),
            relay: Arc::new(Mutex::new(relay)),
            updates,
            publisher_key: switchy_digest::sha256(b"publisher-test-key"),
            metrics_key: switchy_digest::sha256(b"metrics-test-key"),
            origins: Arc::new(HashSet::from(["https://bmux.dev".to_owned()])),
            viewers: Arc::new(Semaphore::new(2)),
            publisher: Arc::new(Semaphore::new(1)),
            requests: Arc::new(Semaphore::new(16)),
            frames: Arc::new(AtomicU64::new(0)),
            repairs: Arc::new(AtomicU64::new(0)),
            limits: Limits {
                viewers: 2,
                message_bytes: MAX_BYTES,
                frames_sec: 60,
                bytes_sec: 32 * 1024 * 1024,
                viewer_egress_sec,
                aggregate_egress_sec,
            },
            ingress: Arc::new(Mutex::new(Rate::new())),
            admission: Arc::new(Admission::new(
                admission::ClientAddress::Peer,
                admission::Budgets::default(),
            )),
            uploaded_bytes: Arc::new(AtomicU64::new(0)),
            delivered_bytes: Arc::new(AtomicU64::new(0)),
            egress: Arc::new(Mutex::new(Rate::new())),
            viewer_throttled: Arc::new(AtomicU64::new(0)),
            aggregate_throttled: Arc::new(AtomicU64::new(0)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = app.clone();
        let task = tokio::spawn(async move {
            serve(listener, server, std::future::pending())
                .await
                .unwrap();
        });
        Self {
            app,
            url,
            task,
            directory,
        }
    }
    async fn viewer(&self) -> Client {
        connect_async_with(
            &format!("{}/v1/viewer/ws", self.url),
            &[("origin", "https://bmux.dev".to_owned())],
            &[],
        )
        .await
        .unwrap()
        .0
    }
    async fn publisher(&self) -> Client {
        let authority = self.app.relay.lock().await.authority.clone();
        connect_async_with(
            &format!("{}/v1/publisher/ws", self.url),
            &[
                ("authorization", "Bearer publisher-test-key".to_owned()),
                ("x-bmux-epoch", authority.epoch.unwrap().to_string()),
                ("x-bmux-fence", authority.fence.to_string()),
            ],
            &[],
        )
        .await
        .unwrap()
        .0
    }
}
#[tokio::test]
async fn late_viewer_receives_complete_current_frame_after_deltas() {
    let fixture = Fixture::new().await;
    let mut publisher = fixture.publisher().await;
    let make = |revision, text: &str| {
        let mut value = serde_json::to_value(frame(revision)).unwrap();
        for (index, ch) in text.chars().enumerate() {
            value["buffer"]["cells"][index]["symbol"] = ch.to_string().into();
        }
        value["image_scene"] = serde_json::json!({"active": {
            "image": {"key":"image", "payload":{"Pixels":{"bytes":vec![123_u8; 4096],
                "width":32,"height":32,"format":"Rgba8"}},
                "destination":{"x":0,"y":0,"width":1,"height":1},
                "clip":{"x":0,"y":0,"width":8,"height":2}, "lifecycle":"Persistent"}
        }});
        serde_json::from_value::<BrowserFrame>(value).unwrap()
    };
    let first = make(1, "ABCDEFGHretained");
    let second = make(2, "ABcDEFGHretained");
    let third = make(3, "ABcDEFGHretainEd");
    for bytes in [
        encode_binary(&first).unwrap(),
        encode_delta(&second, &first).unwrap(),
        encode_delta(&third, &second).unwrap(),
    ] {
        publisher.send(ClientMessage::Binary(bytes)).await.unwrap();
        assert!(
            message(&mut publisher)
                .await
                .into_text()
                .unwrap()
                .contains("ack")
        );
    }
    let mut viewer = fixture.viewer().await;
    let received = decode_binary(&binary(&mut viewer).await, None).unwrap();
    assert_eq!(received.buffer(), third.buffer());
    assert_eq!(received.image_scene(), third.image_scene());
    assert_eq!(received.revision(), 3);
    ack(&mut viewer, 3).await;
    let fourth = make(4, "ABcDEFGHretainED");
    publisher
        .send(ClientMessage::Binary(
            encode_delta(&fourth, &third).unwrap(),
        ))
        .await
        .unwrap();
    assert!(
        message(&mut publisher)
            .await
            .into_text()
            .unwrap()
            .contains("ack")
    );
    let received = decode_binary(&binary(&mut viewer).await, Some(&received)).unwrap();
    assert_eq!(received.buffer(), fourth.buffer());
    assert_eq!(received.image_scene(), fourth.image_scene());
    viewer.close(None).await.unwrap();
    let mut reconnected = fixture.viewer().await;
    let repaired = decode_binary(&binary(&mut reconnected).await, None).unwrap();
    assert_eq!(repaired.buffer(), fourth.buffer());
    assert_eq!(repaired.image_scene(), fourth.image_scene());
    assert_eq!(repaired.revision(), fourth.revision());
}

#[tokio::test]
async fn real_ws_full_delta_ack_and_slow_viewer_snapshot_repair() {
    let fixture = Fixture::new().await;
    let mut viewer = fixture.viewer().await;
    assert!(matches!(message(&mut viewer).await, ClientMessage::Text(_)));
    let mut publisher = fixture.publisher().await;
    let first = frame(1);
    let second = frame(2);
    let third = frame(3);
    publisher
        .send(ClientMessage::Binary(encode_binary(&first).unwrap()))
        .await
        .unwrap();
    assert!(
        message(&mut publisher)
            .await
            .into_text()
            .unwrap()
            .contains("ack")
    );
    let bytes = binary(&mut viewer).await;
    assert_eq!(decode_binary(&bytes, None).unwrap().revision(), 1);
    // Hold viewer ACK while publisher advances twice. No per-viewer delta queue.
    publisher
        .send(ClientMessage::Binary(
            encode_delta(&second, &first).unwrap(),
        ))
        .await
        .unwrap();
    assert!(
        message(&mut publisher)
            .await
            .into_text()
            .unwrap()
            .contains("ack")
    );
    publisher
        .send(ClientMessage::Binary(
            encode_delta(&third, &second).unwrap(),
        ))
        .await
        .unwrap();
    assert!(
        message(&mut publisher)
            .await
            .into_text()
            .unwrap()
            .contains("ack")
    );
    ack(&mut viewer, 1).await;
    let bytes = binary(&mut viewer).await;
    assert_eq!(
        decode_binary(&bytes, None).unwrap().revision(),
        3,
        "gapped viewer must receive a full"
    );
    ack(&mut viewer, 3).await;
    let fourth = frame(4);
    publisher
        .send(ClientMessage::Binary(
            encode_delta(&fourth, &third).unwrap(),
        ))
        .await
        .unwrap();
    assert!(
        message(&mut publisher)
            .await
            .into_text()
            .unwrap()
            .contains("ack")
    );
    let bytes = binary(&mut viewer).await;
    assert!(decode_binary(&bytes, None).is_err());
    assert_eq!(decode_binary(&bytes, Some(&third)).unwrap().revision(), 4);
    viewer
        .send(ClientMessage::Text("{\"type\":\"repair\"}".into()))
        .await
        .unwrap();
    assert_eq!(
        decode_binary(&binary(&mut viewer).await, None)
            .unwrap()
            .revision(),
        4
    );
}
#[tokio::test]
async fn origins_authentication_and_viewer_limit_are_enforced_over_http_upgrade() {
    let fixture = Fixture::new().await;
    assert!(
        connect_async(format!("{}/v1/viewer/ws", fixture.url))
            .await
            .is_err()
    );
    assert!(
        connect_async_with(
            &format!("{}/v1/viewer/ws", fixture.url),
            &[("origin", "https://evil.example".to_owned())],
            &[],
        )
        .await
        .is_err()
    );
    assert!(
        connect_async(format!("{}/v1/publisher/ws", fixture.url))
            .await
            .is_err()
    );
    let _first = fixture.viewer().await;
    let _second = fixture.viewer().await;
    assert!(
        connect_async_with(
            &format!("{}/v1/viewer/ws", fixture.url),
            &[("origin", "https://bmux.dev".to_owned())],
            &[],
        )
        .await
        .is_err()
    );
}
#[tokio::test]
async fn pause_fences_an_already_connected_publisher() {
    let fixture = Fixture::new().await;
    let mut publisher = fixture.publisher().await;
    {
        let mut relay = fixture.app.relay.lock().await;
        relay.control("pause", now()).unwrap();
        fixture.app.updates.send_replace(relay.view());
    }
    publisher
        .send(ClientMessage::Binary(encode_binary(&frame(1)).unwrap()))
        .await
        .unwrap();
    let response = timeout(bmux_test_support::wait::HANG_GUARD, publisher.next())
        .await
        .unwrap();
    assert!(!matches!(response, Some(Ok(ClientMessage::Text(ref text))) if text.contains("ack")));
    assert!(fixture.app.relay.lock().await.delivery.is_none());
}
#[test]
fn exact_key_authorization_and_rate_limits() {
    let expected: [u8; 32] = switchy_digest::sha256(b"test-key");
    let mut headers = HeaderMap::new();
    assert!(authorize(&headers, &expected).is_err());
    headers.insert("authorization", "Bearer wrong").unwrap();
    assert!(authorize(&headers, &expected).is_err());
    headers.insert("authorization", "Bearer test-key").unwrap();
    assert!(authorize(&headers, &expected).is_ok());
    let mut rate = Rate::new();
    assert!(rate.admit(10, 2, 20));
    assert!(rate.admit(10, 2, 20));
    assert!(!rate.admit(1, 2, 20));
}

#[tokio::test]
async fn stop_and_expiry_revoke_socket_and_notify_viewer() {
    for expire in [false, true] {
        let fixture = Fixture::new().await;
        let mut viewer = fixture.viewer().await;
        let _ = message(&mut viewer).await;
        let mut publisher = fixture.publisher().await;
        publisher
            .send(ClientMessage::Binary(encode_binary(&frame(1)).unwrap()))
            .await
            .unwrap();
        let _ = message(&mut publisher).await;
        let _ = binary(&mut viewer).await;
        ack(&mut viewer, 1).await;
        {
            let mut relay = fixture.app.relay.lock().await;
            if expire {
                let expiry = relay.authority.expires_ms;
                assert!(relay.expire(expiry).unwrap());
            } else {
                relay.control("stop", now()).unwrap();
            }
            fixture.app.updates.send_replace(relay.view());
        }
        let state = message(&mut viewer).await.into_text().unwrap();
        let state: Value = serde_json::from_str(&state).unwrap();
        assert_eq!(state["state"], "offline");
        assert_eq!(state["lease_remaining_ms"], 0);
        let disconnected = timeout(bmux_test_support::wait::HANG_GUARD, async {
            loop {
                match publisher.next().await {
                    Some(Ok(ClientMessage::Ping(bytes))) => {
                        let _ = publisher.send(ClientMessage::Pong(bytes)).await;
                    }
                    Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) | None => break,
                    other => panic!("revoked publisher received unexpected message: {other:?}"),
                }
            }
        })
        .await;
        assert!(disconnected.is_ok(), "revoked publisher must disconnect");
        assert!(fixture.app.relay.lock().await.delivery.is_none());
    }
}

#[tokio::test]
async fn publisher_reconnect_requires_new_full_even_with_retained_baseline() {
    let fixture = Fixture::new().await;
    let first = frame(1);
    let second = frame(2);
    let mut publisher = fixture.publisher().await;
    publisher
        .send(ClientMessage::Binary(encode_binary(&first).unwrap()))
        .await
        .unwrap();
    let _ = message(&mut publisher).await;
    publisher.close(None).await.unwrap();
    timeout(bmux_test_support::wait::HANG_GUARD, async {
        while fixture.app.publisher.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut publisher = fixture.publisher().await;
    publisher
        .send(ClientMessage::Binary(
            encode_delta(&second, &first).unwrap(),
        ))
        .await
        .unwrap();
    let repair: Value =
        serde_json::from_str(&message(&mut publisher).await.into_text().unwrap()).unwrap();
    assert_eq!(repair["type"], "repair");
    publisher
        .send(ClientMessage::Binary(encode_binary(&second).unwrap()))
        .await
        .unwrap();
    let ack: Value =
        serde_json::from_str(&message(&mut publisher).await.into_text().unwrap()).unwrap();
    assert_eq!(ack["revision"], "2");
}

#[tokio::test]
async fn one_cell_bmwp4_patch_is_forwarded_unchanged_and_tiny() {
    let fixture = Fixture::new().await;
    let state = PresentationState::new(Rect::new(0, 0, 160, 40));
    let prepared = state.prepare(Damage::Full, |_| {}).unwrap();
    let first = BrowserFrame::from_prepared_in_generation("ws-test", 1, &prepared).unwrap();
    let mut value = serde_json::to_value(&first).unwrap();
    value["revision"] = 2.into();
    value["buffer"]["cells"][100]["symbol"] = "x".into();
    let second: BrowserFrame = serde_json::from_value(value).unwrap();
    let patch = encode_delta(&second, &first).unwrap();
    let full = encode_binary(&second).unwrap();
    assert!(
        patch.len() < full.len() / 4,
        "one-cell patch must not send a full row/frame"
    );
    let mut viewer = fixture.viewer().await;
    let _ = message(&mut viewer).await;
    let mut publisher = fixture.publisher().await;
    publisher
        .send(ClientMessage::Binary(encode_binary(&first).unwrap()))
        .await
        .unwrap();
    let _ = message(&mut publisher).await;
    let _ = binary(&mut viewer).await;
    ack(&mut viewer, 1).await;
    publisher
        .send(ClientMessage::Binary(patch.clone()))
        .await
        .unwrap();
    let _ = message(&mut publisher).await;
    let received = binary(&mut viewer).await;
    assert_eq!(received.as_slice(), patch.as_slice());
    assert_eq!(decode_binary(&received, Some(&first)).unwrap(), second);
}

async fn expect_throttled_disconnect(client: &mut Client) {
    timeout(bmux_test_support::wait::HANG_GUARD, async {
        loop {
            match client.next().await {
                Some(Ok(ClientMessage::Ping(bytes))) => {
                    let _ = client.send(ClientMessage::Pong(bytes)).await;
                }
                Some(Ok(ClientMessage::Text(_))) => {} // Initial authority state is permitted.
                Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) | None => break,
                other => panic!("throttled viewer received payload: {other:?}"),
            }
        }
    })
    .await
    .expect("egress exhaustion must disconnect, not queue");
}

#[tokio::test]
async fn tiny_viewer_budget_bounds_repair_snapshots() {
    let full = encode_binary(&frame(1)).unwrap();
    let fixture = Fixture::with_egress(full.len() as u64, 1024 * 1024).await;
    let mut publisher = fixture.publisher().await;
    publisher.send(ClientMessage::Binary(full)).await.unwrap();
    let _ = message(&mut publisher).await;
    let mut viewer = fixture.viewer().await;
    let _ = binary(&mut viewer).await;
    viewer
        .send(ClientMessage::Text("{\"type\":\"repair\"}".into()))
        .await
        .unwrap();
    expect_throttled_disconnect(&mut viewer).await;
    assert_eq!(fixture.app.viewer_throttled.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.app.aggregate_throttled.load(Ordering::Relaxed), 0);
    assert!(
        fixture
            .app
            .telemetry
            .metrics()
            .contains("event=\"viewer\",reason=\"viewer_throttled\"} 1")
    );
}

#[tokio::test]
async fn aggregate_budget_survives_snapshot_reconnect() {
    let full = encode_binary(&frame(1)).unwrap();
    let fixture = Fixture::with_egress(1024 * 1024, full.len() as u64).await;
    let mut publisher = fixture.publisher().await;
    publisher.send(ClientMessage::Binary(full)).await.unwrap();
    let _ = message(&mut publisher).await;
    let mut first = fixture.viewer().await;
    let _ = binary(&mut first).await;
    first.close(None).await.unwrap();
    let mut reconnected = fixture.viewer().await;
    expect_throttled_disconnect(&mut reconnected).await;
    assert_eq!(fixture.app.aggregate_throttled.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.app.viewer_throttled.load(Ordering::Relaxed), 0);
    assert!(
        fixture
            .app
            .telemetry
            .metrics()
            .contains("event=\"viewer\",reason=\"aggregate_throttled\"} 1")
    );
}

#[tokio::test]
async fn egress_admission_exact_limit_patch_and_window_reset() {
    let fixture = Fixture::with_egress(10, 15).await;
    let mut first = Rate::new();
    assert!(admit_egress(&fixture.app, &mut first, 8).await); // Snapshot.
    assert!(admit_egress(&fixture.app, &mut first, 2).await); // Patch.
    assert!(!admit_egress(&fixture.app, &mut first, 1).await);
    let mut other = Rate::new();
    assert!(admit_egress(&fixture.app, &mut other, 5).await);
    assert!(!admit_egress(&fixture.app, &mut other, 1).await);
    first.started = Instant::now() - Duration::from_secs(2);
    fixture.app.egress.lock().await.started = Instant::now() - Duration::from_secs(2);
    assert!(admit_egress(&fixture.app, &mut first, 10).await);
    assert_eq!(fixture.app.viewer_throttled.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.app.aggregate_throttled.load(Ordering::Relaxed), 1);
}

/// The status a raw HTTP/1.1 request gets from the fixture.
async fn http_status(fixture: &Fixture, request: String) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = fixture.url.trim_start_matches("ws://").to_owned();
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    timeout(
        bmux_test_support::wait::HANG_GUARD,
        stream.read_to_end(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    String::from_utf8_lossy(&response)[9..12].parse().unwrap()
}

#[tokio::test]
async fn http_routes_methods_bodies_and_media_types_keep_their_statuses() {
    let fixture = Fixture::new().await;
    let auth = "Authorization: Bearer publisher-test-key\r\n";
    let post = |path: &str, headers: &str, body: &str| {
        format!(
            "POST {path} HTTP/1.1\r\nHost: relay\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let get =
        |path: &str| format!("GET {path} HTTP/1.1\r\nHost: relay\r\nConnection: close\r\n\r\n");
    assert_eq!(http_status(&fixture, get("/health")).await, 200);
    assert_eq!(http_status(&fixture, get("/missing")).await, 404);
    assert_eq!(http_status(&fixture, post("/health", "", "")).await, 405);
    assert_eq!(http_status(&fixture, get("/v1/publisher/pause")).await, 405);
    assert_eq!(http_status(&fixture, get("/v1/publisher/start")).await, 405);
    // Bodies: media type (415), syntax (400), shape (422), size (413) before auth.
    assert_eq!(
        http_status(&fixture, post("/v1/publisher/start", "", "{}")).await,
        415
    );
    let json = "Content-Type: application/json\r\n";
    assert_eq!(
        http_status(&fixture, post("/v1/publisher/start", json, "{")).await,
        400
    );
    assert_eq!(
        http_status(&fixture, post("/v1/publisher/start", json, "{\"other\":1}")).await,
        422
    );
    assert_eq!(
        http_status(
            &fixture,
            post("/v1/publisher/start", json, &"x".repeat(2048))
        )
        .await,
        413
    );
    // Routes that never read a body ignore its size: this fails on auth, not 413.
    assert_eq!(
        http_status(&fixture, post("/v1/publisher/pause", "", &"x".repeat(2048))).await,
        401
    );
    // Authenticated, well-formed, but a lease is already active.
    let start = format!("{json}{auth}");
    let body = format!("{{\"publisher_id\":\"{}\"}}", Uuid::new_v4());
    assert_eq!(
        http_status(&fixture, post("/v1/publisher/start", &start, &body)).await,
        409
    );
    assert_eq!(
        http_status(&fixture, post("/v1/publisher/start", json, &body)).await,
        401
    );
    // A WebSocket route without an upgrade.
    assert_eq!(http_status(&fixture, get("/v1/viewer/ws")).await, 400);
}

/// A raw HTTP/1.1 GET with extra header lines.
fn raw_get(path: &str, headers: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: relay\r\n{headers}Connection: close\r\n\r\n")
}

#[tokio::test]
async fn anonymous_flood_cannot_starve_the_publisher() {
    let fixture = Fixture::new().await;
    let epoch = fixture.app.relay.lock().await.authority.epoch.unwrap();
    // Exhaust this client's anonymous budget.
    let mut throttled = false;
    for _ in 0..64 {
        if http_status(&fixture, raw_get("/nope", "")).await == 429 {
            throttled = true;
            break;
        }
    }
    assert!(throttled, "anonymous requests must be rate limited");
    // The same address, holding the publisher key, still gets through.
    let auth = format!("Authorization: Bearer publisher-test-key\r\nX-Bmux-Epoch: {epoch}\r\n");
    assert_eq!(
        http_status(&fixture, raw_get("/v1/publisher/status", &auth)).await,
        200
    );
    // A wrong key is anonymous and stays throttled.
    assert_eq!(
        http_status(
            &fixture,
            raw_get("/v1/publisher/status", "Authorization: Bearer wrong\r\n")
        )
        .await,
        429
    );
}

#[tokio::test]
async fn accepted_frames_renew_the_lease_in_memory() {
    let fixture = Fixture::new().await;
    let mut publisher = fixture.publisher().await;
    let short = now() + 2_000;
    fixture.app.relay.lock().await.authority.expires_ms = short;
    publisher
        .send(ClientMessage::Binary(encode_binary(&frame(1)).unwrap()))
        .await
        .unwrap();
    assert!(
        message(&mut publisher)
            .await
            .into_text()
            .unwrap()
            .contains("ack")
    );
    let renewed = fixture.app.relay.lock().await.authority.expires_ms;
    assert!(
        renewed >= short + 5_000,
        "lease was not renewed: {renewed} vs {short}"
    );
}

#[test]
fn renew_waits_until_the_lease_runs_low() {
    let directory = env::temp_dir().join(format!("bmux-relay-renew-test-{}", Uuid::new_v4()));
    let mut relay = Relay::open(directory.join("authority.json"), now()).unwrap();
    assert!(!relay.renew(now()), "no lease to renew");
    let start = now();
    relay.start(Uuid::new_v4(), start).unwrap();
    assert!(!relay.renew(start), "a fresh lease is not renewed");
    assert!(relay.renew(start + bmux_live_relay::LEASE_MS - 1_000));
    assert_eq!(
        relay.authority.expires_ms,
        start + 2 * bmux_live_relay::LEASE_MS - 1_000
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[tokio::test]
async fn viewer_repairs_are_rate_limited() {
    let fixture = Fixture::new().await;
    let mut publisher = fixture.publisher().await;
    publisher
        .send(ClientMessage::Binary(encode_binary(&frame(1)).unwrap()))
        .await
        .unwrap();
    let _ = message(&mut publisher).await;
    let mut viewer = fixture.viewer().await;
    let _ = binary(&mut viewer).await;
    for _ in 0..16 {
        if viewer
            .send(ClientMessage::Text("{\"type\":\"repair\"}".into()))
            .await
            .is_err()
        {
            break;
        }
    }
    timeout(bmux_test_support::wait::HANG_GUARD, async {
        loop {
            match viewer.next().await {
                Some(Ok(ClientMessage::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .expect("a repair loop must disconnect the viewer");
    assert!(
        fixture
            .app
            .telemetry
            .metrics()
            .contains("event=\"viewer\",reason=\"control_throttled\"} 1")
    );
}
