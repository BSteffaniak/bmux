//! Scripts' responses that are read while they come: what holds before a script sees a head, the
//! limits, and the cache.

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use bmux_web_fetch::csp::CspList;
use bmux_web_fetch::loopback::LoopbackNetwork;
use bmux_web_fetch::page::{PageFetcher, ScriptRequest, ScriptResponse};
use bmux_web_fetch::scripted::ScriptedTransport;
use bmux_web_fetch::transport::Streaming;
use bmux_web_fetch::{
    Body, FetchClient, FetchConfig, FetchLimits, Fetcher, HeaderList, Mode, NetworkErrorKind,
    ResourcePolicy,
};

type Opened = ScriptResponse<Option<Body>>;

#[derive(Default)]
struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Something that goes on only when it is polled, as on the thread of a document.
struct Task<T> {
    future: Pin<Box<dyn Future<Output = T> + Send>>,
    flag: Arc<Flag>,
}

impl<T> Task<T> {
    fn new(future: impl Future<Output = T> + Send + 'static) -> Self {
        let task = Self {
            future: Box::pin(future),
            flag: Arc::default(),
        };
        task.flag.0.store(true, Ordering::Relaxed);
        task
    }

    /// Goes on, if something woke it.
    fn run(&mut self) -> Option<T> {
        while self.flag.0.swap(false, Ordering::Relaxed) {
            let waker = Waker::from(Arc::clone(&self.flag));
            let mut cx = Context::from_waker(&waker);
            if let Poll::Ready(done) = self.future.as_mut().poll(&mut cx) {
                return Some(done);
            }
        }
        None
    }
}

struct Page {
    net: ScriptedTransport,
    page: PageFetcher<LoopbackNetwork>,
    streaming: Fetcher<Streaming>,
}

impl Page {
    fn with(config: FetchConfig, max_bodies: usize, client: FetchClient) -> Self {
        let net = ScriptedTransport::new();
        let host = Arc::new(common::TestHost::default());
        let page = PageFetcher::new(LoopbackNetwork::new(), host, config, client);
        let streaming = page
            .fetcher()
            .as_async()
            .streaming(Streaming(Arc::new(net.clone())), max_bodies);
        Self {
            net,
            page,
            streaming,
        }
    }

    fn new() -> Self {
        let client = common::client("https://a.test/page.html");
        Self::with(FetchConfig::default(), 64, client)
    }

    fn open(&self, request: &ScriptRequest) -> Task<Result<Opened, NetworkErrorKind>> {
        let opened = self.page.open_script(&self.streaming, request);
        Task::new(async { opened.await.map_err(|error| error.kind) })
    }

    fn get(&self, url: &str) -> Task<Result<Opened, NetworkErrorKind>> {
        self.open(&ScriptRequest::get(url))
    }
}

fn next(body: &mut Option<Body>) -> Option<Result<Option<Vec<u8>>, NetworkErrorKind>> {
    let Some(Body::Stream(stream)) = body else {
        panic!("no stream: {body:?}");
    };
    let mut next = stream.next_chunk();
    let mut cx = Context::from_waker(Waker::noop());
    match next.as_mut().poll(&mut cx) {
        Poll::Ready(chunk) => Some(chunk.map_err(|error| error.kind)),
        Poll::Pending => None,
    }
}

fn all(body: Option<Body>) -> Task<Result<Vec<u8>, NetworkErrorKind>> {
    let body = body.expect("a body");
    Task::new(async { body.read_all(Some(1000)).await.map_err(|error| error.kind) })
}

#[test]
fn a_head_comes_before_its_body() {
    let page = Page::new();
    let mut task = page.get("/chat");
    assert!(task.run().is_none());
    assert_eq!(page.net.requests()[0].url.as_str(), "https://a.test/chat");
    page.net
        .head(0, 200, &[("X-Kind", "chat"), ("Set-Cookie", "a=b")]);
    let mut response = task.run().expect("a head").unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.response_type, "basic");
    // Filtered as any response.
    assert_eq!(response.headers, [("x-kind".into(), "chat".into())]);
    assert_eq!(next(&mut response.body), None);
    page.net.piece(0, b"one");
    page.net.piece(0, b"two");
    assert_eq!(next(&mut response.body), Some(Ok(Some(b"one".to_vec()))));
    assert_eq!(page.net.unread(0), 1);
    assert_eq!(next(&mut response.body), Some(Ok(Some(b"two".to_vec()))));
    assert_eq!(next(&mut response.body), None);
    page.net.end(0);
    assert_eq!(next(&mut response.body), Some(Ok(None)));
}

/// A body that is read as a whole can be looked at while it comes, within the same bound.
#[test]
fn the_pieces_of_a_whole_body_are_told_as_they_come() {
    let page = Page::with(
        FetchConfig {
            policy: ResourcePolicy {
                limits: FetchLimits {
                    max_body_bytes: Some(10),
                    ..FetchLimits::default()
                },
                ..ResourcePolicy::default()
            },
            ..FetchConfig::default()
        },
        64,
        common::client("https://a.test/page.html"),
    );
    for is_long in [false, true] {
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (fetcher, tell) = (page.streaming.clone(), Arc::clone(&told));
        let url = bmux_web_fetch::Url::parse("https://a.test/page.html").unwrap();
        let mut task = Task::new(async move {
            let request = bmux_web_fetch::Request::navigation(url, None);
            let told = |response: &bmux_web_fetch::Response, piece: &[u8]| {
                tell.lock().unwrap().push((response.status, piece.to_vec()));
            };
            let fetched = fetcher.fetch_pieces(request, told).await;
            fetched.map(|(_, body)| body).map_err(|error| error.kind)
        });
        assert!(task.run().is_none());
        let id = usize::from(is_long);
        page.net.head(id, 200, &[]);
        page.net.piece(id, b"one");
        assert!(task.run().is_none());
        assert_eq!(*told.lock().unwrap(), [(200, b"one".to_vec())]);
        if is_long {
            page.net.piece(id, b"far too long");
            assert_eq!(task.run(), Some(Err(NetworkErrorKind::Limit)));
        } else {
            page.net.piece(id, b"two");
            page.net.end(id);
            assert_eq!(task.run(), Some(Ok(b"onetwo".to_vec())));
        }
    }
}

#[test]
fn what_nobody_wants_is_closed() {
    let page = Page::new();
    let mut before = page.get("/a");
    before.run();
    assert!(page.net.is_open(0));
    drop(before);
    assert!(!page.net.is_open(0));

    let mut after = page.get("/b");
    after.run();
    page.net.head(1, 200, &[]);
    let response = after.run().unwrap().unwrap();
    assert!(page.net.is_open(1));
    drop(response);
    assert!(!page.net.is_open(1));

    // Bodies that scripts do not get.
    let head = ScriptRequest {
        method: "HEAD".to_string(),
        ..ScriptRequest::get("/c")
    };
    let mut task = page.open(&head);
    task.run();
    page.net.head(2, 200, &[]);
    assert!(task.run().unwrap().unwrap().body.is_none());
    assert!(!page.net.is_open(2));
}

#[test]
fn a_broken_connection_is_an_error_where_it_breaks() {
    let page = Page::new();
    let mut task = page.get("/a");
    task.run();
    page.net.fail(0, "refused");
    assert_eq!(
        task.run().unwrap().unwrap_err(),
        NetworkErrorKind::Transport
    );

    let mut task = page.get("/b");
    task.run();
    page.net.head(1, 200, &[]);
    let mut response = task.run().unwrap().unwrap();
    page.net.piece(1, b"half");
    page.net.fail(1, "reset");
    assert_eq!(next(&mut response.body), Some(Ok(Some(b"half".to_vec()))));
    let broken = Some(Err(NetworkErrorKind::Transport));
    assert_eq!(next(&mut response.body), broken);
}

#[test]
fn redirects_are_followed_before_a_script_sees_a_head() {
    let page = Page::new();
    let mut task = page.get("/a");
    task.run();
    page.net.head(0, 302, &[("Location", "/b")]);
    assert!(task.run().is_none());
    // The body of the redirect is of no use.
    assert!(!page.net.is_open(0));
    assert_eq!(page.net.requests()[1].url.as_str(), "https://a.test/b");
    page.net.head(1, 200, &[]);
    let response = task.run().unwrap().unwrap();
    assert!(response.redirected);
    assert_eq!(response.url, "https://a.test/b");
}

#[test]
fn a_response_without_permission_is_closed_before_a_script_sees_its_head() {
    let page = Page::new();
    let mut task = page.get("https://b.test/x");
    task.run();
    page.net.head(0, 200, &[("X-Secret", "1")]);
    assert_eq!(task.run().unwrap().unwrap_err(), NetworkErrorKind::Cors);
    assert!(!page.net.is_open(0));

    let mut task = page.get("https://b.test/x");
    task.run();
    let origin = ("Access-Control-Allow-Origin", "https://a.test");
    page.net.head(1, 200, &[origin, ("X-Secret", "1")]);
    let response = task.run().unwrap().unwrap();
    assert_eq!(response.response_type, "cors");
    assert_eq!(response.headers, []);
    assert!(response.body.is_some());

    // Also where a redirect leads to another server.
    let mut task = page.get("/to-b");
    task.run();
    page.net.head(2, 302, &[("Location", "https://b.test/x")]);
    assert!(task.run().is_none());
    page.net.head(3, 200, &[]);
    assert_eq!(task.run().unwrap().unwrap_err(), NetworkErrorKind::Cors);

    // The server is asked first where it has to be.
    let mut asked = ScriptRequest::get("https://b.test/x");
    asked.method = "PUT".to_string();
    let mut task = page.open(&asked);
    task.run();
    assert_eq!(page.net.requests()[4].method, "OPTIONS");
    page.net.head(4, 204, &[origin]);
    page.net.end(4);
    assert_eq!(task.run().unwrap().unwrap_err(), NetworkErrorKind::Cors);
    assert_eq!(page.net.requests().len(), 5);
}

#[test]
fn an_opaque_response_shows_nothing_and_is_closed() {
    let page = Page::new();
    let request = ScriptRequest {
        mode: Mode::NoCors,
        ..ScriptRequest::get("https://b.test/x")
    };
    let mut task = page.open(&request);
    task.run();
    page.net.head(0, 200, &[("X-Secret", "1")]);
    // Whether it may be given at all depends on what it is.
    assert!(task.run().is_none());
    page.net.piece(0, b"p { color: red }");
    page.net.end(0);
    let response = task.run().unwrap().unwrap();
    assert_eq!((response.response_type, response.status), ("opaque", 0));
    assert_eq!(response.headers, []);
    assert!(response.body.is_none());
    assert!(!page.net.is_open(0));
}

#[test]
fn a_content_security_policy_holds_for_requests_and_redirects() {
    let mut client = common::client("https://a.test/page.html");
    let mut headers = HeaderList::new();
    headers.append(
        "Content-Security-Policy",
        b"connect-src https://a.test".to_vec(),
    );
    client.policy_container.csp_list = CspList::from_headers(&headers);
    let page = Page::with(FetchConfig::default(), 64, client);
    let mut task = page.get("https://b.test/x");
    assert_eq!(task.run().unwrap().unwrap_err(), NetworkErrorKind::Csp);
    assert_eq!(page.net.requests().len(), 0);

    let mut task = page.get("/to-b");
    task.run();
    page.net.head(0, 302, &[("Location", "https://b.test/x")]);
    assert_eq!(task.run().unwrap().unwrap_err(), NetworkErrorKind::Csp);
    assert_eq!(page.net.requests().len(), 1);
}

#[test]
fn mixed_content_is_refused_also_after_a_redirect() {
    let page = Page::new();
    let mut task = page.get("http://b.test/x");
    let mixed = NetworkErrorKind::MixedContent;
    assert_eq!(task.run().unwrap().unwrap_err(), mixed);
    let mut task = page.get("/to-http");
    task.run();
    page.net.head(0, 302, &[("Location", "http://a.test/x")]);
    assert_eq!(task.run().unwrap().unwrap_err(), mixed);
    assert_eq!(page.net.requests().len(), 1);
}

#[test]
fn integrity_needs_the_whole_body_before_the_head() {
    let page = Page::new();
    // Of "hello".
    let request = ScriptRequest {
        integrity: "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=".to_string(),
        ..ScriptRequest::get("/x")
    };
    for (index, (rest, is_right)) in [("lo", true), ("p!", false)].into_iter().enumerate() {
        let mut task = page.open(&request);
        task.run();
        page.net.head(index, 200, &[]);
        page.net.piece(index, b"hel");
        assert!(task.run().is_none());
        page.net.piece(index, rest.as_bytes());
        page.net.end(index);
        let response = task.run().unwrap();
        if is_right {
            let body = response.unwrap().body.unwrap();
            assert_eq!(body.as_bytes(), Some(b"hello".as_slice()));
        } else {
            assert_eq!(response.unwrap_err(), NetworkErrorKind::Integrity);
        }
    }
}

fn limited(max_concurrent: usize, max_body_bytes: u64, cache_bytes: Option<usize>) -> FetchConfig {
    FetchConfig {
        policy: ResourcePolicy {
            limits: FetchLimits {
                max_concurrent,
                max_body_bytes: Some(max_body_bytes),
                ..FetchLimits::default()
            },
            ..ResourcePolicy::default()
        },
        cache_bytes,
        ..FetchConfig::default()
    }
}

#[test]
fn open_bodies_do_not_hold_up_requests_until_there_are_many() {
    let client = common::client("https://a.test/page.html");
    let page = Page::with(limited(1, 1000, None), 2, client);
    let mut first = page.get("/1");
    let mut second = page.get("/2");
    let mut third = page.get("/3");
    first.run();
    second.run();
    // One waits for its head at a time.
    assert_eq!(page.net.requests().len(), 1);
    page.net.head(0, 200, &[]);
    let one = first.run().unwrap().unwrap();
    second.run();
    assert_eq!(page.net.requests().len(), 2);
    page.net.head(1, 200, &[]);
    let _two = second.run().unwrap().unwrap();
    // Two bodies are open.
    third.run();
    assert_eq!(page.net.requests().len(), 2);
    drop(one);
    third.run();
    assert_eq!(page.net.requests().len(), 3);
}

#[test]
fn the_size_of_bodies_is_bounded_only_where_they_are_held() {
    let client = common::client("https://a.test/page.html");
    let page = Page::with(limited(4, 1000, None), 4, client);
    let mut task = page.get("/long");
    task.run();
    page.net.head(0, 200, &[]);
    let mut response = task.run().unwrap().unwrap();
    for _ in 0..10 {
        page.net.piece(0, &[7; 600]);
        assert_eq!(next(&mut response.body), Some(Ok(Some(vec![7; 600]))));
    }
    page.net.piece(0, &[7; 600]);
    let mut whole = all(response.body);
    assert!(whole.run().is_none());
    page.net.piece(0, &[7; 600]);
    assert_eq!(whole.run().unwrap(), Err(NetworkErrorKind::Limit));
    assert!(!page.net.is_open(0));
}

#[test]
fn the_cache_gets_what_was_read_to_its_end() {
    let client = common::client("https://a.test/page.html");
    let page = Page::with(limited(4, 1000, Some(10_000)), 4, client);
    let fresh = [("Cache-Control", "max-age=60")];
    // Left before its end, too long, broken: not kept.
    let mut task = page.get("/x");
    task.run();
    page.net.head(0, 200, &fresh);
    page.net.piece(0, b"part");
    let mut left = task.run().expect("the head does not wait").unwrap();
    assert_eq!(next(&mut left.body), Some(Ok(Some(b"part".to_vec()))));
    drop(left);

    let mut task = page.get("/x");
    task.run();
    page.net.head(1, 200, &fresh);
    let mut long = task.run().unwrap().unwrap();
    page.net.piece(1, &[1; 600]);
    page.net.piece(1, &[1; 600]);
    page.net.end(1);
    while next(&mut long.body).unwrap().unwrap().is_some() {}

    let mut task = page.get("/x");
    task.run();
    page.net.head(2, 200, &fresh);
    page.net.piece(2, b"part");
    page.net.fail(2, "reset");
    let mut broken = all(task.run().unwrap().unwrap().body);
    assert!(broken.run().unwrap().is_err());

    let mut task = page.get("/x");
    task.run();
    page.net.head(3, 200, &fresh);
    page.net.piece(3, b"who");
    page.net.piece(3, b"le");
    page.net.end(3);
    let mut whole = all(task.run().unwrap().unwrap().body);
    assert_eq!(whole.run().unwrap().unwrap(), b"whole");

    let mut again = all(page.get("/x").run().unwrap().unwrap().body);
    assert_eq!(again.run().unwrap().unwrap(), b"whole");
    assert_eq!(page.net.requests().len(), 4);
    // Requests that block have the same cache.
    let blocking = page.page.fetch_script(&ScriptRequest::get("/x")).unwrap();
    assert_eq!(blocking.body, b"whole");
}

#[test]
fn redirects_are_kept_though_nobody_reads_their_bodies() {
    let client = common::client("https://a.test/page.html");
    let page = Page::with(limited(4, 1000, Some(10_000)), 4, client);
    for round in 0..2 {
        let mut task = page.get("/old");
        task.run();
        if round == 0 {
            let moved = [("Location", "/new"), ("Cache-Control", "max-age=60")];
            page.net.head(0, 301, &moved);
            page.net.end(0);
            task.run();
        }
        page.net.head(1 + round, 200, &[]);
        assert_eq!(task.run().unwrap().unwrap().url, "https://a.test/new");
    }
    let urls: Vec<_> = page.net.requests().into_iter().map(|one| one.url).collect();
    let urls: Vec<_> = urls.iter().map(|url| url.path()).collect();
    assert_eq!(urls, ["/old", "/new", "/new"]);
}

#[test]
fn a_body_that_is_said_to_be_too_long_is_not_copied() {
    let client = common::client("https://a.test/page.html");
    for (max_body, cache) in [(1000, 10_000), (10_000, 1000)] {
        let page = Page::with(limited(4, max_body, Some(cache)), 4, client.clone());
        for (index, length) in ["1001", "1000"].into_iter().enumerate() {
            let mut task = page.get("/x");
            task.run();
            let head = [("Cache-Control", "max-age=60"), ("Content-Length", length)];
            page.net.head(index, 200, &head);
            page.net.piece(index, &[1; 10]);
            let mut response = task.run().unwrap().unwrap();
            assert_eq!(next(&mut response.body), Some(Ok(Some(vec![1; 10]))));
            let is_copied = page.streaming.copied_bytes() > 0;
            assert_eq!(is_copied, length == "1000");
        }
    }
}

#[test]
fn all_copies_together_have_the_bound_of_the_cache() {
    let client = common::client("https://a.test/page.html");
    let page = Page::with(limited(8, 1500, Some(3000)), 8, client);
    let mut open = Vec::new();
    for index in 0..4 {
        let mut task = page.get(&format!("/{index}"));
        task.run();
        page.net
            .head(index, 200, &[("Cache-Control", "max-age=60")]);
        open.push(task.run().unwrap().unwrap());
    }
    let mut read = |index: usize, bytes: Option<usize>| {
        match bytes {
            Some(count) => page.net.piece(index, &vec![1; count]),
            None => page.net.end(index),
        }
        let expected = Some(Ok(bytes.map(|count| vec![1; count])));
        assert_eq!(next(&mut open[index].body), expected);
        assert!(page.streaming.copied_bytes() <= 3000);
        page.streaming.copied_bytes()
    };
    assert_eq!(read(0, Some(1000)), 1000);
    assert_eq!(read(1, Some(1000)), 2000);
    assert_eq!(read(2, Some(700)), 2700);
    // A copy grows to twice its size if there is room, else to what it needs.
    assert_eq!(read(0, Some(100)), 2800);
    // No room: the body goes on without a copy.
    assert_eq!(read(3, Some(300)), 2800);
    // A copy that finds none goes, and others can have its room.
    assert_eq!(read(2, Some(250)), 2100);
    assert_eq!(read(2, Some(10)), 2100);
    assert_eq!(read(1, None), 1100);
    assert_eq!(read(0, None), 0);
    assert_eq!(read(2, None), 0);
    assert_eq!(read(3, None), 0);
    // Two of them were copied to their end.
    let count = page.net.requests().len();
    for (index, is_kept) in [true, true, false, false].into_iter().enumerate() {
        let mut task = page.get(&format!("/{index}"));
        assert_eq!(task.run().is_some(), is_kept, "{index}");
    }
    assert_eq!(page.net.requests().len(), count + 2);
}
