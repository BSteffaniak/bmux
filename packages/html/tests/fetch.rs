//! Script `fetch()` and `XMLHttpRequest` through `bmux_web_fetch`: methods, bodies and
//! headers reach a host transport, CORS filters what scripts see, and CSP `connect-src`
//! (from a `<meta>` element) blocks requests.

#![cfg(all(feature = "quickjs", any(feature = "simulator", feature = "native")))]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::{BlockingTransport, HttpRequest, HttpResponse, NetworkError};
use bmux_html::models::{NetworkPolicy, PagePolicy, ScriptPolicy, Viewport};
use bmux_html::{HtmlEngine, NetworkHooks};

/// Answers `https://api.test` with CORS headers echoing the request, and records requests.
struct Api(Arc<Mutex<Vec<HttpRequest>>>);

impl BlockingTransport for Api {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        self.0.lock().unwrap().push(request.clone());
        let mut headers = HeaderList::new();
        headers.append("Access-Control-Allow-Origin", "https://page.test");
        headers.append("Access-Control-Allow-Headers", "x-token, content-type");
        headers.append("Access-Control-Allow-Methods", "POST, PUT");
        headers.append("Content-Type", "application/json");
        headers.append("X-Secret", "hidden");
        let body = format!(
            "{{\"method\":\"{}\",\"body\":\"{}\"}}",
            request.method,
            String::from_utf8_lossy(request.body.as_deref().unwrap_or_default())
                .replace('"', "\\\"")
        );
        Ok(HttpResponse::new(200, headers, body))
    }
}

fn run(engine: &HtmlEngine, source: &str) -> bmux_html::Document {
    let document = engine
        .load(
            source,
            Some("https://page.test/"),
            PagePolicy {
                script: ScriptPolicy::On,
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    for frame in 1..=10 {
        document.tick(Duration::from_millis(frame * 16)).unwrap();
    }
    document
}

const PAGE: &str = r#"<body><script>
window.out = [];
fetch("https://api.test/items", {
  method: "POST",
  headers: { "X-Token": "t1", "Content-Type": "application/json", "Cookie": "no" },
  body: JSON.stringify({ a: 1 }),
}).then(async (r) => {
  out.push(r.type, r.status, r.headers.get("content-type"), String(r.headers.get("x-secret")));
  out.push((await r.json()).method);
}).catch((e) => out.push("error " + e.message));
const xhr = new XMLHttpRequest();
xhr.open("PUT", "https://api.test/x", false);
xhr.setRequestHeader("X-Token", "t2");
xhr.send("payload");
out.push(xhr.status, JSON.parse(xhr.responseText).body, xhr.getResponseHeader("content-type"));
</script></body>"#;

fn engines() -> Vec<HtmlEngine> {
    vec![
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
        #[cfg(feature = "native")]
        HtmlEngine::native(),
    ]
}

#[test]
fn script_requests_carry_methods_bodies_and_headers_through_cors() {
    for engine in engines() {
        let seen: Arc<Mutex<Vec<HttpRequest>>> = Arc::default();
        let engine = engine.with_network(NetworkHooks {
            transport: Some(Arc::new(Api(Arc::clone(&seen)))),
            ..NetworkHooks::default()
        });
        let document = run(&engine, PAGE);
        let out = document.evaluate("JSON.stringify(out)").unwrap();
        assert_eq!(
            out,
            r#"[200,"payload","application/json","cors",200,"application/json","null","POST"]"#,
            "{:?}",
            document.take_console()
        );
        let requests = seen.lock().unwrap();
        // Preflights for both non-simple requests, then the requests themselves.
        assert!(
            requests.iter().any(|r| r.method == "OPTIONS"),
            "{requests:?}"
        );
        let post = requests.iter().find(|r| r.method == "POST").unwrap();
        assert_eq!(post.body.as_deref(), Some(&b"{\"a\":1}"[..]));
        assert!(post.headers.contains("x-token"));
        assert!(
            !post.headers.contains("cookie"),
            "forbidden headers are dropped"
        );
        assert_eq!(
            post.headers.get("origin").as_deref(),
            Some(&b"https://page.test"[..])
        );
    }
}

#[test]
fn meta_csp_connect_src_blocks_script_requests() {
    for engine in engines() {
        let seen: Arc<Mutex<Vec<HttpRequest>>> = Arc::default();
        let engine = engine.with_network(NetworkHooks {
            transport: Some(Arc::new(Api(Arc::clone(&seen)))),
            ..NetworkHooks::default()
        });
        let document = run(
            &engine,
            r#"<html><head><meta http-equiv="Content-Security-Policy" content="connect-src 'self'"></head><body><script>
window.out = "pending";
fetch("https://api.test/items").then(() => { out = "loaded"; }, (e) => { out = e.name; });
</script></body></html>"#,
        );
        assert_eq!(document.evaluate("out").unwrap(), "TypeError");
        assert!(seen.lock().unwrap().is_empty());
    }
}

#[test]
fn meta_csp_script_src_blocks_inline_scripts_without_the_nonce() {
    for engine in engines() {
        let document = run(
            &engine,
            r#"<html><head><meta http-equiv="Content-Security-Policy" content="script-src 'nonce-abc'"></head><body>
<script nonce="abc">window.allowed = true;</script>
<script>window.blocked = true;</script>
</body></html>"#,
        );
        assert_eq!(
            document
                .evaluate("String(window.allowed) + ' ' + String(window.blocked)")
                .unwrap(),
            "true undefined"
        );
    }
}
