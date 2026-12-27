//! The resource-policy hook, limits, the async front end and the page adapter.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use bmux_html_models::{NetworkPolicy, PagePolicy};
use bmux_web_fetch::body::ChunkStream;
use bmux_web_fetch::page::{PageFetcher, ScriptRequest};
use bmux_web_fetch::policy::PolicyDecision;
use bmux_web_fetch::transport::{HttpResponse, Transport};
use bmux_web_fetch::{
    Body, Destination, FetchConfig, FetchLimits, Fetcher, HeaderList, HttpRequest, NetworkError,
    NetworkErrorKind, Request, ResourceBlocking, ResourcePolicy, Response,
};

fn page(url: &str) -> Request {
    Request::from_script(common::url(url), common::client("https://a.test/page.html"))
}

#[test]
fn network_policy_from_bmux_html() {
    let deny = common::harness_with(FetchConfig {
        policy: ResourcePolicy::from_page_policy(&PagePolicy::default()),
        ..FetchConfig::default()
    });
    deny.net.serve("https://a.test", "/x", 200, &[], b"");
    assert_eq!(
        deny.fetcher
            .fetch(page("https://a.test/x"))
            .error
            .map(|e| e.kind),
        Some(NetworkErrorKind::Policy)
    );
    // data: URLs are not network requests.
    assert!(!deny.fetcher.fetch(page("data:,hi")).is_network_error());
    let allow = PagePolicy {
        network: NetworkPolicy::Allow {
            hosts: BTreeSet::from(["A.TEST".to_string()]),
        },
        ..PagePolicy::default()
    };
    let h = common::harness_with(FetchConfig {
        policy: ResourcePolicy::from_page_policy(&allow),
        ..FetchConfig::default()
    });
    h.net.serve("https://a.test", "/x", 200, &[], b"");
    h.net.serve(
        "https://b.test",
        "/x",
        200,
        &[("Access-Control-Allow-Origin", "*")],
        b"",
    );
    assert!(!h.fetcher.fetch(page("https://a.test/x")).is_network_error());
    assert!(h.fetcher.fetch(page("https://b.test/x")).is_network_error());
    assert!(
        h.net
            .requests()
            .iter()
            .all(|r| r.url.hostname() == "a.test")
    );
}

#[test]
fn redirects_are_checked_against_the_policy() {
    let h = common::harness_with(FetchConfig {
        policy: ResourcePolicy {
            network: bmux_web_fetch::NetworkAccess::Hosts(BTreeSet::from(["a.test".to_string()])),
            ..ResourcePolicy::default()
        },
        ..FetchConfig::default()
    });
    h.net.route("https://a.test", "/hop", |_| {
        HttpResponse::new(
            302,
            [("Location", "https://b.test/x")].into_iter().collect(),
            Vec::new(),
        )
    });
    let response = h.fetcher.fetch(page("https://a.test/hop"));
    assert_eq!(
        response.error.map(|e| e.kind),
        Some(NetworkErrorKind::Policy)
    );
}

#[test]
fn resource_blocking_and_filters() {
    let h = common::harness_with(FetchConfig {
        policy: ResourcePolicy {
            blocking: ResourceBlocking {
                images: true,
                media: true,
                fonts: true,
                third_party: true,
                ..ResourceBlocking::default()
            },
            filter: Some(Arc::new(|request: &Request| {
                if request.current_url().path().contains("ads") {
                    PolicyDecision::Block("ad".to_string())
                } else {
                    PolicyDecision::Allow
                }
            })),
            ..ResourcePolicy::default()
        },
        ..FetchConfig::default()
    });
    h.net.serve(
        "https://a.test",
        "/*",
        200,
        &[("Content-Type", "text/javascript")],
        b"x",
    );
    let element = |url: &str, d| {
        Request::new(common::url(url))
            .with_destination(d)
            .with_client(common::client("https://a.test/"))
    };
    let blocked = |r| h.fetcher.fetch(r).error.map(|e| e.kind) == Some(NetworkErrorKind::Policy);
    assert!(blocked(element("https://a.test/i.png", Destination::Image)));
    assert!(blocked(element("https://a.test/v.mp4", Destination::Video)));
    assert!(blocked(element(
        "https://a.test/f.woff2",
        Destination::Font
    )));
    assert!(blocked(element(
        "https://tracker.test/s.js",
        Destination::Script
    )));
    assert!(blocked(element(
        "https://a.test/ads/s.js",
        Destination::Script
    )));
    assert!(!blocked(element(
        "https://a.test/s.js",
        Destination::Script
    )));
}

#[test]
fn body_limits() {
    let h = common::harness_with(FetchConfig {
        policy: ResourcePolicy {
            limits: FetchLimits {
                max_body_bytes: Some(4),
                ..FetchLimits::default()
            },
            ..ResourcePolicy::default()
        },
        ..FetchConfig::default()
    });
    h.net.serve("https://a.test", "/small", 200, &[], b"1234");
    h.net.serve("https://a.test", "/big", 200, &[], b"12345");
    h.net.route("https://a.test", "/stream", |_| HttpResponse {
        status: 200,
        status_message: Vec::new(),
        headers: HeaderList::new(),
        body: Body::Stream(Box::new(ChunkStream::new([
            b"123".to_vec(),
            b"45".to_vec(),
        ]))),
        address: None,
    });
    assert!(h.fetcher.fetch_bytes(page("https://a.test/small")).is_ok());
    assert_eq!(
        h.fetcher
            .fetch(page("https://a.test/big"))
            .error
            .map(|e| e.kind),
        Some(NetworkErrorKind::Limit)
    );
    assert_eq!(
        h.fetcher
            .fetch_bytes(page("https://a.test/stream"))
            .err()
            .map(|e| e.kind),
        Some(NetworkErrorKind::Limit)
    );
}

#[test]
fn timeouts_reach_the_transport() {
    let h = common::harness_with(FetchConfig {
        policy: ResourcePolicy {
            limits: FetchLimits {
                timeout: Some(Duration::from_secs(7)),
                ..FetchLimits::default()
            },
            ..ResourcePolicy::default()
        },
        ..FetchConfig::default()
    });
    h.net.serve("https://a.test", "/x", 200, &[], b"");
    let _ = h.fetcher.fetch(page("https://a.test/x"));
    assert_eq!(h.net.requests()[0].timeout, Some(Duration::from_secs(7)));
}

/// An async transport whose responses stay pending until released, to observe the
/// concurrency limit.
#[derive(Clone, Default)]
struct Gate {
    open: Arc<std::sync::atomic::AtomicBool>,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
}

impl Transport for Gate {
    fn send(
        &self,
        _request: HttpRequest,
    ) -> impl std::future::Future<Output = Result<HttpResponse, NetworkError>> + Send {
        use std::sync::atomic::Ordering;
        let gate = self.clone();
        let now = gate.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        gate.peak.fetch_max(now, Ordering::SeqCst);
        std::future::poll_fn(move |cx| {
            if gate.open.load(Ordering::SeqCst) {
                gate.in_flight.fetch_sub(1, Ordering::SeqCst);
                std::task::Poll::Ready(Ok(HttpResponse::new(200, HeaderList::new(), b"x".to_vec())))
            } else {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        })
    }
}

#[test]
fn concurrency_limit() {
    use std::sync::atomic::Ordering;
    let gate = Gate::default();
    let fetcher = Fetcher::new(
        gate.clone(),
        Arc::new(common::TestHost::default()),
        FetchConfig {
            policy: ResourcePolicy {
                limits: FetchLimits {
                    max_concurrent: 2,
                    ..FetchLimits::default()
                },
                ..ResourcePolicy::default()
            },
            ..FetchConfig::default()
        },
    );
    let handles: Vec<_> = (0..5)
        .map(|i| {
            let fetcher = fetcher.clone();
            std::thread::spawn(move || {
                bmux_web_fetch::block_on(fetcher.fetch(page(&format!("https://a.test/{i}")))).status
            })
        })
        .collect();
    while gate.in_flight.load(Ordering::SeqCst) < 2 {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(gate.peak.load(Ordering::SeqCst), 2);
    gate.open.store(true, Ordering::SeqCst);
    for handle in handles {
        assert_eq!(handle.join().unwrap(), 200);
    }
    assert_eq!(gate.peak.load(Ordering::SeqCst), 2);
}

#[test]
fn async_front_end_streams_bodies() {
    let h = common::harness();
    h.net.route("https://a.test", "/s", |_| HttpResponse {
        status: 200,
        status_message: b"OK".to_vec(),
        headers: [("Content-Type", "text/plain")].into_iter().collect(),
        body: Body::Stream(Box::new(ChunkStream::new([
            b"he".to_vec(),
            b"llo".to_vec(),
        ]))),
        address: None,
    });
    let fetcher = h.fetcher.as_async().clone();
    let mut response: Response = bmux_web_fetch::block_on(fetcher.fetch(page("https://a.test/s")));
    assert!(
        matches!(response.body, Some(Body::Stream(_))),
        "same-origin bodies stay streams"
    );
    assert_eq!(
        bmux_web_fetch::blocking::read_body(&mut response).unwrap(),
        b"hello"
    );
}

struct AssetHost;

impl bmux_web_fetch::FetchHost for AssetHost {
    fn now(&self) -> std::time::SystemTime {
        std::time::SystemTime::UNIX_EPOCH
    }

    fn custom_scheme(&self, request: &Request) -> Option<Response> {
        let url = request.current_url();
        if url.scheme() != "bmux-page" {
            return None;
        }
        let mut response = Response::new(200);
        response.body = Some(Body::Bytes(format!("asset {}", url.path()).into_bytes()));
        Some(response)
    }
}

#[test]
fn page_fetcher_assets_and_scripts() {
    let net = bmux_web_fetch::loopback::LoopbackNetwork::new();
    net.serve(
        "https://a.test",
        "/logo",
        200,
        &[("Content-Type", "text/plain")],
        b"GIF89a\x01\x00",
    );
    net.serve(
        "https://b.test",
        "/api",
        200,
        &[
            ("Access-Control-Allow-Origin", "*"),
            ("Content-Type", "application/json"),
            ("X-Hidden", "1"),
        ],
        b"{\"ok\":true}",
    );
    let page_fetcher = PageFetcher::new(
        net.clone(),
        Arc::new(AssetHost),
        FetchConfig::default(),
        common::client("https://a.test/dir/index.html"),
    );
    // Images are sniffed: a GIF served as text/plain is image/gif in an image context.
    let asset = page_fetcher
        .fetch_asset("../logo", Destination::Image)
        .unwrap();
    assert_eq!(asset.url, "https://a.test/logo");
    assert_eq!(asset.mime_type.unwrap().essence(), "image/gif");
    // fetch() from script: CORS filtered headers.
    let response = page_fetcher
        .fetch_script(&ScriptRequest::get("https://b.test/api"))
        .unwrap();
    assert_eq!(response.response_type, "cors");
    assert_eq!(response.body, b"{\"ok\":true}");
    assert!(
        response
            .headers
            .iter()
            .any(|(n, v)| n == "content-type" && v == "application/json")
    );
    assert!(!response.headers.iter().any(|(n, _)| n == "x-hidden"));
    // Forbidden request headers from script are dropped.
    let mut request = ScriptRequest::get("https://b.test/api");
    request
        .headers
        .push(("Cookie".to_string(), "x=y".to_string()));
    let _ = page_fetcher.fetch_script(&request).unwrap();
    assert!(!net.requests().last().unwrap().headers.contains("cookie"));
    // GET with a body is a TypeError.
    let mut bad = ScriptRequest::get("https://b.test/api");
    bad.body = Some(b"x".to_vec());
    assert!(page_fetcher.fetch_script(&bad).is_err());
    // A host scheme (bmux_html's asset base) goes through the custom scheme hook.
    let local = PageFetcher::new(
        net,
        Arc::new(AssetHost),
        FetchConfig::default(),
        common::client("bmux-page://page/"),
    );
    let asset = local.fetch_asset("img/a.png", Destination::Image).unwrap();
    assert_eq!(asset.bytes, b"asset /img/a.png");
}
