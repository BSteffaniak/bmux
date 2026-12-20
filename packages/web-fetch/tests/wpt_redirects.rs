//! Expectations from WPT `fetch/api/redirect/` (redirect-count, redirect-method,
//! redirect-mode, redirect-location, redirect-schemes, redirect-to-dataurl,
//! redirect-origin, redirect-referrer, redirect-keepalive is out of scope).

mod common;

use bmux_web_fetch::transport::HttpResponse;
use bmux_web_fetch::{HeaderList, Mode, NetworkErrorKind, RedirectMode, Request, ResponseType};

const A: &str = "https://a.test";
const B: &str = "https://b.test";
const C: &str = "https://c.test";

fn redirect(status: u16, location: &str) -> HttpResponse {
    let headers: HeaderList = [("Location", location), ("Access-Control-Allow-Origin", "*")]
        .into_iter()
        .collect();
    HttpResponse::new(status, headers, Vec::new())
}

fn ok(body: &str) -> HttpResponse {
    let headers: HeaderList = [
        ("Content-Type", "text/plain"),
        ("Access-Control-Allow-Origin", "*"),
    ]
    .into_iter()
    .collect();
    HttpResponse::new(200, headers, body.as_bytes().to_vec())
}

fn chain(h: &common::Harness) {
    h.net.route(A, "/count/*", |req| {
        let n: u32 = req.url.path().rsplit('/').next().unwrap().parse().unwrap();
        if n == 0 {
            ok("done")
        } else {
            redirect(302, &format!("/count/{}", n - 1))
        }
    });
}

fn script_get(url: &str) -> Request {
    Request::from_script(common::url(url), common::client("https://a.test/page.html"))
}

#[test]
fn redirect_count_twenty_is_followed() {
    let h = common::harness();
    chain(&h);
    let (response, body) = h
        .fetcher
        .fetch_bytes(script_get("https://a.test/count/20"))
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(body, b"done");
    assert_eq!(response.url_list.len(), 21);
}

#[test]
fn redirect_count_twenty_one_is_a_network_error() {
    let h = common::harness();
    chain(&h);
    let response = h.fetcher.fetch(script_get("https://a.test/count/21"));
    assert_eq!(response.error.unwrap().kind, NetworkErrorKind::Redirect);
}

fn method_case(status: u16, method: &str) -> (String, bool, bool) {
    let h = common::harness();
    h.net.route(A, "/start", move |_| redirect(status, "/end"));
    h.net.route(A, "/end", |_| ok("end"));
    let mut request = script_get("https://a.test/start").with_method(method);
    if method == "POST" {
        request = request
            .with_body(b"payload".to_vec())
            .with_header("Content-Type", "text/plain");
    }
    let response = h.fetcher.fetch(request);
    assert!(!response.is_network_error(), "{status} {method}");
    let last = h.net.requests().pop().unwrap();
    (
        last.method,
        last.body.is_some(),
        last.headers.contains("content-type"),
    )
}

#[test]
fn redirect_method_rewrites() {
    // (status, method) -> (method after redirect, body kept)
    for (status, method, expected, body) in [
        (301, "GET", "GET", false),
        (301, "POST", "GET", false),
        (301, "HEAD", "HEAD", false),
        (302, "GET", "GET", false),
        (302, "POST", "GET", false),
        (302, "HEAD", "HEAD", false),
        (303, "GET", "GET", false),
        (303, "POST", "GET", false),
        (303, "HEAD", "HEAD", false),
        (307, "GET", "GET", false),
        (307, "POST", "POST", true),
        (307, "HEAD", "HEAD", false),
        (308, "GET", "GET", false),
        (308, "POST", "POST", true),
        (308, "HEAD", "HEAD", false),
    ] {
        let (method_after, body_after, content_type_after) = method_case(status, method);
        assert_eq!(method_after, expected, "{status} {method}");
        assert_eq!(body_after, body, "{status} {method} body");
        if method == "POST" {
            assert_eq!(
                content_type_after, body,
                "{status} {method} request-body headers"
            );
        }
    }
}

#[test]
fn redirect_mode_follow_error_manual() {
    for target in ["/end", "https://b.test/end"] {
        let h = common::harness();
        h.net.route(A, "/start", move |_| redirect(301, target));
        h.net.route(A, "/end", |_| ok("end"));
        h.net.route(B, "/end", |_| ok("end"));

        let follow = h.fetcher.fetch(script_get("https://a.test/start"));
        assert_eq!(follow.status, 200);
        assert!(follow.url_list.len() == 2, "redirected");

        let mut error = script_get("https://a.test/start");
        error.redirect_mode = RedirectMode::Error;
        assert!(h.fetcher.fetch(error).is_network_error());

        let mut manual = script_get("https://a.test/start");
        manual.redirect_mode = RedirectMode::Manual;
        let manual = h.fetcher.fetch(manual);
        assert_eq!(manual.response_type, ResponseType::OpaqueRedirect);
        assert_eq!(manual.status, 0);
        assert!(manual.header_list.is_empty());
        assert!(manual.body.is_none());
    }
}

#[test]
fn no_cors_with_manual_redirects_is_a_network_error() {
    let h = common::harness();
    let mut request = script_get("https://b.test/x").with_mode(Mode::NoCors);
    request.redirect_mode = RedirectMode::Manual;
    assert_eq!(
        h.fetcher.fetch(request).error.unwrap().kind,
        NetworkErrorKind::Mode
    );
}

#[test]
fn redirect_location_cases() {
    let h = common::harness();
    h.net.route(A, "/no-location", |_| {
        HttpResponse::new(
            302,
            [("Access-Control-Allow-Origin", "*")].into_iter().collect(),
            Vec::new(),
        )
    });
    h.net.route(A, "/invalid", |_| redirect(302, "http://[bad"));
    h.net.route(A, "/relative", |_| redirect(302, "../end?x=1"));
    h.net.route(A, "/dir/end", |_| ok("dir end"));
    h.net.route(A, "/end", |_| ok("end"));
    // No Location: the redirect response itself.
    let response = h.fetcher.fetch(script_get("https://a.test/no-location"));
    assert_eq!(response.status, 302);
    // Unparsable Location: network error.
    assert!(
        h.fetcher
            .fetch(script_get("https://a.test/invalid"))
            .is_network_error()
    );
    // Relative Location resolves against the response URL.
    let response = h.fetcher.fetch(script_get("https://a.test/relative"));
    assert_eq!(response.url().unwrap().as_str(), "https://a.test/end?x=1");
}

#[test]
fn redirect_schemes_and_data_urls_are_network_errors() {
    for location in [
        "data:text/plain,hi",
        "about:blank",
        "ftp://a.test/x",
        "javascript:alert(1)",
        "blob:https://a.test/x",
    ] {
        let h = common::harness();
        let location = location.to_string();
        h.net.route(A, "/start", move |_| redirect(302, &location));
        let response = h.fetcher.fetch(script_get("https://a.test/start"));
        assert_eq!(
            response.error.map(|e| e.kind),
            Some(NetworkErrorKind::Redirect)
        );
    }
}

#[test]
fn redirect_keeps_the_request_fragment() {
    let h = common::harness();
    h.net.route(A, "/start", |_| redirect(302, "/end"));
    h.net.route(A, "/own", |_| redirect(302, "/end#theirs"));
    h.net.route(A, "/end", |_| ok("end"));
    let response = h.fetcher.fetch(script_get("https://a.test/start#mine"));
    assert_eq!(response.url().unwrap().as_str(), "https://a.test/end#mine");
    let response = h.fetcher.fetch(script_get("https://a.test/own#mine"));
    assert_eq!(
        response.url().unwrap().as_str(),
        "https://a.test/end#theirs"
    );
}

#[test]
fn cross_origin_redirect_taints_the_origin() {
    // a.test -> b.test (redirects) -> c.test: Origin is "null" at c.test.
    let h = common::harness();
    h.net
        .route(B, "/hop", |_| redirect(307, "https://c.test/end"));
    h.net.route(C, "/end", |_| ok("end"));
    let request = script_get("https://b.test/hop")
        .with_method("POST")
        .with_body(b"x".to_vec());
    let response = h.fetcher.fetch(request);
    assert_eq!(response.response_type, ResponseType::Cors);
    let requests = h.net.requests();
    let origin = |i: usize| requests[i].headers.get_str("origin");
    assert_eq!(origin(0).as_deref(), Some("https://a.test"));
    assert_eq!(origin(1).as_deref(), Some("null"));
}

#[test]
fn redirect_back_to_the_same_origin_is_cors_tainted() {
    // a.test -> b.test -> a.test: the final response needs CORS headers.
    let h = common::harness();
    h.net
        .route(B, "/hop", |_| redirect(302, "https://a.test/plain"));
    h.net.serve(
        A,
        "/plain",
        200,
        &[("Content-Type", "text/plain")],
        b"no cors headers",
    );
    let response = h.fetcher.fetch(script_get("https://b.test/hop"));
    assert_eq!(response.error.map(|e| e.kind), Some(NetworkErrorKind::Cors));
}

#[test]
fn cross_origin_redirect_drops_authorization() {
    let h = common::harness();
    h.net
        .route(A, "/start", |_| redirect(302, "https://b.test/end"));
    h.net.route(B, "/end", |_| ok("end"));
    let mut request = script_get("https://a.test/start");
    request.mode = Mode::NoCors;
    request
        .header_list
        .append("Authorization", b"Bearer x".to_vec());
    let _ = h.fetcher.fetch(request);
    let requests = h.net.requests();
    assert!(requests[0].headers.contains("authorization"));
    assert!(!requests[1].headers.contains("authorization"));
}

#[test]
fn redirect_to_url_with_credentials_is_refused_for_cors() {
    let h = common::harness();
    h.net.route(A, "/start", |_| {
        redirect(302, "https://user:pass@b.test/end")
    });
    let response = h.fetcher.fetch(script_get("https://a.test/start"));
    assert_eq!(
        response.error.map(|e| e.kind),
        Some(NetworkErrorKind::Redirect)
    );
}

#[test]
fn redirect_referrer_policy_header_applies_to_the_next_hop() {
    let h = common::harness();
    h.net.route(A, "/start", |_| {
        let headers: HeaderList = [
            ("Location", "https://a.test/end"),
            ("Referrer-Policy", "no-referrer"),
        ]
        .into_iter()
        .collect();
        HttpResponse::new(302, headers, Vec::new())
    });
    h.net.route(A, "/end", |_| ok("end"));
    let _ = h.fetcher.fetch(script_get("https://a.test/start"));
    let requests = h.net.requests();
    assert_eq!(
        requests[0].headers.get_str("referer").as_deref(),
        Some("https://a.test/page.html")
    );
    assert!(!requests[1].headers.contains("referer"));
}

#[test]
fn navigation_manual_redirect_returns_the_redirect() {
    let h = common::harness();
    h.net.route(A, "/start", |_| redirect(301, "/end"));
    let response = h.fetcher.fetch(Request::navigation(
        common::url("https://a.test/start"),
        None,
    ));
    assert_eq!(response.response_type, ResponseType::Basic);
    assert_eq!(response.status, 301);
    assert_eq!(
        response.header_list.get_str("location").as_deref(),
        Some("/end")
    );
}
