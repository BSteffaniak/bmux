//! `WebSocket`: connections from a transport that does what the test says.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bmux_html::fetch::cookies::shared_jar;
use bmux_html::fetch::socket::{
    CloseReason, MAX_UNSENT_BYTES, MAX_WAITING_BYTES, NetworkEnd, SocketEnd, SocketMessage, ToSend,
};
use bmux_html::fetch::{
    AddressKind, FetchConfig, NetworkError, NetworkErrorKind, PrivateNetworkRule, ResourcePolicy,
};
use bmux_html::models::ResourceLimits;
use bmux_html::{Document, DocumentResponse, HtmlEngine, NetworkHooks};

mod scripted;

use scripted::Page;

/// `watch(socket)` logs what happens to it.
const WATCH: &str = "window.watch = (socket) => {
    socket.onopen = () => log('open ' + socket.readyState);
    socket.onerror = () => log('error ' + socket.readyState);
    socket.onmessage = (e) => log(e.data);
    socket.onclose = (e) => log(['close', socket.readyState, e.code, e.reason, e.wasClean].join());
    return window.socket = socket;
};
const thrown = (f) => { try { f(); return 'none'; } catch (e) { return e.name; } };";

fn open(script: &str) -> Page {
    let page = Page::new(&format!("{WATCH} {script}"));
    page.settle();
    page
}

/// A page whose socket is open, and the server's end.
fn opened() -> (Page, NetworkEnd) {
    let page = open("watch(new WebSocket('wss://server.test/x'));");
    let end = page.sockets.accept(0, None, &[]);
    assert_eq!(page.out(), "open 1");
    (page, end)
}

fn text(text: &str) -> SocketMessage {
    SocketMessage::Text(text.to_owned())
}

fn close(code: u16, reason: &str) -> CloseReason {
    Some((code, reason.to_owned()))
}

fn to_send(end: &NetworkEnd) -> Option<ToSend> {
    match end.poll_send(&Context::from_waker(Waker::noop())) {
        Poll::Ready(next) => {
            if let ToSend::Message(message) = &next {
                end.sent(message.len());
            }
            Some(next)
        }
        Poll::Pending => None,
    }
}

fn has_room(end: &NetworkEnd) -> bool {
    end.poll_room(&Context::from_waker(Waker::noop()))
        .is_ready()
}

/// The value of header `name` of handshake `index`.
fn header(page: &Page, index: usize, name: &str) -> Option<String> {
    let requests = page.sockets.requests();
    let value = requests[index].request.headers.get(name)?;
    Some(String::from_utf8_lossy(&value).into_owned())
}

#[test]
fn messages_go_both_ways() {
    let page = open(
        "watch(new WebSocket('wss://server.test/x?a=1', ['one', 'two']));
        log([socket.readyState, socket.url, socket.protocol, socket.extensions, socket.binaryType,
            socket.bufferedAmount].join());
        log(thrown(() => socket.send('early')));",
    );
    assert_eq!(
        page.out(),
        "0,wss://server.test/x?a=1,,,blob,0|InvalidStateError"
    );
    let asked = &page.sockets.requests()[0];
    assert_eq!(asked.request.url.as_str(), "https://server.test/x?a=1");
    assert_eq!(asked.request.method, "GET");
    assert_eq!(asked.protocols, ["one", "two"]);
    assert_eq!(header(&page, 0, "origin").unwrap(), "https://page.test");
    assert_eq!(header(&page, 0, "sec-fetch-mode").unwrap(), "websocket");
    assert_eq!(header(&page, 0, "sec-fetch-site").unwrap(), "cross-site");
    assert_eq!(header(&page, 0, "referer"), None);
    assert!(!page.document.is_loading().unwrap());

    let end = page.sockets.accept(0, Some("two"), &[]);
    // What comes at once waits for the event.
    end.push(text("hello"));
    page.eval(
        "socket.addEventListener('message', (e) => log([e.type, e.origin, e.isTrusted, e.lastEventId,
            e instanceof MessageEvent, e.source, e.ports.length].join()))",
    );
    // (As with all objects outside the document, `onmessage` runs after the listeners.)
    assert_eq!(
        page.out(),
        "open 1|message,wss://server.test,true,,true,,0|hello"
    );
    assert_eq!(page.eval("socket.protocol"), "two");

    page.eval(
        "socket.send('h\\u00e9 \\ud800'); socket.send(new Uint8Array([1, 2, 3]).subarray(1));
        socket.send(new Uint16Array([513]).buffer); socket.send(new Blob(['blob'])); socket.send(''); socket.send(7);
        socket.send(new DataView(new ArrayBuffer(3), 2));",
    );
    assert_eq!(page.eval("socket.bufferedAmount"), "17");
    let expected = [
        text("h\u{e9} \u{fffd}"),
        SocketMessage::Binary(vec![2, 3]),
        SocketMessage::Binary(vec![1, 2]),
        SocketMessage::Binary(b"blob".to_vec()),
        text(""),
        text("7"),
        SocketMessage::Binary(vec![0]),
    ];
    for message in expected {
        assert_eq!(to_send(&end), Some(ToSend::Message(message)));
    }
    assert_eq!(to_send(&end), None);
    assert_eq!(page.eval("socket.bufferedAmount"), "0");
}

#[test]
fn bytes_come_as_a_blob_or_a_buffer() {
    let (page, end) = opened();
    page.eval(
        "socket.onmessage = (e) => {
            if (e.data instanceof Blob) e.data.arrayBuffer().then((b) => log('blob ' + e.data.size + ' ' + new Uint8Array(b)));
            else log([e.data.constructor.name, new Uint8Array(e.data)].join(' '));
        };",
    );
    end.push(SocketMessage::Binary(vec![0, 255]));
    assert_eq!(page.out(), "blob 2 0,255");
    page.eval("socket.binaryType = 'arraybuffer'; socket.binaryType = 'nothing';");
    end.push(SocketMessage::Binary(vec![1, 2]));
    assert_eq!(page.out(), "ArrayBuffer 1,2");
    assert_eq!(page.eval("socket.binaryType"), "arraybuffer");
}

#[test]
fn the_interface_is_that_of_the_standard() {
    let page = open(
        "log([() => new WebSocket(), () => WebSocket('ws://a'), () => new WebSocket('ws://['),
            () => new WebSocket('ftp://a.test'), () => new WebSocket('wss://a.test/#'),
            () => new WebSocket('wss://a.test', 'a b'), () => new WebSocket('wss://a.test', ''),
            () => new WebSocket('wss://a.test', ['x', 'x'])].map(thrown).join());
        log([WebSocket.CONNECTING, WebSocket.OPEN, WebSocket.CLOSING, WebSocket.CLOSED, WebSocket.prototype.CLOSED].join());
        log([new WebSocket('chat').url, new WebSocket('https://b.test').url].join());
        const s = watch(new WebSocket('wss://c.test'));
        log([s, 'onclose' in s, typeof CloseEvent].join());
        const e = new CloseEvent('close', { code: 4000, reason: 'r', wasClean: true });
        log([e, e.code, e.reason, e.wasClean, e.type, new CloseEvent('x').code].join());",
    );
    assert_eq!(
        page.out(),
        "TypeError,TypeError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError\
        |0,1,2,3,3|wss://page.test/dir/chat,wss://b.test/|[object WebSocket],true,function\
        |[object CloseEvent],4000,r,true,close,0"
    );
}

#[test]
fn the_page_closes_it() {
    let (page, end) = opened();
    page.eval(
        "log([() => socket.close(1001), () => socket.close(5000), () => socket.close(NaN), () => socket.close(1000, 'x'.repeat(124)),
            () => socket.close(3000, '\\u00e9'.repeat(62))].map(thrown).join());
        socket.send('last'); socket.close(3000, 'bye'); socket.close(); socket.send('late');
        log([socket.readyState, socket.bufferedAmount].join());",
    );
    assert_eq!(
        page.out(),
        "InvalidAccessError,InvalidAccessError,InvalidAccessError,SyntaxError,SyntaxError|2,8"
    );
    end.push(text("nobody listens"));
    assert_eq!(to_send(&end), Some(ToSend::Message(text("last"))));
    assert_eq!(to_send(&end), Some(ToSend::Close(close(3000, "bye"))));
    assert_eq!(page.out(), "");
    end.end(SocketEnd::clean(close(3000, "ok")));
    assert_eq!(page.out(), "close,3,3000,ok,true");
    assert_eq!(page.eval("socket.bufferedAmount"), "4");
    assert!(!page.document.is_receiving().unwrap());
}

#[test]
fn the_server_closes_it() {
    let (page, end) = opened();
    end.push(text("a"));
    end.push(text("b"));
    end.end(SocketEnd::clean(None));
    assert_eq!(page.out(), "a|b|close,3,1005,,true");
    // Closing it then does nothing.
    page.eval("socket.close(); socket.send('x');");
    assert_eq!(page.out(), "");

    let (page, end) = opened();
    page.eval("socket.send('never')");
    drop(end);
    assert_eq!(page.out(), "error 3|close,3,1006,,false");
    assert_eq!(page.eval("socket.bufferedAmount"), "5");
}

#[test]
fn a_socket_that_does_not_open_says_no_more_than_that() {
    let answers: [fn(&Page); 5] = [
        |page| {
            page.sockets.fail(
                0,
                NetworkError::new(NetworkErrorKind::Transport, "no route"),
            )
        },
        |page| {
            let refused = NetworkErrorKind::Address(AddressKind::Loopback);
            page.sockets.fail(0, NetworkError::new(refused, "at home"));
        },
        |page| page.sockets.refuse(0, 200, &[]),
        |page| {
            page.sockets
                .refuse(0, 302, &[("Location", "https://server.test/y")])
        },
        // It chose no protocol, although there were some.
        |page| drop(page.sockets.accept(0, None, &[])),
    ];
    for answer in answers {
        let page = open("watch(new WebSocket('wss://server.test/x', 'p'));");
        answer(&page);
        assert_eq!(page.out(), "error 3|close,3,1006,,false");
        assert_eq!(page.sockets.requests().len(), 1);
        assert!(!page.document.is_receiving().unwrap());
    }
}

#[test]
fn a_socket_can_be_closed_before_it_is_open() {
    let page = open(
        "watch(new WebSocket('wss://server.test/x')); socket.close(); socket.close(4000);
        log(socket.readyState);",
    );
    assert_eq!(page.out(), "2|error 3|close,3,1006,,false");
    assert!(!page.sockets.is_open(0));
}

#[test]
fn every_message_is_a_task_of_its_own() {
    let (page, end) = opened();
    page.eval(
        "socket.onmessage = (e) => { log(e.data); Promise.resolve().then(() => log('after ' + e.data));
            if (e.data === '1') throw new Error('one listener');
            if (e.data === '2') socket.close(); };",
    );
    let woken = page.woken.load(Ordering::Relaxed);
    end.push(text("1"));
    end.push(text("2"));
    end.push(text("3"));
    assert_eq!(page.woken.load(Ordering::Relaxed), woken + 1);
    // The page closed it, so the third is not for it.
    assert_eq!(page.out(), "1|after 1|2|after 2");
}

#[test]
fn a_silent_socket_costs_no_time() {
    let (page, _end) = opened();
    assert_eq!(page.document.next_wake().unwrap(), None);
    assert!(!page.document.is_loading().unwrap());
    assert!(page.document.is_receiving().unwrap());
}

#[test]
fn a_page_that_works_holds_the_server_back() {
    let (page, end) = opened();
    page.eval("window.sum = 0; socket.onmessage = (e) => { sum += e.data.length; };");
    let piece = "x".repeat(MAX_WAITING_BYTES / 4);
    let mut count = 0;
    while has_room(&end) {
        end.push(text(&piece));
        count += 1;
    }
    assert_eq!(count, 4);
    page.settle();
    assert!(has_room(&end));
    assert_eq!(page.eval("sum"), (4 * piece.len()).to_string());
}

#[test]
fn too_much_to_send_ends_a_socket() {
    let (page, end) = opened();
    let megabytes = MAX_UNSENT_BYTES / (1024 * 1024);
    page.eval(&format!(
        "const mega = new Uint8Array(1048576); for (let i = 0; i < {megabytes}; i++) socket.send(mega);"
    ));
    assert_eq!(page.out(), "error 3|close,3,1006,,false");
    assert!(end.is_over());
}

#[test]
fn what_waits_counts_as_memory_of_the_page() {
    let source = format!("<script>{WATCH} watch(new WebSocket('wss://server.test/x'));</script>");
    let limits = ResourceLimits {
        script_memory_bytes: 16 * 1024 * 1024,
        page_memory_bytes: 16 * 1024 * 1024,
        ..ResourceLimits::default()
    };
    let page = Page::with(&source, limits);
    page.settle();
    let end = page.sockets.accept(0, None, &[]);
    assert_eq!(page.out(), "open 1");
    let _ = page.document.evaluate(
        "const mega = new Uint8Array(1048576); for (let i = 0; i < 40; i++) socket.send(mega);",
    );
    // Its scripts are stopped, and the connection is closed.
    let _ = page.document.tick(std::time::Duration::from_millis(1));
    assert!(end.is_over());
}

#[test]
fn a_document_has_only_so_many_sockets() {
    let page = open(
        "window.all = []; for (let i = 0; i < 65; i++) all.push(new WebSocket('wss://s' + i + '.test'));
        watch(all[64]);",
    );
    assert_eq!(page.sockets.requests().len(), 64);
    assert_eq!(page.out(), "error 3|close,3,1006,,false");
    page.eval("all[3].close(); watch(new WebSocket('wss://again.test'));");
    page.settle();
    assert_eq!(page.sockets.requests().len(), 65);
}

#[test]
fn handshakes_with_one_server_take_turns() {
    let page = open(
        "for (const url of ['wss://a.test/1', 'wss://a.test:443/2', 'wss://b.test/3', 'wss://a.test:444/4']) new WebSocket(url);",
    );
    let paths = || {
        let requests = page.sockets.requests();
        let paths = requests.iter().map(|one| one.request.url.path().to_owned());
        paths.collect::<Vec<_>>().join(" ")
    };
    assert_eq!(paths(), "/1 /3 /4");
    page.sockets.refuse(0, 500, &[]);
    page.settle();
    assert_eq!(paths(), "/1 /3 /4 /2");
}

#[test]
fn closing_the_document_closes_its_sockets() {
    let (page, end) = opened();
    let sockets = page.sockets.clone();
    page.eval("new WebSocket('wss://other.test')");
    page.settle();
    assert!(sockets.is_open(1));
    drop(page);
    // (Its thread ends on its own.)
    for _ in 0..1000 {
        if end.is_over() && !sockets.is_open(1) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(end.is_over());
    assert_eq!(to_send(&end), Some(ToSend::Close(close(1001, ""))));
    assert!(!sockets.is_open(1));
}

/// Loads a page with `config` and `response` and one socket to `url`, and says how many
/// handshakes there were.
fn handshakes(url: &str, config: FetchConfig, response: &DocumentResponse) -> (Page, usize) {
    let source = format!("<script>{WATCH} watch(new WebSocket('{url}'));</script>");
    let limits = ResourceLimits::default();
    let page = Page::load(scripted::engine(), &source, limits, Some(config), response);
    page.settle();
    let count = page.sockets.requests().len();
    if count == 0 {
        assert_eq!(page.out(), "error 3|close,3,1006,,false", "{url}");
    }
    (page, count)
}

#[test]
fn the_checks_of_fetch_are_those_of_sockets() {
    let policy = |value: &str| {
        let headers = vec![("Content-Security-Policy".to_owned(), value.to_owned())];
        DocumentResponse::new(200, headers)
    };
    let none = DocumentResponse::default();
    let count = |url: &str, response: &DocumentResponse| {
        handshakes(url, FetchConfig::default(), response).1
    };
    assert_eq!(count("wss://server.test", &none), 1);
    // Mixed content, and a port that is not for the web.
    assert_eq!(count("ws://server.test", &none), 0);
    assert_eq!(count("wss://server.test:25", &none), 0);
    assert_eq!(count("wss://server.test", &policy("connect-src 'self'")), 0);
    assert_eq!(count("wss://page.test", &policy("connect-src 'self'")), 1);
    let source = policy("connect-src wss://server.test");
    assert_eq!(count("wss://server.test", &source), 1);
    assert_eq!(count("wss://other.test", &source), 0);
    let upgrade = policy("upgrade-insecure-requests");
    let (page, _) = handshakes("ws://server.test", FetchConfig::default(), &upgrade);
    let url = page.sockets.requests()[0].request.url.clone();
    assert_eq!(url.as_str(), "https://server.test/");
}

#[test]
fn sockets_do_not_reach_the_local_network() {
    let config = |allows: bool| FetchConfig {
        policy: ResourcePolicy {
            private_networks: Some(Arc::new(PrivateNetworkRule {
                sites: allows.then(|| "page.test".to_owned()).into_iter().collect(),
                hint: String::new(),
            })),
            ..ResourcePolicy::default()
        },
        ..FetchConfig::default()
    };
    let public = DocumentResponse::default().with_address(Some(AddressKind::Public));
    let count = |url: &str, allows| handshakes(url, config(allows), &public).1;
    assert_eq!(count("wss://127.0.0.1", false), 0);
    assert_eq!(count("ws://localhost", false), 0);
    assert_eq!(count("wss://192.168.1.1", false), 0);
    assert_eq!(count("wss://127.0.0.1", true), 1);
    // A name is looked up by the transport, which is told what it may connect to.
    let (page, _) = handshakes("wss://server.test", config(false), &public);
    let nearest = page.sockets.requests()[0].request.nearest;
    assert_eq!(nearest, AddressKind::Public);
}

#[test]
fn cookies_go_with_a_handshake_and_come_with_its_answer() {
    let jar = shared_jar();
    let config = FetchConfig {
        cookies: Some(Arc::new(jar.clone())),
        ..FetchConfig::default()
    };
    let none = DocumentResponse::default();
    let (page, _) = handshakes("wss://page.test/x", config, &none);
    assert_eq!(header(&page, 0, "cookie"), None);
    let _end = page
        .sockets
        .accept(0, None, &[("Set-Cookie", "a=1; Secure; SameSite=Strict")]);
    assert_eq!(page.out(), "open 1");
    page.eval("new WebSocket('wss://page.test/y'); new WebSocket('wss://server.test')");
    page.settle();
    assert_eq!(header(&page, 1, "cookie").unwrap(), "a=1");
    assert_eq!(header(&page, 2, "cookie"), None);
}

#[test]
fn without_a_transport_sockets_fail() {
    let load = |engine: HtmlEngine| -> Document {
        let source = format!(
            "<script>window.out = []; const log = (what) => out.push(what); {WATCH} watch(new WebSocket('wss://a.test'));</script>"
        );
        let policy = bmux_html::models::PagePolicy::default();
        engine
            .load(&source, Some("https://page.test/"), policy)
            .unwrap()
    };
    let document = load(scripted::engine().with_network(NetworkHooks::default()));
    document.tick(std::time::Duration::from_millis(1)).unwrap();
    let out = document.evaluate("out.join('|')").unwrap();
    assert_eq!(out, "error 3|close,3,1006,,false");
}
