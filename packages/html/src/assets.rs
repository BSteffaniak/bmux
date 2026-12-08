//! Asset requests: URL resolution against the document base, the page's
//! network policy, `data:` URLs, and the host's resolver.
//!
//! The engine never opens connections or reads files. Every permitted request
//! is answered by the host's [`AssetResolver`].

use std::sync::Arc;

use url::Url;

use crate::models::{ErrorKind, HtmlError, PagePolicy};

/// The base URL used when the host does not supply one.
pub const DEFAULT_BASE: &str = "bmux-page://page/";

/// A request the host's resolver answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRequest {
    /// The absolute URL.
    pub url: String,
    /// The path relative to the document base, when the URL lies under it.
    /// Hosts that store page assets by relative path use this.
    pub relative_path: Option<String>,
    /// Whether this is a network request permitted by the page's policy
    /// (rather than an asset under the document base).
    pub network: bool,
}

/// Supplies the bytes of page assets (images, stylesheets, fonts).
pub trait AssetResolver: Send + Sync {
    /// The bytes of `request`, or `None` when the asset does not exist.
    fn resolve(&self, request: &AssetRequest) -> Option<Vec<u8>>;
}

/// A resolver that has no assets.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoAssets;

impl AssetResolver for NoAssets {
    fn resolve(&self, _request: &AssetRequest) -> Option<Vec<u8>> {
        None
    }
}

impl<F> AssetResolver for F
where
    F: Fn(&AssetRequest) -> Option<Vec<u8>> + Send + Sync,
{
    fn resolve(&self, request: &AssetRequest) -> Option<Vec<u8>> {
        self(request)
    }
}

/// Resolves references for one document under its policy.
#[derive(Clone)]
pub struct AssetLoader {
    base: Url,
    policy: PagePolicy,
    resolver: Arc<dyn AssetResolver>,
}

impl std::fmt::Debug for AssetLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetLoader")
            .field("base", &self.base.as_str())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl AssetLoader {
    /// Create a loader for a document at `base` (or [`DEFAULT_BASE`]).
    ///
    /// # Errors
    ///
    /// * `base` is not an absolute URL that relative references can resolve
    ///   against.
    pub fn new(
        base: Option<&str>,
        policy: PagePolicy,
        resolver: Arc<dyn AssetResolver>,
    ) -> Result<Self, HtmlError> {
        let base = Url::parse(base.unwrap_or(DEFAULT_BASE)).map_err(|error| {
            HtmlError::new(ErrorKind::Load, format!("invalid base URL: {error}"))
        })?;
        if base.cannot_be_a_base() {
            return Err(HtmlError::new(
                ErrorKind::Load,
                format!("base URL cannot resolve relative references: {base}"),
            ));
        }
        Ok(Self {
            base,
            policy,
            resolver,
        })
    }

    /// The document base URL.
    #[must_use]
    pub fn base(&self) -> &str {
        self.base.as_str()
    }

    /// The page policy.
    #[must_use]
    pub const fn policy(&self) -> &PagePolicy {
        &self.policy
    }

    /// Resolve `href` against the base. Fragment-only and unparsable references
    /// are returned unchanged.
    #[must_use]
    pub fn resolve_href(&self, href: &str) -> String {
        if href.starts_with('#') {
            return href.to_string();
        }
        self.base
            .join(href)
            .map_or_else(|_| href.to_string(), |url| url.to_string())
    }

    /// Fetch an absolute URL under the page policy.
    ///
    /// # Errors
    ///
    /// * The policy denies the URL.
    /// * The resolver has no such asset.
    /// * The asset exceeds the policy's size bound.
    /// * A `data:` URL is malformed.
    pub fn fetch(&self, url: &str) -> Result<Vec<u8>, HtmlError> {
        let parsed = Url::parse(url)
            .or_else(|_| self.base.join(url))
            .map_err(|error| HtmlError::new(ErrorKind::NotFound, format!("{url}: {error}")))?;
        let bytes = if parsed.scheme() == "data" {
            decode_data_url(parsed.as_str())?
        } else {
            let request = self.classify(&parsed)?;
            self.resolver.resolve(&request).ok_or_else(|| {
                HtmlError::new(ErrorKind::NotFound, format!("no asset for {parsed}"))
            })?
        };
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > self.policy.limits.max_asset_bytes {
            return Err(HtmlError::new(
                ErrorKind::Limit,
                format!("{url} exceeds {} bytes", self.policy.limits.max_asset_bytes),
            ));
        }
        Ok(bytes)
    }

    fn classify(&self, url: &Url) -> Result<AssetRequest, HtmlError> {
        let base = self.base.as_str();
        let under_base = url.as_str().starts_with(base)
            && url.scheme() == self.base.scheme()
            && url.host_str() == self.base.host_str();
        if under_base {
            let rest = &url.as_str()[base.len()..];
            let path = rest.split(['?', '#']).next().unwrap_or(rest);
            return Ok(AssetRequest {
                url: url.to_string(),
                relative_path: Some(percent_decode(path)),
                network: false,
            });
        }
        let network_scheme = matches!(url.scheme(), "http" | "https");
        if network_scheme
            && let Some(host) = url.host_str()
            && self.policy.network.permits_host(host)
        {
            return Ok(AssetRequest {
                url: url.to_string(),
                relative_path: None,
                network: true,
            });
        }
        Err(HtmlError::new(
            ErrorKind::Limit,
            format!("the page policy does not permit requesting {url}"),
        ))
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            out.push(high << 4 | low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode a `data:` URL's payload.
///
/// # Errors
///
/// * The URL has no comma or its base64 payload is malformed.
pub fn decode_data_url(url: &str) -> Result<Vec<u8>, HtmlError> {
    let body = url.strip_prefix("data:").unwrap_or(url);
    let (header, payload) = body
        .split_once(',')
        .ok_or_else(|| HtmlError::new(ErrorKind::Load, "data URL without a comma"))?;
    let payload = percent_decode_bytes(payload);
    if header.ends_with(";base64") {
        decode_base64(&payload)
            .ok_or_else(|| HtmlError::new(ErrorKind::Load, "malformed base64 in data URL"))
    } else {
        Ok(payload)
    }
}

fn percent_decode_bytes(text: &str) -> Vec<u8> {
    percent_decode(text).into_bytes()
}

fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for &byte in input {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buffer = (buffer << 6 | u32::from(value)) & 0x00FF_FFFF;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from(buffer >> bits & 0xFF).unwrap_or(0));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NetworkPolicy;
    use std::sync::Mutex;

    fn loader(policy: PagePolicy, seen: Arc<Mutex<Vec<AssetRequest>>>) -> AssetLoader {
        AssetLoader::new(
            Some("file:///pages/one/"),
            policy,
            Arc::new(move |request: &AssetRequest| {
                seen.lock().unwrap().push(request.clone());
                Some(b"asset".to_vec())
            }),
        )
        .unwrap()
    }

    #[test]
    fn relative_assets_reach_the_resolver_with_their_path() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let loader = loader(PagePolicy::default(), Arc::clone(&seen));
        assert_eq!(loader.fetch("img/a%20b.png").unwrap(), b"asset");
        let first = seen.lock().unwrap()[0].clone();
        assert_eq!(first.relative_path.as_deref(), Some("img/a b.png"));
        assert!(!first.network);
    }

    #[test]
    fn network_is_denied_by_default_and_allow_lists_hosts() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let denied = loader(PagePolicy::default(), Arc::clone(&seen));
        assert_eq!(
            denied.fetch("https://example.com/x.png").unwrap_err().kind,
            ErrorKind::Limit
        );
        assert!(denied.fetch("file:///etc/passwd").is_err());
        assert!(seen.lock().unwrap().is_empty());

        let allowed = loader(
            PagePolicy {
                network: NetworkPolicy::Allow {
                    hosts: ["Example.com".to_string()].into(),
                },
                ..PagePolicy::default()
            },
            Arc::clone(&seen),
        );
        assert!(allowed.fetch("https://example.com/x.png").is_ok());
        assert!(allowed.fetch("https://other.com/x.png").is_err());
        assert!(seen.lock().unwrap()[0].network);
    }

    #[test]
    fn data_urls_decode_without_the_resolver() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let loader = loader(PagePolicy::default(), Arc::clone(&seen));
        assert_eq!(loader.fetch("data:text/plain;base64,aGk=").unwrap(), b"hi");
        assert_eq!(loader.fetch("data:,a%20b").unwrap(), b"a b");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn oversized_assets_are_refused() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut policy = PagePolicy::default();
        policy.limits.max_asset_bytes = 2;
        let loader = loader(policy, seen);
        assert_eq!(loader.fetch("a.png").unwrap_err().kind, ErrorKind::Limit);
    }
}
