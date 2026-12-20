//! CORS (Fetch section 3.2 and 4.8-4.10): the CORS check, preflight requests and their
//! validation, and the CORS-preflight cache.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use crate::headers::{
    HeaderList, InvalidHeaderValue, cors_unsafe_request_header_names, is_cors_safelisted_method,
};
use crate::request::{CredentialsMode, Request};
use crate::response::Response;

/// The longest preflight cache lifetime honored (two hours, as Chromium caps it).
pub const MAX_PREFLIGHT_AGE: Duration = Duration::from_hours(2);
/// The lifetime when `Access-Control-Max-Age` is absent.
pub const DEFAULT_PREFLIGHT_AGE: Duration = Duration::from_secs(5);

/// "Extract header list values" for a comma-separated list: `None` when absent,
/// `Err` on failure (a malformed element).
///
/// # Errors
///
/// * [`InvalidHeaderValue`] when an element is not a token (for method and header-name
///   lists).
pub fn extract_token_list(
    headers: &HeaderList,
    name: &str,
) -> Result<Option<Vec<String>>, InvalidHeaderValue> {
    let Some(values) = headers.get_decode_split(name) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        if !crate::headers::is_header_name(value.as_bytes()) {
            return Err(InvalidHeaderValue);
        }
        out.push(value);
    }
    Ok(Some(out))
}

/// The CORS check: whether `response` permits `request`'s origin to read it.
#[must_use]
pub fn cors_check(request: &Request, response: &Response) -> bool {
    let Some(origin) = response.header_list.get("access-control-allow-origin") else {
        return false;
    };
    if request.credentials_mode != CredentialsMode::Include && origin == b"*" {
        return true;
    }
    if request.serialized_origin().as_bytes() != origin.as_slice() {
        return false;
    }
    if request.credentials_mode != CredentialsMode::Include {
        return true;
    }
    response
        .header_list
        .get("access-control-allow-credentials")
        .is_some_and(|v| v == b"true")
}

/// Whether `name` is a CORS non-wildcard request-header name (`Authorization`).
#[must_use]
pub const fn is_non_wildcard_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
}

/// Whether the request needs a preflight before it is sent, given the cache.
#[must_use]
pub fn needs_preflight(request: &Request, cache: &PreflightCache, now: SystemTime) -> bool {
    let method_cached = cache.method_match(request, &request.method, now);
    if !method_cached && (!is_cors_safelisted_method(&request.method) || request.use_cors_preflight)
    {
        return true;
    }
    cors_unsafe_request_header_names(&request.header_list)
        .iter()
        .any(|name| !cache.header_match(request, name, now))
}

/// The preflight request's extra headers: `Accept`, `Access-Control-Request-Method`
/// and (when needed) `Access-Control-Request-Headers`.
#[must_use]
pub fn preflight_headers(request: &Request) -> HeaderList {
    let mut headers = HeaderList::new();
    headers.append("Accept", b"*/*".to_vec());
    headers.append(
        "Access-Control-Request-Method",
        request.method.as_bytes().to_vec(),
    );
    let names = cors_unsafe_request_header_names(&request.header_list);
    if !names.is_empty() {
        headers.append(
            "Access-Control-Request-Headers",
            names.join(",").into_bytes(),
        );
    }
    headers
}

/// Why a preflight response was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightError(pub String);

/// Validate a preflight response for `request` and, on success, record it in `cache`.
///
/// # Errors
///
/// * [`PreflightError`] when the CORS check fails, the status is not ok, the allow
///   lists are malformed, or the method or a header is not allowed.
pub fn validate_preflight(
    request: &Request,
    response: &Response,
    cache: &mut PreflightCache,
    now: SystemTime,
) -> Result<(), PreflightError> {
    if !cors_check(request, response) {
        return Err(PreflightError("preflight CORS check failed".to_string()));
    }
    if !response.ok() {
        return Err(PreflightError(format!(
            "preflight status {} is not ok",
            response.status
        )));
    }
    let methods = extract_token_list(&response.header_list, "access-control-allow-methods")
        .map_err(|_| PreflightError("malformed Access-Control-Allow-Methods".to_string()))?;
    let header_names = extract_token_list(&response.header_list, "access-control-allow-headers")
        .map_err(|_| PreflightError("malformed Access-Control-Allow-Headers".to_string()))?
        .unwrap_or_default();
    let mut methods = methods.unwrap_or_default();
    if methods.is_empty() && request.use_cors_preflight {
        methods = vec![request.method.clone()];
    }
    let include = request.credentials_mode == CredentialsMode::Include;
    if !methods.contains(&request.method)
        && !is_cors_safelisted_method(&request.method)
        && (include || !methods.iter().any(|m| m == "*"))
    {
        return Err(PreflightError(format!(
            "method {} is not allowed by Access-Control-Allow-Methods",
            request.method
        )));
    }
    for (name, _) in request.header_list.iter() {
        if is_non_wildcard_header_name(name)
            && !header_names.iter().any(|h| h.eq_ignore_ascii_case(name))
        {
            return Err(PreflightError(format!(
                "header {name} must be listed explicitly in Access-Control-Allow-Headers"
            )));
        }
    }
    for name in cors_unsafe_request_header_names(&request.header_list) {
        if !header_names.iter().any(|h| h.eq_ignore_ascii_case(&name))
            && (include || !header_names.iter().any(|h| h == "*"))
        {
            return Err(PreflightError(format!(
                "header {name} is not allowed by Access-Control-Allow-Headers"
            )));
        }
    }
    let max_age = response
        .header_list
        .get_decode_split("access-control-max-age")
        .and_then(|values| {
            if values.len() == 1
                && !values[0].is_empty()
                && values[0].bytes().all(|b| b.is_ascii_digit())
            {
                values[0].parse::<u64>().ok()
            } else {
                None
            }
        })
        .map_or(DEFAULT_PREFLIGHT_AGE, Duration::from_secs)
        .min(MAX_PREFLIGHT_AGE);
    if max_age.is_zero() {
        return Ok(());
    }
    let credentials = include;
    for method in &methods {
        cache.insert(
            request,
            CacheItem::Method(method.clone()),
            credentials,
            max_age,
            now,
        );
    }
    for name in &header_names {
        cache.insert(
            request,
            CacheItem::Header(name.to_ascii_lowercase()),
            credentials,
            max_age,
            now,
        );
    }
    Ok(())
}

/// What a preflight cache entry allows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum CacheItem {
    /// A method (byte-exact, or `*`).
    Method(String),
    /// A header name (lowercase, or `*`).
    Header(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CacheKey {
    origin: String,
    url: String,
    credentials: bool,
    item: CacheItem,
}

/// The CORS-preflight cache.
#[derive(Debug, Clone, Default)]
pub struct PreflightCache {
    entries: BTreeMap<CacheKey, SystemTime>,
}

impl PreflightCache {
    /// An empty cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// The number of live and expired entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn insert(
        &mut self,
        request: &Request,
        item: CacheItem,
        credentials: bool,
        max_age: Duration,
        now: SystemTime,
    ) {
        let key = CacheKey {
            origin: request.serialized_origin(),
            url: request.current_url().as_str().to_string(),
            credentials,
            item,
        };
        self.entries.insert(key, now + max_age);
    }

    fn live(&self, request: &Request, item: &CacheItem, now: SystemTime) -> bool {
        let include = request.credentials_mode == CredentialsMode::Include;
        let origin = request.serialized_origin();
        let url = request.current_url().as_str();
        [false, true].into_iter().any(|credentials| {
            if !credentials && include {
                return false;
            }
            let key = CacheKey {
                origin: origin.clone(),
                url: url.to_string(),
                credentials,
                item: item.clone(),
            };
            self.entries.get(&key).is_some_and(|expiry| *expiry > now)
        })
    }

    /// "Method cache entry match".
    #[must_use]
    pub fn method_match(&self, request: &Request, method: &str, now: SystemTime) -> bool {
        self.live(request, &CacheItem::Method(method.to_string()), now)
            || (request.credentials_mode != CredentialsMode::Include
                && self.live(request, &CacheItem::Method("*".to_string()), now))
    }

    /// "Header-name cache entry match".
    #[must_use]
    pub fn header_match(&self, request: &Request, name: &str, now: SystemTime) -> bool {
        self.live(request, &CacheItem::Header(name.to_ascii_lowercase()), now)
            || (request.credentials_mode != CredentialsMode::Include
                && !is_non_wildcard_header_name(name)
                && self.live(request, &CacheItem::Header("*".to_string()), now))
    }

    /// "Clear cache entries" for the request's origin and URL (after a failed fetch).
    pub fn clear_for(&mut self, request: &Request) {
        let origin = request.serialized_origin();
        let url = request.current_url().as_str().to_string();
        self.entries
            .retain(|key, _| key.origin != origin || key.url != url);
    }

    /// Drop expired entries.
    pub fn purge(&mut self, now: SystemTime) {
        self.entries.retain(|_, expiry| *expiry > now);
    }
}
