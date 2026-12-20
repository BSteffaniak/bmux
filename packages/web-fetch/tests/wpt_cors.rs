//! Expectations from WPT `fetch/api/cors/` (cors-basic, cors-filtering, cors-expose-star,
//! cors-multiple-origins, cors-origin, cors-preflight, cors-preflight-star,
//! cors-preflight-status, cors-preflight-redirect, cors-preflight-cache,
//! cors-preflight-not-cors-safelisted, cors-cookies, cors-no-preflight) and
//! `fetch/api/basic/mode-same-origin` / `mode-no-cors`.

mod common;

use std::sync::Arc;

use bmux_web_fetch::transport::{HttpRequest, HttpResponse};
use bmux_web_fetch::{
    CredentialsMode, FetchConfig, HeaderList, Mode, NetworkErrorKind, Request, ResponseType,
};

const B: &str = "https://b.test";

fn page_request(url: &str) -> Request {
    Request::from_script(common::url(url), common::client("https://a.test/page.html"))
}

fn respond(headers: &[(&str, &str)], body: &str) -> HttpResponse {
    let headers: HeaderList = headers
        .iter()
        .map(|(n, v)| (n.to_string(), v.as_bytes().to_vec()))
        .collect();
    HttpResponse::new(200, headers, body.as_bytes().to_vec())
}

/// A CORS endpoint that answers preflights with `preflight` headers and actual requests
/// with `actual` headers.
fn endpoint(
    h: &common::Harness,
    path: &str,
    preflight: &'static [(&'static str, &'static str)],
    actual: &'static [(&'static str, &'static str)],
) {
    h.net.route(B, path, move |req: &HttpRequest| {
        if req.method == "OPTIONS" {
            respond(preflight, "")
        } else {
            respond(actual, "body")
        }
    });
}

#[test]
fn cors_basic() {
    let h = common::harness();
    h.net.serve(B, "/none", 200, &[], b"x");
    h.net.serve(
        B,
        "/star",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"x",
    );
    h.net.serve(
        B,
        "/exact",
        200,
        &[("Access-Control-Allow-Origin", "https://a.test")],
        b"x",
    );
    h.net.serve(
        B,
        "/wrong",
        200,
        &[("Access-Control-Allow-Origin", "https://c.test")],
        b"x",
    );
    h.net.serve(
        B,
        "/trailing",
        200,
        &[("Access-Control-Allow-Origin", "https://a.test/")],
        b"x",
    );
    h.net.serve(
        B,
        "/multiple",
        200,
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Origin", "https://a.test"),
        ],
        b"x",
    );
    h.net.serve("https://a.test", "/same", 200, &[], b"x");
    assert_eq!(
        h.fetcher
            .fetch(page_request("https://a.test/same"))
            .response_type,
        ResponseType::Basic
    );
    assert!(
        h.fetcher
            .fetch(page_request("https://b.test/none"))
            .is_network_error()
    );
    assert_eq!(
        h.fetcher
            .fetch(page_request("https://b.test/star"))
            .response_type,
        ResponseType::Cors
    );
    assert_eq!(
        h.fetcher
            .fetch(page_request("https://b.test/exact"))
            .response_type,
        ResponseType::Cors
    );
    assert!(
        h.fetcher
            .fetch(page_request("https://b.test/wrong"))
            .is_network_error()
    );
    assert!(
        h.fetcher
            .fetch(page_request("https://b.test/trailing"))
            .is_network_error()
    );
    assert!(
        h.fetcher
            .fetch(page_request("https://b.test/multiple"))
            .is_network_error()
    );
}

#[test]
fn cors_origin_header() {
    let h = common::harness();
    h.net
        .serve(B, "/x", 200, &[("Access-Control-Allow-Origin", "*")], b"x");
    h.net.serve("https://a.test", "/x", 200, &[], b"x");
    let _ = h.fetcher.fetch(page_request("https://b.test/x"));
    let _ = h.fetcher.fetch(page_request("https://a.test/x"));
    let _ = h.fetcher.fetch(
        page_request("https://a.test/x")
            .with_method("POST")
            .with_body(b"x".to_vec()),
    );
    let requests = h.net.requests();
    assert_eq!(
        requests[0].headers.get_str("origin").as_deref(),
        Some("https://a.test")
    );
    assert!(
        !requests[1].headers.contains("origin"),
        "same-origin GET has no Origin"
    );
    assert_eq!(
        requests[2].headers.get_str("origin").as_deref(),
        Some("https://a.test")
    );
}

#[test]
fn cors_filtering_and_expose_headers() {
    let h = common::harness();
    h.net.serve(
        B,
        "/plain",
        200,
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Content-Type", "text/plain"),
            ("Cache-Control", "no-cache"),
            ("X-Custom", "secret"),
            ("Set-Cookie", "a=b"),
        ],
        b"x",
    );
    h.net.serve(
        B,
        "/exposed",
        200,
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Expose-Headers", "x-custom"),
            ("X-Custom", "v"),
        ],
        b"x",
    );
    h.net.serve(
        B,
        "/star",
        200,
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Credentials", "true"),
            ("Access-Control-Expose-Headers", "*"),
            ("X-Custom", "v"),
        ],
        b"x",
    );
    let plain = h.fetcher.fetch(page_request("https://b.test/plain"));
    assert_eq!(
        plain.header_list.get_str("content-type").as_deref(),
        Some("text/plain")
    );
    assert_eq!(
        plain.header_list.get_str("cache-control").as_deref(),
        Some("no-cache")
    );
    assert!(!plain.header_list.contains("x-custom"));
    assert!(!plain.header_list.contains("set-cookie"));
    assert!(!plain.header_list.contains("access-control-allow-origin"));
    let exposed = h.fetcher.fetch(page_request("https://b.test/exposed"));
    assert_eq!(
        exposed.header_list.get_str("x-custom").as_deref(),
        Some("v")
    );
    // `*` exposes everything without credentials, but is a literal name with them.
    let star = h.fetcher.fetch(page_request("https://b.test/star"));
    assert_eq!(star.header_list.get_str("x-custom").as_deref(), Some("v"));
    let star = h
        .fetcher
        .fetch(page_request("https://b.test/star").with_credentials(CredentialsMode::Include));
    assert!(!star.header_list.contains("x-custom"));
}

fn count_options(h: &common::Harness) -> usize {
    h.net
        .requests()
        .iter()
        .filter(|r| r.method == "OPTIONS")
        .count()
}

#[test]
fn cors_no_preflight_for_simple_requests() {
    let h = common::harness();
    h.net
        .serve(B, "/x", 200, &[("Access-Control-Allow-Origin", "*")], b"x");
    for (method, headers) in [
        ("GET", vec![]),
        ("HEAD", vec![]),
        ("POST", vec![("Content-Type", "text/plain;charset=UTF-8")]),
        (
            "POST",
            vec![("Content-Type", "application/x-www-form-urlencoded")],
        ),
        (
            "GET",
            vec![
                ("Accept", "*/*"),
                ("Accept-Language", "en-US, fr;q=0.5"),
                ("Content-Language", "en"),
            ],
        ),
        ("GET", vec![("Range", "bytes=0-10")]),
    ] {
        let mut request = page_request("https://b.test/x").with_method(method);
        for (n, v) in headers {
            request = request.with_header(n, v);
        }
        let response = h.fetcher.fetch(request);
        assert!(!response.is_network_error(), "{method}");
    }
    assert_eq!(count_options(&h), 0);
}

#[test]
fn cors_preflight_for_non_simple_requests() {
    let h = common::harness();
    endpoint(
        &h,
        "/put",
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Methods", "PUT"),
        ],
        &[("Access-Control-Allow-Origin", "https://a.test")],
    );
    let response = h
        .fetcher
        .fetch(page_request("https://b.test/put").with_method("PUT"));
    assert_eq!(response.response_type, ResponseType::Cors);
    let requests = h.net.requests();
    assert_eq!(requests[0].method, "OPTIONS");
    assert_eq!(
        requests[0]
            .headers
            .get_str("access-control-request-method")
            .as_deref(),
        Some("PUT")
    );
    assert!(
        !requests[0]
            .headers
            .contains("access-control-request-headers")
    );
    assert_eq!(
        requests[0].headers.get_str("accept").as_deref(),
        Some("*/*")
    );
    assert_eq!(requests[1].method, "PUT");
}

#[test]
fn cors_preflight_request_headers_are_sorted_and_lowercase() {
    let h = common::harness();
    endpoint(
        &h,
        "/h",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Headers", "X-B, x-a, content-type"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    let request = page_request("https://b.test/h")
        .with_header("X-B", "1")
        .with_header("x-a", "2")
        .with_header("Content-Type", "application/json");
    assert!(!h.fetcher.fetch(request).is_network_error());
    let preflight = &h.net.requests()[0];
    assert_eq!(
        preflight
            .headers
            .get_str("access-control-request-headers")
            .as_deref(),
        Some("content-type,x-a,x-b")
    );
}

#[test]
fn cors_preflight_rejections() {
    let h = common::harness();
    endpoint(
        &h,
        "/no-methods",
        &[("Access-Control-Allow-Origin", "*")],
        &[("Access-Control-Allow-Origin", "*")],
    );
    endpoint(
        &h,
        "/no-acao",
        &[("Access-Control-Allow-Methods", "PUT")],
        &[("Access-Control-Allow-Origin", "*")],
    );
    endpoint(
        &h,
        "/no-header",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "PUT"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    endpoint(
        &h,
        "/case",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "put"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    let kind = |r: Request| h.fetcher.fetch(r).error.map(|e| e.kind);
    assert_eq!(
        kind(page_request("https://b.test/no-methods").with_method("PUT")),
        Some(NetworkErrorKind::Cors)
    );
    assert_eq!(
        kind(page_request("https://b.test/no-acao").with_method("PUT")),
        Some(NetworkErrorKind::Cors)
    );
    assert_eq!(
        kind(
            page_request("https://b.test/no-header")
                .with_method("PUT")
                .with_header("X-Test", "1")
        ),
        Some(NetworkErrorKind::Cors)
    );
    // Methods compare byte-exactly ("put" does not allow "PUT"); the actual request is
    // never sent.
    assert_eq!(
        kind(page_request("https://b.test/case").with_method("PUT")),
        Some(NetworkErrorKind::Cors)
    );
    assert!(h.net.requests().iter().all(|r| r.method == "OPTIONS"));
}

#[test]
fn cors_preflight_star() {
    let h = common::harness();
    endpoint(
        &h,
        "/star",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "*"),
            ("Access-Control-Allow-Headers", "*"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    endpoint(
        &h,
        "/star-credentials",
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Credentials", "true"),
            ("Access-Control-Allow-Methods", "*"),
            ("Access-Control-Allow-Headers", "*"),
        ],
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Credentials", "true"),
        ],
    );
    let ok = |r: Request| !h.fetcher.fetch(r).is_network_error();
    assert!(ok(page_request("https://b.test/star")
        .with_method("DELETE")
        .with_header("X-Any", "1")));
    // `*` never covers Authorization.
    assert!(!ok(
        page_request("https://b.test/star").with_header("Authorization", "Bearer t")
    ));
    // With credentials `*` is a literal method / header name.
    assert!(!ok(page_request("https://b.test/star-credentials")
        .with_method("DELETE")
        .with_credentials(CredentialsMode::Include)));
    assert!(!ok(page_request("https://b.test/star-credentials")
        .with_header("X-Any", "1")
        .with_credentials(CredentialsMode::Include)));
}

#[test]
fn cors_preflight_status() {
    for (status, ok) in [
        (200, true),
        (204, true),
        (299, true),
        (300, false),
        (301, false),
        (400, false),
        (500, false),
    ] {
        let h = common::harness();
        h.net.route(B, "/s", move |req: &HttpRequest| {
            let headers: HeaderList = [
                ("Access-Control-Allow-Origin", "*"),
                ("Access-Control-Allow-Methods", "PUT"),
                ("Location", "https://b.test/elsewhere"),
            ]
            .into_iter()
            .collect();
            if req.method == "OPTIONS" {
                HttpResponse::new(status, headers, Vec::new())
            } else {
                HttpResponse::new(200, headers, b"ok".to_vec())
            }
        });
        let response = h
            .fetcher
            .fetch(page_request("https://b.test/s").with_method("PUT"));
        assert_eq!(
            !response.is_network_error(),
            ok,
            "preflight status {status}"
        );
    }
}

#[test]
fn cors_preflight_cache() {
    let h = common::harness();
    endpoint(
        &h,
        "/cached",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "PUT"),
            ("Access-Control-Allow-Headers", "x-test"),
            ("Access-Control-Max-Age", "10"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    endpoint(
        &h,
        "/uncached",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Methods", "PUT"),
            ("Access-Control-Max-Age", "0"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    let put = |path: &str| {
        page_request(&format!("https://b.test{path}"))
            .with_method("PUT")
            .with_header("X-Test", "1")
    };
    assert!(!h.fetcher.fetch(put("/cached")).is_network_error());
    assert!(!h.fetcher.fetch(put("/cached")).is_network_error());
    assert_eq!(
        count_options(&h),
        1,
        "second request uses the preflight cache"
    );
    // A header the cache does not cover needs a new preflight.
    let other = page_request("https://b.test/cached")
        .with_method("PUT")
        .with_header("X-Other", "1");
    assert!(h.fetcher.fetch(other).is_network_error());
    assert_eq!(count_options(&h), 2);
    h.host.advance(11);
    assert!(!h.fetcher.fetch(put("/cached")).is_network_error());
    assert_eq!(count_options(&h), 3, "expired entries preflight again");
    let put0 = || page_request("https://b.test/uncached").with_method("PUT");
    assert!(!h.fetcher.fetch(put0()).is_network_error());
    assert!(!h.fetcher.fetch(put0()).is_network_error());
    assert_eq!(count_options(&h), 5, "max-age 0 is never cached");
}

#[test]
fn cors_preflight_for_long_safelisted_values() {
    let h = common::harness();
    endpoint(
        &h,
        "/long",
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Access-Control-Allow-Headers", "accept"),
        ],
        &[("Access-Control-Allow-Origin", "*")],
    );
    let long = "a".repeat(129);
    assert!(
        !h.fetcher
            .fetch(page_request("https://b.test/long").with_header("Accept", &long))
            .is_network_error()
    );
    assert_eq!(count_options(&h), 1);
    h.host.advance(6);
    let unsafe_byte = page_request("https://b.test/long").with_header("Accept", "\"x\"");
    assert!(!h.fetcher.fetch(unsafe_byte).is_network_error());
    assert_eq!(count_options(&h), 2);
}

#[test]
fn cors_cookies() {
    let jar = bmux_web_fetch::cookies::shared_jar();
    let config = FetchConfig {
        cookies: Some(Arc::new(jar.clone())),
        ..FetchConfig::default()
    };
    let h = common::harness_with(config);
    h.net.serve(
        B,
        "/set",
        200,
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Credentials", "true"),
            ("Set-Cookie", "c=1; Secure; SameSite=None"),
        ],
        b"",
    );
    h.net.serve(
        B,
        "/star",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"",
    );
    h.net.serve(
        B,
        "/no-acac",
        200,
        &[("Access-Control-Allow-Origin", "https://a.test")],
        b"",
    );
    h.net.serve(
        B,
        "/get",
        200,
        &[
            ("Access-Control-Allow-Origin", "https://a.test"),
            ("Access-Control-Allow-Credentials", "true"),
        ],
        b"",
    );
    // Without credentials the cookie is not stored.
    let _ = h.fetcher.fetch(page_request("https://b.test/set"));
    assert!(jar.lock().unwrap().is_empty());
    let include = |path: &str| {
        page_request(&format!("https://b.test{path}")).with_credentials(CredentialsMode::Include)
    };
    assert!(!h.fetcher.fetch(include("/set")).is_network_error());
    assert_eq!(jar.lock().unwrap().len(), 1);
    assert!(
        h.fetcher.fetch(include("/star")).is_network_error(),
        "* with credentials"
    );
    assert!(
        h.fetcher.fetch(include("/no-acac")).is_network_error(),
        "missing ACAC"
    );
    h.net.clear_log();
    assert!(!h.fetcher.fetch(include("/get")).is_network_error());
    let _ = h.fetcher.fetch(page_request("https://b.test/get"));
    let _ = h
        .fetcher
        .fetch(page_request("https://b.test/get").with_credentials(CredentialsMode::Omit));
    let requests = h.net.requests();
    assert_eq!(
        requests[0].headers.get_str("cookie").as_deref(),
        Some("c=1")
    );
    assert!(
        !requests[1].headers.contains("cookie"),
        "same-origin credentials, cross-origin URL"
    );
    assert!(!requests[2].headers.contains("cookie"), "omit");
}

#[test]
fn mode_same_origin_and_no_cors() {
    let h = common::harness();
    h.net.serve(
        B,
        "/x",
        200,
        &[("Content-Type", "text/javascript"), ("X-Secret", "1")],
        b"var x;",
    );
    let same = page_request("https://b.test/x").with_mode(Mode::SameOrigin);
    assert_eq!(
        h.fetcher.fetch(same).error.map(|e| e.kind),
        Some(NetworkErrorKind::Mode)
    );
    let no_cors = h
        .fetcher
        .fetch(page_request("https://b.test/x").with_mode(Mode::NoCors));
    assert_eq!(no_cors.response_type, ResponseType::Opaque);
    assert_eq!(no_cors.status, 0);
    assert!(no_cors.header_list.is_empty());
    assert!(no_cors.url_list.is_empty());
    assert!(no_cors.body.is_none());
    // The internal response keeps everything for the engine.
    assert_eq!(no_cors.internal_response().status, 200);
}

#[test]
fn cors_requires_http_schemes() {
    let h = common::harness();
    // From an insecure page, so mixed content blocking does not answer first.
    let request = Request::from_script(
        common::url("ftp://b.test/x"),
        common::client("http://a.test/"),
    );
    assert_eq!(
        h.fetcher.fetch(request).error.map(|e| e.kind),
        Some(NetworkErrorKind::Scheme)
    );
}
