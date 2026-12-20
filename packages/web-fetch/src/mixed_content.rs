//! Mixed Content (W3C Mixed Content Level 2) and `upgrade-insecure-requests` (W3C
//! Upgrade Insecure Requests).

use switchy_url::{HostRef, Url};

use crate::request::{Destination, FetchClient, Initiator, Request};
use crate::site::{is_trustworthy_origin, is_trustworthy_url};

/// "Does settings prohibit mixed security contexts?".
#[must_use]
pub fn prohibits_mixed_content(client: &FetchClient) -> bool {
    client
        .prohibits_mixed_content
        .unwrap_or_else(|| is_trustworthy_origin(&client.origin))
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

    use super::{should_block_request, upgrade_mixed_content, upgrade_url};
    use crate::request::{Destination, FetchClient, Request};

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
