//! `EventSource`: event streams from a transport that does what the test says.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::fmt::Write as _;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bmux_html::models::ResourceLimits;

mod scripted;

use scripted::Page;

/// `watch(source)` logs what happens to it.
const WATCH: &str = "window.watch = (source) => {
    source.onopen = (e) => log('open ' + source.readyState);
    source.onerror = (e) => log('error ' + source.readyState);
    source.onmessage = (e) => log(e.data + ' ' + e.lastEventId);
    return window.source = source;
};";

const STREAM: &[(&str, &str)] = &[("Content-Type", "text/event-stream")];

fn open(script: &str) -> Page {
    let page = Page::new(&format!("{WATCH} {script}"));
    page.settle();
    page
}

/// A page whose event source is open.
fn opened() -> Page {
    let page = open("watch(new EventSource('events'));");
    page.net.head(0, 200, STREAM);
    assert_eq!(page.out(), "open 1");
    page
}

/// The value of header `name` of request `index`.
fn header(page: &Page, index: usize, name: &str) -> Option<String> {
    let requests = page.net.requests();
    let value = requests[index].headers.get(name)?;
    Some(String::from_utf8_lossy(&value).into_owned())
}

/// When the page wants to go on, in milliseconds.
fn next(page: &Page) -> Option<u128> {
    page.document.next_wake().unwrap().map(|at| at.as_millis())
}

#[test]
fn events_come_while_the_stream_goes_on() {
    let page = open(
        "watch(new EventSource('events?a=1#part'));
        source.addEventListener('tick', (e) => log([e.type, e.data, e.origin, e.lastEventId, e.isTrusted,
            e instanceof MessageEvent, e.target === source, e.bubbles, e.cancelable, e.source, e.ports.length].join()));
        log([source.readyState, source.url, source.withCredentials].join());",
    );
    assert_eq!(page.out(), "0,https://page.test/dir/events?a=1#part,false");
    let request = &page.net.requests()[0];
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.url.without_fragment(),
        "https://page.test/dir/events?a=1"
    );
    assert_eq!(header(&page, 0, "accept").unwrap(), "text/event-stream");
    assert_eq!(header(&page, 0, "cache-control").unwrap(), "no-cache");
    assert_eq!(header(&page, 0, "last-event-id"), None);
    page.net
        .head(0, 200, &[("Content-Type", "Text/Event-Stream; charset=x")]);
    assert_eq!(page.out(), "open 1");
    let woken = page.woken.load(Ordering::Relaxed);
    page.net
        .piece(0, b"\xef\xbb\xbfdata: one\n\nevent: tick\nid: 7\nda");
    assert_eq!(page.woken.load(Ordering::Relaxed), woken + 1);
    assert_eq!(page.out(), "one ");
    page.net.piece(0, b"ta: two\r\ndata: \xe2\x82");
    assert_eq!(page.out(), "");
    page.net.piece(0, b"\xac\r\n\r\ndata: three\n\n");
    assert_eq!(
        page.out(),
        "tick,two\n\u{20ac},https://page.test,7,true,true,true,false,false,,0|three 7"
    );
    // It waits for more without a time of its own, and the page does not appear to load.
    assert_eq!(next(&page), None);
    assert!(!page.document.is_loading().unwrap());
    assert!(page.net.is_open(0));
}

#[test]
fn the_interface_is_that_of_the_standard() {
    let page = open(
        "const name = (f) => { try { f(); return 'none'; } catch (e) { return e.name; } };
        log(name(() => new EventSource()));
        log(name(() => EventSource('a')));
        log(name(() => new EventSource('http://[')));
        log(name(() => new EventSource('a', 1)));
        log([EventSource.CONNECTING, EventSource.OPEN, EventSource.CLOSED, EventSource.prototype.CLOSED].join());
        const s = new EventSource('a', { withCredentials: 1 });
        log([s.withCredentials, s.onmessage, s, typeof EventSource, 'onerror' in s].join());
        s.readyState = 2; log(s.readyState);
        s.close(); s.close(); log(s.readyState);",
    );
    assert_eq!(
        page.out(),
        "TypeError|TypeError|SyntaxError|TypeError|0,1,2,2|true,,[object EventSource],function,true|0|2"
    );
    // Closed before it began.
    assert_eq!(page.net.requests().len(), 0);
    assert_eq!(next(&page), None);
}

#[test]
fn every_event_is_a_task_of_its_own() {
    let page = open(
        "watch(new EventSource('events'));
        source.onmessage = (e) => { log(e.data); Promise.resolve().then(() => log('after ' + e.data));
            if (e.data === '1') throw new Error('one listener'); };",
    );
    page.net.head(0, 200, STREAM);
    page.net.piece(0, b"data: 1\n\ndata: 2\n\n");
    assert_eq!(page.out(), "open 1|1|after 1|2|after 2");
}

#[test]
fn it_connects_again_with_the_last_id() {
    let page = opened();
    page.net
        .piece(0, b"id: \xc3\xa9 1\ndata: a\n\nid: lost\ndata: b");
    page.net.end(0);
    assert_eq!(page.out(), "a \u{e9} 1|error 0");
    assert_eq!(next(&page), Some(3000));
    page.settle_at(2999);
    assert_eq!(page.net.requests().len(), 1);
    page.settle_at(3000);
    assert_eq!(page.net.requests().len(), 2);
    assert_eq!(header(&page, 1, "last-event-id").unwrap(), "\u{e9} 1");
    page.net.head(1, 200, STREAM);
    // The ID goes on until there is another; one without data counts, too.
    page.net.piece(1, b"retry: 700\ndata: c\n\nid: 2\n\n");
    assert_eq!(page.out(), "open 1|c \u{e9} 1");
    page.net.fail(1, "reset");
    assert_eq!(page.out(), "error 0");
    assert_eq!(next(&page), Some(3700));
    page.settle_at(3700);
    assert_eq!(header(&page, 2, "last-event-id").unwrap(), "2");
    page.net.head(2, 200, STREAM);
    page.net.piece(2, b"id\ndata: d\n\n");
    page.net.end(2);
    assert_eq!(page.out(), "open 1|d |error 0");
    page.settle_at(5000);
    assert_eq!(header(&page, 3, "last-event-id"), None);
}

#[test]
fn the_pause_grows_while_nothing_comes() {
    let page = open("watch(new EventSource('events'));");
    let mut now = 0;
    // Failures, and streams without an event, are the same.
    for (index, pause) in [3000, 6000, 12_000, 24_000, 48_000, 60_000, 60_000]
        .into_iter()
        .enumerate()
    {
        if index % 2 == 0 {
            page.net.fail(index, "refused");
            assert_eq!(page.out(), "error 0");
        } else {
            page.net.head(index, 200, STREAM);
            page.net.piece(index, b": hello\n\n");
            page.net.end(index);
            assert_eq!(page.out(), "open 1|error 0");
        }
        assert_eq!(page.net.requests().len(), index + 1);
        now += pause;
        assert_eq!(next(&page), Some(u128::from(now)), "{index}");
        page.settle_at(now);
    }
    // One that lasted was no failure, though it brought no event.
    page.net.head(7, 200, STREAM);
    page.settle_at(now);
    now += 10_000;
    page.settle_at(now);
    page.net.end(7);
    page.settle_at(now);
    assert_eq!(page.out(), "open 1|error 0");
    assert_eq!(next(&page), Some(u128::from(now + 3000)));
    now += 3000;
    page.settle_at(now);
    // An event ends that. A server cannot ask for a pause of nothing, nor for one of years.
    page.net.head(8, 200, STREAM);
    page.net.piece(8, b"retry: 0\ndata: a\n\n");
    page.net.end(8);
    assert_eq!(page.out(), "open 1|a |error 0");
    assert_eq!(next(&page), Some(u128::from(now + 500)));
    now += 500;
    page.settle_at(now);
    page.net.head(9, 200, STREAM);
    page.net
        .piece(9, b"retry: 99999999999999999999\ndata: a\n\n");
    page.net.end(9);
    page.settle();
    assert_eq!(next(&page), Some(u128::from(now + 86_400_000)));
}

#[test]
fn other_answers_end_it() {
    for (status, headers) in [
        (204, STREAM),
        (404, STREAM),
        (500, STREAM),
        (206, STREAM),
        (200, &[][..]),
        (200, &[("Content-Type", "text/plain")]),
        (200, &[("Content-Type", "text/event-stream-x")]),
    ] {
        let page = open("watch(new EventSource('events'));");
        page.net.head(0, status, headers);
        page.net.piece(0, b"data: a\n\n");
        assert_eq!(page.out(), "error 2", "{status} {headers:?}");
        assert!(!page.net.is_open(0));
        assert_eq!(next(&page), None);
    }
}

#[test]
fn redirects_are_followed_and_other_origins_have_to_agree() {
    let page = open(
        "watch(new EventSource('events'));
        source.onmessage = (e) => log(e.origin + ' ' + source.url);",
    );
    page.net
        .head(0, 307, &[("Location", "https://other.test/stream")]);
    page.settle();
    assert_eq!(
        page.net.requests()[1].url.as_str(),
        "https://other.test/stream"
    );
    assert_eq!(header(&page, 1, "origin").unwrap(), "https://page.test");
    page.net.head(
        1,
        200,
        &[
            STREAM[0],
            ("Access-Control-Allow-Origin", "https://page.test"),
        ],
    );
    page.net.piece(1, b"data: a\n\n");
    assert_eq!(
        page.out(),
        "open 1|https://other.test https://page.test/dir/events"
    );

    // Without agreement it is over; with credentials the agreement has to name them.
    let any = ("Access-Control-Allow-Origin", "*");
    let page_test = ("Access-Control-Allow-Origin", "https://page.test");
    let credentials = ("Access-Control-Allow-Credentials", "true");
    for (init, headers, expected) in [
        ("false", vec![STREAM[0]], "error 2"),
        ("false", vec![STREAM[0], any], "open 1"),
        ("true", vec![STREAM[0], any], "error 2"),
        ("true", vec![STREAM[0], page_test], "error 2"),
        ("true", vec![STREAM[0], page_test, credentials], "open 1"),
    ] {
        let page = open(&format!(
            "watch(new EventSource('https://other.test/', {{ withCredentials: {init} }}));"
        ));
        page.net.head(0, 200, &headers);
        assert_eq!(page.out(), expected, "{init} {headers:?}");
        assert_eq!(page.net.requests().len(), 1);
    }
}

#[test]
fn a_last_event_id_needs_no_preflight() {
    let page = open("watch(new EventSource('https://other.test/'));");
    let head = [STREAM[0], ("Access-Control-Allow-Origin", "*")];
    page.net.head(0, 200, &head);
    page.net.piece(0, b"id: a,\"b\"\ndata: a\n\n");
    page.net.end(0);
    page.settle();
    page.settle_at(3000);
    assert_eq!(page.net.requests()[1].method, "GET");
    assert_eq!(header(&page, 1, "last-event-id").unwrap(), "a,\"b\"");
}

#[test]
fn policies_apply_as_to_fetch() {
    let policy = "<meta http-equiv=content-security-policy content=\"connect-src 'self'\">";
    for (url, expected) in [
        ("https://other.test/", "error 2"),
        ("http://page.test/", "error 2"),
        ("https://page.test:6000/", "error 2"),
        ("data:text/event-stream,data:a%0A%0A", "error 2"),
        ("events", ""),
    ] {
        let page = Page::with(
            &format!("{policy}<script>{WATCH} watch(new EventSource('{url}'));</script>"),
            ResourceLimits::default(),
        );
        assert_eq!(page.out(), expected, "{url}");
        let count = usize::from(expected.is_empty());
        assert_eq!(page.net.requests().len(), count, "{url}");
        assert_eq!(next(&page), None, "{url}");
    }
}

#[test]
fn close_ends_it_wherever_it_is() {
    let page = open("watch(new EventSource('events'));");
    assert!(page.net.is_open(0));
    page.eval("source.close(); 0");
    assert!(!page.net.is_open(0));

    let page = opened();
    page.eval("source.onmessage = (e) => { log(e.data); source.close(); }; 0");
    page.net.piece(0, b"data: a\n\ndata: b\n\n");
    assert_eq!(page.out(), "a");
    assert!(!page.net.is_open(0));

    let page = open(
        "watch(new EventSource('events')); source.onopen = () => { log('open'); source.close(); };",
    );
    page.net.head(0, 200, STREAM);
    page.net.piece(0, b"data: a\n\n");
    assert_eq!(page.out(), "open");
    assert!(!page.net.is_open(0));

    // While it waits, and as it hears of that.
    for close in [
        "source.close(); 0",
        "source.onerror = () => { log('error'); source.close(); }; 0",
    ] {
        let page = opened();
        if close.contains("onerror") {
            page.eval(close);
        }
        page.net.end(0);
        page.settle();
        page.eval(close);
        assert_eq!(next(&page), None);
        assert_eq!(page.eval("source.readyState"), "2");
        page.settle_at(10_000);
        assert_eq!(page.net.requests().len(), 1);
    }
}

/// (Only bmux_js has frames.)
#[cfg(feature = "bmux_js")]
#[test]
fn a_document_that_goes_closes_its_streams() {
    let page = Page::with(
        "<iframe srcdoc=\"<script>new EventSource('https://page.test/inner')</script>\"></iframe>
        <script>new EventSource('outer')</script>",
        ResourceLimits::default(),
    );
    page.settle();
    let requests = page.net.requests();
    assert_eq!(requests.len(), 2);
    let inner = usize::from(requests[1].url.path() == "/inner");
    page.net.head(inner, 200, STREAM);
    page.settle();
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
    panic!("the stream is still open");
}

#[test]
fn a_stream_may_be_long_but_not_its_events() {
    let limits = ResourceLimits {
        max_asset_bytes: 100_000,
        ..ResourceLimits::default()
    };
    let page = Page::with(
        &format!(
            "<script>{WATCH} watch(new EventSource('events'));
            window.count = 0; source.onmessage = (e) => {{ count += e.data.length; }};</script>"
        ),
        limits,
    );
    page.settle();
    page.net.head(0, 200, STREAM);
    let event = format!("data: {}\n\n", "x".repeat(90_000));
    for _ in 0..10 {
        for piece in event.as_bytes().chunks(16_384) {
            page.net.piece(0, piece);
        }
    }
    page.settle();
    assert_eq!(page.eval("count"), "900000");
    assert_eq!(page.out(), "open 1");
    // Neither as one line without an end, nor as many.
    page.net.piece(0, b"data: last\n\n");
    for _ in 0..20 {
        page.net
            .piece(0, format!("data: {}\n", "x".repeat(9_990)).as_bytes());
    }
    assert_eq!(page.out(), "error 2");
    assert_eq!(page.eval("count"), "900004");
    assert!(!page.net.is_open(0));
    assert_eq!(next(&page), None);
}

#[test]
fn what_a_stream_holds_counts_as_memory_of_the_page() {
    let limits = ResourceLimits {
        page_memory_bytes: 4 * 1024 * 1024,
        ..ResourceLimits::default()
    };
    let page = Page::with("<script>new EventSource('events');</script>", limits);
    page.settle();
    page.net.head(0, 200, STREAM);
    page.settle();
    page.net.piece(0, b"data: ");
    for _ in 0..200 {
        page.net.piece(0, &[b'x'; 65_536]);
        page.settle();
        if !page.net.is_open(0) {
            return;
        }
    }
    panic!("the page holds 12 MiB");
}

#[test]
fn a_page_that_does_not_come_along_holds_the_server_back() {
    let page = opened();
    page.eval("source.onmessage = null; 0");
    let mut events = String::new();
    for at in 0..8000 {
        let _ = write!(events, "data: {at} {}\n\n", "x".repeat(1000));
    }
    for piece in events.as_bytes().chunks(65_536) {
        page.net.piece(0, piece);
    }
    let all = page.net.unread(0);
    page.document.tick(Duration::ZERO).unwrap();
    assert!(
        page.net.unread(0) > all / 2,
        "{} of {all}",
        page.net.unread(0)
    );
    page.settle();
    assert_eq!(page.net.unread(0), 0);
}

#[test]
fn many_events_take_more_than_one_turn() {
    let page = opened();
    page.eval("window.count = 0; source.onmessage = () => { count++; }; 0");
    page.net.piece(0, "data:1\n\n".repeat(8000).as_bytes());
    page.document.tick(Duration::ZERO).unwrap();
    let count: usize = page.eval("count").parse().unwrap();
    assert!((64..4000).contains(&count), "{count}");
    page.settle();
    assert_eq!(page.eval("count"), "8000");
}

#[test]
fn a_long_id_does_not_multiply() {
    let page = opened();
    page.eval(
        "window.count = 0; window.size = 0;
        source.onmessage = (e) => { count++; size = e.lastEventId.length; }; 0",
    );
    let id = "i".repeat(1024 * 1024);
    page.net.piece(0, format!("id:{id}\n\n").as_bytes());
    page.settle();
    page.net.piece(0, "data:a\n\n".repeat(100).as_bytes());
    // One answer has one event of these, not 64 with the ID each.
    page.document.tick(Duration::ZERO).unwrap();
    let count: usize = page.eval("count").parse().unwrap();
    assert!((1..64).contains(&count), "{count}");
    page.settle();
    assert_eq!(page.eval("count + ' ' + size"), "100 1048576");
    // It is no header, so there is no other connection.
    page.net.end(0);
    assert_eq!(page.out(), "error 0");
    page.settle_at(3000);
    assert_eq!(page.out(), "error 2");
    assert_eq!(page.net.requests().len(), 1);
    assert_eq!(next(&page), None);
}

#[test]
fn there_are_not_more_than_fetch_can_do_without() {
    let page = open(
        "window.all = Array.from({ length: 40 }, (_, i) => {
            const source = new EventSource('s' + i);
            source.onerror = () => log('error ' + i + ' ' + source.readyState);
            return source;
        }); 0",
    );
    let refused: Vec<String> = (32..40).map(|at| format!("error {at} 2")).collect();
    assert_eq!(page.out(), refused.join("|"));
    for at in 0..32 {
        // (Not all may wait for their heads at the same time.)
        page.net.head(at, 200, STREAM);
        page.settle();
    }
    page.eval("fetch('a').then((r) => log(r.status)); 0");
    page.settle();
    page.net.head(32, 200, &[]);
    assert_eq!(page.out(), "200");
    page.eval("all[3].close(); new EventSource('again'); 0");
    page.settle();
    assert_eq!(page.net.requests().len(), 34);
}
