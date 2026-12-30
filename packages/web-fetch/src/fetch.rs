//! The fetch algorithm (Fetch section 4): main fetch, scheme fetch, HTTP fetch,
//! HTTP-redirect fetch, HTTP-network-or-cache fetch, CORS-preflight fetch and
//! HTTP-network fetch, over a [`Transport`].

use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use switchy_http_cache::{Lookup, Storage as _};
use switchy_url::{Origin, Url};

use crate::address::{AddressKind, AddressRefusal};
use crate::body::{Body, BoxFuture, LimitedStream};
use crate::cached_body::{CopiedStream, NewEntry, SharedCache};
use crate::cookies::{CookieStore, context_for};
use crate::cors::{
    PreflightCache, cors_check, needs_preflight, preflight_headers, validate_preflight,
};
use crate::csp::{CspDecision, CspList, Disposition};
use crate::error::{NetworkError, NetworkErrorKind};
use crate::headers::{
    HeaderList, cors_unsafe_request_header_names, is_cors_safelisted_method, isomorphic_decode,
};
use crate::host::FetchHost;
use crate::limits::Semaphore;
use crate::mime::{MimeType, determine_nosniff};
use crate::mixed_content;
use crate::orb::{self, OrbDecision};
use crate::policy::{PolicyDecision, ResourcePolicy};
use crate::referrer::{ReferrerPolicy, determine_referrer};
use crate::request::{
    CacheMode, CredentialsMode, Destination, Mode, RedirectMode, Referrer, Request, RequestOrigin,
    ResponseTainting,
};
use crate::response::{
    CacheState, Response, ResponseType, is_null_body_status, is_redirect_status,
};
use crate::site::{
    includes_credentials, is_bad_port, is_http_scheme, is_local_scheme, is_trustworthy_url,
    same_site,
};
use crate::sri;
use crate::transport::{HttpRequest, Transport};

/// How a [`Fetcher`] behaves.
#[derive(Clone)]
pub struct FetchConfig {
    /// The resource policy and limits.
    pub policy: ResourcePolicy,
    /// The `User-Agent` sent when a request has none.
    pub user_agent: Option<String>,
    /// The `Accept-Language` sent when a request has none.
    pub accept_language: Option<String>,
    /// Where cookies live; `None` sends and stores no cookies.
    pub cookies: Option<Arc<dyn CookieStore>>,
    /// The size in bytes of an HTTP cache of the fetcher's own; `None` disables it.
    pub cache_bytes: Option<usize>,
    /// The HTTP cache the fetcher shares with others, instead of one of its own.
    pub shared_cache: Option<SharedCache>,
    /// Whose entries of [`Self::shared_cache`] the fetcher uses and makes: those of fetchers
    /// with another partition are not there for it. Without spaces at its ends.
    pub cache_partition: String,
    /// Apply opaque response blocking to `no-cors` responses.
    pub orb: bool,
    /// Send `Sec-Fetch-*` metadata headers to potentially trustworthy URLs.
    pub fetch_metadata: bool,
}

impl Default for FetchConfig {
    fn default() -> Self {
        Self {
            policy: ResourcePolicy::default(),
            user_agent: None,
            accept_language: None,
            cookies: None,
            cache_bytes: None,
            shared_cache: None,
            cache_partition: String::new(),
            orb: true,
            fetch_metadata: true,
        }
    }
}

impl std::fmt::Debug for FetchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchConfig")
            .field("policy", &self.policy)
            .field("user_agent", &self.user_agent)
            .field("cookies", &self.cookies.is_some())
            .field("cache_bytes", &self.cache_bytes)
            .field("shared_cache", &self.shared_cache)
            .field("cache_partition", &self.cache_partition)
            .field("orb", &self.orb)
            .field("fetch_metadata", &self.fetch_metadata)
            .finish_non_exhaustive()
    }
}

struct Inner<T> {
    transport: T,
    host: Arc<dyn FetchHost>,
    config: FetchConfig,
    preflight: Arc<Mutex<PreflightCache>>,
    cache: Option<SharedCache>,
    semaphore: Semaphore,
    /// Bodies that may be open at once, if they are counted apart from the exchanges.
    bodies: Option<Semaphore>,
}

/// Runs fetches over a transport. Cheap to clone; clones share caches and limits.
pub struct Fetcher<T> {
    inner: Arc<Inner<T>>,
}

impl<T> Clone for Fetcher<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> std::fmt::Debug for Fetcher<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetcher")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

fn error(kind: NetworkErrorKind, message: impl Into<String>) -> Response {
    Response::network_error(kind, message)
}

fn lock<V>(mutex: &Mutex<V>) -> std::sync::MutexGuard<'_, V> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The URL in a key of the cache (see [`FetchConfig::cache_partition`]).
fn url_of(key: &str) -> &str {
    key.rsplit(' ').next().unwrap_or_default()
}

/// Whether the head says that the body has more bytes than one of the limits.
fn is_too_long(
    head: &switchy_http_cache::Response,
    limit: Option<u64>,
    cache_bytes: usize,
) -> bool {
    let length = head
        .headers
        .get("content-length")
        .and_then(|value| value.trim().parse::<u64>().ok());
    let cache_bytes = u64::try_from(cache_bytes).ok();
    length.is_some_and(|length| {
        limit
            .into_iter()
            .chain(cache_bytes)
            .any(|most| length > most)
    })
}

/// Take the body from a (possibly filtered) response.
fn take_body(response: &mut Response) -> Option<Body> {
    if response.body.is_some() {
        return response.body.take();
    }
    response.internal.as_deref_mut().and_then(|i| i.body.take())
}

impl<T: Transport> Fetcher<T> {
    /// A fetcher over `transport` with `host` and `config`.
    #[must_use]
    pub fn new(transport: T, host: Arc<dyn FetchHost>, config: FetchConfig) -> Self {
        let cache =
            (config.shared_cache.clone()).or_else(|| config.cache_bytes.map(SharedCache::new));
        let semaphore = Semaphore::new(config.policy.limits.max_concurrent);
        Self {
            inner: Arc::new(Inner {
                transport,
                host,
                config,
                preflight: Arc::default(),
                cache,
                semaphore,
                bodies: None,
            }),
        }
    }

    /// A fetcher for responses that are read while they come: over `transport`, with the caches
    /// of this one.
    ///
    /// An exchange counts as in flight until its head is there. Then its body counts as one of
    /// the `max_bodies` that may be open, and further requests wait. The bound on the size of
    /// bodies holds for those that are read as a whole, not for what passes through a stream.
    ///
    /// Its exchanges are not counted with those of this fetcher: a thread that blocks for one
    /// here must not wait for others that it alone can finish.
    #[must_use]
    pub fn streaming<U: Transport>(&self, transport: U, max_bodies: usize) -> Fetcher<U> {
        let config = self.inner.config.clone();
        Fetcher {
            inner: Arc::new(Inner {
                transport,
                host: Arc::clone(&self.inner.host),
                semaphore: Semaphore::new(config.policy.limits.max_concurrent),
                config,
                preflight: Arc::clone(&self.inner.preflight),
                cache: self.inner.cache.clone(),
                bodies: Some(Semaphore::new(max_bodies)),
            }),
        }
    }

    /// The configuration.
    #[must_use]
    pub fn config(&self) -> &FetchConfig {
        &self.inner.config
    }

    /// Connect to the server of `url`, if it is one the policy permits to ask
    /// ([`Transport::preconnect`]).
    pub fn preconnect(&self, url: &Url) {
        let network = &self.inner.config.policy.network;
        if is_http_scheme(url.scheme()) && network.permits_host(url.hostname()) {
            self.inner.transport.preconnect(url);
        }
    }

    /// The transport.
    #[must_use]
    pub fn transport(&self) -> &T {
        &self.inner.transport
    }

    /// The bytes that unfinished copies of bodies for the HTTP cache take: never more than the
    /// cache may have. A body whose copy has no room goes on without one.
    #[must_use]
    pub fn copied_bytes(&self) -> usize {
        (self.inner.cache.as_ref()).map_or(0, |cache| cache.copies.bytes())
    }

    /// The number of entries in the CORS-preflight cache.
    #[must_use]
    pub fn preflight_cache_len(&self) -> usize {
        lock(&self.inner.preflight).len()
    }

    /// Fetch `request`. Failures are network error responses
    /// ([`Response::is_network_error`]).
    pub async fn fetch(&self, mut request: Request) -> Response {
        if matches!(request.origin, RequestOrigin::Client) {
            request.origin = RequestOrigin::Origin(request.resolved_origin());
        }
        if !crate::headers::is_method(&request.method) {
            return error(NetworkErrorKind::BadRequest, "invalid method");
        }
        if let Some(Body::Stream(_)) = &request.body
            && let Some(body) = request.body.take()
        {
            match body.read_all(None).await {
                Ok(bytes) => request.body = Some(Body::Bytes(bytes)),
                Err(e) => return Response::from_error(e),
            }
        }
        if !request.header_list.contains("accept") {
            request.header_list.append(
                "Accept",
                request.destination.default_accept().as_bytes().to_vec(),
            );
        }
        if !request.header_list.contains("accept-language")
            && let Some(language) = &self.inner.config.accept_language
        {
            request
                .header_list
                .append("Accept-Language", language.as_bytes().to_vec());
        }
        self.main_fetch(&mut request, false).await
    }

    /// Fetch `request` and read the whole body (within the body limit).
    ///
    /// # Errors
    ///
    /// * The network error, or a body read failure.
    pub async fn fetch_bytes(&self, request: Request) -> Result<(Response, Vec<u8>), NetworkError> {
        let (response, body) = self.fetch_body(request).await?;
        let body = match body {
            Some(body) => {
                body.read_all(self.inner.config.policy.limits.max_body_bytes)
                    .await?
            }
            None => Vec::new(),
        };
        Ok((response, body))
    }

    /// [`Self::fetch_bytes`], which calls `came` with the response and each piece of its body
    /// when it is there (over a transport that streams; else the whole body is one).
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch_bytes`].
    pub async fn fetch_pieces(
        &self,
        request: Request,
        mut came: impl FnMut(&Response, &[u8]) + Send,
    ) -> Result<(Response, Vec<u8>), NetworkError> {
        let limit = self.inner.config.policy.limits.max_body_bytes;
        let (response, body) = self.fetch_body(request).await?;
        let mut stream = match body {
            Some(Body::Stream(stream)) => stream,
            Some(body) => {
                let bytes = body.read_all(limit).await?;
                came(&response, &bytes);
                return Ok((response, bytes));
            }
            None => return Ok((response, Vec::new())),
        };
        let mut bytes = Vec::new();
        while let Some(piece) = stream.next_chunk().await? {
            let length = u64::try_from(bytes.len() + piece.len()).unwrap_or(u64::MAX);
            if limit.is_some_and(|limit| length > limit) {
                return Err(crate::body::limit_error(limit));
            }
            came(&response, &piece);
            bytes.extend_from_slice(&piece);
        }
        Ok((response, bytes))
    }

    async fn fetch_body(&self, request: Request) -> Result<(Response, Option<Body>), NetworkError> {
        let mut response = self.fetch(request).await;
        if let Some(error) = response.error.clone() {
            return Err(error);
        }
        let body = take_body(&mut response);
        Ok((response, body))
    }

    fn report(&self, decision: &CspDecision) {
        for violation in &decision.violations {
            self.inner.host.report_violation(violation);
        }
    }

    fn csp_list(request: &Request) -> Option<CspList> {
        request
            .client
            .as_ref()
            .map(|c| c.policy_container.csp_list.clone())
            .filter(|list| !list.is_empty())
    }

    /// Main fetch.
    fn main_fetch<'a>(
        &'a self,
        request: &'a mut Request,
        recursive: bool,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            if request.local_urls_only && !is_local_url(request.current_url()) {
                return error(NetworkErrorKind::Mode, "only local URLs may be fetched");
            }
            let csp = Self::csp_list(request);
            let origin = request.resolved_origin();
            if let Some(csp) = &csp {
                self.report(&csp.check_request(request, &origin, Some(Disposition::Report)));
            }
            mixed_content::upgrade_insecure_request(request);
            mixed_content::upgrade_mixed_content(request);
            if let Some(response) = self.blocked(request, csp.as_ref(), &origin) {
                return response;
            }
            if request.referrer_policy == ReferrerPolicy::Empty {
                request.referrer_policy =
                    request.client.as_ref().map_or(ReferrerPolicy::Empty, |c| {
                        c.policy_container.referrer_policy
                    });
            }
            Self::set_referrer(request);

            let url = request.current_url().clone();
            let response = if (url.origin().same_origin(&origin)
                && request.response_tainting == ResponseTainting::Basic)
                || url.scheme() == "data"
                || matches!(request.mode, Mode::Navigate | Mode::WebSocket)
            {
                request.response_tainting = ResponseTainting::Basic;
                self.scheme_fetch(request).await
            } else if request.mode == Mode::SameOrigin {
                error(
                    NetworkErrorKind::Mode,
                    "cross-origin request in same-origin mode",
                )
            } else if request.mode == Mode::NoCors {
                if request.redirect_mode == RedirectMode::Follow {
                    request.response_tainting = ResponseTainting::Opaque;
                    self.scheme_fetch(request).await
                } else {
                    error(
                        NetworkErrorKind::Mode,
                        "no-cors requests must follow redirects",
                    )
                }
            } else if !is_http_scheme(url.scheme()) {
                error(
                    NetworkErrorKind::Scheme,
                    format!("{} is not an HTTP(S) URL", url.scheme()),
                )
            } else if request.use_cors_preflight
                || (request.unsafe_request
                    && (!is_cors_safelisted_method(&request.method)
                        || !cors_unsafe_request_header_names(&request.header_list).is_empty()))
            {
                request.response_tainting = ResponseTainting::Cors;
                let response = self.http_fetch(request, true).await;
                if response.is_network_error() {
                    lock(&self.inner.preflight).clear_for(request);
                }
                response
            } else {
                request.response_tainting = ResponseTainting::Cors;
                self.http_fetch(request, false).await
            };
            if recursive {
                return response;
            }
            self.finalize(request, response, csp.as_ref(), &origin)
                .await
        })
    }

    /// Main fetch step 6 plus the resource policy.
    fn blocked(
        &self,
        request: &Request,
        csp: Option<&CspList>,
        origin: &Origin,
    ) -> Option<Response> {
        let url = request.current_url();
        if is_http_scheme(url.scheme()) && url.port().is_some_and(is_bad_port) {
            return Some(error(
                NetworkErrorKind::BadPort,
                format!("port {} is blocked", url.port_str()),
            ));
        }
        if mixed_content::should_block_request(request) {
            return Some(error(
                NetworkErrorKind::MixedContent,
                format!("mixed content: {url}"),
            ));
        }
        if let Some(csp) = csp {
            let decision = csp.check_request(request, origin, Some(Disposition::Enforce));
            self.report(&decision);
            if decision.blocked {
                return Some(error(
                    NetworkErrorKind::Csp,
                    format!("blocked by Content Security Policy: {url}"),
                ));
            }
        }
        let policy = &self.inner.config.policy;
        if let PolicyDecision::Block(reason) = policy.decide(request) {
            return Some(error(NetworkErrorKind::Policy, reason));
        }
        // Hosts that say where they are need no lookup, which a proxy would do elsewhere.
        if let Some(address) = AddressKind::of_host(url)
            && address < policy.nearest(request)
        {
            return Some(self.refuse_address(request, address));
        }
        None
    }

    fn set_referrer(request: &mut Request) {
        let source = match &request.referrer {
            Referrer::NoReferrer => return,
            Referrer::Client => match &request.client {
                Some(client) if !client.origin.is_opaque() => client.creation_url.clone(),
                _ => {
                    request.referrer = Referrer::NoReferrer;
                    return;
                }
            },
            Referrer::Url(url) => url.clone(),
        };
        let policy = match request.referrer_policy {
            ReferrerPolicy::Empty => ReferrerPolicy::DEFAULT,
            policy => policy,
        };
        request.referrer = determine_referrer(&source, request.current_url(), policy)
            .map_or(Referrer::NoReferrer, Referrer::Url);
    }

    /// Main fetch steps 12 onwards: checks on the final response, filtering, null
    /// bodies and integrity.
    // One step after another of main fetch; splitting it would scatter the order.
    #[allow(clippy::too_many_lines)]
    async fn finalize(
        &self,
        request: &Request,
        mut response: Response,
        csp: Option<&CspList>,
        origin: &Origin,
    ) -> Response {
        if response.is_network_error() {
            return response;
        }
        let limit = self.inner.config.policy.limits.max_body_bytes;
        {
            let internal = response.internal_response_mut();
            if internal.url_list.is_empty() {
                internal.url_list.clone_from(&request.url_list);
            }
            internal.has_cross_origin_redirects = request
                .url_list
                .windows(2)
                .any(|pair| !pair[0].origin().same_origin(&pair[1].origin()));
            internal.timing_allow_passed = true;
        }
        if response.url_list.is_empty() && response.response_type != ResponseType::Opaque {
            response.url_list.clone_from(&request.url_list);
        }
        // Opaque response blocking.
        if self.inner.config.orb
            && request.response_tainting == ResponseTainting::Opaque
            && !response.is_filtered()
        {
            let body = match take_body(&mut response) {
                Some(body) => match body.read_all(limit).await {
                    Ok(bytes) => bytes,
                    Err(e) => return Response::from_error(e),
                },
                None => Vec::new(),
            };
            if let OrbDecision::Block(reason) =
                orb::check(response.status, &response.header_list, &body)
            {
                return error(
                    NetworkErrorKind::Orb,
                    format!("opaque response blocked: {reason}"),
                );
            }
            response.body = Some(Body::Bytes(body));
        }
        {
            let internal = response.internal_response();
            if mixed_content::should_block_response(request, internal.url()) {
                return error(NetworkErrorKind::MixedContent, "response is mixed content");
            }
            if let Some(csp) = csp {
                let decision = csp.check_response(request, &internal.url_list, origin);
                self.report(&decision);
                if decision.blocked {
                    return error(
                        NetworkErrorKind::Csp,
                        "response blocked by Content Security Policy",
                    );
                }
            }
            if blocked_by_mime_type(request.destination, &internal.header_list) {
                return error(
                    NetworkErrorKind::MimeType,
                    "response MIME type is not allowed for this destination",
                );
            }
            if blocked_by_nosniff(request.destination, &internal.header_list) {
                return error(
                    NetworkErrorKind::MimeType,
                    "blocked by X-Content-Type-Options: nosniff",
                );
            }
            if request.response_tainting == ResponseTainting::Opaque
                && internal.status == 206
                && internal.range_requested
                && !request.header_list.contains("range")
            {
                return error(
                    NetworkErrorKind::Orb,
                    "opaque partial response to a request without Range",
                );
            }
        }
        // Filter.
        if !response.is_filtered() {
            if request.response_tainting == ResponseTainting::Cors {
                expose_headers(request, &mut response);
            }
            response = match request.response_tainting {
                ResponseTainting::Basic => response.into_basic(),
                ResponseTainting::Cors => response.into_cors(),
                ResponseTainting::Opaque => response.into_opaque(),
            };
        }
        let status = response.internal_response().status;
        if matches!(request.method.as_str(), "HEAD" | "CONNECT") || is_null_body_status(status) {
            response.body = None;
            response.internal_response_mut().body = None;
        }
        if !request.integrity.is_empty() {
            if !matches!(
                response.response_type,
                ResponseType::Basic | ResponseType::Cors | ResponseType::Default
            ) {
                return error(
                    NetworkErrorKind::Integrity,
                    "integrity metadata on an opaque response",
                );
            }
            let bytes = match take_body(&mut response) {
                Some(body) => match body.read_all(limit).await {
                    Ok(bytes) => bytes,
                    Err(e) => return Response::from_error(e),
                },
                None => Vec::new(),
            };
            if !sri::bytes_match(&bytes, &request.integrity) {
                return error(
                    NetworkErrorKind::Integrity,
                    "subresource integrity mismatch",
                );
            }
            response.body = Some(Body::Bytes(bytes));
        }
        response
    }

    /// Scheme fetch.
    fn scheme_fetch<'a>(&'a self, request: &'a mut Request) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            let url = request.current_url().clone();
            let mut response = match url.scheme() {
                "about" => {
                    if url.path() == "blank" {
                        let mut response = Response::new(200);
                        response.status_message = b"OK".to_vec();
                        response
                            .header_list
                            .append("Content-Type", b"text/html;charset=utf-8".to_vec());
                        response.body = Some(Body::Bytes(Vec::new()));
                        response
                    } else {
                        error(NetworkErrorKind::Scheme, format!("{url} is not fetchable"))
                    }
                }
                "blob" => {
                    if request.method != "GET" {
                        return error(NetworkErrorKind::Blob, "blob: URLs only support GET");
                    }
                    let Some(entry) = self.inner.host.blob(&url) else {
                        return error(NetworkErrorKind::Blob, format!("no blob for {url}"));
                    };
                    let mut response = Response::new(200);
                    response.status_message = b"OK".to_vec();
                    response
                        .header_list
                        .append("Content-Length", entry.bytes.len().to_string().into_bytes());
                    let content_type = MimeType::parse(&entry.content_type)
                        .map_or_else(String::new, |m| m.serialize());
                    response
                        .header_list
                        .append("Content-Type", content_type.into_bytes());
                    response.body = Some(Body::Bytes(entry.bytes));
                    response
                }
                "data" => match crate::data_url::process(&url) {
                    Some(data) => {
                        let mut response = Response::new(200);
                        response.status_message = b"OK".to_vec();
                        response
                            .header_list
                            .append("Content-Type", data.mime_type.serialize().into_bytes());
                        response.body = Some(Body::Bytes(data.body));
                        response
                    }
                    None => error(NetworkErrorKind::DataUrl, "malformed data: URL"),
                },
                "file" => {
                    if !self.inner.config.policy.allow_file {
                        return error(NetworkErrorKind::Scheme, "file: URLs are disabled");
                    }
                    match self.inner.host.read_file(&url) {
                        Ok(file) => {
                            let mut response = Response::new(200);
                            response.status_message = b"OK".to_vec();
                            if let Some(mime) = file.mime_type {
                                response
                                    .header_list
                                    .append("Content-Type", mime.serialize().into_bytes());
                            }
                            response.body = Some(Body::Bytes(file.bytes));
                            response
                        }
                        Err(message) => error(NetworkErrorKind::File, message),
                    }
                }
                "http" | "https" => return self.http_fetch(request, false).await,
                _ => self.inner.host.custom_scheme(request).unwrap_or_else(|| {
                    error(
                        NetworkErrorKind::Scheme,
                        format!("{} URLs are not fetchable", url.scheme()),
                    )
                }),
            };
            if response.url_list.is_empty() {
                response.url_list.clone_from(&request.url_list);
            }
            response
        })
    }

    /// HTTP fetch.
    fn http_fetch<'a>(
        &'a self,
        request: &'a mut Request,
        make_preflight: bool,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            if make_preflight {
                let now = self.inner.host.now();
                let needed = needs_preflight(request, &lock(&self.inner.preflight), now);
                if needed {
                    let preflight = self.cors_preflight_fetch(request).await;
                    if preflight.is_network_error() {
                        return preflight;
                    }
                }
            }
            let response = self.http_network_or_cache_fetch(request).await;
            if response.is_network_error() {
                return response;
            }
            if request.response_tainting == ResponseTainting::Cors
                && !cors_check(request, &response)
            {
                return error(
                    NetworkErrorKind::Cors,
                    format!("CORS check failed for {}", request.current_url()),
                );
            }
            if (request.response_tainting == ResponseTainting::Opaque
                || response.response_type == ResponseType::Opaque)
                && corp_blocks(request, &response)
            {
                return error(
                    NetworkErrorKind::Orb,
                    "blocked by Cross-Origin-Resource-Policy",
                );
            }
            if is_redirect_status(response.status) {
                if response.status != 303
                    && request.body.is_some()
                    && request.body.as_ref().and_then(Body::as_bytes).is_none()
                {
                    return error(NetworkErrorKind::Redirect, "cannot replay a streamed body");
                }
                return match request.redirect_mode {
                    RedirectMode::Error => {
                        error(NetworkErrorKind::Redirect, "redirect mode is error")
                    }
                    RedirectMode::Manual => {
                        if request.mode == Mode::Navigate {
                            response
                        } else {
                            response.into_opaque_redirect()
                        }
                    }
                    RedirectMode::Follow => self.http_redirect_fetch(request, response).await,
                };
            }
            response
        })
    }

    /// HTTP-redirect fetch.
    async fn http_redirect_fetch(&self, request: &mut Request, response: Response) -> Response {
        let internal = response.internal_response();
        let fragment = request.current_url().fragment().map(str::to_string);
        let location = match internal.location_url(fragment.as_deref()) {
            None => return response,
            Some(Err(())) => return error(NetworkErrorKind::Redirect, "invalid Location"),
            Some(Ok(location)) => location,
        };
        if !is_http_scheme(location.scheme()) {
            return error(
                NetworkErrorKind::Redirect,
                format!("redirect to a {} URL", location.scheme()),
            );
        }
        if request.redirect_count >= self.inner.config.policy.limits.max_redirects {
            return error(NetworkErrorKind::Redirect, "too many redirects");
        }
        request.redirect_count += 1;
        let request_origin = request.resolved_origin();
        let location_origin = location.origin();
        if request.mode == Mode::Cors
            && includes_credentials(&location)
            && !request_origin.same_origin(&location_origin)
        {
            return error(
                NetworkErrorKind::Redirect,
                "cross-origin redirect to a URL with credentials",
            );
        }
        if request.response_tainting == ResponseTainting::Cors && includes_credentials(&location) {
            return error(
                NetworkErrorKind::Redirect,
                "CORS redirect to a URL with credentials",
            );
        }
        let status = internal.status;
        if ((status == 301 || status == 302) && request.method == "POST")
            || (status == 303 && !matches!(request.method.as_str(), "GET" | "HEAD"))
        {
            request.method = "GET".to_string();
            request.body = None;
            for name in [
                "content-encoding",
                "content-language",
                "content-location",
                "content-type",
            ] {
                request.header_list.delete(name);
            }
        }
        let current_origin = request.current_url().origin();
        if !current_origin.same_origin(&location_origin) {
            request.header_list.delete("authorization");
        }
        if request.response_tainting == ResponseTainting::Cors
            && !location_origin.same_origin(&current_origin)
            && !request_origin.same_origin(&current_origin)
        {
            request.tainted_origin = true;
        }
        let policy = ReferrerPolicy::from_headers(&internal.header_list);
        drop(response);
        request.url_list.push(location);
        if policy != ReferrerPolicy::Empty {
            request.referrer_policy = policy;
        }
        self.main_fetch(request, true).await
    }

    /// CORS-preflight fetch.
    async fn cors_preflight_fetch(&self, request: &Request) -> Response {
        let mut preflight = Request::new(request.current_url().clone());
        preflight.method = "OPTIONS".to_string();
        preflight.header_list = preflight_headers(request);
        preflight.initiator = request.initiator;
        preflight.destination = request.destination;
        preflight.origin = RequestOrigin::Origin(request.resolved_origin());
        preflight.tainted_origin = request.tainted_origin;
        preflight.referrer = request.referrer.clone();
        preflight.referrer_policy = request.referrer_policy;
        preflight.mode = Mode::Cors;
        preflight.response_tainting = ResponseTainting::Cors;
        preflight.credentials_mode = CredentialsMode::Omit;
        preflight.cache_mode = CacheMode::NoStore;
        preflight.client.clone_from(&request.client);
        preflight.is_by_script = request.is_by_script;
        let response = self.http_network_or_cache_fetch(&preflight).await;
        if response.is_network_error() {
            return response;
        }
        let now = self.inner.host.now();
        let result = validate_preflight(request, &response, &mut lock(&self.inner.preflight), now);
        match result {
            Ok(()) => response,
            Err(e) => error(NetworkErrorKind::Cors, e.0),
        }
    }

    /// Refuses `request`, whose host is at an address of the kind `address`.
    fn refuse_address(&self, request: &Request, address: AddressKind) -> Response {
        if let Some(client) = &request.client {
            let refusal = AddressRefusal::new(&client.origin, address);
            self.inner.host.report_refused_address(&refusal);
        }
        Response::from_error(self.inner.config.policy.refused_address(request, address))
    }

    /// HTTP-network-or-cache fetch.
    #[allow(clippy::too_many_lines)]
    async fn http_network_or_cache_fetch(&self, request: &Request) -> Response {
        let include_credentials = request.credentials_mode == CredentialsMode::Include
            || (request.credentials_mode == CredentialsMode::SameOrigin
                && request.response_tainting == ResponseTainting::Basic);
        let mut headers = request.header_list.clone();
        let mut cache_mode = request.cache_mode;
        if cache_mode == CacheMode::Default
            && [
                "if-modified-since",
                "if-none-match",
                "if-unmodified-since",
                "if-match",
                "if-range",
            ]
            .iter()
            .any(|name| headers.contains(name))
        {
            cache_mode = CacheMode::NoStore;
        }
        if cache_mode == CacheMode::NoCache
            && !request.prevent_no_cache_cache_control_header_modification
            && !headers.contains("cache-control")
        {
            headers.append("Cache-Control", b"max-age=0".to_vec());
        }
        if matches!(cache_mode, CacheMode::NoStore | CacheMode::Reload) {
            if !headers.contains("pragma") {
                headers.append("Pragma", b"no-cache".to_vec());
            }
            if !headers.contains("cache-control") {
                headers.append("Cache-Control", b"no-cache".to_vec());
            }
        }
        if headers.contains("range") {
            headers.append("Accept-Encoding", b"identity".to_vec());
        }
        if let Referrer::Url(referrer) = &request.referrer {
            headers.append("Referer", referrer.as_str().as_bytes().to_vec());
        }
        append_origin_header(request, &mut headers);
        if self.inner.config.fetch_metadata && is_trustworthy_url(request.current_url()) {
            append_fetch_metadata(request, &mut headers);
        }
        if !headers.contains("user-agent")
            && let Some(agent) = &self.inner.config.user_agent
        {
            headers.append("User-Agent", agent.as_bytes().to_vec());
        }
        let url = request.current_url().clone();
        let now = self.inner.host.now();
        if include_credentials {
            if let Some(store) = &self.inner.config.cookies
                && !headers.contains("cookie")
                && let Some(cookie) = store.cookie_header(&url, context_for(request), now)
            {
                headers.append("Cookie", cookie.into_bytes());
            }
            if !headers.contains("authorization")
                && request.use_url_credentials
                && includes_credentials(&url)
            {
                let user = switchy_url::percent::decode(url.username().as_bytes()).into_owned();
                let pass = switchy_url::percent::decode(url.password().as_bytes()).into_owned();
                let mut pair = user;
                pair.push(b':');
                pair.extend_from_slice(&pass);
                headers.append(
                    "Authorization",
                    format!("Basic {}", crate::base64::encode(&pair)).into_bytes(),
                );
            }
        }
        let mut wire_url = url.clone();
        wire_url.set_username("");
        wire_url.set_password("");
        let partition = &self.inner.config.cache_partition;
        // (A URL has no spaces.)
        let key_of = |url: &str| format!("{partition} {url}");
        let cache_key = key_of(wire_url.without_fragment());
        let is_shared = self.inner.config.shared_cache.is_some();
        // A frame's document is not shared: it is governed by the address it came from, which
        // is known of a response of the network only.
        let cache =
            (self.inner.cache.as_ref()).filter(|_| !(is_shared && request.is_navigation_request()));
        let cache_request = switchy_http_cache::Request {
            method: request.method.clone(),
            url: cache_key.clone(),
            headers: headers.to_wire(),
        };

        let mut stored: Option<Response> = None;
        let mut revalidate: Option<switchy_http_cache::Entry> = None;
        if let Some(SharedCache { cache, .. }) = cache
            && !matches!(cache_mode, CacheMode::NoStore | CacheMode::Reload)
        {
            let mut cache = lock(cache);
            match cache_mode {
                CacheMode::ForceCache | CacheMode::OnlyIfCached => {
                    if matches!(request.method.as_str(), "GET" | "HEAD") {
                        let entry = cache
                            .storage()
                            .get(&cache_key)
                            .into_iter()
                            .filter(|e| e.matches(&cache_request))
                            .max_by_key(|e| e.response_time);
                        stored = entry.map(|e| response_from_entry(e, CacheState::Local, now));
                    }
                }
                _ => match cache.lookup(&cache_request, now) {
                    // `no-cache` revalidates even a fresh response.
                    Lookup::Fresh(entry) | Lookup::StaleWhileRevalidate(entry, _)
                        if cache_mode == CacheMode::NoCache =>
                    {
                        let conditional = switchy_http_cache::policy::conditional_headers(&entry);
                        if !conditional.is_empty() {
                            for (name, value) in conditional.iter() {
                                headers.set(name, value.to_vec());
                            }
                            revalidate = Some(entry);
                        }
                    }
                    // Nothing revalidates in the background: a page may use what it has, but
                    // not all that come after it.
                    Lookup::StaleWhileRevalidate(entry, _) if is_shared => {
                        let conditional = switchy_http_cache::policy::conditional_headers(&entry);
                        if !conditional.is_empty() {
                            for (name, value) in conditional.iter() {
                                headers.set(name, value.to_vec());
                            }
                            revalidate = Some(entry);
                        }
                    }
                    Lookup::Fresh(entry) | Lookup::StaleWhileRevalidate(entry, _) => {
                        stored = Some(response_from_entry(entry, CacheState::Local, now));
                    }
                    Lookup::Revalidate(entry, conditional) => {
                        for (name, value) in conditional.iter() {
                            headers.set(name, value.to_vec());
                        }
                        revalidate = Some(entry);
                    }
                    Lookup::Miss { .. } => {}
                },
            }
            drop(cache);
        }
        if stored.is_none() && cache_mode == CacheMode::OnlyIfCached {
            return error(
                NetworkErrorKind::Cache,
                "only-if-cached and nothing is cached",
            );
        }
        let mut response = if let Some(stored) = stored {
            stored
        } else {
            if !headers.contains("priority") {
                headers.append("Priority", request.urgency().as_bytes().to_vec());
            }
            let http_request = HttpRequest {
                method: request.method.clone(),
                url: wire_url,
                headers,
                body: request
                    .body
                    .as_ref()
                    .and_then(Body::as_bytes)
                    .map(<[u8]>::to_vec),
                timeout: self.inner.config.policy.limits.timeout,
                nearest: self.inner.config.policy.nearest(request),
            };
            let request_time = now;
            let mut forward = self
                .http_network_fetch(request, http_request, include_credentials)
                .await;
            if forward.is_network_error() {
                return forward;
            }
            let response_time = self.inner.host.now();
            let mut result = None;
            if let Some(shared) = cache {
                let cache = &shared.cache;
                let head = switchy_http_cache::Response {
                    status: forward.status,
                    headers: forward.header_list.to_wire(),
                };
                if !matches!(
                    request.method.as_str(),
                    "GET" | "HEAD" | "OPTIONS" | "TRACE"
                ) && (200..=399).contains(&forward.status)
                {
                    let base = url.clone();
                    lock(cache).invalidate(
                        &cache_request,
                        &head,
                        |value| {
                            Url::parse_with_base(value, Some(&base))
                                .ok()
                                .map(|url| key_of(&url.into_string()))
                        },
                        |a, b| match (Url::parse(url_of(a)), Url::parse(url_of(b))) {
                            (Ok(a), Ok(b)) => a.origin().same_origin(&b.origin()),
                            _ => false,
                        },
                    );
                }
                if let Some(entry) = revalidate.take()
                    && forward.status == 304
                    && let Some(entry) = lock(cache).revalidated(
                        &cache_request,
                        entry,
                        &head,
                        request_time,
                        response_time,
                    )
                {
                    result = Some(response_from_entry(
                        entry,
                        CacheState::Validated,
                        response_time,
                    ));
                }
                if result.is_none()
                    && cache_mode != CacheMode::NoStore
                    && switchy_http_cache::policy::is_storable(
                        lock(cache).policy(),
                        &cache_request,
                        &head,
                    )
                    && let Some(body) = forward.body.take()
                {
                    forward.body = match self
                        .cached(
                            shared,
                            body,
                            cache_request,
                            head,
                            [request_time, response_time],
                        )
                        .await
                    {
                        Ok(body) => Some(body),
                        Err(e) => return Response::from_error(e),
                    };
                }
            }
            result.unwrap_or(forward)
        };
        response.url_list.clone_from(&request.url_list);
        response.range_requested = request.header_list.contains("range");
        response.request_includes_credentials = include_credentials;
        response
    }

    /// The `body` of a storable response, which goes to the cache: at once if it is there or
    /// nobody will read it, else when its end was read.
    async fn cached(
        &self,
        shared: &SharedCache,
        body: Body,
        request: switchy_http_cache::Request,
        head: switchy_http_cache::Response,
        [request_time, response_time]: [SystemTime; 2],
    ) -> Result<Body, NetworkError> {
        let limit = self.inner.config.policy.limits.max_body_bytes;
        let entry = NewEntry {
            cache: Arc::clone(&shared.cache),
            request,
            head,
            request_time,
            response_time,
        };
        match body {
            Body::Stream(inner) if is_too_long(&entry.head, limit, shared.limit()) => {
                Ok(Body::Stream(inner))
            }
            Body::Stream(inner)
                if !is_redirect_status(entry.head.status)
                    && !is_null_body_status(entry.head.status) =>
            {
                let limit = limit.and_then(|limit| usize::try_from(limit).ok());
                let copies = shared.copies.clone();
                Ok(Body::Stream(Box::new(CopiedStream::new(
                    inner, limit, entry, copies,
                ))))
            }
            body => {
                let bytes = body.read_all(limit).await?;
                entry.store(bytes.clone());
                Ok(Body::Bytes(bytes))
            }
        }
    }

    /// HTTP-network fetch: one exchange through the transport.
    async fn http_network_fetch(
        &self,
        request: &Request,
        http_request: HttpRequest,
        include_credentials: bool,
    ) -> Response {
        let slot = match &self.inner.bodies {
            Some(bodies) => Some(bodies.acquire().await),
            None => None,
        };
        let permit = self.inner.semaphore.acquire().await;
        let url = http_request.url.clone();
        let limit = self.inner.config.policy.limits.max_body_bytes;
        let reply = match self.inner.transport.send(http_request).await {
            Ok(reply) => reply,
            Err(NetworkError {
                kind: NetworkErrorKind::Address(address),
                ..
            }) => {
                return self.refuse_address(request, address);
            }
            Err(e) => return Response::from_error(e),
        };
        let mut response = Response::new(reply.status);
        response.status_message = reply.status_message;
        response.header_list = reply.headers;
        response.address = reply.address;
        response.body = Some(match reply.body {
            Body::Bytes(bytes) => {
                drop(permit);
                if limit.is_some_and(|limit| u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit)
                {
                    return error(
                        NetworkErrorKind::Limit,
                        format!("{url}: body exceeds {} bytes", limit.unwrap_or_default()),
                    );
                }
                Body::Bytes(bytes)
            }
            Body::Stream(stream) => Body::Stream(Box::new(match slot {
                Some(slot) => {
                    drop(permit);
                    LimitedStream::new(stream, None, slot)
                }
                None => LimitedStream::new(stream, limit, permit),
            })),
        });
        if include_credentials && let Some(store) = &self.inner.config.cookies {
            let fields: Vec<String> = response
                .header_list
                .get_all("set-cookie")
                .map(isomorphic_decode)
                .collect();
            if !fields.is_empty() {
                store.store(
                    request.current_url(),
                    &fields,
                    context_for(request),
                    self.inner.host.now(),
                );
            }
        }
        response
    }
}

/// A local URL: its scheme is `about`, `blob` or `data`.
fn is_local_url(url: &Url) -> bool {
    is_local_scheme(url.scheme())
}

fn response_from_entry(
    entry: switchy_http_cache::Entry,
    state: CacheState,
    now: std::time::SystemTime,
) -> Response {
    let mut response = Response::new(entry.status);
    response.header_list = HeaderList::from_wire(&entry.headers);
    response
        .header_list
        .set("Age", entry.age_seconds(now).to_string().into_bytes());
    response.body = Some(Body::Bytes(entry.body));
    response.cache_state = state;
    response
}

fn expose_headers(request: &Request, response: &mut Response) {
    let Ok(Some(names)) =
        crate::cors::extract_token_list(&response.header_list, "access-control-expose-headers")
    else {
        return;
    };
    if request.credentials_mode != CredentialsMode::Include && names.iter().any(|n| n == "*") {
        let mut all: Vec<String> = Vec::new();
        for (name, _) in response.header_list.iter() {
            if !all.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                all.push(name.to_string());
            }
        }
        response.cors_exposed_header_names = all;
    } else {
        response.cors_exposed_header_names = names;
    }
}

/// "Append a request `Origin` header".
fn append_origin_header(request: &Request, headers: &mut HeaderList) {
    let mut serialized = request.serialized_origin();
    if request.response_tainting == ResponseTainting::Cors || request.mode == Mode::WebSocket {
        headers.append("Origin", serialized.into_bytes());
    } else if !matches!(request.method.as_str(), "GET" | "HEAD") {
        if request.mode != Mode::Cors {
            let origin = request.resolved_origin();
            let current = request.current_url();
            match request.referrer_policy {
                ReferrerPolicy::NoReferrer => serialized = "null".to_string(),
                ReferrerPolicy::NoReferrerWhenDowngrade
                | ReferrerPolicy::StrictOrigin
                | ReferrerPolicy::StrictOriginWhenCrossOrigin
                | ReferrerPolicy::Empty => {
                    if matches!(&origin, Origin::Tuple { scheme, .. } if scheme == "https")
                        && current.scheme() != "https"
                    {
                        serialized = "null".to_string();
                    }
                }
                ReferrerPolicy::SameOrigin if !origin.same_origin(&current.origin()) => {
                    serialized = "null".to_string();
                }
                _ => {}
            }
        }
        headers.append("Origin", serialized.into_bytes());
    }
}

/// `Sec-Fetch-Dest`, `Sec-Fetch-Mode`, `Sec-Fetch-Site` and `Sec-Fetch-User`.
fn append_fetch_metadata(request: &Request, headers: &mut HeaderList) {
    let dest = match request.destination {
        Destination::Empty => "empty",
        d => d.as_str(),
    };
    headers.set("Sec-Fetch-Dest", dest.as_bytes().to_vec());
    headers.set("Sec-Fetch-Mode", request.mode.as_str().as_bytes().to_vec());
    let origin = request.resolved_origin();
    let site = if request.mode == Mode::Navigate && request.client.is_none() {
        "none"
    } else {
        let mut site = "same-origin";
        for url in &request.url_list {
            let url_origin = url.origin();
            if origin.same_origin(&url_origin) {
                continue;
            }
            if same_site(&origin, &url_origin) {
                site = "same-site";
            } else {
                site = "cross-site";
                break;
            }
        }
        if request.tainted_origin && site == "same-origin" {
            "cross-site"
        } else {
            site
        }
    };
    headers.set("Sec-Fetch-Site", site.as_bytes().to_vec());
    if request.mode == Mode::Navigate && request.user_activation {
        headers.set("Sec-Fetch-User", b"?1".to_vec());
    }
}

/// "Should response to request be blocked due to its MIME type?".
fn blocked_by_mime_type(destination: Destination, headers: &HeaderList) -> bool {
    let Some(mime) = headers.extract_mime_type() else {
        return false;
    };
    destination.is_script_like()
        && (mime.type_() == "audio"
            || mime.type_() == "image"
            || mime.type_() == "video"
            || mime.essence() == "text/csv")
}

/// "Should response to request be blocked due to nosniff?".
fn blocked_by_nosniff(destination: Destination, headers: &HeaderList) -> bool {
    if !determine_nosniff(headers) {
        return false;
    }
    let mime = headers.extract_mime_type();
    if destination.is_script_like() {
        return !mime.as_ref().is_some_and(MimeType::is_javascript);
    }
    if destination == Destination::Style {
        return mime.as_ref().is_none_or(|m| m.essence() != "text/css");
    }
    false
}

/// The cross-origin resource policy check.
fn corp_blocks(request: &Request, response: &Response) -> bool {
    let Some(policy) = response.header_list.get("cross-origin-resource-policy") else {
        return false;
    };
    let origin = request.resolved_origin();
    let url_origin = request.current_url().origin();
    if request.mode == Mode::Navigate {
        return false;
    }
    match policy.as_slice() {
        b"same-origin" => !origin.same_origin(&url_origin),
        b"same-site" => {
            let secure_ok = matches!(&origin, Origin::Tuple { scheme, .. } if scheme == "https")
                || request.current_url().scheme() != "https";
            !(crate::site::schemelessly_same_site(&origin, &url_origin) && secure_ok)
        }
        _ => false,
    }
}
