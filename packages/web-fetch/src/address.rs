//! Where a connection goes: to the internet, the local network, or this computer.
//!
//! Scripts of a page may ask no address that is nearer than the page's own, if the policy has a
//! [`PrivateNetworkRule`]. Otherwise any page could speak to the programs of its reader and to
//! the devices around them, which often trust whoever can reach them.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use switchy_url::{HostRef, Origin, Url};

/// What kind of address something has, the nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddressKind {
    /// This computer.
    Loopback,
    /// The local network, or another that is not the internet.
    Private,
    /// The internet.
    Public,
}

impl AddressKind {
    /// The kind of `address`. An IPv6 address that carries one of IPv4 has the kind of that.
    #[must_use]
    pub fn of(address: IpAddr) -> Self {
        match address {
            IpAddr::V4(address) => Self::of_v4(address),
            IpAddr::V6(address) => Self::of_v6(address),
        }
    }

    const fn of_v4(address: Ipv4Addr) -> Self {
        match address.octets() {
            // (Systems connect to themselves at 0.0.0.0.)
            [0 | 127, ..] => Self::Loopback,
            [10 | 224..=239, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 168, ..]
            | [255, 255, 255, 255] => Self::Private,
            _ => Self::Public,
        }
    }

    fn of_v6(address: Ipv6Addr) -> Self {
        let v4 = |high: u16, low: u16| {
            Self::of_v4(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)))
        };
        match address.segments() {
            [0, 0, 0, 0, 0, 0, 0, 0 | 1] => Self::Loopback,
            // Mapped and compatible, NAT64, 6to4.
            [0, 0, 0, 0, 0, 0 | 0xffff, high, low]
            | [0x64, 0xff9b, 0, 0, 0, 0, high, low]
            | [0x2002, high, low, ..] => v4(high, low),
            // Unique local, link-local, site-local (outdated) and multicast.
            [0xfc00..=0xfdff | 0xfe80..=0xfeff | 0xff00..=0xffff, ..] => Self::Private,
            _ => Self::Public,
        }
    }

    /// What the host of `url` says without a lookup: addresses, and `localhost` with the names
    /// under it. `file:` is this computer.
    #[must_use]
    pub fn of_host(url: &Url) -> Option<Self> {
        if url.scheme() == "file" {
            return Some(Self::Loopback);
        }
        match url.host()? {
            HostRef::Ipv4(address) => Some(Self::of_v4(address.into())),
            HostRef::Ipv6(address) => Some(Self::of_v6(address.into())),
            HostRef::Domain(name) => is_localhost(name).then_some(Self::Loopback),
            _ => None,
        }
    }
}

fn is_localhost(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    let last = name.rsplit('.').next().unwrap_or(name);
    last.eq_ignore_ascii_case("localhost")
}

/// A script's request that the [`PrivateNetworkRule`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressRefusal {
    /// The host of the script's document, which would be one of [`PrivateNetworkRule::sites`].
    /// `None` if it has none (as in a sandbox).
    pub site: Option<String>,
    /// Where the request would have gone.
    pub address: AddressKind,
}

impl AddressRefusal {
    pub(crate) fn new(origin: &Origin, address: AddressKind) -> Self {
        Self {
            site: host_of(origin),
            address,
        }
    }
}

/// The rule that scripts ask no address nearer than their page's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrivateNetworkRule {
    /// Hosts of documents whose scripts may, each with the hosts under it: `example.com` (or
    /// `*.example.com`, which is the same).
    pub sites: BTreeSet<String>,
    /// Added to the reason of a refusal, with the document's host for each `HOST`: how to allow it.
    pub hint: String,
}

impl PrivateNetworkRule {
    /// Whether documents of `origin` are an exception.
    #[must_use]
    pub fn permits(&self, origin: &Origin) -> bool {
        let Some(host) = host_of(origin) else {
            return false;
        };
        let host = host.trim_end_matches('.');
        self.sites.iter().any(|site| {
            let site = site.trim().to_ascii_lowercase();
            let site = site.trim_start_matches("*.").trim_end_matches('.');
            !site.is_empty()
                && (host.strip_suffix(site))
                    .is_some_and(|before| before.is_empty() || before.ends_with('.'))
        })
    }

    /// Why a script of `origin` at `page` may not ask `target` at `address`.
    #[must_use]
    pub fn reason(
        &self,
        origin: &Origin,
        page: AddressKind,
        target: &str,
        address: AddressKind,
    ) -> String {
        let place = match address {
            AddressKind::Loopback => "on this computer",
            AddressKind::Private | AddressKind::Public => "in the local network",
        };
        let from = match page {
            AddressKind::Private => "the local network",
            AddressKind::Loopback | AddressKind::Public => "the internet",
        };
        let hint = host_of(origin).map_or_else(String::new, |host| {
            format!(" {}", self.hint.replace("HOST", &host))
        });
        format!("{target} is {place}, which scripts of pages from {from} may not ask.{hint}")
    }
}

fn host_of(origin: &Origin) -> Option<String> {
    match origin {
        Origin::Tuple { host, .. } => Some(host.to_string().to_ascii_lowercase()),
        Origin::Opaque => None,
    }
}

#[cfg(test)]
mod tests {
    use switchy_url::Url;

    use super::{AddressKind, PrivateNetworkRule};

    #[test]
    fn addresses_have_kinds() {
        use AddressKind::{Loopback, Private, Public};
        for (address, kind) in [
            ("127.0.0.1", Loopback),
            ("127.255.0.9", Loopback),
            ("0.0.0.0", Loopback),
            ("0.1.2.3", Loopback),
            ("10.0.0.1", Private),
            ("100.63.255.255", Public),
            ("100.64.0.1", Private),
            ("100.127.255.255", Private),
            ("100.128.0.0", Public),
            ("169.254.169.254", Private),
            ("172.15.0.1", Public),
            ("172.16.0.1", Private),
            ("172.31.255.255", Private),
            ("172.32.0.1", Public),
            ("192.168.1.1", Private),
            ("192.169.1.1", Public),
            ("224.0.0.251", Private),
            ("255.255.255.255", Private),
            ("1.1.1.1", Public),
            ("::1", Loopback),
            ("::", Loopback),
            ("::2", Loopback),
            ("::ffff:127.0.0.1", Loopback),
            ("::ffff:192.168.0.1", Private),
            ("::ffff:8.8.8.8", Public),
            ("::10.0.0.1", Private),
            ("64:ff9b::7f00:1", Loopback),
            ("64:ff9b::808:808", Public),
            ("2002:c0a8:101::1", Private),
            ("2002:808:808::1", Public),
            ("fc00::1", Private),
            ("fdff::1", Private),
            ("fe80::1", Private),
            ("fec0::1", Private),
            ("ff02::fb", Private),
            ("2606:4700::1111", Public),
        ] {
            assert_eq!(AddressKind::of(address.parse().unwrap()), kind, "{address}");
        }
    }

    #[test]
    fn some_hosts_need_no_lookup() {
        use AddressKind::{Loopback, Private, Public};
        for (url, kind) in [
            ("file:///home/a.html", Some(Loopback)),
            ("http://localhost:3000/", Some(Loopback)),
            ("http://LOCALHOST./", Some(Loopback)),
            ("http://a.b.localhost/", Some(Loopback)),
            ("http://notlocalhost/", None),
            ("http://localhost.example.com/", None),
            ("http://2130706433/", Some(Loopback)),
            ("http://0x7f.1/", Some(Loopback)),
            ("http://[::ffff:10.0.0.1]/", Some(Private)),
            ("http://[::1]:80/", Some(Loopback)),
            ("https://8.8.8.8/", Some(Public)),
            ("https://example.com/", None),
            ("data:text/html,a", None),
        ] {
            assert_eq!(
                AddressKind::of_host(&Url::parse(url).unwrap()),
                kind,
                "{url}"
            );
        }
    }

    #[test]
    fn sites_are_hosts_with_those_under_them() {
        let rule = PrivateNetworkRule {
            sites: ["App.example.com", "*.example.org.", "", "."]
                .map(String::from)
                .into(),
            hint: String::new(),
        };
        for (url, permitted) in [
            ("https://app.example.com/", true),
            ("http://app.example.com:8080/", true),
            ("https://example.com/", false),
            ("https://a.app.example.com./", true),
            ("https://a.b.example.org/", true),
            ("https://example.org/", true),
            ("https://badexample.org/", false),
            ("data:text/html,a", false),
        ] {
            let origin = Url::parse(url).unwrap().origin();
            assert_eq!(rule.permits(&origin), permitted, "{url}");
        }
    }
}
