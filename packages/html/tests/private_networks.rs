//! Scripts of pages that came from the internet do not reach the local network, and learn
//! nothing about it.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::sync::{Arc, Mutex};

use bmux_html::fetch::{
    AddressKind, AddressRefusal, FetchConfig, NetworkError, NetworkErrorKind, PrivateNetworkRule,
};
use bmux_html::models::{ConsoleMessage, ResourceLimits};
use bmux_html::{ConsoleSink, DocumentResponse};

mod scripted;

use scripted::Page;

/// Logs what a script sees of each way to ask `name`.
const ASK: &str = "window.ask = (url, name) => {
    fetch(url).then(() => log(name + ' fetch'), (e) => log([name, e.name, e.message, e.cause].join()));
    const xhr = new XMLHttpRequest();
    xhr.open('GET', url);
    xhr.onloadend = () => log([name, xhr.readyState, xhr.status, xhr.statusText, xhr.responseText].join());
    xhr.onerror = () => log(name + ' xhr error');
    xhr.send();
    const source = new EventSource(url);
    source.onopen = () => log(name + ' source');
    source.onerror = () => { log(name + ' source ' + source.readyState); source.close(); };
};";

/// What the page's console got.
#[derive(Clone, Default)]
struct Console(Arc<Mutex<Vec<String>>>);

impl ConsoleSink for Console {
    fn message(&self, _: &str, message: &ConsoleMessage) {
        self.0.lock().unwrap().push(message.text.clone());
    }
}

impl Console {
    fn text(&self) -> String {
        self.0.lock().unwrap().join("\n")
    }
}

fn page(address: Option<AddressKind>, has_rule: bool, body: &str) -> (Page, Console) {
    let mut config = FetchConfig::default();
    config.policy.private_networks = has_rule.then(|| {
        Arc::new(PrivateNetworkRule {
            hint: "See the setting for HOST.".to_owned(),
            ..PrivateNetworkRule::default()
        })
    });
    let console = Console::default();
    let page = Page::load(
        scripted::engine().with_console(Arc::new(console.clone())),
        &format!("<script>{ASK}</script>{body}"),
        ResourceLimits::default(),
        Some(config),
        &DocumentResponse::default().with_address(address),
    );
    page.settle();
    (page, console)
}

fn first_refusal(page: &Page) -> Option<AddressRefusal> {
    let first = page
        .document
        .with_page(|page| page.assets.refused_address());
    first.unwrap()
}

fn refusal(site: &str, address: AddressKind) -> Option<AddressRefusal> {
    Some(AddressRefusal {
        site: Some(site.to_owned()),
        address,
    })
}

fn paths(page: &Page) -> Vec<String> {
    let requests = page.net.requests();
    requests.iter().map(|one| one.url.to_string()).collect()
}

#[test]
fn a_page_cannot_tell_a_refusal_from_a_host_that_is_not_there() {
    let (page, console) = page(
        Some(AddressKind::Public),
        true,
        "<script>
            ask('http://127.0.0.1:631/', 'x'); ask('https://nas.test/', 'x');
            ask('https://nobody.test/', 'x');
        </script>",
    );
    // The first was not sent at all. The others say what they may connect to.
    let requests = page.net.requests();
    assert_eq!(requests.len(), 6, "{:?}", paths(&page));
    assert!(
        requests
            .iter()
            .all(|one| one.nearest == AddressKind::Public)
    );
    let refused = page.out();
    assert_eq!(
        first_refusal(&page),
        refusal("page.test", AddressKind::Loopback)
    );
    for (index, one) in requests.iter().enumerate() {
        if one.url.hostname() == "nas.test" {
            let kind = NetworkErrorKind::Address(AddressKind::Private);
            page.net
                .fail_with(index, NetworkError::new(kind, "refused"));
        }
    }
    let refused_after_lookup = page.out();
    for (index, one) in requests.iter().enumerate() {
        if one.url.hostname() == "nobody.test" {
            page.net.fail(index, "nobody.test: no such host");
        }
    }
    let failed = page.out();
    let mut lines: Vec<&str> = failed.split('|').collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "x source 0",
            "x xhr error",
            "x,4,0,,",
            "x,TypeError,Failed to fetch,",
        ]
    );
    for other in [&refused, &refused_after_lookup] {
        let mut others: Vec<&str> = other.split('|').collect();
        others.sort_unstable();
        assert_eq!(others, lines);
    }
    let console = console.text();
    for reason in [
        "127.0.0.1 is on this computer, which scripts of pages from the internet may not ask. \
         See the setting for page.test.",
        "nas.test is in the local network, which",
        "no such host",
    ] {
        assert_eq!(console.matches(reason).count(), 3, "{reason}: {console}");
    }
}

#[test]
fn requests_that_wait_follow_the_rule() {
    let (page, console) = page(Some(AddressKind::Public), true, "");
    let script = "(() => {
        const xhr = new XMLHttpRequest();
        xhr.open('GET', 'http://localhost/', false);
        try { xhr.send(); } catch (e) { return e.name; }
        return xhr.status;
    })()";
    assert_ne!(page.eval(script), "200");
    assert!(console.text().contains("localhost is on this computer"));
    let beacon = "navigator.sendBeacon('http://localhost/', 'a'); 0";
    page.eval(beacon);
    page.settle();
    assert!(page.net.requests().is_empty());
}

#[test]
fn without_the_rule_or_from_this_computer_everything_is_asked() {
    for (address, has_rule) in [
        (Some(AddressKind::Public), false),
        (Some(AddressKind::Loopback), true),
    ] {
        let (page, _) = page(
            address,
            has_rule,
            "<script>ask('http://127.0.0.1/', 'x')</script>",
        );
        let requests = page.net.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(first_refusal(&page), None);
        assert!(
            requests
                .iter()
                .all(|one| one.nearest == AddressKind::Loopback)
        );
    }
}

/// (Only bmux_js has frames.)
#[cfg(feature = "bmux_js")]
#[test]
fn frames_without_a_response_are_from_where_their_page_is() {
    for (address, nearest) in [
        (AddressKind::Public, AddressKind::Public),
        (AddressKind::Private, AddressKind::Private),
        (AddressKind::Loopback, AddressKind::Loopback),
    ] {
        let (page, _) = page(
            Some(address),
            true,
            "<iframe srcdoc=\"<script>fetch('https://nas.test/a')</script>\"></iframe>
            <iframe id='blank'></iframe>
            <script>
                document.getElementById('blank').contentWindow.fetch('https://nas.test/b');
            </script>",
        );
        let requests = page.net.requests();
        assert_eq!(requests.len(), 2, "{:?}", paths(&page));
        for one in &requests {
            assert_eq!(one.nearest, nearest);
        }
    }
}

#[cfg(feature = "bmux_js")]
#[test]
fn a_page_knows_what_was_refused_in_its_frames() {
    let (page, _) = page(
        Some(AddressKind::Public),
        true,
        "<iframe srcdoc=\"<script>for (let i = 0; i < 100; i += 1) fetch('http://127.0.0.1:' + i)</script>\"></iframe>",
    );
    assert_eq!(
        first_refusal(&page),
        refusal("page.test", AddressKind::Loopback)
    );
    assert!(page.net.requests().is_empty());
}

/// The rule goes for scripts in a frame that a script puts in later, too.
#[cfg(feature = "bmux_js")]
#[test]
fn frames_put_in_later_do_not_reach_the_local_network() {
    let (page, _) = page(
        Some(AddressKind::Public),
        true,
        "<body><script>
            addEventListener('load', () => setTimeout(() => {
                const frame = document.createElement('iframe');
                frame.srcdoc = `<script>fetch('http://127.0.0.1:81/').catch((e) => parent.out.push(e.name))<\\/script>`;
                document.body.append(frame);
            }));
        </script></body>",
    );
    assert_eq!(page.out(), "TypeError");
    assert_eq!(
        first_refusal(&page),
        refusal("page.test", AddressKind::Loopback)
    );
    assert!(page.net.requests().is_empty());
}

#[cfg(feature = "bmux_js")]
#[test]
fn a_frame_taken_out_asks_for_nothing() {
    let ask = "const w = window.w;
        w.fetch('https://nas.test/a').catch(() => {});
        try { const xhr = new w.XMLHttpRequest(); xhr.open('GET', 'https://nas.test/b', false); xhr.send(); } catch (e) {}
        try { const xhr = new w.XMLHttpRequest(); xhr.open('GET', 'https://nas.test/c'); xhr.send(); } catch (e) {}
        try { new w.EventSource('https://nas.test/d'); } catch (e) {}
        try { new w.WebSocket('wss://nas.test/e'); } catch (e) {}
        w.navigator.sendBeacon && w.navigator.sendBeacon('https://nas.test/f', 'x');";
    for (removed, asked) in [(false, true), (true, false)] {
        let remove = if removed { "frame.remove();" } else { "" };
        let (page, _) = page(
            Some(AddressKind::Public),
            true,
            &format!(
                "<body><iframe id='frame'></iframe><script>
                    window.w = frame.contentWindow; {remove} {ask}
                </script></body>"
            ),
        );
        assert_eq!(!page.net.requests().is_empty(), asked, "{:?}", paths(&page));
        assert_eq!(!page.sockets.requests().is_empty(), asked);
    }
}
