//! Referrer Policy (W3C Referrer Policy): parsing, stripping URLs, and determining a
//! request's referrer.

use switchy_url::{Origin, Url};

use crate::headers::HeaderList;
use crate::site::is_trustworthy_url;

/// A referrer policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ReferrerPolicy {
    /// The empty policy (defer to the default).
    #[default]
    Empty,
    /// `no-referrer`.
    NoReferrer,
    /// `no-referrer-when-downgrade`.
    NoReferrerWhenDowngrade,
    /// `same-origin`.
    SameOrigin,
    /// `origin`.
    Origin,
    /// `strict-origin`.
    StrictOrigin,
    /// `origin-when-cross-origin`.
    OriginWhenCrossOrigin,
    /// `strict-origin-when-cross-origin` (the default policy).
    StrictOriginWhenCrossOrigin,
    /// `unsafe-url`.
    UnsafeUrl,
}

impl ReferrerPolicy {
    /// The default referrer policy.
    pub const DEFAULT: Self = Self::StrictOriginWhenCrossOrigin;

    /// The policy's token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "",
            Self::NoReferrer => "no-referrer",
            Self::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
            Self::SameOrigin => "same-origin",
            Self::Origin => "origin",
            Self::StrictOrigin => "strict-origin",
            Self::OriginWhenCrossOrigin => "origin-when-cross-origin",
            Self::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
            Self::UnsafeUrl => "unsafe-url",
        }
    }

    /// Parse a token (ASCII case-insensitive, as the `referrerpolicy` attribute is).
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        [
            Self::Empty,
            Self::NoReferrer,
            Self::NoReferrerWhenDowngrade,
            Self::SameOrigin,
            Self::Origin,
            Self::StrictOrigin,
            Self::OriginWhenCrossOrigin,
            Self::StrictOriginWhenCrossOrigin,
            Self::UnsafeUrl,
        ]
        .into_iter()
        .find(|policy| policy.as_str().eq_ignore_ascii_case(token))
    }

    /// "Parse a referrer policy from a `Referrer-Policy` header": the last recognized
    /// non-empty token.
    #[must_use]
    pub fn from_headers(headers: &HeaderList) -> Self {
        let Some(tokens) = headers.get_decode_split("referrer-policy") else {
            return Self::Empty;
        };
        let mut policy = Self::Empty;
        for token in tokens {
            if let Some(parsed) = Self::parse(&token)
                && parsed != Self::Empty
            {
                policy = parsed;
            }
        }
        policy
    }
}

/// "Strip url for use as a referrer". `None` is no referrer.
#[must_use]
pub fn strip_for_referrer(url: &Url, origin_only: bool) -> Option<String> {
    if crate::site::is_local_scheme(url.scheme()) {
        return None;
    }
    let mut url = url.clone();
    url.set_username("");
    url.set_password("");
    url.set_hash("");
    if origin_only {
        url.set_pathname("/");
        url.set_search("");
    }
    let mut serialized = url.into_string();
    if serialized.ends_with('#') {
        serialized.pop();
    }
    Some(serialized)
}

/// "Determine request's referrer" given the referrer source URL (the client's URL or
/// the request's referrer), the current URL and the policy.
#[must_use]
pub fn determine_referrer(
    referrer_source: &Url,
    current_url: &Url,
    policy: ReferrerPolicy,
) -> Option<Url> {
    let referrer_url = strip_for_referrer(referrer_source, false)?;
    let referrer_origin = strip_for_referrer(referrer_source, true)?;
    let referrer_url = if referrer_url.len() > 4096 {
        referrer_origin.clone()
    } else {
        referrer_url
    };
    let referrer_url = Url::parse(&referrer_url).ok()?;
    let referrer_origin = Url::parse(&referrer_origin).ok()?;
    let downgrade = is_trustworthy_url(&referrer_url) && !is_trustworthy_url(current_url);
    let same_origin = referrer_url.origin().same_origin(&current_url.origin());
    match policy {
        ReferrerPolicy::NoReferrer => None,
        ReferrerPolicy::Origin => Some(referrer_origin),
        ReferrerPolicy::UnsafeUrl => Some(referrer_url),
        ReferrerPolicy::StrictOrigin => (!downgrade).then_some(referrer_origin),
        ReferrerPolicy::StrictOriginWhenCrossOrigin | ReferrerPolicy::Empty => {
            if same_origin {
                Some(referrer_url)
            } else if downgrade {
                None
            } else {
                Some(referrer_origin)
            }
        }
        ReferrerPolicy::SameOrigin => same_origin.then_some(referrer_url),
        ReferrerPolicy::OriginWhenCrossOrigin => {
            if same_origin {
                Some(referrer_url)
            } else {
                Some(referrer_origin)
            }
        }
        ReferrerPolicy::NoReferrerWhenDowngrade => (!downgrade).then_some(referrer_url),
    }
}

/// Whether `origin` is an opaque origin (a client with one sends no referrer).
#[must_use]
pub const fn is_opaque(origin: &Origin) -> bool {
    origin.is_opaque()
}

#[cfg(test)]
mod tests {
    use switchy_url::Url;

    use super::{ReferrerPolicy, determine_referrer, strip_for_referrer};
    use crate::headers::HeaderList;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn strips() {
        let u = url("https://user:pw@a.test/p?q#f");
        assert_eq!(
            strip_for_referrer(&u, false).as_deref(),
            Some("https://a.test/p?q")
        );
        assert_eq!(
            strip_for_referrer(&u, true).as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(strip_for_referrer(&url("data:,x"), false), None);
    }

    #[test]
    fn policies() {
        let source = url("https://a.test/page?x");
        let same = url("https://a.test/img");
        let cross = url("https://b.test/img");
        let insecure = url("http://b.test/img");
        let d = |target: &Url, p| determine_referrer(&source, target, p).map(Url::into_string);
        assert_eq!(
            d(&same, ReferrerPolicy::DEFAULT).as_deref(),
            Some("https://a.test/page?x")
        );
        assert_eq!(
            d(&cross, ReferrerPolicy::DEFAULT).as_deref(),
            Some("https://a.test/")
        );
        assert_eq!(d(&insecure, ReferrerPolicy::DEFAULT), None);
        assert_eq!(
            d(&insecure, ReferrerPolicy::UnsafeUrl).as_deref(),
            Some("https://a.test/page?x")
        );
        assert_eq!(d(&cross, ReferrerPolicy::SameOrigin), None);
        assert_eq!(d(&insecure, ReferrerPolicy::NoReferrerWhenDowngrade), None);
        assert_eq!(d(&cross, ReferrerPolicy::NoReferrer), None);
    }

    #[test]
    fn header_parsing_takes_the_last_valid_token() {
        let headers: HeaderList = [
            ("Referrer-Policy", "origin, bogus"),
            ("referrer-policy", "unsafe-url"),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            ReferrerPolicy::from_headers(&headers),
            ReferrerPolicy::UnsafeUrl
        );
        let headers: HeaderList = std::iter::once(("Referrer-Policy", "origin, bogus")).collect();
        assert_eq!(
            ReferrerPolicy::from_headers(&headers),
            ReferrerPolicy::Origin
        );
    }
}
