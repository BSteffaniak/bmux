use super::*;
use bmux_ports_model::Label;
use std::sync::Mutex;

/// `api` (here) and `web.desk` echo every byte back; `secret` is forbidden;
/// `down` is unreachable; nothing else exists. Remembers the routes asked
/// for.
#[derive(Default)]
struct Echoes {
    asked: Mutex<Vec<String>>,
}

impl Router for Echoes {
    fn connect<'a>(&'a self, route: &'a Route) -> Connecting<'a> {
        Box::pin(async move {
            self.asked.lock().unwrap().push(route.host_name());
            match (route.app.as_str(), route.host.as_ref().map(Label::as_str)) {
                ("api", None) | ("web", Some("desk")) => {
                    let (gateway, mut app) = switchy_async::io::duplex(64 * 1024);
                    switchy_async::task::spawn(async move {
                        let (mut read, mut write) = switchy_async::io::split(&mut app);
                        let _ = switchy_async::io::copy(&mut read, &mut write).await;
                        let _ = write.shutdown().await;
                    });
                    Ok(Box::new(gateway) as Upstream)
                }
                ("secret", None) => Err(Unreachable::Forbidden),
                ("down", None) => Err(Unreachable::Unavailable("connection refused".into())),
                _ => Err(Unreachable::NotFound),
            }
        })
    }

    fn apps(&self) -> Listing<'_> {
        Box::pin(async {
            vec![
                Route::parse("web.desk.localhost").unwrap(),
                Route::parse("api.localhost").unwrap(),
            ]
        })
    }
}

const LISTENING: Listening = Listening {
    port: 1355,
    secure: false,
};

/// Send `request` through the gateway (closing our side after it) and
/// return everything that comes back.
async fn exchange(router: &Echoes, request: &[u8]) -> (std::io::Result<()>, String) {
    let (gateway, mut client) = switchy_async::io::duplex(64 * 1024);
    let request = request.to_vec();
    let client = switchy_async::task::spawn(async move {
        client.write_all(&request).await.unwrap();
        client.shutdown().await.unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    });
    let served = serve(gateway, router, LISTENING, None).await;
    (served, client.await.unwrap())
}

#[switchy_async::test]
async fn a_request_reaches_its_app_with_its_head_and_body_and_the_reply_returns() {
    let router = Echoes::default();
    let request =
        b"POST /items HTTP/1.1\r\nHost: api.localhost:1355\r\nContent-Length: 5\r\n\r\nhello";
    let (served, answer) = exchange(&router, request).await;
    served.unwrap();
    // The echo app returns exactly what it received: the head as sent, then
    // the body, until our half-close reached it.
    assert_eq!(answer.as_bytes(), request);
    assert_eq!(*router.asked.lock().unwrap(), ["api.localhost"]);
}

#[switchy_async::test]
async fn a_head_split_across_reads_is_reassembled() {
    let router = Echoes::default();
    let (gateway, mut client) = switchy_async::io::duplex(64 * 1024);
    let client = switchy_async::task::spawn(async move {
        for part in [
            &b"GET / HTTP/1.1\r\nHo"[..],
            b"st: api.localhost\r",
            b"\n\r",
            b"\nrest",
        ] {
            client.write_all(part).await.unwrap();
            switchy_async::task::yield_now().await;
        }
        client.shutdown().await.unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        answer
    });
    serve(gateway, &router, LISTENING, None).await.unwrap();
    assert_eq!(
        client.await.unwrap(),
        b"GET / HTTP/1.1\r\nHost: api.localhost\r\n\r\nrest"
    );
}

#[switchy_async::test]
async fn routes_name_apps_on_saved_hosts() {
    let router = Echoes::default();
    let (served, answer) = exchange(
        &router,
        b"GET / HTTP/1.1\r\nHOST: Web.Desk.localhost\r\n\r\n",
    )
    .await;
    served.unwrap();
    assert!(answer.starts_with("GET / HTTP/1.1"));
    assert_eq!(*router.asked.lock().unwrap(), ["web.desk.localhost"]);
}

#[switchy_async::test]
async fn bare_localhost_lists_every_app() {
    let router = Echoes::default();
    let (served, answer) =
        exchange(&router, b"GET / HTTP/1.1\r\nHost: localhost:1355\r\n\r\n").await;
    served.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    let api = answer.find("http://api.localhost:1355/").unwrap();
    let web = answer.find("http://web.desk.localhost:1355/").unwrap();
    assert!(api < web, "sorted by host name");
    assert!(router.asked.lock().unwrap().is_empty());
}

#[switchy_async::test]
async fn unroutable_requests_get_pages() {
    let router = Echoes::default();
    for (host, status, text) in [
        (
            "nope.localhost",
            "404 Not Found",
            "No app is called <b>nope.localhost</b>",
        ),
        ("secret.localhost", "403 Forbidden", "may not reach"),
        (
            "down.localhost",
            "502 Bad Gateway",
            "could not be reached: connection refused",
        ),
    ] {
        let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let (served, answer) = exchange(&router, request.as_bytes()).await;
        served.unwrap();
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}\r\n")),
            "{answer}"
        );
        assert!(answer.contains(text), "{answer}");
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(
            head.contains(&format!("content-length: {}", body.len())),
            "{head}"
        );
    }
    // The not-found page offers the apps that do exist.
    let (_, answer) = exchange(&router, b"GET / HTTP/1.1\r\nHost: nope.localhost\r\n\r\n").await;
    assert!(answer.contains("http://api.localhost:1355/"));
}

#[switchy_async::test]
async fn malformed_and_oversized_heads_are_refused() {
    let router = Echoes::default();
    let (served, answer) = exchange(&router, b"\x16\x03\x01 not http\r\n\r\n").await;
    assert!(served.is_err());
    assert!(
        answer.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "{answer}"
    );

    let mut huge = b"GET / HTTP/1.1\r\nX: ".to_vec();
    huge.resize(MAX_HEAD + 10, b'a');
    let (served, answer) = exchange(&router, &huge).await;
    assert!(served.is_err());
    assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");

    // A client that closes without a request is not an error.
    let (served, answer) = exchange(&router, b"").await;
    served.unwrap();
    assert_eq!(answer, "");
}

#[test]
fn page_text_is_escaped() {
    assert_eq!(
        escape("<a href=\"x\">&'</a>"),
        "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;"
    );
}

/// A plain request through [`serve_any`]: the byte read to tell HTTP from
/// TLS is given back, so the app sees the request whole.
#[switchy_async::test]
async fn serve_any_passes_plain_http_through_whole() {
    let router = Echoes::default();
    let (gateway, mut client) = switchy_async::io::duplex(64 * 1024);
    let request = b"GET / HTTP/1.1\r\nHost: api.localhost\r\n\r\n".to_vec();
    let sent = request.clone();
    let client = switchy_async::task::spawn(async move {
        client.write_all(&sent).await.unwrap();
        client.shutdown().await.unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        answer
    });
    serve_any(gateway, &router, 1355, None, None).await.unwrap();
    assert_eq!(client.await.unwrap(), request);
}

/// HTTPS on the same port: a client that trusts only the local CA reaches
/// the app the request's `Host` names, over TLS end to end.
#[switchy_async::test]
async fn serve_any_answers_tls_with_a_certificate_for_the_name() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let authority =
        std::sync::Arc::new(bmux_ports_tls::Authority::load_or_create(root.path()).unwrap());
    let server = authority.server_config().unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(authority.certificate_der().clone()).unwrap();
    let client_config = std::sync::Arc::new(
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );
    let router = Echoes::default();
    let (gateway, client) = switchy_async::io::duplex(64 * 1024);
    let request = b"GET / HTTP/1.1\r\nHost: api.localhost:1355\r\n\r\n".to_vec();
    let sent = request.clone();
    let client = switchy_async::task::spawn(async move {
        let name = rustls::pki_types::ServerName::try_from("api.localhost").unwrap();
        let mut tls = switchy_rustls::connect(client_config, name, client)
            .await
            .unwrap();
        tls.write_all(&sent).await.unwrap();
        tls.shutdown().await.unwrap();
        let mut answer = Vec::new();
        tls.read_to_end(&mut answer).await.unwrap();
        answer
    });
    serve_any(gateway, &router, 1355, Some(&server), None)
        .await
        .unwrap();
    assert_eq!(client.await.unwrap(), request);
    assert_eq!(*router.asked.lock().unwrap(), ["api.localhost"]);
}
