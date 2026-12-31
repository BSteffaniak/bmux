//! Expectations from WPT `fetch/api/headers/` (headers-basic, headers-errors,
//! headers-normalize, headers-no-cors, request-forbidden-headers,
//! response-forbidden-headers, header-setcookie), `fetch/api/basic/` (scheme-about,
//! scheme-blob, scheme-data, scheme-others, request-head, status-null-body,
//! request-referrer, block-mime-as-script), `fetch/api/request/request-cache-*`,
//! `fetch/nosniff/`, `fetch/orb/`, `fetch/cross-origin-resource-policy/`,
//! `fetch/metadata/`, `fetch/range/`, `subresource-integrity/` and
//! `mixed-content/`.

mod common;

use std::sync::Arc;

use bmux_web_fetch::headers::{Guard, Headers, HeadersError};
use bmux_web_fetch::host::BlobEntry;
use bmux_web_fetch::transport::{HttpRequest, HttpResponse};
use bmux_web_fetch::{
    CacheMode, CredentialsMode, Destination, FetchConfig, HeaderList, Mode, NetworkErrorKind,
    ReferrerPolicy, Request, ResponseType,
};

fn page(url: &str) -> Request {
    Request::from_script(common::url(url), common::client("https://a.test/page.html"))
}

fn element(url: &str, destination: Destination) -> Request {
    Request::new(common::url(url))
        .with_destination(destination)
        .with_mode(Mode::NoCors)
        .with_credentials(CredentialsMode::Include)
        .with_client(common::client("https://a.test/page.html"))
}

// ---- headers ----

#[test]
fn headers_basic() {
    let mut h = Headers::new(Guard::None);
    h.append("Content-Type", b"text/plain").unwrap();
    h.append("X-Multi", b"a").unwrap();
    h.append("x-multi", b"b").unwrap();
    assert_eq!(h.get("x-MULTI").unwrap().as_deref(), Some(&b"a, b"[..]));
    h.set("X-Multi", b"c").unwrap();
    assert_eq!(h.get("x-multi").unwrap().as_deref(), Some(&b"c"[..]));
    assert!(h.has("content-type").unwrap());
    h.delete("Content-Type").unwrap();
    assert!(!h.has("content-type").unwrap());
    h.append("B", b"2").unwrap();
    h.append("a", b"1").unwrap();
    let names: Vec<String> = h.entries().into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, vec!["a", "b", "x-multi"]);
}

#[test]
fn headers_set_cookie_is_not_combined() {
    let mut h = Headers::new(Guard::None);
    h.append("Set-Cookie", b"a=1").unwrap();
    h.append("Set-Cookie", b"b=2").unwrap();
    assert_eq!(h.get_set_cookie(), vec![b"a=1".to_vec(), b"b=2".to_vec()]);
    let entries = h.entries();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|(n, _)| n == "set-cookie"));
}

#[test]
fn headers_errors() {
    let mut h = Headers::new(Guard::None);
    for name in ["", "[", "Héllo", "a b", "a:b"] {
        assert_eq!(
            h.append(name, b"x"),
            Err(HeadersError::InvalidName),
            "{name:?}"
        );
    }
    for value in [&b"a\nb"[..], b"a\rb", b"a\0b"] {
        assert_eq!(h.append("x", value), Err(HeadersError::InvalidValue));
    }
    let mut immutable = Headers::new(Guard::Immutable);
    assert_eq!(immutable.append("x", b"y"), Err(HeadersError::Immutable));
    assert_eq!(immutable.delete("x"), Err(HeadersError::Immutable));
    assert!(immutable.get("x").unwrap().is_none());
}

#[test]
fn headers_normalize() {
    let mut h = Headers::new(Guard::None);
    h.append("x", b" \t\r\n value \t\n").unwrap();
    assert_eq!(h.get("x").unwrap().as_deref(), Some(&b"value"[..]));
    h.set("y", b"\n\na b\t").unwrap();
    assert_eq!(h.get("y").unwrap().as_deref(), Some(&b"a b"[..]));
}

#[test]
fn request_forbidden_headers_are_ignored() {
    let mut h = Headers::new(Guard::Request);
    for (name, value) in [
        ("Accept-Charset", "x"),
        ("Accept-Encoding", "x"),
        ("Access-Control-Request-Headers", "x"),
        ("Access-Control-Request-Method", "x"),
        ("Connection", "close"),
        ("Content-Length", "1"),
        ("Cookie", "a=b"),
        ("Cookie2", "a=b"),
        ("Date", "x"),
        ("DNT", "1"),
        ("Expect", "x"),
        ("Host", "x"),
        ("Keep-Alive", "x"),
        ("Origin", "x"),
        ("Referer", "x"),
        ("Set-Cookie", "x"),
        ("TE", "x"),
        ("Trailer", "x"),
        ("Transfer-Encoding", "x"),
        ("Upgrade", "x"),
        ("Via", "x"),
        ("Proxy-Authorization", "x"),
        ("Sec-Fetch-Dest", "x"),
        ("X-HTTP-Method-Override", "TRACE"),
        ("X-HTTP-Method", "GET, CONNECT"),
        ("X-Method-Override", "track"),
    ] {
        h.append(name, value.as_bytes()).unwrap();
        assert!(!h.has(name).unwrap(), "{name} must be ignored");
    }
    h.append("X-HTTP-Method-Override", b"PUT").unwrap();
    assert!(h.has("x-http-method-override").unwrap());
}

#[test]
fn response_forbidden_headers_are_ignored() {
    let mut h = Headers::new(Guard::Response);
    h.append("Set-Cookie", b"a=b").unwrap();
    h.append("Set-Cookie2", b"a=b").unwrap();
    h.append("Cookie", b"a=b").unwrap();
    assert!(!h.has("set-cookie").unwrap());
    assert!(!h.has("set-cookie2").unwrap());
    assert!(h.has("cookie").unwrap());
}

#[test]
fn headers_no_cors_guard() {
    let mut h = Headers::new(Guard::RequestNoCors);
    h.append("Accept", b"text/html").unwrap();
    h.append("Content-Type", b"application/json").unwrap();
    h.append("X-Custom", b"1").unwrap();
    h.append("Content-Language", b"en").unwrap();
    h.append("Accept", &[b'a'; 125]).unwrap();
    assert!(h.has("accept").unwrap());
    assert_eq!(
        h.get("accept").unwrap().as_deref(),
        Some(&b"text/html"[..]),
        "combined value over 128 bytes is refused"
    );
    assert!(!h.has("content-type").unwrap());
    assert!(!h.has("x-custom").unwrap());
    assert!(h.has("content-language").unwrap());
    h.append("Range", b"bytes=0-").unwrap();
    assert!(!h.has("range").unwrap());
    h.delete("X-Custom").unwrap();
}

// ---- schemes ----

#[test]
fn scheme_about() {
    let h = common::harness();
    // `fetch("about:blank")` is a CORS request to a non-HTTP(S) URL: a network error.
    assert!(h.fetcher.fetch(page("about:blank")).is_network_error());
    let nav = Request::navigation(
        common::url("about:blank"),
        Some(common::client("https://a.test/")),
    );
    let (response, body) = h.fetcher.fetch_bytes(nav).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header_list.get_str("content-type").as_deref(),
        Some("text/html;charset=utf-8")
    );
    assert!(body.is_empty());
    for url in [
        "about:srcdoc",
        "about:invalid.com",
        "about:config",
        "about:unicorn",
    ] {
        let nav = Request::navigation(common::url(url), None);
        assert!(h.fetcher.fetch(nav).is_network_error(), "{url}");
    }
}

#[test]
fn scheme_blob() {
    let h = common::harness();
    h.host.blobs.lock().unwrap().push((
        "blob:https://a.test/1234".to_string(),
        BlobEntry {
            bytes: b"blob body".to_vec(),
            content_type: "Text/Plain".to_string(),
        },
    ));
    let (response, body) = h
        .fetcher
        .fetch_bytes(page("blob:https://a.test/1234"))
        .unwrap();
    assert_eq!(body, b"blob body");
    assert_eq!(
        response.header_list.get_str("content-type").as_deref(),
        Some("text/plain")
    );
    assert_eq!(
        response.header_list.get_str("content-length").as_deref(),
        Some("9")
    );
    assert!(
        h.fetcher
            .fetch(page("blob:https://a.test/missing"))
            .is_network_error()
    );
    let post = page("blob:https://a.test/1234").with_method("POST");
    assert_eq!(
        h.fetcher.fetch(post).error.map(|e| e.kind),
        Some(NetworkErrorKind::Blob)
    );
}

#[test]
fn scheme_others_are_network_errors() {
    let h = common::harness();
    for url in [
        "ftp://a.test/x",
        "javascript:alert(1)",
        "mailto:a@a.test",
        "foo://bar",
        "ws://a.test/",
    ] {
        assert!(h.fetcher.fetch(page(url)).is_network_error(), "{url}");
    }
    // file: is behind a policy flag.
    assert!(
        h.fetcher
            .fetch(page("file:///etc/hosts"))
            .is_network_error()
    );
}

#[test]
fn request_head_and_null_body_statuses() {
    let h = common::harness();
    h.net.serve("https://a.test", "/body", 200, &[], b"hello");
    h.net.serve("https://a.test", "/204", 204, &[], b"ignored");
    let head = h
        .fetcher
        .fetch(page("https://a.test/body").with_method("HEAD"));
    assert!(head.body.is_none() && head.internal_response().body.is_none());
    let no_content = h.fetcher.fetch(page("https://a.test/204"));
    assert!(no_content.body.is_none());
}

#[test]
fn request_referrer() {
    let h = common::harness();
    h.net.serve("https://a.test", "/x", 200, &[], b"");
    h.net.serve(
        "https://b.test",
        "/x",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"",
    );
    h.net.serve(
        "http://c.test",
        "/x",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"",
    );
    let mut client = common::client("https://a.test/dir/page.html?q=1#frag");
    let _ = h.fetcher.fetch(Request::from_script(
        common::url("https://a.test/x"),
        client.clone(),
    ));
    let _ = h.fetcher.fetch(Request::from_script(
        common::url("https://b.test/x"),
        client.clone(),
    ));
    let mut no_ref = Request::from_script(common::url("https://a.test/x"), client.clone());
    no_ref.referrer_policy = ReferrerPolicy::NoReferrer;
    let _ = h.fetcher.fetch(no_ref);
    client.policy_container.referrer_policy = ReferrerPolicy::UnsafeUrl;
    let _ = h.fetcher.fetch(Request::from_script(
        common::url("https://b.test/x"),
        client,
    ));
    let referers: Vec<Option<String>> = h
        .net
        .requests()
        .iter()
        .map(|r| r.headers.get_str("referer"))
        .collect();
    assert_eq!(
        referers,
        vec![
            Some("https://a.test/dir/page.html?q=1".to_string()),
            Some("https://a.test/".to_string()),
            None,
            Some("https://a.test/dir/page.html?q=1".to_string()),
        ]
    );
}

#[test]
fn block_mime_as_script() {
    let h = common::harness();
    for (mime, blocked) in [
        ("image/png", true),
        ("audio/mpeg", true),
        ("video/mp4", true),
        ("text/csv", true),
        ("text/javascript", false),
        ("text/plain", false),
    ] {
        let path = format!("/{}", mime.replace('/', "-"));
        h.net.serve(
            "https://a.test",
            &path,
            200,
            &[("Content-Type", mime)],
            b"var x;",
        );
        let response = h.fetcher.fetch(element(
            &format!("https://a.test{path}"),
            Destination::Script,
        ));
        assert_eq!(response.is_network_error(), blocked, "{mime}");
    }
}

#[test]
fn nosniff() {
    let h = common::harness();
    for (destination, mime, blocked) in [
        (Destination::Script, "text/javascript", false),
        (Destination::Script, "application/json", true),
        (Destination::Script, "text/plain", true),
        (Destination::Style, "text/css", false),
        (Destination::Style, "text/html", true),
        (Destination::Image, "text/html", false),
    ] {
        let path = format!("/{}/{}", destination.as_str(), mime.replace('/', "-"));
        h.net.serve(
            "https://a.test",
            &path,
            200,
            &[
                ("Content-Type", mime),
                ("X-Content-Type-Options", "nosniff"),
            ],
            b"x",
        );
        let response = h
            .fetcher
            .fetch(element(&format!("https://a.test{path}"), destination));
        assert_eq!(response.is_network_error(), blocked, "{destination} {mime}");
    }
}

#[test]
fn opaque_response_blocking() {
    let h = common::harness();
    h.net.serve(
        "https://b.test",
        "/data.json",
        200,
        &[("Content-Type", "application/json")],
        br#"{"secret": 1}"#,
    );
    h.net.serve(
        "https://b.test",
        "/img.png",
        200,
        &[("Content-Type", "image/png")],
        b"\x89PNG\r\n\x1a\n0000",
    );
    h.net.serve(
        "https://b.test",
        "/page.html",
        200,
        &[("Content-Type", "text/html")],
        b"<!DOCTYPE html><p>x",
    );
    h.net.serve(
        "https://b.test",
        "/doc.pdf",
        200,
        &[("Content-Type", "application/pdf")],
        b"%PDF-1.4",
    );
    h.net.serve(
        "https://b.test",
        "/lib.js",
        200,
        &[("Content-Type", "application/javascript")],
        b"f()",
    );
    let kind = |path: &str, d| {
        h.fetcher
            .fetch(element(&format!("https://b.test{path}"), d))
            .error
            .map(|e| e.kind)
    };
    assert_eq!(
        kind("/data.json", Destination::Image),
        Some(NetworkErrorKind::Orb)
    );
    assert_eq!(
        kind("/page.html", Destination::Image),
        Some(NetworkErrorKind::Orb)
    );
    assert_eq!(
        kind("/doc.pdf", Destination::Empty),
        Some(NetworkErrorKind::Orb)
    );
    assert_eq!(kind("/img.png", Destination::Image), None);
    assert_eq!(kind("/lib.js", Destination::Script), None);
}

#[test]
fn cross_origin_resource_policy() {
    let h = common::harness();
    h.net.serve(
        "https://b.test",
        "/same-origin",
        200,
        &[
            ("Cross-Origin-Resource-Policy", "same-origin"),
            ("Content-Type", "image/png"),
        ],
        b"\x89PNG\r\n\x1a\n",
    );
    h.net.serve(
        "https://x.a.test",
        "/same-site",
        200,
        &[
            ("Cross-Origin-Resource-Policy", "same-site"),
            ("Content-Type", "image/png"),
        ],
        b"\x89PNG\r\n\x1a\n",
    );
    h.net.serve(
        "https://b.test",
        "/same-site",
        200,
        &[
            ("Cross-Origin-Resource-Policy", "same-site"),
            ("Content-Type", "image/png"),
        ],
        b"\x89PNG\r\n\x1a\n",
    );
    let blocked = |url: &str| {
        h.fetcher
            .fetch(element(url, Destination::Image))
            .is_network_error()
    };
    assert!(blocked("https://b.test/same-origin"));
    assert!(!blocked("https://x.a.test/same-site"));
    assert!(blocked("https://b.test/same-site"));
}

#[test]
fn fetch_metadata_headers() {
    let h = common::harness();
    h.net.serve("https://a.test", "/x", 200, &[], b"");
    h.net.serve(
        "https://sub.a.test",
        "/x",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"",
    );
    h.net.serve(
        "https://b.test",
        "/x",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"",
    );
    let _ = h.fetcher.fetch(page("https://a.test/x"));
    let _ = h.fetcher.fetch(page("https://sub.a.test/x"));
    let _ = h
        .fetcher
        .fetch(element("https://b.test/x", Destination::Image));
    let mut nav = Request::navigation(common::url("https://a.test/x"), None);
    nav.user_activation = true;
    let _ = h.fetcher.fetch(nav);
    let requests = h.net.requests();
    let get = |i: usize, n: &str| requests[i].headers.get_str(n);
    assert_eq!(get(0, "sec-fetch-site").as_deref(), Some("same-origin"));
    assert_eq!(get(0, "sec-fetch-mode").as_deref(), Some("cors"));
    assert_eq!(get(0, "sec-fetch-dest").as_deref(), Some("empty"));
    assert_eq!(get(1, "sec-fetch-site").as_deref(), Some("same-site"));
    assert_eq!(get(2, "sec-fetch-site").as_deref(), Some("cross-site"));
    assert_eq!(get(2, "sec-fetch-mode").as_deref(), Some("no-cors"));
    assert_eq!(get(2, "sec-fetch-dest").as_deref(), Some("image"));
    assert_eq!(get(3, "sec-fetch-site").as_deref(), Some("none"));
    assert_eq!(get(3, "sec-fetch-mode").as_deref(), Some("navigate"));
    assert_eq!(get(3, "sec-fetch-user").as_deref(), Some("?1"));
}

#[test]
fn bad_ports() {
    let h = common::harness();
    for port in [1, 21, 25, 6667, 10080] {
        let response = h.fetcher.fetch(page(&format!("https://a.test:{port}/")));
        assert_eq!(
            response.error.map(|e| e.kind),
            Some(NetworkErrorKind::BadPort),
            "{port}"
        );
    }
}

#[test]
fn range_requests_get_identity_encoding() {
    let h = common::harness();
    h.net.serve(
        "https://a.test",
        "/r",
        206,
        &[("Content-Range", "bytes 0-1/10")],
        b"ab",
    );
    let response = h
        .fetcher
        .fetch(page("https://a.test/r").with_header("Range", "bytes=0-1"));
    assert_eq!(response.status, 206);
    let sent = h.net.requests().pop().unwrap();
    assert_eq!(
        sent.headers.get_str("accept-encoding").as_deref(),
        Some("identity")
    );
}

// ---- integrity ----

#[test]
fn subresource_integrity() {
    let h = common::harness();
    let body = b"alert('Hello, world.');";
    h.net.serve(
        "https://a.test",
        "/s.js",
        200,
        &[("Content-Type", "text/javascript")],
        body,
    );
    h.net.serve(
        "https://b.test",
        "/s.js",
        200,
        &[
            ("Content-Type", "text/javascript"),
            ("Access-Control-Allow-Origin", "*"),
        ],
        body,
    );
    let good = "sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng=";
    let bad = "sha256-deadbeef";
    let with = |url: &str, integrity: &str, mode: Mode| {
        let mut r = element(url, Destination::Script).with_mode(mode);
        if mode == Mode::Cors {
            r.credentials_mode = CredentialsMode::SameOrigin;
        }
        r.integrity = integrity.to_string();
        h.fetcher.fetch(r)
    };
    assert!(!with("https://a.test/s.js", good, Mode::NoCors).is_network_error());
    assert_eq!(
        with("https://a.test/s.js", bad, Mode::NoCors)
            .error
            .map(|e| e.kind),
        Some(NetworkErrorKind::Integrity)
    );
    assert!(!with("https://b.test/s.js", good, Mode::Cors).is_network_error());
    // An opaque response can never satisfy integrity metadata.
    assert_eq!(
        with("https://b.test/s.js", good, Mode::NoCors)
            .error
            .map(|e| e.kind),
        Some(NetworkErrorKind::Integrity)
    );
    // Unknown algorithms are ignored (empty metadata matches).
    assert!(!with("https://a.test/s.js", "md5-xyz", Mode::NoCors).is_network_error());
    // The strongest algorithm decides: a good SHA-512 wins over a bad SHA-256.
    let sha512 = "sha512-Q2bFTOhEALkN8hOms2FKTDLy7eugP2zFZ1T8LCvX42Fp3WoNr3bjZSAHeOsHrbV1Fu9/A0EzCinRE7Af1ofPrw==";
    assert!(
        !with(
            "https://a.test/s.js",
            &format!("{bad} {sha512}"),
            Mode::NoCors
        )
        .is_network_error()
    );
    assert!(
        with(
            "https://a.test/s.js",
            &format!("{good} sha512-AAAA"),
            Mode::NoCors
        )
        .is_network_error()
    );
}

// ---- mixed content ----

#[test]
fn mixed_content() {
    let h = common::harness();
    h.net.serve(
        "https://b.test",
        "/i.png",
        200,
        &[("Content-Type", "image/png")],
        b"\x89PNG\r\n\x1a\n",
    );
    h.net.serve(
        "http://b.test",
        "/s.js",
        200,
        &[("Content-Type", "text/javascript")],
        b"x",
    );
    // Images are upgraded to https.
    let image = h
        .fetcher
        .fetch(element("http://b.test/i.png", Destination::Image));
    assert!(!image.is_network_error());
    assert_eq!(h.net.requests()[0].url.as_str(), "https://b.test/i.png");
    // Scripts are blocked.
    let script = h
        .fetcher
        .fetch(element("http://b.test/s.js", Destination::Script));
    assert_eq!(
        script.error.map(|e| e.kind),
        Some(NetworkErrorKind::MixedContent)
    );
    // An insecure page is not restricted.
    let insecure = Request::new(common::url("http://b.test/s.js"))
        .with_destination(Destination::Script)
        .with_client(common::client("http://a.test/"));
    assert!(!h.fetcher.fetch(insecure).is_network_error());
    // localhost is potentially trustworthy.
    h.net.serve(
        "http://localhost:8080",
        "/s.js",
        200,
        &[("Content-Type", "text/javascript")],
        b"x",
    );
    assert!(
        !h.fetcher
            .fetch(element("http://localhost:8080/s.js", Destination::Script))
            .is_network_error()
    );
}

#[test]
fn mixed_content_redirects_are_blocked() {
    let h = common::harness();
    h.net.route("https://a.test", "/hop", |_| {
        HttpResponse::new(
            302,
            [("Location", "http://b.test/s.js")].into_iter().collect(),
            Vec::new(),
        )
    });
    let response = h
        .fetcher
        .fetch(element("https://a.test/hop", Destination::Script));
    assert_eq!(
        response.error.map(|e| e.kind),
        Some(NetworkErrorKind::MixedContent)
    );
}

// ---- cache modes ----

fn counting(
    h: &common::Harness,
    path: &'static str,
    headers: &'static [(&'static str, &'static str)],
) {
    h.net
        .route("https://a.test", path, move |req: &HttpRequest| {
            if req.headers.get_str("if-none-match").as_deref() == Some("\"v1\"") {
                return HttpResponse::new(
                    304,
                    [("ETag", "\"v1\"")].into_iter().collect(),
                    Vec::new(),
                );
            }
            let headers: HeaderList = headers
                .iter()
                .map(|(n, v)| (n.to_string(), v.as_bytes().to_vec()))
                .collect();
            HttpResponse::new(200, headers, b"cached body".to_vec())
        });
}

fn cached_harness() -> common::Harness {
    common::harness_with(FetchConfig {
        cache_bytes: Some(1 << 20),
        ..FetchConfig::default()
    })
}

fn with_cache_mode(url: &str, mode: CacheMode) -> Request {
    let mut r = page(url);
    r.cache_mode = mode;
    r
}

#[test]
fn request_cache_default_serves_fresh_responses() {
    let h = cached_harness();
    counting(
        &h,
        "/fresh",
        &[("Cache-Control", "max-age=3600"), ("ETag", "\"v1\"")],
    );
    let (_, first) = h.fetcher.fetch_bytes(page("https://a.test/fresh")).unwrap();
    let (second, body) = h.fetcher.fetch_bytes(page("https://a.test/fresh")).unwrap();
    assert_eq!(first, body);
    assert_eq!(h.net.requests().len(), 1);
    assert_eq!(
        second.internal_response().cache_state,
        bmux_web_fetch::response::CacheState::Local
    );
}

#[test]
fn request_cache_no_store_and_reload() {
    let h = cached_harness();
    counting(&h, "/r", &[("Cache-Control", "max-age=3600")]);
    let _ = h
        .fetcher
        .fetch(with_cache_mode("https://a.test/r", CacheMode::NoStore));
    let _ = h.fetcher.fetch(page("https://a.test/r"));
    assert_eq!(
        h.net.requests().len(),
        2,
        "no-store neither reads nor writes the cache"
    );
    let _ = h
        .fetcher
        .fetch(with_cache_mode("https://a.test/r", CacheMode::Reload));
    assert_eq!(h.net.requests().len(), 3, "reload bypasses the cache");
    let requests = h.net.requests();
    assert_eq!(
        requests[0].headers.get_str("cache-control").as_deref(),
        Some("no-cache")
    );
    assert_eq!(
        requests[0].headers.get_str("pragma").as_deref(),
        Some("no-cache")
    );
    let _ = h.fetcher.fetch(page("https://a.test/r"));
    assert_eq!(h.net.requests().len(), 3, "the reload response was stored");
}

#[test]
fn request_cache_no_cache_revalidates() {
    let h = cached_harness();
    counting(
        &h,
        "/v",
        &[("Cache-Control", "max-age=3600"), ("ETag", "\"v1\"")],
    );
    let _ = h.fetcher.fetch(page("https://a.test/v"));
    let (response, body) = h
        .fetcher
        .fetch_bytes(with_cache_mode("https://a.test/v", CacheMode::NoCache))
        .unwrap();
    let requests = h.net.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].headers.get_str("cache-control").as_deref(),
        Some("max-age=0")
    );
    assert_eq!(
        requests[1].headers.get_str("if-none-match").as_deref(),
        Some("\"v1\"")
    );
    assert_eq!(response.status, 200);
    assert_eq!(body, b"cached body");
    assert_eq!(
        response.internal_response().cache_state,
        bmux_web_fetch::response::CacheState::Validated
    );
}

#[test]
fn request_cache_force_cache_and_only_if_cached() {
    let h = cached_harness();
    counting(
        &h,
        "/stale",
        &[("Cache-Control", "max-age=1"), ("ETag", "\"v1\"")],
    );
    let miss = with_cache_mode("https://a.test/stale", CacheMode::OnlyIfCached);
    assert_eq!(
        h.fetcher.fetch(miss).error.map(|e| e.kind),
        Some(NetworkErrorKind::Cache)
    );
    let _ = h.fetcher.fetch(page("https://a.test/stale"));
    h.host.advance(100);
    let forced = h.fetcher.fetch(with_cache_mode(
        "https://a.test/stale",
        CacheMode::ForceCache,
    ));
    assert_eq!(forced.status, 200);
    let only = h.fetcher.fetch(with_cache_mode(
        "https://a.test/stale",
        CacheMode::OnlyIfCached,
    ));
    assert_eq!(only.status, 200);
    assert_eq!(
        h.net.requests().len(),
        1,
        "stale entries are used without the network"
    );
}

#[test]
fn request_cache_conditional_headers_imply_no_store() {
    let h = cached_harness();
    counting(&h, "/c", &[("Cache-Control", "max-age=3600")]);
    let _ = h.fetcher.fetch(page("https://a.test/c"));
    let _ = h.fetcher.fetch(
        page("https://a.test/c").with_header("If-Modified-Since", "Sat, 01 Jan 2000 00:00:00 GMT"),
    );
    assert_eq!(h.net.requests().len(), 2);
}

#[test]
fn unsafe_methods_invalidate_the_cache() {
    let h = cached_harness();
    counting(&h, "/inv", &[("Cache-Control", "max-age=3600")]);
    let _ = h.fetcher.fetch(page("https://a.test/inv"));
    let _ = h.fetcher.fetch(
        page("https://a.test/inv")
            .with_method("POST")
            .with_body(b"x".to_vec()),
    );
    let _ = h.fetcher.fetch(page("https://a.test/inv"));
    assert_eq!(h.net.requests().len(), 3);
}

// ---- cookies and SameSite ----

#[test]
fn cookies_follow_credentials_and_same_site() {
    let jar = bmux_web_fetch::cookies::shared_jar();
    let h = common::harness_with(FetchConfig {
        cookies: Some(Arc::new(jar.clone())),
        ..FetchConfig::default()
    });
    h.net.serve(
        "https://a.test",
        "/login",
        200,
        &[
            ("Set-Cookie", "strict=1; Secure; SameSite=Strict"),
            ("Set-Cookie", "lax=1; Secure; SameSite=Lax"),
            ("Set-Cookie", "none=1; Secure; SameSite=None"),
        ],
        b"",
    );
    h.net.serve(
        "https://a.test",
        "/x",
        200,
        &[("Content-Type", "image/png")],
        b"\x89PNG\r\n\x1a\n",
    );
    let _ = h.fetcher.fetch(Request::navigation(
        common::url("https://a.test/login"),
        None,
    ));
    assert_eq!(jar.lock().unwrap().len(), 3);
    // Same-site subresource: every cookie.
    let _ = h
        .fetcher
        .fetch(element("https://a.test/x", Destination::Image));
    // Cross-site subresource (from b.test's page): only SameSite=None.
    let cross = Request::new(common::url("https://a.test/x"))
        .with_destination(Destination::Image)
        .with_credentials(CredentialsMode::Include)
        .with_client(common::client("https://b.test/"));
    let _ = h.fetcher.fetch(cross);
    // Cross-site top-level navigation with GET: Lax and None.
    let nav = Request::navigation(
        common::url("https://a.test/x"),
        Some(common::client("https://b.test/")),
    );
    let _ = h.fetcher.fetch(nav);
    let cookies: Vec<String> = h
        .net
        .requests()
        .iter()
        .skip(1)
        .map(|r| r.headers.get_str("cookie").unwrap_or_default())
        .collect();
    assert_eq!(cookies[0], "strict=1; lax=1; none=1");
    assert_eq!(cookies[1], "none=1");
    assert_eq!(cookies[2], "lax=1; none=1");
}

#[test]
fn url_credentials_become_basic_auth() {
    let h = common::harness();
    h.net.serve("https://a.test", "/auth", 200, &[], b"");
    let mut request = element("https://user:p%40ss@a.test/auth", Destination::Empty);
    request.use_url_credentials = true;
    let _ = h.fetcher.fetch(request);
    let sent = h.net.requests().pop().unwrap();
    assert_eq!(
        sent.headers.get_str("authorization").as_deref(),
        Some("Basic dXNlcjpwQHNz")
    );
    assert_eq!(sent.url.as_str(), "https://a.test/auth");
}

#[test]
fn default_accept_headers_by_destination() {
    let h = common::harness();
    h.net.serve(
        "https://a.test",
        "/*",
        200,
        &[("Content-Type", "text/css")],
        b"",
    );
    let _ = h
        .fetcher
        .fetch(element("https://a.test/a", Destination::Style));
    let _ = h.fetcher.fetch(page("https://a.test/b"));
    let _ = h
        .fetcher
        .fetch(page("https://a.test/c").with_header("Accept", "x/y"));
    let accepts: Vec<String> = h
        .net
        .requests()
        .iter()
        .map(|r| r.headers.get_str("accept").unwrap())
        .collect();
    assert_eq!(accepts, vec!["text/css,*/*;q=0.1", "*/*", "x/y"]);
}

#[test]
fn response_type_is_basic_for_same_origin() {
    let h = common::harness();
    h.net.serve(
        "https://a.test",
        "/x",
        200,
        &[("Set-Cookie", "a=b"), ("X-Ok", "1")],
        b"",
    );
    let response = h.fetcher.fetch(page("https://a.test/x"));
    assert_eq!(response.response_type, ResponseType::Basic);
    assert!(!response.header_list.contains("set-cookie"));
    assert!(response.header_list.contains("x-ok"));
}

/// Fetchers that share a cache, each with what its transport was asked.
fn sharing(cache: &bmux_web_fetch::SharedCache, partition: &str) -> common::Harness {
    common::harness_with(FetchConfig {
        shared_cache: Some(cache.clone()),
        cache_partition: partition.to_string(),
        ..FetchConfig::default()
    })
}

#[test]
fn a_shared_cache_serves_fetchers_of_one_partition() {
    const FRESH: &[(&str, &str)] = &[("Cache-Control", "max-age=3600"), ("ETag", "\"v1\"")];
    let cache = bmux_web_fetch::SharedCache::new(1 << 20);
    let asked = |partition: &str| {
        let h = sharing(&cache, partition);
        counting(&h, "/shared.js", FRESH);
        let (_, body) = (h.fetcher)
            .fetch_bytes(page("https://a.test/shared.js"))
            .unwrap();
        assert_eq!(body, b"cached body");
        h.net.requests().len()
    };
    assert_eq!(asked("https://one.test"), 1);
    assert_eq!(asked("https://one.test"), 0, "another document has it");
    assert_eq!(asked("https://two.test"), 1, "another site cannot tell");
    assert_eq!(asked("https://one.test https://two.test"), 1);
    assert!(cache.bytes() > 0);
    cache.clear();
    assert_eq!(cache.bytes(), 0);
    assert_eq!(asked("https://one.test"), 1);
}

/// A cache on disk is there for the next run, as far as partitions and `no-store` allow.
#[cfg(feature = "disk-cache")]
#[test]
fn a_cache_on_disk_serves_the_next_run() {
    type Fields = &'static [(&'static str, &'static str)];
    const KEPT: Fields = &[("Cache-Control", "max-age=3600")];
    const NEVER: Fields = &[("Cache-Control", "no-store"), ("ETag", "\"v1\"")];
    let name = format!("bmux-web-fetch-disk-cache-{}", std::process::id());
    let directory = std::env::temp_dir().join(name);
    let asked = |partition: &str, fields: Fields, path: &'static str| {
        // (Dropped at the end, as when a program ends.)
        let cache = bmux_web_fetch::SharedCache::on_disk(&directory, 1 << 20, 1 << 20).unwrap();
        let h = sharing(&cache, partition);
        counting(&h, path, fields);
        let (_, body) = (h.fetcher)
            .fetch_bytes(page(&format!("https://a.test{path}")))
            .unwrap();
        assert_eq!(body, b"cached body");
        h.net.requests().len()
    };
    assert_eq!(asked("https://one.test", KEPT, "/kept.js"), 1);
    assert_eq!(asked("https://one.test", KEPT, "/kept.js"), 0);
    assert_eq!(asked("https://two.test", KEPT, "/kept.js"), 1);
    for _ in 0..2 {
        assert_eq!(asked("https://one.test", NEVER, "/never.js"), 1);
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_shared_cache_asks_again_for_what_is_stale() {
    let cache = bmux_web_fetch::SharedCache::new(1 << 20);
    for validated in [false, true] {
        let h = sharing(&cache, "https://one.test");
        counting(
            &h,
            "/stale.js",
            &[
                ("Cache-Control", "max-age=0, stale-while-revalidate=86400"),
                ("ETag", "\"v1\""),
            ],
        );
        let (_, body) = (h.fetcher)
            .fetch_bytes(page("https://a.test/stale.js"))
            .unwrap();
        assert_eq!(body, b"cached body");
        let requests = h.net.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers.contains("if-none-match"), validated);
    }
}

#[test]
fn a_shared_cache_forgets_what_a_post_changed() {
    let cache = bmux_web_fetch::SharedCache::new(1 << 20);
    let h = sharing(&cache, "https://one.test");
    counting(&h, "/r", &[("Cache-Control", "max-age=3600")]);
    let get = || h.fetcher.fetch_bytes(page("https://a.test/r")).unwrap();
    get();
    get();
    assert_eq!(h.net.requests().len(), 1);
    let mut post = page("https://a.test/r");
    post.method = "POST".to_string();
    h.fetcher.fetch_bytes(post).unwrap();
    get();
    assert_eq!(h.net.requests().len(), 3);
}

#[test]
fn a_shared_cache_does_not_keep_documents_of_frames() {
    let cache = bmux_web_fetch::SharedCache::new(1 << 20);
    let h = sharing(&cache, "https://one.test");
    counting(&h, "/frame", &[("Cache-Control", "max-age=3600")]);
    for _ in 0..2 {
        let mut frame = page("https://a.test/frame");
        frame.destination = bmux_web_fetch::Destination::IFrame;
        h.fetcher.fetch_bytes(frame).unwrap();
    }
    assert_eq!(h.net.requests().len(), 2);
    assert_eq!(cache.bytes(), 0);
}
