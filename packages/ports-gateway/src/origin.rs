//! Requests other sites' pages make, kept from the apps.
//!
//! Browsers let any page send requests to `*.localhost`: a `fetch` in
//! `no-cors` mode, a form posted into a frame, a WebSocket. Through the
//! gateway those reach apps on this machine and on every saved host, so a
//! router refuses them ([`cross_site`], [`refused`]) unless the page that
//! made them is one of the apps' own:
//!
//! * a top-level page load (`Sec-Fetch-Mode: navigate` with
//!   `Sec-Fetch-Dest: document`) is let through whatever its method and
//!   origin: a link followed, or an OAuth provider posting its answer back
//!   (`response_mode=form_post`);
//! * any other request with an `Origin` is let through only when that origin's host
//!   is one the router trusts (`localhost`, `*.localhost`, a loopback
//!   address, or the router's network names); `Origin: null` (a sandboxed
//!   page, a redirect across sites) never is;
//! * a request without one is let through unless the browser says another
//!   site made it (`Sec-Fetch-Site: cross-site` or `same-site`) and it isn't
//!   a navigation by `GET` or `HEAD`, or its `Referer` names a trusted host.
//!
//! [`Screen`] applies the same to every later request on a kept-alive
//! connection.
//!
//! Requests from programs that aren't browsers (`curl`, CLIs, other
//! servers) name neither and pass. The check keys on the origin's host, not
//! on `Sec-Fetch-Site`: `localhost` is not on the Public Suffix List, so a
//! browser calls two `*.localhost` apps cross-site even though they are
//! both this machine's.

use std::net::IpAddr;

/// `host` without a port, brackets or a trailing dot, lowercase.
fn bare(host: &str) -> String {
    let host = host.trim();
    let host = host.strip_prefix('[').map_or_else(
        || {
            if host.matches(':').count() == 1 {
                host.split(':').next().unwrap_or(host)
            } else {
                host
            }
        },
        |rest| rest.split_once(']').map_or(rest, |(address, _)| address),
    );
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether `host` (with or without a port) is this machine by name:
/// `localhost`, a name under it, or a loopback address.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let host = bare(host);
    host == "localhost"
        || host.ends_with(".localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// The host of a URL or origin (`http://a.localhost:1355/x` is
/// `a.localhost`), lowercase; `None` for an opaque one.
fn url_host(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = bare(authority);
    (!host.is_empty()).then_some(host)
}

/// Whether the request `head` was made by another site's page, by the
/// rules in the [module documentation](self); `trusted` says which hosts'
/// pages are the apps' own.
#[must_use]
pub fn cross_site(head: &[u8], trusted: &dyn Fn(&str) -> bool) -> bool {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(request.parse(head), Ok(httparse::Status::Complete(_))) {
        return false;
    }
    let value = |name: &str| {
        request
            .headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(name))
            .map(|header| String::from_utf8_lossy(header.value).trim().to_owned())
    };
    let is =
        |name: &str, wanted: &str| value(name).is_some_and(|got| got.eq_ignore_ascii_case(wanted));
    // A top-level page load (a link followed, a form posted, an OAuth
    // provider's `form_post` callback) is what a person does: it passes,
    // whatever site it came from.
    let top_level = is("sec-fetch-mode", "navigate") && is("sec-fetch-dest", "document");
    if let Some(origin) = value("origin") {
        // `null`: a sandboxed page or a redirect across sites, never one
        // of the apps' own pages.
        return match url_host(&origin) {
            None => true,
            Some(_) if top_level => false,
            Some(host) => !trusted(&host),
        };
    }
    if top_level {
        return false;
    }
    let site = value("sec-fetch-site").unwrap_or_default();
    if !(site.eq_ignore_ascii_case("cross-site") || site.eq_ignore_ascii_case("same-site")) {
        return false;
    }
    let method = request.method.unwrap_or("");
    let navigation =
        value("sec-fetch-mode").is_some_and(|mode| mode.eq_ignore_ascii_case("navigate"));
    if navigation && (method == "GET" || method == "HEAD") {
        return false;
    }
    !value("referer")
        .and_then(|referer| url_host(&referer))
        .is_some_and(|host| trusted(&host))
}

/// What a gateway's kept-alive stream to an app does to each request on it.
///
/// As [`crate::http1::Rules`]: one another site's page made ([`cross_site`])
/// ends the connection (its first request was answered `403` already, so a
/// later one only gets there on a connection that page reused); the others
/// pass, rewritten to name `client` ([`bmux_ports_model::forwarded`]) when
/// it is another machine's.
pub struct Screen {
    trusted: Box<dyn Fn(&str) -> bool + Send>,
    client: Option<std::net::IpAddr>,
}

impl Screen {
    /// Requests from pages on hosts `trusted` says are the apps' own, named
    /// as from `client` when given.
    pub fn new(
        trusted: impl Fn(&str) -> bool + Send + 'static,
        client: Option<std::net::IpAddr>,
    ) -> Self {
        Self {
            trusted: Box::new(trusted),
            client,
        }
    }
}

impl crate::http1::Rules for Screen {
    fn request(&mut self, head: &[u8]) -> crate::http1::Verdict {
        use crate::http1::Verdict;
        if cross_site(head, &*self.trusted) {
            return Verdict::Refuse;
        }
        let Some(client) = self.client else {
            return Verdict::Forward(head.to_vec());
        };
        let forwarded = bmux_ports_model::forwarded::Forwarded {
            client,
            proto: "http",
            close: false,
            drop: &[],
        };
        bmux_ports_model::forwarded::rewrite_request(head, &forwarded)
            .map_or(Verdict::Refuse, Verdict::Forward)
    }
}

/// The answer to a request [`cross_site`] refuses.
#[must_use]
pub fn refused() -> Vec<u8> {
    crate::page(
        403,
        "Blocked a request from another site",
        "<p>A page on another site sent this request. The gateway passes requests \
         only from the apps' own pages (<code>*.localhost</code>), pages you open, \
         and programs that aren't browsers.</p>",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(host: &str) -> bool {
        is_loopback_host(host)
    }

    fn crossed(extra: &str) -> bool {
        crossed_with("POST", extra)
    }

    fn crossed_with(method: &str, extra: &str) -> bool {
        let head = format!("{method} /x HTTP/1.1\r\nHost: api.localhost:1355\r\n{extra}\r\n");
        cross_site(head.as_bytes(), &local)
    }

    #[test]
    fn only_the_apps_own_pages_links_and_programs_pass() {
        // Programs, and the apps' own pages.
        assert!(!crossed(""));
        assert!(!crossed("Origin: http://api.localhost:1355\r\n"));
        assert!(!crossed("Origin: http://web.desk.localhost:1355\r\n"));
        assert!(!crossed("Origin: http://localhost:3000\r\n"));
        assert!(!crossed("Origin: http://127.0.0.1:8080\r\n"));
        assert!(!crossed("Origin: http://[::1]:8080\r\n"));
        assert!(!crossed(
            "Sec-Fetch-Site: cross-site\r\nReferer: http://web.localhost:1355/\r\n"
        ));
        // Other sites' pages.
        assert!(crossed("Origin: https://evil.example\r\n"));
        assert!(crossed("Origin: https://localhost.evil.example\r\n"));
        assert!(crossed("Origin: null\r\n"));
        assert!(crossed(
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: no-cors\r\n"
        ));
        assert!(crossed_with(
            "GET",
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: no-cors\r\nReferer: https://evil.example/\r\n"
        ));
        assert!(crossed_with(
            "GET",
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: websocket\r\nOrigin: https://evil.example\r\n"
        ));
        // A link followed from anywhere.
        assert!(!crossed_with(
            "GET",
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n"
        ));
        assert!(crossed(
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n"
        ));
        // A top-level form post from another site (an OAuth provider's
        // `form_post`), with its Origin: a page load, so it passes.
        assert!(!crossed(
            "Origin: https://appleid.apple.com\r\nSec-Fetch-Site: cross-site\r\n\
             Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n"
        ));
        assert!(!crossed(
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n"
        ));
        // Not into a frame, not with Origin null, not as a fetch.
        assert!(crossed(
            "Origin: https://evil.example\r\nSec-Fetch-Site: cross-site\r\n\
             Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: iframe\r\n"
        ));
        assert!(crossed(
            "Origin: null\r\nSec-Fetch-Site: cross-site\r\n\
             Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n"
        ));
        assert!(crossed(
            "Origin: https://evil.example\r\nSec-Fetch-Site: cross-site\r\n\
             Sec-Fetch-Mode: cors\r\nSec-Fetch-Dest: empty\r\n"
        ));
    }

    #[test]
    fn loopback_hosts_are_this_machine_by_name() {
        for host in [
            "localhost",
            "LOCALHOST:1355",
            "api.localhost",
            "api.localhost.",
            "127.0.0.1",
            "127.1.2.3:80",
            "[::1]:1355",
            "::1",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "evil.example",
            "localhost.evil.example",
            "192.168.1.2",
            "[::2]",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }
}
