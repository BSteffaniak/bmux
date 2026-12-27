//! Mixed Content (W3C Mixed Content Level 2) and `upgrade-insecure-requests` (W3C
//! Upgrade Insecure Requests).

use switchy_url::{HostRef, Origin, Url};

use crate::request::{Destination, FetchClient, Initiator, Request};
use crate::site::is_trustworthy_url;

/// "Does settings prohibit mixed security contexts?", for documents from `https:` and in them.
///
/// The standard says so for every potentially trustworthy origin, so also for
/// `http://localhost`, but browsers let such pages ask `http:`, which who develops relies on.
#[must_use]
pub fn prohibits_mixed_content(client: &FetchClient) -> bool {
    client.prohibits_mixed_content.unwrap_or_else(|| {
        is_https(&client.origin)
            || client.creation_url.scheme() == "https"
            || client.ancestor_origins.iter().any(is_https)
    })
}

fn is_https(origin: &Origin) -> bool {
    matches!(origin, Origin::Tuple { scheme, .. } if scheme == "https")
}

fn host_is_ip(url: &Url) -> bool {
    matches!(url.host(), Some(HostRef::Ipv4(_) | HostRef::Ipv6(_)))
}

/// Rewrite `http:` to `https:` (and `ws:` to `wss:`), keeping everything else; port 80
/// becomes the default.
#[must_use]
pub fn upgrade_url(url: &Url) -> Option<Url> {
    let scheme = match url.scheme() {
        "http" => "https",
        "ws" => "wss",
        _ => return None,
    };
    let mut upgraded = url.clone();
    upgraded.set_protocol(scheme);
    if crate::site::explicit_port(&upgraded) == Some(80) {
        upgraded.set_port("");
    }
    (upgraded.scheme() == scheme).then_some(upgraded)
}

/// "Upgrade a mixed content request to a potentially trustworthy URL, if appropriate".
/// Returns whether the request was upgraded.
///
/// # Panics
///
/// Never: a request always has a URL.
pub fn upgrade_mixed_content(request: &mut Request) -> bool {
    let Some(client) = &request.client else {
        return false;
    };
    let url = request.current_url();
    if is_trustworthy_url(url)
        || host_is_ip(url)
        || !prohibits_mixed_content(client)
        || !matches!(
            request.destination,
            Destination::Image | Destination::Audio | Destination::Video
        )
        || (request.destination == Destination::Image && request.initiator == Initiator::ImageSet)
    {
        return false;
    }
    if url.scheme() != "http" {
        return false;
    }
    if let Some(upgraded) = upgrade_url(url) {
        *request.url_list.last_mut().expect("non-empty") = upgraded;
        return true;
    }
    false
}

/// "Should fetching request be blocked as mixed content?".
#[must_use]
pub fn should_block_request(request: &Request) -> bool {
    let Some(client) = &request.client else {
        return false;
    };
    should_block_url(request, client, request.current_url())
}

/// "Should response to request be blocked as mixed content?" (the response's URL).
#[must_use]
pub fn should_block_response(request: &Request, response_url: Option<&Url>) -> bool {
    let (Some(client), Some(url)) = (&request.client, response_url) else {
        return false;
    };
    should_block_url(request, client, url)
}

fn should_block_url(request: &Request, client: &FetchClient, url: &Url) -> bool {
    if is_trustworthy_url(url) || !prohibits_mixed_content(client) {
        return false;
    }
    // Top-level navigations are not mixed content.
    if request.destination == Destination::Document && client.top_level_origin.is_none() {
        return false;
    }
    true
}

/// "Upgrade request to a potentially trustworthy URL, if appropriate"
/// (`upgrade-insecure-requests`). Returns whether the request was upgraded.
///
/// # Panics
///
/// Never: a request always has a URL.
pub fn upgrade_insecure_request(request: &mut Request) -> bool {
    let Some(client) = &request.client else {
        return false;
    };
    let url = request.current_url();
    if !matches!(url.scheme(), "http" | "ws") {
        return false;
    }
    let applies = if request.is_navigation_request() {
        // Only navigations to the client's own host (or hosts recorded in its
        // insecure navigations set) are upgraded.
        let host = url.hostname().to_ascii_lowercase();
        let own = match &client.origin {
            switchy_url::Origin::Tuple { host: h, .. } => h.to_string() == host,
            switchy_url::Origin::Opaque => false,
        };
        client.policy_container.csp_list.upgrade_insecure_requests()
            && (own
                || client
                    .upgrade_insecure_navigations
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(&host)))
    } else {
        client.policy_container.csp_list.upgrade_insecure_requests()
    };
    if !applies {
        return false;
    }
    if let Some(upgraded) = upgrade_url(url) {
        *request.url_list.last_mut().expect("non-empty") = upgraded;
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use switchy_url::Url;

    use super::{
        prohibits_mixed_content, should_block_request, upgrade_mixed_content, upgrade_url,
    };
    use crate::request::{Destination, FetchClient, Request};

    #[test]
    fn only_documents_from_https_and_those_in_them_are_kept_from_http() {
        let client = |url: &str| FetchClient::new(Url::parse(url).unwrap());
        for (url, prohibits) in [
            ("https://a.test/", true),
            ("https://localhost/", true),
            ("http://a.test/", false),
            ("http://localhost:3000/", false),
            ("http://127.0.0.1/", false),
            ("file:///a.html", false),
        ] {
            let client = client(url);
            assert_eq!(prohibits_mixed_content(&client), prohibits, "{url}");
            let request = Request::new(Url::parse("http://b.test/").unwrap()).with_client(client);
            assert_eq!(should_block_request(&request), prohibits, "{url}");
        }
        let mut framed = client("http://localhost:3000/");
        framed.ancestor_origins = vec![client("https://a.test/").origin];
        assert!(prohibits_mixed_content(&framed));
    }

    #[test]
    fn upgrades_and_blocks() {
        let client = FetchClient::new(Url::parse("https://a.test/").unwrap());
        let mut image = Request::new(Url::parse("http://b.test/i.png").unwrap())
            .with_destination(Destination::Image)
            .with_client(client.clone());
        assert!(upgrade_mixed_content(&mut image));
        assert_eq!(image.current_url().as_str(), "https://b.test/i.png");
        let script = Request::new(Url::parse("http://b.test/s.js").unwrap())
            .with_destination(Destination::Script)
            .with_client(client);
        assert!(should_block_request(&script));
        assert_eq!(
            upgrade_url(&Url::parse("http://x.test:80/a").unwrap())
                .unwrap()
                .as_str(),
            "https://x.test/a"
        );
    }
}
