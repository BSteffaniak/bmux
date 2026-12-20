//! Expectations from WPT `content-security-policy/` (connect-src, default-src,
//! img-src, script-src nonce / hash / strict-dynamic, style-src, font-src, media-src,
//! frame-src / child-src, worker-src, base-uri, form-action,
//! upgrade-insecure-requests, reporting, report-only, path matching after
//! redirects, multiple policies).

mod common;

use bmux_web_fetch::csp::{CspList, Disposition, InlineType};
use bmux_web_fetch::request::ParserMetadata;
use bmux_web_fetch::transport::HttpResponse;
use bmux_web_fetch::{
    CredentialsMode, Destination, FetchClient, HeaderList, Mode, NetworkErrorKind, Request,
};

fn client_with(policy: &str) -> FetchClient {
    let mut client = common::client("https://a.test/page.html");
    let headers: HeaderList = [("Content-Security-Policy", policy)].into_iter().collect();
    client.policy_container.csp_list = CspList::from_headers(&headers);
    client
}

fn harness() -> common::Harness {
    let h = common::harness();
    let ok = |_: &bmux_web_fetch::HttpRequest| {
        let headers: HeaderList = [
            ("Access-Control-Allow-Origin", "*"),
            ("Content-Type", "text/javascript"),
        ]
        .into_iter()
        .collect();
        HttpResponse::new(200, headers, b"x".to_vec())
    };
    for origin in [
        "https://a.test",
        "https://b.test",
        "https://cdn.b.test",
        "https://c.test",
    ] {
        h.net.route(origin, "/*", ok);
    }
    h
}

fn fetch_as(
    h: &common::Harness,
    client: &FetchClient,
    url: &str,
    destination: Destination,
) -> Option<NetworkErrorKind> {
    let mut request = Request::new(common::url(url))
        .with_destination(destination)
        .with_client(client.clone());
    if destination == Destination::Empty {
        request.mode = Mode::Cors;
        request.unsafe_request = true;
    } else {
        request.mode = Mode::NoCors;
        request.credentials_mode = CredentialsMode::Include;
    }
    h.fetcher.fetch(request).error.map(|e| e.kind)
}

const CSP: Option<NetworkErrorKind> = Some(NetworkErrorKind::Csp);

#[test]
fn connect_src() {
    let h = harness();
    let client = client_with("connect-src 'self' https://b.test");
    assert_eq!(
        fetch_as(&h, &client, "https://a.test/x", Destination::Empty),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/x", Destination::Empty),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://c.test/x", Destination::Empty),
        CSP
    );
    let violations = h.host.violations();
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].effective_directive, "connect-src");
    assert_eq!(violations[0].directive, "connect-src");
    assert_eq!(violations[0].blocked_url, "https://c.test/x");
    assert_eq!(violations[0].disposition, Disposition::Enforce);
    assert!(
        h.net
            .requests()
            .iter()
            .all(|r| r.url.host_str() != "c.test"),
        "blocked before the network"
    );
}

#[test]
fn default_src_fallback_and_overrides() {
    let h = harness();
    let client = client_with("default-src 'none'; img-src https://b.test");
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/i.png", Destination::Image),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/f.woff", Destination::Font),
        CSP
    );
    assert_eq!(
        fetch_as(&h, &client, "https://a.test/s.css", Destination::Style),
        CSP
    );
    assert_eq!(
        fetch_as(&h, &client, "https://a.test/x", Destination::Empty),
        CSP
    );
    let none = client_with("img-src 'none'");
    assert_eq!(
        fetch_as(&h, &none, "https://a.test/i.png", Destination::Image),
        CSP
    );
    assert_eq!(
        fetch_as(&h, &none, "https://a.test/s.js", Destination::Script),
        None,
        "img-src does not govern scripts"
    );
}

#[test]
fn fetch_directives_by_destination() {
    let h = harness();
    for (directive, destination) in [
        ("img-src", Destination::Image),
        ("font-src", Destination::Font),
        ("media-src", Destination::Video),
        ("media-src", Destination::Audio),
        ("media-src", Destination::Track),
        ("style-src", Destination::Style),
        ("script-src", Destination::Script),
        ("connect-src", Destination::Empty),
        ("frame-src", Destination::IFrame),
        ("object-src", Destination::Object),
        ("manifest-src", Destination::Manifest),
        ("worker-src", Destination::Worker),
    ] {
        let client = client_with(&format!("{directive} https://b.test"));
        assert_eq!(
            fetch_as(&h, &client, "https://b.test/r", destination),
            None,
            "{directive} allows"
        );
        assert_eq!(
            fetch_as(&h, &client, "https://c.test/r", destination),
            CSP,
            "{directive} blocks"
        );
    }
}

#[test]
fn frame_src_falls_back_to_child_src_and_worker_src_to_script_src() {
    let h = harness();
    let client = client_with("child-src https://b.test; script-src https://c.test");
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/f", Destination::IFrame),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://c.test/f", Destination::IFrame),
        CSP
    );
    // worker-src -> child-src -> script-src: child-src governs.
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/w.js", Destination::Worker),
        None
    );
    let client = client_with("script-src https://c.test");
    assert_eq!(
        fetch_as(&h, &client, "https://c.test/w.js", Destination::Worker),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/w.js", Destination::Worker),
        CSP
    );
}

#[test]
fn script_src_nonce_and_strict_dynamic() {
    let h = harness();
    let client = client_with("script-src 'nonce-abc123' 'strict-dynamic' https://b.test");
    let script = |nonce: &str, parser: ParserMetadata, url: &str| {
        let mut request = Request::new(common::url(url))
            .with_destination(Destination::Script)
            .with_mode(Mode::NoCors)
            .with_client(client.clone());
        request.cryptographic_nonce = nonce.to_string();
        request.parser_metadata = parser;
        h.fetcher.fetch(request).error.map(|e| e.kind)
    };
    assert_eq!(
        script(
            "abc123",
            ParserMetadata::ParserInserted,
            "https://c.test/s.js"
        ),
        None,
        "nonce matches"
    );
    assert_eq!(
        script(
            "wrong",
            ParserMetadata::ParserInserted,
            "https://c.test/s.js"
        ),
        CSP
    );
    // 'strict-dynamic': host sources are ignored for parser-inserted scripts...
    assert_eq!(
        script("", ParserMetadata::ParserInserted, "https://b.test/s.js"),
        CSP
    );
    // ...and script-inserted scripts are trusted.
    assert_eq!(
        script("", ParserMetadata::NotParserInserted, "https://c.test/s.js"),
        None
    );
}

#[test]
fn script_src_hash_matches_integrity_metadata() {
    let h = harness();
    let client = client_with("script-src 'sha256-LJW6wIsVO+umUk6GnBm2TrZXE5xmH14XiCYpaB0NtS8='");
    let mut request = Request::new(common::url("https://b.test/s.js"))
        .with_destination(Destination::Script)
        .with_mode(Mode::Cors)
        .with_client(client.clone());
    request.integrity = "sha256-LJW6wIsVO+umUk6GnBm2TrZXE5xmH14XiCYpaB0NtS8=".to_string();
    // The CSP pre-request check passes on the hash; the body ("x") then fails SRI.
    assert_eq!(
        h.fetcher.fetch(request).error.map(|e| e.kind),
        Some(NetworkErrorKind::Integrity)
    );
    let plain = Request::new(common::url("https://b.test/s.js"))
        .with_destination(Destination::Script)
        .with_mode(Mode::NoCors)
        .with_client(client);
    assert_eq!(h.fetcher.fetch(plain).error.map(|e| e.kind), CSP);
}

#[test]
fn source_expressions() {
    let h = harness();
    let client = client_with("img-src *.b.test https://c.test:443/images/ data:");
    for (url, allowed) in [
        ("https://cdn.b.test/i.png", true),
        ("https://b.test/i.png", false),
        ("https://c.test/images/i.png", true),
        ("https://c.test/other/i.png", false),
        ("data:image/png,xyz", true),
    ] {
        let result = fetch_as(&h, &client, url, Destination::Image);
        assert_eq!(result != CSP, allowed, "{url}: {result:?}");
    }
    let star = client_with("img-src *");
    assert_eq!(
        fetch_as(&h, &star, "https://c.test/i.png", Destination::Image),
        None
    );
    assert_eq!(
        fetch_as(&h, &star, "data:image/png,x", Destination::Image),
        CSP,
        "* does not cover data:"
    );
    let insecure_source = client_with("img-src http://b.test");
    assert_eq!(
        fetch_as(
            &h,
            &insecure_source,
            "https://b.test/i.png",
            Destination::Image
        ),
        None,
        "http: matches https:"
    );
}

#[test]
fn paths_are_ignored_after_redirects() {
    let h = common::harness();
    h.net.route("https://b.test", "/allowed", |_| {
        let headers: HeaderList = [
            ("Location", "https://b.test/elsewhere"),
            ("Access-Control-Allow-Origin", "*"),
        ]
        .into_iter()
        .collect();
        HttpResponse::new(302, headers, Vec::new())
    });
    h.net.serve(
        "https://b.test",
        "/elsewhere",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"ok",
    );
    let client = client_with("connect-src https://b.test/allowed");
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/allowed", Destination::Empty),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/elsewhere", Destination::Empty),
        CSP
    );
}

#[test]
fn redirects_to_blocked_origins_are_blocked() {
    let h = harness();
    h.net.route("https://b.test", "/hop", |_| {
        let headers: HeaderList = [
            ("Location", "https://c.test/x"),
            ("Access-Control-Allow-Origin", "*"),
        ]
        .into_iter()
        .collect();
        HttpResponse::new(302, headers, Vec::new())
    });
    let client = client_with("connect-src https://b.test");
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/hop", Destination::Empty),
        CSP
    );
}

#[test]
fn report_only_reports_without_blocking() {
    let h = harness();
    let mut client = common::client("https://a.test/");
    let headers: HeaderList = [(
        "Content-Security-Policy-Report-Only",
        "img-src 'none'; report-uri /csp",
    )]
    .into_iter()
    .collect();
    client.policy_container.csp_list = CspList::from_headers(&headers);
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/i.png", Destination::Image),
        None
    );
    let violations = h.host.violations();
    assert!(!violations.is_empty());
    assert_eq!(violations[0].disposition, Disposition::Report);
    assert_eq!(violations[0].report_endpoints, vec!["/csp".to_string()]);
}

#[test]
fn multiple_policies_must_all_allow() {
    let h = harness();
    let mut client = common::client("https://a.test/");
    let headers: HeaderList = [
        (
            "Content-Security-Policy",
            "img-src https://b.test https://c.test",
        ),
        ("Content-Security-Policy", "img-src https://b.test"),
    ]
    .into_iter()
    .collect();
    client.policy_container.csp_list = CspList::from_headers(&headers);
    assert_eq!(
        fetch_as(&h, &client, "https://b.test/i", Destination::Image),
        None
    );
    assert_eq!(
        fetch_as(&h, &client, "https://c.test/i", Destination::Image),
        CSP
    );
    // Comma-separated policies in one header are separate policies too.
    let headers: HeaderList = [("Content-Security-Policy", "img-src *, img-src 'self'")]
        .into_iter()
        .collect();
    assert_eq!(CspList::from_headers(&headers).policies.len(), 2);
}

#[test]
fn upgrade_insecure_requests() {
    let h = harness();
    let mut client = client_with("upgrade-insecure-requests");
    client.origin = common::url("http://a.test/").origin();
    client.creation_url = common::url("http://a.test/page.html");
    assert_eq!(
        fetch_as(&h, &client, "http://b.test/s.js", Destination::Script),
        None
    );
    assert_eq!(
        h.net.requests().last().unwrap().url.as_str(),
        "https://b.test/s.js"
    );
    // Navigations are upgraded only for the page's own host.
    let nav = Request::navigation(common::url("http://a.test/next"), Some(client.clone()));
    let _ = h.fetcher.fetch(nav);
    assert_eq!(
        h.net.requests().last().unwrap().url.as_str(),
        "https://a.test/next"
    );
}

#[test]
fn inline_script_and_style() {
    let mut csp = CspList::new();
    csp.add_meta("script-src 'self' 'nonce-n0nce' 'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='; style-src 'unsafe-inline'");
    assert!(
        !csp.check_inline(InlineType::Script, "n0nce", "anything")
            .blocked
    );
    assert!(
        !csp.check_inline(InlineType::Script, "", "alert('Hello, world.');")
            .blocked
    );
    assert!(csp.check_inline(InlineType::Script, "", "alert(1)").blocked);
    // Hashes do not apply to event handlers without 'unsafe-hashes'.
    assert!(
        csp.check_inline(InlineType::ScriptAttribute, "", "alert('Hello, world.');")
            .blocked
    );
    assert!(!csp.check_inline(InlineType::Style, "", "p{}").blocked);
    assert!(
        !csp.check_inline(InlineType::StyleAttribute, "", "color: red")
            .blocked
    );
    let mut hashes = CspList::new();
    hashes.add_meta(
        "script-src 'unsafe-hashes' 'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='",
    );
    assert!(
        !hashes
            .check_inline(InlineType::ScriptAttribute, "", "alert('Hello, world.');")
            .blocked
    );
    let mut sample = CspList::new();
    sample.add_meta("script-src 'none' 'report-sample'");
    let decision = sample.check_inline(
        InlineType::Script,
        "",
        "doSomethingVeryLongThatGetsTruncatedAtFortyCharacters()",
    );
    assert_eq!(decision.violations[0].sample.chars().count(), 40);
}

#[test]
fn eval_requires_unsafe_eval() {
    let mut strict = CspList::new();
    strict.add_meta("script-src 'self'");
    assert!(strict.check_eval().blocked);
    let mut lax = CspList::new();
    lax.add_meta("script-src 'self' 'unsafe-eval'");
    assert!(!lax.check_eval().blocked);
    let mut fallback = CspList::new();
    fallback.add_meta("default-src 'self'");
    assert!(fallback.check_eval().blocked);
}

#[test]
fn base_uri_and_form_action() {
    let headers: HeaderList = [(
        "Content-Security-Policy",
        "base-uri 'self'; form-action https://b.test",
    )]
    .into_iter()
    .collect();
    let csp = CspList::from_headers(&headers);
    let origin = common::url("https://a.test/").origin();
    assert!(
        !csp.check_base_uri(&common::url("https://a.test/base/"), &origin)
            .blocked
    );
    assert!(
        csp.check_base_uri(&common::url("https://c.test/"), &origin)
            .blocked
    );
    assert!(
        !csp.check_form_action(&common::url("https://b.test/submit"), &origin)
            .blocked
    );
    assert!(
        csp.check_form_action(&common::url("https://a.test/submit"), &origin)
            .blocked
    );
    // base-uri and form-action do not fall back to default-src.
    let headers: HeaderList = [("Content-Security-Policy", "default-src 'none'")]
        .into_iter()
        .collect();
    let csp = CspList::from_headers(&headers);
    assert!(
        !csp.check_base_uri(&common::url("https://c.test/"), &origin)
            .blocked
    );
    assert!(
        !csp.check_form_action(&common::url("https://c.test/"), &origin)
            .blocked
    );
}

#[test]
fn meta_policies_ignore_header_only_directives() {
    let mut csp = CspList::new();
    csp.add_meta("frame-ancestors 'none'; report-uri /r; sandbox; img-src 'none'");
    let names: Vec<&str> = csp.policies[0]
        .directives
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(names, vec!["img-src"]);
}
