//! Script `fetch()` and `XMLHttpRequest` through `bmux_web_fetch`: methods, bodies and
//! headers reach a host transport, CORS filters what scripts see, and CSP `connect-src`
//! (from a `<meta>` element) blocks requests.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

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

/// A `'sha256-...'` source for `text`.
fn sha256_source(text: &str) -> String {
    let digest = bmux_html::fetch::sri::Algorithm::Sha256.digest(text.as_bytes());
    format!("'sha256-{}'", bmux_html::fetch::base64::encode(&digest))
}

#[test]
fn meta_csp_after_the_first_parser_blocking_script_applies_from_there_on() {
    for engine in engines() {
        let document = run(
            &engine,
            r#"<html><head>
<script>window.before = true;</script>
<meta http-equiv="Content-Security-Policy" content="script-src 'nonce-n'">
<script>window.after = true;</script>
<script nonce="n">window.nonced = true;</script>
</head><body></body></html>"#,
        );
        assert_eq!(
            document
                .evaluate("[window.before, window.after, window.nonced].map(String).join(' ')")
                .unwrap(),
            "true undefined true",
            "{engine:?} {:?}",
            document.take_console()
        );
    }
}

#[cfg(feature = "native")]
#[test]
fn style_src_governs_inline_styles_and_style_attributes_but_not_the_cssom() {
    let engine = HtmlEngine::native();
    let hashed = "#h { color: rgb(0, 0, 255) }";
    let document = run(
        &engine,
        &format!(
            r#"<html><head><meta http-equiv="Content-Security-Policy" content="style-src 'self' 'nonce-ok' {}">
<style>#blocked {{ color: rgb(255, 0, 0) }}</style>
<style nonce="ok">#nonced {{ color: rgb(0, 128, 0) }}</style>
<style>{hashed}</style>
</head><body>
<p id="blocked">a</p><p id="nonced">b</p><p id="h">c</p>
<p id="attr" style="color: rgb(255, 0, 0)">d</p><p id="cssom">e</p>
<script nonce="ok">document.getElementById("cssom").style.color = "rgb(10, 20, 30)";</script>
</body></html>"#,
            sha256_source(hashed)
        ),
    );
    let color = |id: &str| {
        document
            .evaluate(&format!(
                "getComputedStyle(document.getElementById('{id}')).color"
            ))
            .unwrap()
    };
    assert_eq!(color("blocked"), "rgb(0, 0, 0)");
    assert_eq!(color("nonced"), "rgb(0, 128, 0)");
    assert_eq!(color("h"), "rgb(0, 0, 255)");
    assert_eq!(color("attr"), "rgb(0, 0, 0)");
    assert_eq!(color("cssom"), "rgb(10, 20, 30)");
}

#[test]
fn script_src_attr_and_unsafe_hashes_govern_event_handler_attributes() {
    for engine in engines() {
        let handler = "window.hashed = true";
        let document = run(
            &engine,
            &format!(
                r#"<html><head><meta http-equiv="Content-Security-Policy" content="script-src 'nonce-n' 'unsafe-hashes' {}"></head><body>
<button id="a" onclick="window.plain = true">a</button>
<button id="b" onclick="{handler}">b</button>
<script nonce="n">document.getElementById("a").click(); document.getElementById("b").click();</script>
</body></html>"#,
                sha256_source(handler)
            ),
        );
        assert_eq!(
            document
                .evaluate("[window.plain, window.hashed].map(String).join(' ')")
                .unwrap(),
            "undefined true"
        );
    }
}

#[test]
fn unsafe_eval_governs_eval_function_constructors_and_string_timers() {
    for engine in engines() {
        let probe = r#"<script nonce="n">
window.out = [];
const attempt = (name, f) => { try { f(); out.push(name + ":ok"); } catch (e) { out.push(name + ":" + e.name); } };
attempt("eval", () => eval("1"));
attempt("function", () => new Function("return 1")());
attempt("constructor", () => (function () {}).constructor("return 1")());
attempt("async", () => Object.getPrototypeOf(async function () {}).constructor("return 1"));
attempt("closure", () => [1].map((x) => x + 1));
setTimeout("window.timer = true", 0);
</script>"#;
        let blocked = run(
            &engine,
            &format!(
                r#"<html><head><meta http-equiv="Content-Security-Policy" content="script-src 'nonce-n'"></head><body>{probe}</body></html>"#
            ),
        );
        assert_eq!(
            blocked
                .evaluate("out.join(' ') + ' ' + String(window.timer)")
                .unwrap(),
            "eval:EvalError function:EvalError constructor:EvalError async:EvalError closure:ok undefined"
        );
        let allowed = run(
            &engine,
            &format!(
                r#"<html><head><meta http-equiv="Content-Security-Policy" content="script-src 'nonce-n' 'unsafe-eval'"></head><body>{probe}</body></html>"#
            ),
        );
        assert_eq!(
            allowed
                .evaluate("out.join(' ') + ' ' + String(window.timer)")
                .unwrap(),
            "eval:ok function:ok constructor:ok async:ok closure:ok true"
        );
    }
}

#[test]
fn base_uri_governs_the_frozen_base_url() {
    for engine in engines() {
        let free = run(
            &engine,
            r#"<html><head><base href="https://cdn.test/assets/"></head><body><a id="l" href="x.html">x</a></body></html>"#,
        );
        assert_eq!(
            free.evaluate("document.baseURI + ' ' + document.getElementById('l').href")
                .unwrap(),
            "https://cdn.test/assets/ https://cdn.test/assets/x.html"
        );
        let refused = run(
            &engine,
            r#"<html><head><meta http-equiv="Content-Security-Policy" content="base-uri 'self'"><base href="https://cdn.test/assets/"></head><body><a id="l" href="x.html">x</a></body></html>"#,
        );
        assert_eq!(
            refused
                .evaluate("document.baseURI + ' ' + document.getElementById('l').href")
                .unwrap(),
            "https://page.test/ https://page.test/x.html"
        );
    }
}

#[test]
fn form_action_governs_form_submission() {
    for engine in engines() {
        let page = |policy: &str| {
            format!(
                r#"<html><head><meta http-equiv="Content-Security-Policy" content="{policy}"></head><body>
<form id="f" action="https://elsewhere.test/post"><input name="q" value="1"></form>
<script>document.getElementById("f").submit();</script></body></html>"#
            )
        };
        let refused = run(&engine, &page("form-action 'self'"));
        assert!(
            refused
                .take_activations()
                .unwrap()
                .iter()
                .all(|a| !matches!(a, bmux_html::models::Activation::Submit { .. }))
        );
        let allowed = run(&engine, &page("form-action https://elsewhere.test"));
        assert!(
            allowed
                .take_activations()
                .unwrap()
                .iter()
                .any(|a| matches!(a, bmux_html::models::Activation::Submit { .. }))
        );
    }
}

/// Answers every request; cross-origin CORS permission only from `https://cors.test`.
struct Origins(Arc<Mutex<Vec<HttpRequest>>>);

impl BlockingTransport for Origins {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        self.0.lock().unwrap().push(request.clone());
        let mut headers = HeaderList::new();
        if request.url.as_str().contains("cors.test") {
            headers.append("Access-Control-Allow-Origin", "https://page.test");
        }
        headers.append("Content-Type", "text/javascript");
        let body = if request.url.as_str().ends_with(".js") {
            format!("window.loaded.push({:?});", request.url.as_str())
        } else {
            String::new()
        };
        Ok(HttpResponse::new(200, headers, body))
    }
}

#[test]
fn crossorigin_attributes_fetch_scripts_in_cors_mode() {
    for engine in engines() {
        let seen: Arc<Mutex<Vec<HttpRequest>>> = Arc::default();
        let engine = engine.with_network(NetworkHooks {
            transport: Some(Arc::new(Origins(Arc::clone(&seen)))),
            ..NetworkHooks::default()
        });
        let document = run(
            &engine,
            r#"<html><head><script>window.loaded = [];</script>
<script src="https://plain.test/a.js"></script>
<script src="https://plain.test/b.js" crossorigin></script>
<script src="https://cors.test/c.js" crossorigin="anonymous"></script>
</head><body></body></html>"#,
        );
        assert_eq!(
            document.evaluate("loaded.join(' ')").unwrap(),
            "https://plain.test/a.js https://cors.test/c.js"
        );
        let requests = seen.lock().unwrap();
        let origin = |needle: &str| {
            requests
                .iter()
                .find(|r| r.url.as_str().contains(needle))
                .and_then(|r| r.headers.get("origin"))
        };
        assert_eq!(origin("a.js"), None);
        assert_eq!(origin("c.js").as_deref(), Some(&b"https://page.test"[..]));
    }
}

fn run_response(
    engine: &HtmlEngine,
    source: &str,
    headers: &[(&str, &str)],
) -> bmux_html::Document {
    let response = bmux_html::DocumentResponse::new(
        200,
        headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect(),
    );
    let document = engine
        .load_response(
            source,
            Some("https://page.test/doc#frag"),
            PagePolicy {
                script: ScriptPolicy::On,
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
            &response,
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    for frame in 1..=10 {
        document.tick(Duration::from_millis(frame * 16)).unwrap();
    }
    document
}

const VIOLATION_LISTENER: &str = r#"<script nonce="n">
window.events = [];
document.addEventListener("securitypolicyviolation", (e) => {
  events.push([e.type, e.constructor.name, e.isTrusted, e.bubbles, e.composed, e.target.nodeName,
    e.documentURI, e.blockedURI, e.violatedDirective, e.effectiveDirective, e.originalPolicy,
    e.disposition, e.sample, e.statusCode, e.sourceFile, e.lineNumber].map(String).join("|"));
});
</script>"#;

#[test]
fn csp_violations_fire_events_and_send_csp_reports() {
    for engine in engines() {
        let seen: Arc<Mutex<Vec<HttpRequest>>> = Arc::default();
        let engine = engine.with_network(NetworkHooks {
            transport: Some(Arc::new(Api(Arc::clone(&seen)))),
            ..NetworkHooks::default()
        });
        let policy = "script-src 'nonce-n' 'report-sample'; report-uri https://api.test/csp";
        let document = run_response(
            &engine,
            &format!("<body>{VIOLATION_LISTENER}<script>window.blocked = true;</script></body>"),
            &[("Content-Security-Policy", policy)],
        );
        assert_eq!(
            document.evaluate("events.join('\\n')").unwrap(),
            format!(
                "securitypolicyviolation|SecurityPolicyViolationEvent|true|true|true|SCRIPT|\
                 https://page.test/doc|inline|script-src-elem|script-src-elem|{policy}|enforce|\
                 window.blocked = true;|200|https://page.test/doc|0"
            ),
            "{engine:?} {:?}",
            document.take_console()
        );
        assert_eq!(
            document.evaluate("String(window.blocked)").unwrap(),
            "undefined"
        );
        let requests = seen.lock().unwrap();
        let reports: Vec<_> = requests
            .iter()
            .filter(|r| r.url.as_str() == "https://api.test/csp")
            .collect();
        assert_eq!(reports.len(), 1, "{requests:?}");
        assert_eq!(reports[0].method, "POST");
        assert_eq!(
            reports[0].headers.get("content-type").as_deref(),
            Some(&b"application/csp-report"[..])
        );
        let body = String::from_utf8_lossy(reports[0].body.as_deref().unwrap()).into_owned();
        for field in [
            r#"{"csp-report":{"document-uri":"https://page.test/doc""#,
            r#""blocked-uri":"inline""#,
            r#""script-sample":"window.blocked = true;""#,
            r#""status-code":200"#,
        ] {
            assert!(body.contains(field), "{body}");
        }
    }
}

#[test]
fn report_to_sends_reports_json_to_the_declared_endpoint() {
    for engine in engines() {
        let seen: Arc<Mutex<Vec<HttpRequest>>> = Arc::default();
        let engine = engine.with_network(NetworkHooks {
            transport: Some(Arc::new(Api(Arc::clone(&seen)))),
            ..NetworkHooks::default()
        });
        let document = run_response(
            &engine,
            &format!(
                "<body>{VIOLATION_LISTENER}<script>window.ran = 1;</script>\
                 <script>window.ran += 1;</script></body>"
            ),
            &[
                (
                    "Content-Security-Policy-Report-Only",
                    "script-src 'nonce-n'; report-uri https://api.test/old; report-to main",
                ),
                ("Reporting-Endpoints", "main=\"https://api.test/reports\""),
            ],
        );
        // Report-only: both scripts run, and both are reported.
        assert_eq!(document.evaluate("String(window.ran)").unwrap(), "2");
        let events = document.evaluate("events.join('\\n')").unwrap();
        assert_eq!(events.lines().count(), 2, "{events}");
        assert!(
            events
                .lines()
                .all(|e| e.contains("|inline|") && e.contains("|report|")),
            "{events}"
        );
        let requests = seen.lock().unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.as_str() != "https://api.test/old")
        );
        let reports: Vec<_> = requests
            .iter()
            .filter(|r| r.url.as_str() == "https://api.test/reports")
            .collect();
        // Identical reports (no sample tells the two apart) go to an endpoint once.
        assert_eq!(reports.len(), 1, "{requests:?}");
        assert_eq!(
            reports[0].headers.get("content-type").as_deref(),
            Some(&b"application/reports+json"[..])
        );
        let body = String::from_utf8_lossy(reports[0].body.as_deref().unwrap()).into_owned();
        assert!(body.starts_with(r#"[{"type":"csp-violation""#), "{body}");
        assert!(body.contains(r#""disposition":"report""#), "{body}");
    }
}

#[test]
fn csp_sandbox_without_allow_scripts_stops_scripts() {
    for engine in engines() {
        let page = "<body><script>document.body.setAttribute('data-ran', '1');</script></body>";
        let sandboxed = run_response(&engine, page, &[("Content-Security-Policy", "sandbox")]);
        assert!(sandboxed.evaluate("1").is_err(), "scripts do not run");
        let allowed = run_response(
            &engine,
            page,
            &[("Content-Security-Policy", "sandbox allow-scripts")],
        );
        assert_eq!(
            allowed
                .evaluate("document.body.getAttribute('data-ran')")
                .unwrap(),
            "1"
        );
    }
}

#[test]
fn security_policy_violation_events_construct_from_scripts() {
    for engine in engines() {
        let document = run(&engine, "<body></body>");
        assert_eq!(
            document
                .evaluate(
                    r#"(() => {
  const e = new SecurityPolicyViolationEvent("securitypolicyviolation", {
    documentURI: "https://a.test/", violatedDirective: "img-src", effectiveDirective: "img-src",
    originalPolicy: "img-src 'none'", disposition: "report", statusCode: 200, lineNumber: 3 });
  let missing;
  try { new SecurityPolicyViolationEvent("x", { documentURI: "" }); } catch (err) { missing = err.name; }
  const handler = typeof document.body.onsecuritypolicyviolation;
  const same = window.SecurityPolicyViolationEvent === e.constructor;
  return [same && e instanceof Event, e.isTrusted, e.disposition, e.statusCode, e.lineNumber,
    e.columnNumber, e.blockedURI, e.sample, missing, handler].join(" ");
})()"#
                )
                .unwrap(),
            "true false report 200 3 0   TypeError object"
        );
    }
}
