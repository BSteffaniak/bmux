//! Origins and sites (HTML section 7.1.1) and potential trustworthiness (Secure
//! Contexts section 3).

use switchy_url::{Host, Origin, Url};

/// The registrable domain of `host` (`None` for IP addresses and when unknown).
///
/// With the `psl` feature this uses the Public Suffix List. Without it, the last two
/// labels are used, which is wrong for multi-label suffixes such as `co.uk` but never
/// merges unrelated sites under one label.
#[must_use]
pub fn registrable_domain(host: &Host) -> Option<String> {
    let Host::Domain(domain) = host else {
        return None;
    };
    let domain = domain.trim_end_matches('.');
    #[cfg(feature = "psl")]
    {
        switchy_http_cookie::psl::registrable_domain(domain).map(str::to_string)
    }
    #[cfg(not(feature = "psl"))]
    {
        let labels: Vec<&str> = domain.split('.').collect();
        if labels.len() < 2 {
            return None;
        }
        Some(labels[labels.len() - 2..].join("."))
    }
}

/// The site of `origin`, such as `https://example.org`: two origins with the same one are
/// [`same_site`]. `None` for opaque origins.
#[must_use]
pub fn site(origin: &Origin) -> Option<String> {
    let Origin::Tuple { scheme, host, .. } = origin else {
        return None;
    };
    let domain = registrable_domain(host).unwrap_or_else(|| host.to_string());
    Some(format!("{scheme}://{domain}"))
}

/// "Schemelessly same site".
#[must_use]
pub fn schemelessly_same_site(a: &Origin, b: &Origin) -> bool {
    match (a, b) {
        (Origin::Tuple { host: ha, .. }, Origin::Tuple { host: hb, .. }) => {
            if ha == hb {
                return true;
            }
            match (registrable_domain(ha), registrable_domain(hb)) {
                (Some(ra), Some(rb)) => ra == rb,
                _ => false,
            }
        }
        _ => false,
    }
}

/// "Same site": schemelessly same site and the same scheme (opaque origins are never
/// same site with anything else here).
#[must_use]
pub fn same_site(a: &Origin, b: &Origin) -> bool {
    match (a, b) {
        (Origin::Tuple { scheme: sa, .. }, Origin::Tuple { scheme: sb, .. }) => {
            sa == sb && schemelessly_same_site(a, b)
        }
        _ => false,
    }
}

/// Whether `origin` is a potentially trustworthy origin.
#[must_use]
pub fn is_trustworthy_origin(origin: &Origin) -> bool {
    let Origin::Tuple { scheme, host, .. } = origin else {
        return false;
    };
    if matches!(scheme.as_str(), "https" | "wss" | "file") {
        return true;
    }
    match host {
        Host::Ipv4(address) => address >> 24 == 127,
        Host::Ipv6(pieces) => *pieces == [0, 0, 0, 0, 0, 0, 0, 1],
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.');
            domain == "localhost" || domain.ends_with(".localhost")
        }
        _ => false,
    }
}

/// Whether `url` is a potentially trustworthy URL.
#[must_use]
pub fn is_trustworthy_url(url: &Url) -> bool {
    if url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc") {
        return true;
    }
    // `file:` origins are opaque in this URL implementation, so check the scheme.
    if matches!(url.scheme(), "data" | "file") {
        return true;
    }
    is_trustworthy_origin(&url.origin())
}

/// Whether `scheme` is an HTTP(S) scheme.
#[must_use]
pub fn is_http_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "https")
}

/// Whether `scheme` is a local scheme (`about`, `blob`, `data`).
#[must_use]
pub fn is_local_scheme(scheme: &str) -> bool {
    matches!(scheme, "about" | "blob" | "data")
}

/// Whether `scheme` is a fetch scheme.
#[must_use]
pub fn is_fetch_scheme(scheme: &str) -> bool {
    matches!(
        scheme,
        "about" | "blob" | "data" | "file" | "http" | "https"
    )
}

/// Whether `url` includes credentials (a username or password).
#[must_use]
pub fn includes_credentials(url: &Url) -> bool {
    !url.username().is_empty() || !url.password().is_empty()
}

/// Whether `a` and `b` are same origin.
#[must_use]
pub fn same_origin(a: &Origin, b: &Origin) -> bool {
    a.same_origin(b)
}

const BAD_PORTS: &[u16] = &[
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

/// Whether `port` is a bad port (Fetch section 2.9).
#[must_use]
pub fn is_bad_port(port: u16) -> bool {
    BAD_PORTS.binary_search(&port).is_ok()
}

/// The port of `url` as a number, if it has an explicit one.
#[must_use]
pub const fn explicit_port(url: &Url) -> Option<u16> {
    url.port()
}

#[cfg(test)]
mod tests {
    use switchy_url::Url;

    use super::{is_bad_port, is_trustworthy_url, same_site};

    #[test]
    fn trustworthiness() {
        for (url, expected) in [
            ("https://a.test/", true),
            ("http://a.test/", false),
            ("http://localhost:8000/", true),
            ("http://127.0.0.1/", true),
            ("http://[::1]/", true),
            ("data:,x", true),
            ("about:blank", true),
            ("file:///tmp/x", true),
            ("ws://a.test/", false),
        ] {
            assert_eq!(
                is_trustworthy_url(&Url::parse(url).unwrap()),
                expected,
                "{url}"
            );
        }
    }

    #[test]
    fn sites() {
        let a = Url::parse("https://www.example.com/").unwrap().origin();
        let b = Url::parse("https://cdn.example.com/").unwrap().origin();
        let c = Url::parse("http://cdn.example.com/").unwrap().origin();
        assert!(same_site(&a, &b));
        assert!(!same_site(&a, &c));
        assert!(is_bad_port(6667));
        assert!(!is_bad_port(8080));
    }
}
