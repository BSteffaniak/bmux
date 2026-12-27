//! Scripts' `fetch()` beside the page: responses that come in pieces from a transport that does
//! what the test says.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::scripted::ScriptedTransport;
use bmux_html::fetch::{BlockingTransport, HttpRequest, HttpResponse, NetworkError};
use bmux_html::models::{NetworkPolicy, PagePolicy, ResourceLimits, ScriptPolicy};
use bmux_html::{Document, HtmlEngine, NetworkHooks};

/// Answers what does not go beside the page.
struct Whole;

impl BlockingTransport for Whole {
    fn send_blocking(&self, _: HttpRequest) -> Result<HttpResponse, NetworkError> {
        Ok(HttpResponse::new(200, HeaderList::new(), "at once"))
    }
}

struct Page {
    net: ScriptedTransport,
    document: Document,
    woken: Arc<AtomicUsize>,
    now: Cell<u64>,
}

const SETUP: &str = "<script>
    window.out = [];
    const log = (what) => out.push(what);
    const failed = (error) => out.push(error.name + ': ' + error.message);
    const text = (bytes) => new TextDecoder().decode(bytes);
</script>";

impl Page {
    fn with(source: &str, limits: ResourceLimits) -> Self {
        #[cfg(feature = "native")]
        let engine = HtmlEngine::native();
        #[cfg(not(feature = "native"))]
        let engine = HtmlEngine::simulator();
        let net = ScriptedTransport::new();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        let document = engine
            .with_network(NetworkHooks {
                transport: Some(Arc::new(Whole)),
                streaming: Some(Arc::new(net.clone())),
                wake: Some(Arc::new(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                })),
                ..NetworkHooks::default()
            })
            .load(
                &format!("{SETUP}{source}"),
                Some("https://page.test/dir/"),
                PagePolicy {
                    script: ScriptPolicy::On,
                    network: NetworkPolicy::Allow {
                        hosts: std::collections::BTreeSet::new(),
                    },
                    limits,
                },
            )
            .unwrap();
        Self {
            net,
            document,
            woken,
            now: Cell::new(0),
        }
    }

    fn new(script: &str) -> Self {
        Self::with(
            &format!("<script>{script}</script>"),
            ResourceLimits::default(),
        )
    }

    /// Ticks as long as something is due at `ms`.
    fn settle_at(&self, ms: u64) {
        self.now.set(ms);
        let now = Duration::from_millis(ms);
        for _ in 0..10_000 {
            match self.document.next_wake().unwrap() {
                Some(next) if next <= now => {
                    self.document.tick(now).unwrap();
                }
                _ => return,
            }
        }
        panic!("the page does not come to rest");
    }

    fn settle(&self) {
        self.settle_at(self.now.get());
    }

    fn eval(&self, script: &str) -> String {
        self.document.evaluate(script).unwrap()
    }

    /// What the page logged since the last call.
    fn out(&self) -> String {
        self.settle();
        self.eval("out.splice(0).join('|')")
    }
}

#[test]
fn a_page_goes_on_while_a_response_comes() {
    let page = Page::new(
        "fetch('chat').then(async (response) => {
            log(response.status + ' ' + response.url + ' ' + response.headers.get('x-kind'));
            const reader = response.body.getReader();
            for (;;) {
                const { done, value } = await reader.read();
                if (done) break;
                log(text(value));
            }
            log('end');
        }).catch(failed);
        setTimeout(() => log('timer'), 5);",
    );
    assert_eq!(page.out(), "");
    assert!(page.document.is_loading().unwrap());
    assert!(page.document.is_receiving().unwrap());
    page.settle_at(5);
    assert_eq!(page.out(), "timer");
    let woken = page.woken.load(Ordering::Relaxed);
    page.net.head(0, 200, &[("X-Kind", "chat")]);
    assert_eq!(page.woken.load(Ordering::Relaxed), woken + 1);
    assert_eq!(
        page.document.next_wake().unwrap(),
        Some(Duration::from_millis(5))
    );
    page.settle_at(5);
    assert_eq!(page.out(), "200 https://page.test/dir/chat chat");
    // A stream may have no end: nobody has to wait for it.
    assert!(!page.document.is_loading().unwrap());
    assert!(page.document.is_receiving().unwrap());
    page.net.piece(0, b"one");
    assert_eq!(page.out(), "one");
    page.net.piece(0, b"two");
    page.net.piece(0, b"three");
    assert_eq!(page.out(), "two|three");
    page.net.end(0);
    assert_eq!(page.out(), "end");
    assert_eq!(page.document.next_wake().unwrap(), None);
    assert!(!page.document.is_receiving().unwrap());
}

#[test]
fn whole_bodies_come_when_they_are_whole() {
    let page = Page::new(
        "const get = (how) => fetch(how).then((r) => r[how]()).then((v) => v, failed);
        get('text').then((v) => log(v));
        get('json').then((v) => log(v.a));
        get('arrayBuffer').then((v) => log(v.byteLength));
        get('bytes').then((v) => log(text(v)));
        get('blob').then((v) => log(v.type + v.size));
        get('formData').then((v) => log(v.get('x')));",
    );
    page.settle();
    let types = [
        "",
        "",
        "",
        "",
        "text/css",
        "application/x-www-form-urlencoded",
    ];
    let bodies = [
        "\u{feff}text \u{fffd}",
        "{\"a\": 5}",
        "12345",
        "bytes",
        "blob",
        "x=1+2",
    ];
    for (index, kind) in types.into_iter().enumerate() {
        page.net.head(index, 200, &[("Content-Type", kind)]);
    }
    assert_eq!(page.out(), "");
    assert!(page.document.is_loading().unwrap());
    for (index, body) in bodies.into_iter().enumerate() {
        let (first, second) = body.as_bytes().split_at(2);
        page.net.piece(index, first);
        assert_eq!(page.out(), "");
        page.net.piece(index, second);
        page.net.end(index);
        let expected = ["text \u{fffd}", "5", "5", "bytes", "text/css4", "1 2"][index];
        assert_eq!(page.out(), expected);
    }
    assert!(!page.document.is_loading().unwrap());
    // The streams were not needed.
    assert_eq!(
        page.eval("typeof Object.getOwnPropertyDescriptor(window, 'ReadableStream').get"),
        "function"
    );
}

#[test]
fn answers_come_in_the_order_of_the_network() {
    let page = Page::new(
        "for (const name of ['a', 'b', 'c']) {
            fetch(name).then((r) => { log('head ' + name); return r.text(); }).then((t) => log(name + t));
        }
        fetch('d').catch(failed);",
    );
    page.settle();
    let paths: Vec<_> = page.net.requests().into_iter().map(|one| one.url).collect();
    let paths: Vec<_> = paths.iter().map(|url| url.path()).collect();
    assert_eq!(paths, ["/dir/a", "/dir/b", "/dir/c", "/dir/d"]);
    page.net.head(2, 200, &[]);
    page.net.fail(3, "gone");
    page.net.head(0, 200, &[]);
    page.net.head(1, 200, &[]);
    assert_eq!(
        page.out(),
        "head c|TypeError: Failed to fetch: https://page.test/dir/d: gone|head a|head b"
    );
    page.net.piece(1, b"1");
    page.net.end(1);
    page.net.end(2);
    page.net.piece(0, b"0");
    page.net.end(0);
    assert_eq!(page.out(), "b1|c|a0");
}

#[test]
fn every_answer_is_a_task_of_its_own() {
    let page = Page::new(
        "const say = (name) => (r) => {
            log(name);
            setTimeout(() => log('timer of ' + name), 0);
            queueMicrotask(() => log('microtask of ' + name));
        };
        fetch('a').then(say('a'));
        fetch('b').then(say('b'));",
    );
    page.settle();
    page.net.head(0, 200, &[]);
    page.net.head(1, 200, &[]);
    assert_eq!(
        page.out(),
        "a|microtask of a|b|microtask of b|timer of a|timer of b"
    );
}

#[test]
fn a_body_is_not_taken_faster_than_it_is_read() {
    let page = Page::new(
        "fetch('big').then((r) => { window.reader = r.body.getReader(); });
        window.next = () => reader.read().then(({ value }) => log(value[0] + ':' + value.length), failed);",
    );
    page.settle();
    page.net.head(0, 200, &[]);
    for index in 0..20 {
        page.net.piece(0, &[index; 40_000]);
    }
    page.settle();
    // Two pieces fill what is held, and the rest stays in the network.
    assert_eq!(page.net.unread(0), 18);
    page.settle_at(1000);
    assert_eq!(page.net.unread(0), 18);
    for index in 0..5 {
        page.eval("next(); 0");
        assert_eq!(page.out(), format!("{index}:40000"));
    }
    assert_eq!(page.net.unread(0), 13);
    assert!(page.net.is_open(0));
}

#[test]
fn small_bodies_that_nobody_reads_end_anyway() {
    let page = Page::new("window.kept = fetch('beacon').then((r) => r);");
    page.settle();
    page.net.head(0, 200, &[]);
    page.net.piece(0, b"ok");
    page.net.end(0);
    page.settle();
    assert!(!page.net.is_open(0));
    page.eval("kept.then((r) => r.text()).then(log); 0");
    assert_eq!(page.out(), "ok");
}

#[test]
fn abort_ends_a_request_wherever_it_is() {
    let page = Page::new(
        "window.control = [];
        const get = (name, then) => {
            const c = new AbortController();
            control.push(c);
            fetch(name, { signal: c.signal }).then(then).then(log).catch(failed);
        };
        get('head', () => 'head');
        get('text', (r) => { log('in text'); return r.text(); });
        get('read', async (r) => {
            const reader = r.body.getReader();
            reader.closed.catch((e) => log('closed ' + e));
            log(text((await reader.read()).value));
            await reader.read();
        });
        get('later', (r) => { window.unread = r; return 'kept'; });
        get('early', (r) => r.text());
        control[4].abort('at once');",
    );
    page.settle();
    assert_eq!(page.net.requests().len(), 4);
    assert_eq!(page.out(), "undefined: undefined");
    for index in 1..4 {
        page.net.head(index, 200, &[]);
        page.net.piece(index, b"half");
    }
    assert_eq!(page.out(), "in text|kept|half");
    page.eval("control[0].abort(); control[1].abort(); control[2].abort('why'); control[3].abort(new Error('mine')); 0");
    assert_eq!(
        page.out(),
        "closed why|AbortError: aborted|AbortError: aborted|undefined: undefined"
    );
    for index in 0..4 {
        assert!(!page.net.is_open(index), "{index}");
    }
    page.eval("unread.text().then(log, failed); 0");
    assert_eq!(page.out(), "Error: mine");
}

#[test]
fn abort_after_the_end_changes_nothing() {
    let page = Page::new(
        "window.c = new AbortController();
        fetch('a', { signal: c.signal }).then((r) => { window.r = r; return r.clone().text(); }).then(log);",
    );
    page.settle();
    page.net.head(0, 200, &[]);
    page.net.piece(0, b"all");
    page.net.end(0);
    assert_eq!(page.out(), "all");
    page.eval("c.abort(); r.text().then(log, failed); 0");
    assert_eq!(page.out(), "all");
}

#[test]
fn a_canceled_or_forgotten_body_closes_its_connection() {
    let page = Page::new(
        "fetch('a').then((r) => { r.body.cancel().then(() => log('canceled')); });
        fetch('b').then((r) => log('head'));",
    );
    page.settle();
    page.net.head(0, 200, &[]);
    page.net.head(1, 200, &[]);
    assert_eq!(page.out(), "canceled|head");
    assert!(!page.net.is_open(0));
    // (QuickJS closes it at once.)
    page.document.collect_garbage().unwrap();
    page.settle();
    assert!(!page.net.is_open(1));
}

#[test]
fn a_signal_that_lives_on_does_not_keep_a_forgotten_body() {
    let page = Page::new(
        "window.c = new AbortController();
        fetch('b', { signal: c.signal }).then((r) => log('head'));",
    );
    page.settle();
    page.net.head(0, 200, &[]);
    assert_eq!(page.out(), "head");
    page.document.collect_garbage().unwrap();
    page.settle();
    assert!(!page.net.is_open(0));
}

#[test]
fn many_forgotten_bodies_do_not_stop_others() {
    let page = Page::new("for (let i = 0; i < 70; i++) fetch('forgotten' + i).then(() => {});");
    page.settle();
    let mut answered = 0;
    while answered < page.net.requests().len() {
        page.net.head(answered, 200, &[]);
        answered += 1;
        page.settle();
    }
    page.eval("fetch('last').then((r) => r.text()).then(log); 0");
    page.settle();
    while answered < page.net.requests().len() {
        page.net.head(answered, 200, &[]);
        page.net.piece(answered, b"it");
        page.net.end(answered);
        answered += 1;
        page.settle();
    }
    assert_eq!(page.out(), "it");
    assert_eq!(answered, 71);
}

#[test]
fn clones_share_a_body() {
    let page = Page::new(
        "fetch('a').then((r) => {
            const second = r.clone(), third = second.clone();
            log(r.bodyUsed);
            r.text().then((t) => log('first ' + t));
            log(r.bodyUsed + ' ' + second.bodyUsed);
            second.json().then((j) => log('second ' + j[0]));
            new Response(third.body).text().then((t) => log('third ' + t));
            r.text().catch(failed);
            log(r.body.locked);
        });
        fetch('b').then(async (r) => {
            const second = r.clone(), third = r.clone();
            const reader = second.body.getReader();
            log('piece ' + text((await reader.read()).value));
            log('text ' + await r.text());
            log('rest ' + text((await reader.read()).value) + ' ' + (await third.arrayBuffer()).byteLength);
        }).catch(failed);",
    );
    page.settle();
    page.net.head(0, 200, &[]);
    page.net.piece(0, b"[1");
    page.net.piece(0, b"]");
    page.net.end(0);
    assert_eq!(
        page.out(),
        "false|true false|true|TypeError: Failed to execute: body stream already read|first [1]|second 1|third [1]"
    );
    page.net.head(1, 200, &[]);
    page.net.piece(1, b"one");
    assert_eq!(page.out(), "piece one");
    page.net.piece(1, b"two");
    page.net.end(1);
    assert_eq!(page.out(), "text onetwo|rest two 6");
}

#[test]
fn a_connection_that_breaks_is_an_error_for_who_reads() {
    let page = Page::new(
        "fetch('a').then((r) => r.text()).then(log, failed);
        fetch('b').then(async (r) => {
            const reader = r.body.getReader();
            log(text((await reader.read()).value));
            await reader.read();
        }).catch(failed);
        fetch('c').then((r) => { window.unread = r; });",
    );
    page.settle();
    for index in 0..3 {
        page.net.head(index, 200, &[]);
        page.net.piece(index, b"half");
        page.net.fail(index, "reset");
    }
    assert_eq!(
        page.out(),
        "TypeError: Failed to fetch: reset|half|TypeError: Failed to fetch: reset"
    );
    page.eval("unread.text().catch(failed); 0");
    assert_eq!(page.out(), "TypeError: Failed to fetch: reset");
}

#[test]
fn responses_without_a_body_are_over_with_their_head() {
    let page = Page::new(
        "const show = (r) => { log(r.type + ' ' + r.status + ' ' + r.body); return r.text(); };
        fetch('a').then(show).then(log);
        fetch('b', { method: 'HEAD' }).then(show).then(log);
        fetch('https://other.test/', { mode: 'no-cors' }).then(show).then(log);",
    );
    page.settle();
    page.net.head(0, 204, &[]);
    page.net.head(1, 200, &[]);
    page.net.head(2, 200, &[]);
    page.net.end(2);
    assert_eq!(page.out(), "basic 204 null||basic 200 null||opaque 0 null|");
    assert!((0..3).all(|index| !page.net.is_open(index)));
}

#[test]
fn a_page_sees_no_head_that_it_may_not_see() {
    let page = Page::with(
        "<meta http-equiv='Content-Security-Policy' content=\"connect-src 'self' https://other.test http://page.test\">
        <script>
            window.kept = [];
            const get = (url) => fetch(url).then((r) => { kept.push(r); log(r.url + ' ' + r.headers.get('x-secret')); }, () => log('no ' + url));
            get('https://blocked.test/');
            get('http://page.test/mixed');
            get('https://other.test/no');
            get('https://other.test/yes');
            get('to-blocked');
            get('to-mixed');
            get('to-self');
        </script>",
        ResourceLimits::default(),
    );
    // Refused without a request.
    assert_eq!(
        page.out(),
        "no https://blocked.test/|no http://page.test/mixed"
    );
    assert_eq!(page.net.requests().len(), 5);
    let secret = ("X-Secret", "1");
    page.net.head(0, 200, &[secret]);
    let allowed = ("Access-Control-Allow-Origin", "https://page.test");
    page.net.head(1, 200, &[secret, allowed]);
    page.net
        .head(2, 302, &[("Location", "https://blocked.test/")]);
    page.net.head(3, 302, &[("Location", "http://page.test/")]);
    page.net.head(4, 302, &[("Location", "/there"), secret]);
    assert_eq!(
        page.out(),
        "no https://other.test/no|https://other.test/yes null|no to-blocked|no to-mixed"
    );
    assert!((0..5).all(|index| page.net.is_open(index) == (index == 1)));
    page.net.head(5, 200, &[secret]);
    assert_eq!(page.out(), "https://page.test/there 1");
}

#[test]
fn what_the_page_holds_is_bounded() {
    let limits = ResourceLimits {
        max_asset_bytes: 100_000,
        ..ResourceLimits::default()
    };
    let page = Page::with(
        "<script>
            fetch('whole').then((r) => r.text()).then((t) => log(t.length), failed);
            fetch('pieces').then(async (r) => {
                let size = 0;
                for await (const piece of r.body) size += piece.length;
                log(size);
            }).catch(failed);
        </script>",
        limits,
    );
    page.settle();
    for index in 0..2 {
        page.net.head(index, 200, &[]);
        for _ in 0..10 {
            page.net.piece(index, &[b'x'; 30_000]);
        }
        page.net.end(index);
    }
    assert_eq!(
        page.out(),
        "TypeError: Failed to fetch: the response has more than 100000 bytes|300000"
    );
}

#[test]
fn collected_bodies_count_as_memory_of_the_page() {
    let limits = ResourceLimits {
        page_memory_bytes: 8 * 1024 * 1024,
        ..ResourceLimits::default()
    };
    let page = Page::with(
        "<script>for (let i = 0; i < 3; i++) fetch(i).then((r) => r.text());</script>",
        limits,
    );
    page.settle();
    for index in 0..3 {
        page.net.head(index, 200, &[]);
        for _ in 0..4 {
            page.net.piece(index, &vec![b'x'; 1024 * 1024]);
        }
    }
    let mut result = Ok(());
    for _ in 0..200 {
        result = page.document.tick(Duration::ZERO).map(|_| ());
        if !(0..3).any(|index| page.net.is_open(index)) {
            break;
        }
    }
    let _ = result;
    assert!((0..3).all(|index| !page.net.is_open(index)));
    let console = page.document.take_console().unwrap();
    assert!(
        console
            .iter()
            .any(|line| line.text.contains("page memory bound")),
        "{console:?}"
    );
}

// (QuickJS has no scripts in frames.)
#[cfg(feature = "bmux_js")]
#[test]
fn a_document_that_goes_closes_its_requests() {
    let page = Page::with(
        "<iframe srcdoc=\"<script>fetch('/inner').then((r) => r.text())</script>\"></iframe>
        <script>fetch('outer');</script>",
        ResourceLimits::default(),
    );
    page.settle();
    let requests = page.net.requests();
    assert_eq!(requests.len(), 2);
    let inner = usize::from(requests[1].url.path() == "/inner");
    page.net.head(inner, 200, &[]);
    page.settle();
    assert!(page.document.is_loading().unwrap());
    page.eval("document.querySelector('iframe').remove(); 0");
    page.settle();
    assert!(!page.net.is_open(inner));
    assert!(page.net.is_open(1 - inner));
    let net = page.net.clone();
    drop(page);
    // (Its thread ends on its own.)
    for _ in 0..1000 {
        if !net.is_open(1 - inner) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the request is still open");
}

#[test]
fn a_hidden_page_holds_no_more_than_another() {
    let page = Page::new("fetch('a').then((r) => { window.kept = r; });");
    page.settle();
    page.document.set_hidden(true).unwrap();
    page.net.head(0, 200, &[]);
    for _ in 0..10 {
        page.net.piece(0, &[0; 65_536]);
    }
    page.settle();
    assert_eq!(page.net.unread(0), 9);
}

#[test]
fn other_urls_are_answered_as_before() {
    let page = Page::new(
        "fetch('data:,text').then((r) => r.text()).then(log);
        fetch(URL.createObjectURL(new Blob(['blob']))).then((r) => r.text()).then(log);",
    );
    assert_eq!(page.out(), "text|blob");
    assert_eq!(page.net.requests().len(), 0);
}

#[test]
fn a_request_body_that_is_a_stream_is_read_first() {
    let page = Page::new(
        "const body = new ReadableStream({ start(c) { c.enqueue(new Uint8Array([104, 105])); c.close(); } });
        fetch('a', { method: 'POST', body, duplex: 'half' }).then((r) => log(r.status), failed);",
    );
    page.settle();
    assert_eq!(page.net.requests()[0].body.as_deref(), Some(&b"hi"[..]));
    page.net.head(0, 201, &[]);
    assert_eq!(page.out(), "201");
}

/// Logs what happens to an `XMLHttpRequest`.
const WATCH: &str = "window.watch = (xhr) => {
    const show = (e) => e.type + (e instanceof ProgressEvent ? ' ' + e.loaded + '/' + e.total : ' ' + xhr.readyState);
    for (const type of ['readystatechange', 'loadstart', 'progress', 'load', 'error', 'abort', 'timeout', 'loadend'])
        xhr.addEventListener(type, (e) => log(show(e)));
    return xhr;
};";

#[test]
fn an_xhr_shows_its_text_while_it_comes() {
    let page = Page::new(&format!(
        "{WATCH} window.xhr = watch(new XMLHttpRequest());
        xhr.open('GET', 'a'); xhr.send();
        try {{ xhr.send(); }} catch (e) {{ log(e.name); }}"
    ));
    assert_eq!(
        page.out(),
        "readystatechange 1|loadstart 0/0|InvalidStateError"
    );
    page.net
        .head(0, 200, &[("Content-Length", "9"), ("X-Kind", "k")]);
    assert_eq!(page.out(), "readystatechange 2");
    assert_eq!(page.eval("xhr.getResponseHeader('x-kind')"), "k");
    // The first bytes of a character wait for the others.
    page.net.piece(0, b"one\xe2\x82");
    assert_eq!(page.out(), "readystatechange 3|progress 5/9");
    assert_eq!(page.eval("xhr.responseText + xhr.response.length"), "one3");
    assert!(page.document.is_loading().unwrap());
    // More within 50 ms is told together.
    page.net.piece(0, b"\xac");
    page.net.piece(0, b"tw");
    assert_eq!(page.out(), "");
    page.settle_at(50);
    assert_eq!(page.out(), "readystatechange 3|progress 8/9");
    assert_eq!(page.eval("xhr.responseText"), "one\u{20ac}tw");
    page.net.piece(0, b"o");
    page.net.end(0);
    page.settle_at(60);
    assert_eq!(
        page.out(),
        "progress 9/9|readystatechange 4|load 9/9|loadend 9/9"
    );
    assert_eq!(
        page.eval("xhr.responseText + xhr.status"),
        "one\u{20ac}two200"
    );
    page.settle_at(1000);
    assert_eq!(page.out(), "");
}

#[test]
fn an_xhr_gives_other_types_at_its_end() {
    let page = Page::new(
        "window.all = ['json', 'arraybuffer', 'blob'].map((type) => {
            const xhr = new XMLHttpRequest();
            xhr.open('POST', type); xhr.responseType = type;
            xhr.onprogress = () => log(xhr.response);
            xhr.onload = () => log(type);
            xhr.send('sent');
            return xhr;
        });",
    );
    page.settle();
    for index in 0..3 {
        assert_eq!(
            page.net.requests()[index].body.as_deref(),
            Some(&b"sent"[..])
        );
        page.net.head(index, 200, &[]);
        page.net.piece(index, b"[1,");
        page.net.piece(index, b"2]");
    }
    assert_eq!(page.out(), "||");
    for index in 0..3 {
        page.net.end(index);
    }
    assert_eq!(page.out(), "|json||arraybuffer||blob");
    assert_eq!(
        page.eval(
            "all[0].response[1] + ' ' + all[1].response.byteLength + ' ' + all[2].response.size"
        ),
        "2 5 5"
    );
}

#[test]
fn an_xhr_ends_early() {
    let page = Page::new(&format!(
        "{WATCH} const get = (name, timeout) => {{
            const xhr = watch(new XMLHttpRequest());
            xhr.open('GET', name); xhr.timeout = timeout || 0; xhr.send();
            return xhr;
        }};
        window.first = get('abort'); get('broken'); get('slow', 30); window.again = get('again'); out = [];"
    ));
    page.settle();
    page.net.head(0, 200, &[]);
    page.net.piece(0, b"half");
    page.settle();
    page.eval("out = []; first.abort(); log(first.readyState + first.responseText); 0");
    assert_eq!(page.out(), "readystatechange 4|abort 0/0|loadend 0/0|0");
    assert!(!page.net.is_open(0));
    page.net.head(1, 200, &[]);
    page.net.piece(1, b"half");
    page.net.fail(1, "reset");
    assert_eq!(
        page.out(),
        "readystatechange 2|readystatechange 3|progress 4/0|readystatechange 4|error 0/0|loadend 0/0"
    );
    page.settle_at(29);
    assert_eq!(page.out(), "");
    page.settle_at(30);
    assert_eq!(page.out(), "readystatechange 4|timeout 0/0|loadend 0/0");
    assert!(!page.net.is_open(2));
    page.eval("again.open('GET', 'other'); again.send(); 0");
    page.settle_at(30);
    assert!(!page.net.is_open(3));
    assert!(page.net.is_open(4));
}

#[test]
fn a_synchronous_xhr_holds_the_page() {
    let page = Page::new(&format!(
        "{WATCH} const xhr = watch(new XMLHttpRequest());
        xhr.open('GET', 'a', false); xhr.send(); log(xhr.responseText);"
    ));
    assert_eq!(
        page.out(),
        "readystatechange 1|readystatechange 2|readystatechange 3|readystatechange 4|load 7/0|loadend 7/0|at once"
    );
    assert_eq!(page.net.requests().len(), 0);
}

#[test]
fn what_an_xhr_keeps_is_bounded() {
    let limits = ResourceLimits {
        max_asset_bytes: 100_000,
        ..ResourceLimits::default()
    };
    let page = Page::with(
        "<script>const xhr = new XMLHttpRequest(); xhr.open('GET', 'a'); xhr.send();
        xhr.onload = () => log('load'); xhr.onerror = () => log('error');</script>",
        limits,
    );
    page.settle();
    page.net.head(0, 200, &[]);
    for _ in 0..4 {
        page.net.piece(0, &[b'x'; 30_000]);
    }
    assert_eq!(page.out(), "error");
    assert!(!page.net.is_open(0));
}

#[test]
fn an_xhr_may_be_ended_or_opened_again_by_its_own_events() {
    let page = Page::new(&format!(
        "{WATCH} const get = (name, type, state, act) => {{
            const xhr = watch(new XMLHttpRequest());
            let isDone = false;
            xhr.addEventListener(type, () => {{
                if (isDone || xhr.readyState !== state) return;
                isDone = true;
                act(xhr);
            }});
            xhr.open('GET', name); xhr.send();
        }};
        const abort = (xhr) => xhr.abort();
        get('0', 'progress', 3, abort);
        get('1', 'readystatechange', 2, abort);
        get('2', 'readystatechange', 3, abort);
        get('3', 'readystatechange', 4, abort);
        get('4', 'progress', 3, (xhr) => {{ window.again = xhr; xhr.open('GET', 'new'); xhr.send(); }});
        out = [];"
    ));
    page.settle();
    let ended = "readystatechange 4|abort 0/0|loadend 0/0";
    let expected = [
        format!("readystatechange 2|readystatechange 3|progress 4/0|{ended}"),
        format!("readystatechange 2|{ended}"),
        format!("readystatechange 2|readystatechange 3|{ended}"),
        // The response was there: nothing is left to abort, but no more events come either.
        "readystatechange 2|readystatechange 3|progress 4/0|progress 4/0|readystatechange 4"
            .to_string(),
        "readystatechange 2|readystatechange 3|progress 4/0|readystatechange 1|loadstart 0/0"
            .to_string(),
    ];
    for (index, expected) in expected.into_iter().enumerate() {
        page.net.head(index, 200, &[]);
        page.net.piece(index, b"half");
        if index == 3 {
            page.net.end(index);
        }
        assert_eq!(page.out(), expected, "{index}");
        assert!(!page.net.is_open(index), "{index}");
    }
    page.net.head(5, 200, &[]);
    page.net.piece(5, b"new");
    page.net.end(5);
    assert_eq!(
        page.out(),
        "readystatechange 2|readystatechange 3|progress 3/0|progress 3/0|readystatechange 4|load 3/0|loadend 3/0"
    );
    assert_eq!(page.eval("again.responseText"), "new");
    page.settle_at(1000);
    assert_eq!(page.out(), "");
}

#[test]
fn an_xhr_has_its_time_for_the_body_too() {
    let page = Page::new(&format!(
        "{WATCH} window.all = ['slow', 'fast'].map((name) => {{
            const xhr = watch(new XMLHttpRequest());
            xhr.open('GET', name); xhr.timeout = 30; xhr.send();
            return xhr;
        }});
        out = [];"
    ));
    page.settle();
    for index in 0..2 {
        page.net.head(index, 200, &[]);
        page.net.piece(index, b"half");
    }
    page.net.end(1);
    page.settle_at(29);
    page.eval("out = []; 0");
    page.settle_at(30);
    // Not for the one that was there in time.
    assert_eq!(page.out(), "readystatechange 4|timeout 0/0|loadend 0/0");
    assert!(!page.net.is_open(0));
    assert_eq!(
        page.eval("all.map((xhr) => xhr.status + xhr.responseText).join()"),
        "0,200half"
    );
    assert_eq!(page.document.next_wake().unwrap(), None);
}
