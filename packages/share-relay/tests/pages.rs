//! What the relay's public front answers, byte for byte: its pages, the
//! notice before a link's first page, the request an app receives and the
//! response a visitor gets. Pinned so the relay behind share.bmux.io keeps
//! saying exactly this.

use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::io::HostIo;
use bmux_plugin_runtime::rt::quic;
use bmux_remote_transport::transport::forward::{Refusal, Resolve, Target};
use bmux_remote_transport::transport::share::{HostSession, RelayAddr, SECRET_LEN};
use bmux_share_relay::{Config, Running, start};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use switchy_share_relay::PublicBase;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// An HTTP app answering every request with the request head it received.
async fn mirror() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") && socket.read_exact(&mut byte).await.is_ok() {
                    head.push(byte[0]);
                }
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: id=1; Domain=share.localhost; Path=/\r\n\
                             set-cookie: b=2;domain=.share.localhost\r\nContent-Length: {}\r\n\r\n",
                            head.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = socket.write_all(&head).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    address
}

/// `request` sent raw to the relay's front; the whole response.
async fn raw(front: SocketAddr, request: &[u8]) -> String {
    let mut stream = tokio::net::TcpStream::connect(front).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut response))
        .await
        .expect("the relay answered")
        .unwrap();
    String::from_utf8(response).unwrap()
}

async fn get(front: SocketAddr, host: &str, extra: &str) -> String {
    raw(
        front,
        format!("GET /docs?x=1 HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes(),
    )
    .await
}

/// A relay for `scheme` links on `share.localhost:8080` (served as plain
/// HTTP), with an abuse contact.
async fn relay(scheme: &str, root: &std::path::Path) -> Running {
    start(&Config {
        public: PublicBase {
            scheme: scheme.to_owned(),
            domain: "share.localhost".to_owned(),
            port: 8080,
        },
        http: "127.0.0.1:0".parse().unwrap(),
        quic: "127.0.0.1:0".parse().unwrap(),
        advertise: String::new(),
        key_file: root.join("relay.key"),
        tls: None,
        contact: Some("abuse@example.com".to_owned()),
        blocked: None,
        relays: bmux_remote_transport::relay::RelayPolicy::Disabled,
        client_addr: switchy_share_relay::front::ClientAddr::Socket,
    })
    .await
    .unwrap()
}

/// A host publishing `api` (the mirror), `secret` (forbidden), `down`
/// (unavailable), `busy` and `udp`, each under its slug.
async fn host(running: &Running) -> (Arc<HostSession>, Vec<String>) {
    let relay: RelayAddr = running.address.parse().unwrap();
    let scope = BackgroundTasks::new().with_host_io(
        [HostIo::Quic, HostIo::TcpConnect, HostIo::Udp]
            .iter()
            .collect(),
    );
    let secret = quic::SecretKey::from_bytes(&[1; 32]);
    let endpoint = scope
        .scoped(quic::Endpoint::bind(
            &bmux_remote_transport::transport::config(
                &secret,
                &bmux_remote_transport::relay::RelayPolicy::Disabled,
                Some("127.0.0.1:0".parse().unwrap()),
                &[],
            ),
        ))
        .await
        .unwrap();
    let session = Arc::new(
        scope
            .scoped(HostSession::connect(
                &endpoint,
                &relay,
                Duration::from_secs(10),
            ))
            .await
            .unwrap(),
    );
    let mut slugs = Vec::new();
    for app in ["api", "secret", "down", "busy", "udp"] {
        let (slug, _) = session
            .publish(app, &[7; SECRET_LEN])
            .await
            .unwrap()
            .unwrap();
        slugs.push(slug);
    }
    let mirror = mirror().await;
    let resolve: Resolve = Arc::new(move |slug: String| {
        Box::pin(async move {
            match slug.split('-').next() {
                Some("api") => Ok(Target::Tcp(mirror)),
                Some("secret") => Err(Refusal::Forbidden),
                Some("down") => Err(Refusal::Unavailable("not accepting connections".to_owned())),
                Some("busy") => Err(Refusal::Busy),
                Some("udp") => Ok(Target::Udp("127.0.0.1:9".parse().unwrap())),
                _ => Err(Refusal::NotFound),
            }
        })
    });
    let serving = Arc::clone(&session);
    tokio::spawn(scope.scoped(async move {
        serving
            .serve(
                resolve,
                &bmux_remote_transport::transport::forward::forwarding(8),
            )
            .await;
        drop(endpoint);
    }));
    (session, slugs)
}

const PAGE_STYLE: &str = "<style>body{font:15px/1.5 system-ui,sans-serif;max-width:40em;margin:3em auto;padding:0 1em}code{font-size:90%}</style>";

/// A page as the front writes it.
fn page(status: &str, title: &str, body: &str) -> String {
    let page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>{PAGE_STYLE}</head><body><h1>{title}</h1>{body}</body></html>"
    );
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n{page}",
        page.len()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fronts_pages_are_pinned() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let running = relay("https", root.path()).await;
    let (_session, slugs) = host(&running).await;
    let front = running.http;
    assert_eq!(slugs[0], "api-srxvgskifkisdr2jfq2w");

    let index = page(
        "200 OK",
        "bmux share relay",
        "<p>This relay carries links to apps shared from machines running bmux \
         (<code>bmux ports share</code>). A link names its app; this page names none.</p>\
         <p>Report abuse: <a href=\"mailto:abuse@example.com\">abuse@example.com</a></p>",
    );
    assert_eq!(get(front, "share.localhost:8080", "").await, index);
    assert_eq!(get(front, "elsewhere.example", "").await, index);
    // A name no slug could be is the index too.
    assert_eq!(get(front, "a_b.share.localhost", "").await, index);
    assert_eq!(raw(front, b"GET / HTTP/1.1\r\n\r\n").await, index);

    assert_eq!(
        get(front, "api-aaaaaaaaaaaa.share.localhost:8080", "").await,
        page(
            "404 Not Found",
            "No such app",
            "<p>No app is called <b>api-aaaaaaaaaaaa.share.localhost</b>.</p>\
             <p><i>None yet. Start a server in a bmux pane, or name a port with \
             <code>bmux ports expose</code>.</i></p>"
        )
    );
    let host_of = |slug: &str| format!("{slug}.share.localhost:8080");
    assert_eq!(
        get(front, &host_of(&slugs[1]), "").await,
        page(
            "403 Forbidden",
            "Not shared with this device",
            &format!(
                "<p>This device may not reach <b>{}.share.localhost</b>.</p>",
                slugs[1]
            )
        )
    );
    for (slug, reason) in [
        (&slugs[2], "not accepting connections"),
        (&slugs[3], "the machine sharing this app is busy; try again"),
        (
            &slugs[4],
            "this share is a UDP app, which a browser can&#39;t reach",
        ),
    ] {
        assert_eq!(
            get(front, &host_of(slug), "").await,
            page(
                "502 Bad Gateway",
                "App unreachable",
                &format!("<p><b>{slug}.share.localhost</b> could not be reached: {reason}</p>")
            ),
            "{slug}"
        );
    }
    assert_eq!(
        raw(front, b"NOT HTTP\r\n\r\n").await,
        page(
            "400 Bad Request",
            "Bad request",
            "<p>That isn't an HTTP request the gateway can read.</p>"
        )
    );
    let mut long = b"GET / HTTP/1.1\r\nHost: share.localhost\r\nX: ".to_vec();
    // One byte past the limit, so the front has read all of it when it
    // answers (unread bytes would reset the connection under the answer).
    long.resize(32 * 1024 + 1, b'x');
    assert_eq!(
        raw(front, &long).await,
        page(
            "431 Request Header Fields Too Large",
            "Request too large",
            "<p>The request head is too large.</p>"
        )
    );
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_visit_is_screened_and_scoped_byte_for_byte() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let running = relay("https", root.path()).await;
    let (_session, slugs) = host(&running).await;
    let front = running.http;
    let name = format!("{}.share.localhost:8080", slugs[0]);

    // A browser's first visit: the notice.
    let notice_page = "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>A shared app</title><style>\
         body{font:16px/1.55 system-ui,sans-serif;max-width:34em;margin:4em auto;padding:0 1em;color:#222}\
         a.button{display:inline-block;padding:.6em 1.2em;border-radius:.4em;background:#2457d6;color:#fff;text-decoration:none}\
         .small{font-size:85%;color:#666}</style></head><body>\
         <h1>You're about to open an app someone shared</h1>\
         <p>This link reaches an app running on someone's own computer, shared with \
         <code>bmux ports share</code>. The relay that carries it doesn't run or check the app.</p>\
         <p>Continue only if you know who sent you this link and expect it. Don't enter \
         passwords or payment details you wouldn't give that person.</p>\
         <p><a class=\"button\" href=\"/docs?x=1&amp;__bmux_share=continue\">Continue to the app</a></p>\
         <p class=\"small\">Report abuse: <a href=\"mailto:abuse@example.com\">abuse@example.com</a></p>\
         </body></html>";
    assert_eq!(
        get(front, &name, "Sec-Fetch-Mode: navigate\r\n").await,
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\
             cache-control: no-store\r\nx-robots-tag: noindex\r\nreferrer-policy: same-origin\r\n\
             connection: close\r\n\r\n{notice_page}",
            notice_page.len()
        )
    );
    // Continuing (the button's own click) sets consent for this host
    // alone, and goes back.
    assert_eq!(
        raw(
            front,
            format!(
                "GET /docs?x=1&__bmux_share=continue HTTP/1.1\r\nHost: {name}\r\n\
                 Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: navigate\r\n\r\n"
            )
            .as_bytes()
        )
        .await,
        "HTTP/1.1 303 See Other\r\nlocation: /docs?x=1\r\n\
         set-cookie: __Host-bmux_share_seen=1; Path=/; Max-Age=604800; HttpOnly; SameSite=Lax; Secure\r\n\
         content-length: 0\r\ncache-control: no-store\r\nconnection: close\r\n\r\n"
    );
    // With consent the app gets the request, its connection kept alive and
    // the visitor named by the relay; its cookies lose their domain and the
    // response gains HSTS.
    let sent = format!(
        "GET /docs?x=1 HTTP/1.1\r\nHost: {name}\r\nSec-Fetch-Mode: navigate\r\n\
         Cookie: __Host-bmux_share_seen=1\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\n\r\n"
    );
    let forwarded = format!(
        "X-Forwarded-For: 127.0.0.1\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Host: {name}\r\n\
         Forwarded: for=127.0.0.1;proto=https;host=\"{name}\"\r\n"
    );
    let received = format!(
        "GET /docs?x=1 HTTP/1.1\r\nHost: {name}\r\nSec-Fetch-Mode: navigate\r\n\
         Cookie: __Host-bmux_share_seen=1\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\n\
         {forwarded}\r\n"
    );
    assert_eq!(
        raw(front, sent.as_bytes()).await,
        format!(
            "HTTP/1.1 200 OK\r\nSet-Cookie: id=1; Path=/\r\nset-cookie: b=2\r\n\
             Content-Length: {}\r\nStrict-Transport-Security: max-age=31536000; includeSubDomains\r\n\
             \r\n{received}",
            received.len()
        )
    );
    // An API call passes without a notice, and the app is told who sent
    // it by the relay alone; so is an upgrade.
    let api = format!(
        "POST /api HTTP/1.1\r\nHost: {name}\r\nX-Forwarded-For: 10.0.0.1\r\n\
         Content-Length: 0\r\n\r\n"
    );
    let api_received =
        format!("POST /api HTTP/1.1\r\nHost: {name}\r\nContent-Length: 0\r\n{forwarded}\r\n");
    assert!(
        raw(front, api.as_bytes()).await.ends_with(&api_received),
        "{api_received}"
    );
    let upgrade = format!(
        "GET /ws HTTP/1.1\r\nHost: {name}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
    );
    let upgrade_received = format!(
        "GET /ws HTTP/1.1\r\nHost: {name}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         {forwarded}\r\n"
    );
    let answered = raw(front, upgrade.as_bytes()).await;
    assert!(answered.ends_with(&upgrade_received), "{answered}");
    running.stop().await;

    // A relay without https links sets no Secure cookie and adds no HSTS.
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let running = relay("http", root.path()).await;
    let (_session, slugs) = host(&running).await;
    let name = format!("{}.share.localhost:8080", slugs[0]);
    assert!(
        raw(
            running.http,
            format!(
                "GET /?__bmux_share=continue HTTP/1.1\r\nHost: {name}\r\n\
                 Sec-Fetch-Site: same-origin\r\n\r\n"
            )
            .as_bytes()
        )
        .await
        .contains("SameSite=Lax\r\n")
    );
    let plain = raw(
        running.http,
        format!("GET / HTTP/1.1\r\nHost: {name}\r\n\r\n").as_bytes(),
    )
    .await;
    assert!(!plain.contains("Strict-Transport-Security"), "{plain}");
    running.stop().await;
}

#[test]
fn the_key_file_and_the_blocklist_read_as_they_always_have() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let path = root.path().join("relay.key");
    std::fs::write(&path, format!("{}\n", "01".repeat(32))).unwrap();
    let key = bmux_share_relay::load_or_create_key(&path).unwrap();
    assert_eq!(key.to_bytes(), [1; 32]);
    std::fs::write(&path, "not a key").unwrap();
    assert!(bmux_share_relay::load_or_create_key(&path).is_err());
    // A new key is written as 64 hex digits, readable by this user alone.
    let fresh = root.path().join("keys").join("new.key");
    let key = bmux_share_relay::load_or_create_key(&fresh).unwrap();
    let text = std::fs::read_to_string(&fresh).unwrap();
    assert_eq!(text.len(), 64);
    assert_eq!(
        bmux_share_relay::load_or_create_key(&fresh)
            .unwrap()
            .to_bytes(),
        key.to_bytes()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let one = quic::SecretKey::from_bytes(&[1; 32]).public();
    let two = quic::SecretKey::from_bytes(&[2; 32]).public();
    let blocked = bmux_share_relay::parse_blocked(&format!(
        "# abuse reports\n{one}  # phishing\n\n   {two}\nnot-a-key\n"
    ));
    assert_eq!(blocked, [one, two].into_iter().collect());
}
