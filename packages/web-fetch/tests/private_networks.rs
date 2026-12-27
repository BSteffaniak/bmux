//! Scripts of pages ask no address that is nearer than their page's.

mod common;

use std::sync::Arc;

use bmux_web_fetch::loopback::LoopbackNetwork;
use bmux_web_fetch::page::{PageFetcher, ScriptRequest};
use bmux_web_fetch::{
    AddressKind, Destination, FetchClient, FetchConfig, HttpRequest, HttpResponse, NetworkError,
    NetworkErrorKind, PrivateNetworkRule, StaticHost, block_on,
};

/// A network with one host per kind of address, which only a connection finds out.
#[derive(Clone)]
struct Net {
    seen: LoopbackNetwork,
}

fn kind_of(host: &str) -> AddressKind {
    match host {
        "nas.test" | "10.0.0.2" | "10.0.0.3" => AddressKind::Private,
        "me.test" | "localhost" | "127.0.0.1" => AddressKind::Loopback,
        _ => AddressKind::Public,
    }
}

impl bmux_web_fetch::BlockingTransport for Net {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let kind = kind_of(request.url.hostname());
        if kind < request.nearest {
            return Err(NetworkError::new(NetworkErrorKind::Address(kind), "no"));
        }
        let mut response = self.seen.send_blocking(request)?;
        response.address = Some(kind);
        Ok(response)
    }
}

fn rule(sites: &[&str]) -> Option<Arc<PrivateNetworkRule>> {
    Some(Arc::new(PrivateNetworkRule {
        sites: sites.iter().map(ToString::to_string).collect(),
        hint: "Allow HOST.".to_owned(),
    }))
}

struct Page {
    net: Net,
    page: PageFetcher<Net>,
}

impl Page {
    fn new(url: &str, address: Option<AddressKind>, rule: Option<Arc<PrivateNetworkRule>>) -> Self {
        let seen = LoopbackNetwork::new();
        for host in [
            "nas.test",
            "me.test",
            "far.test",
            "localhost",
            "127.0.0.1",
            "10.0.0.3",
        ] {
            let origin = format!("http://{host}");
            let open = ("Access-Control-Allow-Origin", "*");
            let allows = ("Access-Control-Allow-Headers", "x-a");
            seen.serve(&origin, "/", 200, &[open, allows], b"here");
            seen.serve(&format!("https://{host}"), "/", 200, &[open], b"here");
            for (path, to) in [("/me", "http://me.test/"), ("/local", "http://127.0.0.1/")] {
                seen.serve(&origin, path, 302, &[open, ("Location", to)], b"");
            }
        }
        let net = Net { seen };
        let mut config = FetchConfig::default();
        config.policy.private_networks = rule;
        let mut client = FetchClient::new(common::url(url));
        client.address = address;
        let host = Arc::new(StaticHost::default());
        let page = PageFetcher::new(net.clone(), host, config, client);
        Self { net, page }
    }

    fn ask(&self, url: &str) -> Result<Vec<u8>, NetworkError> {
        self.page
            .fetch_script(&ScriptRequest::get(url))
            .map(|response| response.body)
    }

    /// Asks for `url` and sees that nothing was sent to its host.
    fn refused(&self, url: &str, kind: AddressKind) -> String {
        self.net.seen.clear_log();
        let error = self.ask(url).unwrap_err();
        assert_eq!(
            error.kind,
            NetworkErrorKind::Address(kind),
            "{url}: {error}"
        );
        let sent = self.net.seen.requests();
        assert!(
            sent.iter().all(|one| kind_of(one.url.hostname()) > kind),
            "{url}: {sent:?}"
        );
        error.message
    }
}

#[test]
fn pages_of_the_internet_do_not_reach_nearer_addresses() {
    let page = Page::new("http://far.test/", Some(AddressKind::Public), rule(&[]));
    assert_eq!(page.ask("http://far.test/").unwrap(), b"here");
    assert_eq!(
        page.refused("http://nas.test/", AddressKind::Private),
        "nas.test is in the local network, which scripts of pages from the internet may not ask. \
         Allow far.test."
    );
    page.refused("http://me.test/", AddressKind::Loopback);
    page.refused("http://localhost/", AddressKind::Loopback);
    page.refused("http://a.localhost/", AddressKind::Loopback);
    page.refused("http://0.0.0.0/", AddressKind::Loopback);
    page.refused("http://[::ffff:127.0.0.1]/", AddressKind::Loopback);
    // Redirects are asked again, for a name and for an address.
    page.refused("http://far.test/me", AddressKind::Loopback);
    page.refused("http://far.test/local", AddressKind::Loopback);
}

#[test]
fn preflights_and_opaque_requests_follow_the_rule_too() {
    let page = Page::new("http://far.test/", None, rule(&[]));
    let mut request = ScriptRequest::get("http://nas.test/");
    request.headers = vec![("x-a".to_owned(), "1".to_owned())];
    let error = page.page.fetch_script(&request).unwrap_err();
    assert_eq!(error.kind, NetworkErrorKind::Address(AddressKind::Private));
    let mut request = ScriptRequest::get("http://nas.test/");
    request.mode = bmux_web_fetch::Mode::NoCors;
    let error = page.page.fetch_script(&request).unwrap_err();
    assert_eq!(error.kind, NetworkErrorKind::Address(AddressKind::Private));
    assert!(page.net.seen.requests().is_empty());
}

#[test]
fn pages_of_a_private_network_reach_it_but_not_this_computer() {
    // As in a tailnet or a company: pages and services in one network.
    for (url, address) in [
        ("http://nas.test/", Some(AddressKind::Private)),
        ("http://10.0.0.2/", None),
    ] {
        let page = Page::new(url, address, rule(&[]));
        assert_eq!(page.ask("http://nas.test/").unwrap(), b"here");
        assert_eq!(page.ask("http://10.0.0.3/").unwrap(), b"here");
        assert_eq!(page.ask("http://far.test/").unwrap(), b"here");
        page.refused("http://me.test/", AddressKind::Loopback);
        page.refused("http://nas.test/local", AddressKind::Loopback);
    }
}

#[test]
fn pages_of_this_computer_reach_everything() {
    for url in ["http://localhost/", "http://127.0.0.1/", "file:///a.html"] {
        let page = Page::new(url, None, rule(&[]));
        for target in [
            "http://localhost/",
            "http://127.0.0.1/",
            "https://me.test/",
            "https://nas.test/",
            "https://far.test/",
        ] {
            assert_eq!(page.ask(target).unwrap(), b"here", "{url} {target}");
        }
    }
}

#[test]
fn exceptions_and_no_rule_let_pages_through() {
    for rule in [rule(&["far.test"]), None] {
        let page = Page::new("http://far.test/", Some(AddressKind::Public), rule);
        for url in [
            "http://nas.test/",
            "http://localhost/",
            "http://far.test/local",
        ] {
            assert_eq!(page.ask(url).unwrap(), b"here", "{url}");
        }
    }
    let page = Page::new("http://far.test/", None, rule(&["other.test"]));
    page.refused("http://nas.test/", AddressKind::Private);
}

#[test]
fn elements_are_not_part_of_the_rule() {
    let page = Page::new("http://far.test/", Some(AddressKind::Public), rule(&[]));
    page.page
        .fetch_asset("http://nas.test/", Destination::Image)
        .unwrap();
}

#[test]
fn a_refused_event_stream_may_ask_again_as_one_that_nobody_answers() {
    let page = Page::new("http://far.test/", Some(AddressKind::Public), rule(&[]));
    // Whether it is final shows to the page.
    let is_final = |url: &str| {
        let opened = page
            .page
            .open_events(page.page.fetcher().as_async(), url, true, "");
        block_on(opened).map(drop).unwrap_err().is_final
    };
    for url in [
        "http://nas.test/",
        "http://me.test/",
        "http://localhost/",
        "http://nobody.test/",
    ] {
        assert!(!is_final(url), "{url}");
    }
}
