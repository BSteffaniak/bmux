//! Resource policy: which requests a host lets a page make (network access, resource
//! blocking in the style of trowser's reader mode, a custom hook) and the resource
//! limits fetch enforces.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use bmux_html_models::NetworkPolicy;

use crate::address::{AddressKind, PrivateNetworkRule};
use crate::error::{NetworkError, NetworkErrorKind};
use crate::request::{Destination, Request};
use crate::site::{is_http_scheme, schemelessly_same_site};

/// Which hosts network requests may reach.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetworkAccess {
    /// Every host.
    #[default]
    Any,
    /// No network request (`http(s)`) is made.
    Deny,
    /// Only these hosts (ASCII case-insensitive).
    Hosts(BTreeSet<String>),
}

impl From<&NetworkPolicy> for NetworkAccess {
    /// `Deny` denies; `Allow` with no hosts permits every host; otherwise the hosts.
    fn from(policy: &NetworkPolicy) -> Self {
        match policy {
            NetworkPolicy::Deny => Self::Deny,
            NetworkPolicy::Allow { hosts } if hosts.is_empty() => Self::Any,
            NetworkPolicy::Allow { hosts } => {
                Self::Hosts(hosts.iter().map(|h| h.to_ascii_lowercase()).collect())
            }
        }
    }
}

impl NetworkAccess {
    /// Whether a request to `host` is permitted.
    #[must_use]
    pub fn permits_host(&self, host: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Deny => false,
            Self::Hosts(hosts) => hosts.contains(&host.to_ascii_lowercase()),
        }
    }
}

/// Kinds of subresources a host may block (as trowser's lightweight modes do).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResourceBlocking {
    /// Images.
    pub images: bool,
    /// Audio, video and text tracks.
    pub media: bool,
    /// Fonts.
    pub fonts: bool,
    /// Stylesheets.
    pub stylesheets: bool,
    /// Scripts and workers.
    pub scripts: bool,
    /// Frames and embedded objects.
    pub frames: bool,
    /// Requests whose site differs from the top-level document's.
    pub third_party: bool,
}

/// Resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchLimits {
    /// The largest response body accepted, in bytes.
    pub max_body_bytes: Option<u64>,
    /// The deadline for each network exchange (connect, headers and body).
    pub timeout: Option<Duration>,
    /// Network exchanges in flight at once; more wait, in the order they came. How many
    /// connections they share is the transport's business: with HTTP/2 and HTTP/3 it is one
    /// per server, which takes about a hundred at once.
    pub max_concurrent: usize,
    /// The most redirects followed (the spec's limit is 20).
    pub max_redirects: u32,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: Some(bmux_html_models::ResourceLimits::DEFAULT_MAX_ASSET_BYTES),
            timeout: Some(Duration::from_secs(30)),
            max_concurrent: 128,
            max_redirects: 20,
        }
    }
}

/// A hook's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Let the request through.
    Allow,
    /// Refuse it with a reason.
    Block(String),
}

/// A host-supplied request filter, run after the built-in checks.
pub trait RequestFilter: Send + Sync {
    /// Decide on a request about to be fetched (called again for each redirect).
    fn decide(&self, request: &Request) -> PolicyDecision;
}

impl<F: Fn(&Request) -> PolicyDecision + Send + Sync> RequestFilter for F {
    fn decide(&self, request: &Request) -> PolicyDecision {
        self(request)
    }
}

/// The resource policy for a fetcher.
#[derive(Clone, Default)]
pub struct ResourcePolicy {
    /// Network access.
    pub network: NetworkAccess,
    /// Resource blocking.
    pub blocking: ResourceBlocking,
    /// Allow `file:` URLs.
    pub allow_file: bool,
    /// Keeps scripts from addresses that are nearer than their page.
    pub private_networks: Option<Arc<PrivateNetworkRule>>,
    /// Limits.
    pub limits: FetchLimits,
    /// An extra filter.
    pub filter: Option<Arc<dyn RequestFilter>>,
}

impl std::fmt::Debug for ResourcePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourcePolicy")
            .field("network", &self.network)
            .field("blocking", &self.blocking)
            .field("allow_file", &self.allow_file)
            .field("private_networks", &self.private_networks)
            .field("limits", &self.limits)
            .field("filter", &self.filter.is_some())
            .finish()
    }
}

impl ResourcePolicy {
    /// The fetch policy for a `bmux_html` page policy: its network policy and its asset
    /// size bound.
    #[must_use]
    pub fn from_page_policy(policy: &bmux_html_models::PagePolicy) -> Self {
        Self {
            network: NetworkAccess::from(&policy.network),
            limits: FetchLimits {
                max_body_bytes: Some(policy.limits.max_asset_bytes),
                ..FetchLimits::default()
            },
            ..Self::default()
        }
    }

    /// The nearest kind of address that `request` may go to.
    #[must_use]
    pub fn nearest(&self, request: &Request) -> AddressKind {
        match (&self.private_networks, &request.client) {
            (Some(rule), Some(client)) if request.is_by_script && !rule.permits(&client.origin) => {
                client.address_kind()
            }
            _ => AddressKind::Loopback,
        }
    }

    /// The refusal of `request`, whose host is at an address of the kind `address`.
    pub(crate) fn refused_address(&self, request: &Request, address: AddressKind) -> NetworkError {
        let host = request.current_url().hostname();
        let reason = match (&self.private_networks, &request.client) {
            (Some(rule), Some(client)) => {
                rule.reason(&client.origin, client.address_kind(), host, address)
            }
            _ => format!("{host} is at an address that may not be asked"),
        };
        NetworkError::new(NetworkErrorKind::Address(address), reason)
    }

    /// Decide on `request` (its current URL and destination).
    #[must_use]
    pub fn decide(&self, request: &Request) -> PolicyDecision {
        let url = request.current_url();
        if is_http_scheme(url.scheme()) && !self.network.permits_host(url.hostname()) {
            return PolicyDecision::Block(format!(
                "network access to {} is not permitted",
                url.hostname()
            ));
        }
        if url.scheme() == "file" && !self.allow_file {
            return PolicyDecision::Block("file: URLs are not permitted".to_string());
        }
        let b = self.blocking;
        let blocked_kind = match request.destination {
            Destination::Image if b.images => Some("images"),
            Destination::Audio | Destination::Video | Destination::Track if b.media => {
                Some("media")
            }
            Destination::Font if b.fonts => Some("fonts"),
            Destination::Style if b.stylesheets => Some("stylesheets"),
            d if d.is_script_like() && b.scripts => Some("scripts"),
            Destination::Frame | Destination::IFrame | Destination::Object | Destination::Embed
                if b.frames =>
            {
                Some("frames")
            }
            _ => None,
        };
        if let Some(kind) = blocked_kind {
            return PolicyDecision::Block(format!("{kind} are blocked"));
        }
        if b.third_party
            && is_http_scheme(url.scheme())
            && let Some(client) = &request.client
            && !schemelessly_same_site(client.top_level(), &url.origin())
        {
            return PolicyDecision::Block("third-party requests are blocked".to_string());
        }
        if let Some(filter) = &self.filter {
            return filter.decide(request);
        }
        PolicyDecision::Allow
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use bmux_html_models::NetworkPolicy;
    use switchy_url::Url;

    use super::{NetworkAccess, PolicyDecision, ResourceBlocking, ResourcePolicy};
    use crate::request::{Destination, FetchClient, Request};

    #[test]
    fn maps_network_policy() {
        assert_eq!(
            NetworkAccess::from(&NetworkPolicy::Deny),
            NetworkAccess::Deny
        );
        let allow_all = NetworkPolicy::Allow {
            hosts: BTreeSet::new(),
        };
        assert_eq!(NetworkAccess::from(&allow_all), NetworkAccess::Any);
        let some = NetworkPolicy::Allow {
            hosts: std::iter::once("Example.COM".to_string()).collect(),
        };
        assert!(NetworkAccess::from(&some).permits_host("example.com"));
        assert!(!NetworkAccess::from(&some).permits_host("other.com"));
    }

    #[test]
    fn blocks_kinds_and_third_parties() {
        let policy = ResourcePolicy {
            blocking: ResourceBlocking {
                images: true,
                third_party: true,
                ..ResourceBlocking::default()
            },
            ..ResourcePolicy::default()
        };
        let client = FetchClient::new(Url::parse("https://www.site.test/").unwrap());
        let img = Request::new(Url::parse("https://www.site.test/a.png").unwrap())
            .with_destination(Destination::Image)
            .with_client(client.clone());
        assert!(matches!(policy.decide(&img), PolicyDecision::Block(_)));
        let third = Request::new(Url::parse("https://ads.test/x.js").unwrap())
            .with_destination(Destination::Script)
            .with_client(client.clone());
        assert!(matches!(policy.decide(&third), PolicyDecision::Block(_)));
        let first = Request::new(Url::parse("https://cdn.site.test/x.js").unwrap())
            .with_destination(Destination::Script)
            .with_client(client);
        assert_eq!(policy.decide(&first), PolicyDecision::Allow);
    }
}
