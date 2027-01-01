//! Asset requests through `bmux_web_fetch`: URL resolution against the document base, the
//! Fetch Standard (policy, CSP, mixed content, CORS for scripts, MIME sniffing, `data:`
//! URLs), and the host's resolver or transport.
//!
//! The engine never opens connections or reads files itself:
//!
//! * Page assets under the document's directory (the host's `bmux-page:` scheme, other
//!   custom schemes, and `file:` documents' siblings) are answered by the host's
//!   [`AssetResolver`] through `bmux_web_fetch`'s scheme hooks.
//! * `http(s)` requests the page policy permits go to the host's transport
//!   ([`NetworkHooks::transport`]) or, without one, to the [`AssetResolver`] as before.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::SystemTime;

use bmux_web_fetch::csp::{CspDecision, CspList, InlineType, SandboxFlags, Violation};
use bmux_web_fetch::csp_report::{
    ReportContext, ReportDelivery, ReportingEndpoints, ViolationEvent, report_requests,
};
use bmux_web_fetch::headers::HeaderList;
#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
use bmux_web_fetch::page::EventsRefused;
use bmux_web_fetch::page::{PageFetcher, ScriptRequest};
use bmux_web_fetch::policy::{PolicyDecision, RequestFilter};
use bmux_web_fetch::socket::Sockets;
use bmux_web_fetch::transport::Streaming;
use bmux_web_fetch::{
    AddressKind, AddressRefusal, BlobEntry, BlockingTransport, Destination, FetchClient,
    FetchConfig, FetchHost, Fetcher, FileData, HttpRequest, HttpResponse, MimeType, NetworkError,
    NetworkErrorKind, Priority, ReferrerPolicy, Request, ResourcePolicy, Response, SocketTransport,
    StaticHost, StreamingTransport, Url,
};

use crate::ahead::{Ahead, Key, Loaded, Spawn};
use crate::models::{ErrorKind, HtmlError, PagePolicy, ViolationDetail};
use crate::page_time::PageTime;

/// The base URL used when the host does not supply one.
pub const DEFAULT_BASE: &str = "bmux-page://page/";

/// A request the host's resolver answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRequest {
    /// The absolute URL.
    pub url: String,
    /// The path relative to the document's directory, when the URL lies under it.
    /// Hosts that store page assets by relative path use this.
    pub relative_path: Option<String>,
    /// Whether this is a network request permitted by the page's policy
    /// (rather than an asset under the document's directory).
    pub network: bool,
}

/// Supplies the bytes of page assets (images, stylesheets, fonts, scripts).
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

/// How a host connects documents to the network, beyond its [`AssetResolver`].
///
/// Every field is optional: without a transport, `http(s)` requests the policy permits are
/// answered by the resolver (whose responses carry no headers, so they are treated as
/// CORS-permitted, as the resolver is the host's own loader).
#[derive(Clone, Default)]
pub struct NetworkHooks {
    /// Performs `http(s)` exchanges (for example `bmux_web_fetch`'s `SwitchyTransport`
    /// wrapped in `Blocking`, or a host's own client). Fetch adds cookies, caching,
    /// redirects, CORS and the policy checks around it.
    pub transport: Option<Arc<dyn BlockingTransport>>,
    /// Performs the exchanges of scripts' `fetch()` beside the page, whose responses scripts
    /// then get while they come. Without it a script's request holds the page until its whole
    /// response is there.
    pub streaming: Option<Arc<dyn StreamingTransport>>,
    /// Opens the connections of scripts' `WebSocket`s. Without it each of them fails, as with a
    /// server that cannot be reached.
    pub sockets: Option<Arc<dyn SocketTransport>>,
    /// Called when something came for a script: `Document::next_wake` is due then. It may be
    /// called on any thread, also while the document works, so it must not call the document.
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs futures beside the page, on what [`Self::streaming`] needs. With both, a document
    /// loads its stylesheets, scripts and images at the same time, and
    /// [`crate::Document::layout`] shows what it has instead of waiting for the rest:
    /// [`Self::wake`] tells when there is more, [`crate::Document::next_wake`] is due then and
    /// the document's next tick goes on. Without it a document waits for each of them in turn.
    pub spawn: Option<Spawn>,
    /// As [`Self::spawn`], for what may take as long as a server wants: the requests of scripts,
    /// which [`Self::streaming`] limits. A host that ends what it spawns after some time must not
    /// do so here. Without it such a request goes on between what else the page does.
    pub spawn_lasting: Option<Spawn>,
    /// A document's time goes on by itself, also while its scripts run, as in any browser.
    /// Otherwise it is only what the host says ([`crate::Document::tick`]), so that a document
    /// does the same each time.
    pub live_time: bool,
    /// The embedder's side of fetch: the clock, `blob:` URLs, other `file:` URLs, other
    /// custom schemes and CSP violation reports. Page assets under the document's
    /// directory are still answered by the resolver first.
    pub host: Option<Arc<dyn FetchHost>>,
    /// The fetch configuration (cookie store, HTTP cache, `User-Agent`, ORB, resource
    /// blocking). Its resource policy's network access, file access and body limit are
    /// replaced by the page policy's.
    pub config: Option<FetchConfig>,
}

impl std::fmt::Debug for NetworkHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkHooks")
            .field("transport", &self.transport.is_some())
            .field("streaming", &self.streaming.is_some())
            .field("sockets", &self.sockets.is_some())
            .field("wake", &self.wake.is_some())
            .field("spawn", &self.spawn.is_some())
            .field("spawn_lasting", &self.spawn_lasting.is_some())
            .field("live_time", &self.live_time)
            .field("host", &self.host.is_some())
            .field("config", &self.config.is_some())
            .finish()
    }
}

/// What `filter` allows and the host's own one, too.
fn with_host_filter(
    filter: Arc<dyn RequestFilter>,
    host_filter: Option<Arc<dyn RequestFilter>>,
) -> Arc<dyn RequestFilter> {
    let Some(host_filter) = host_filter else {
        return filter;
    };
    Arc::new(move |request: &Request| match filter.decide(request) {
        PolicyDecision::Allow => host_filter.decide(request),
        blocked @ PolicyDecision::Block(_) => blocked,
    })
}

/// What a document's response said about it (the headers fetch honours: CSP and
/// `Referrer-Policy`), and its status (which CSP violation reports carry).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentResponse {
    /// The response's header fields.
    pub headers: Vec<(String, String)>,
    /// The HTTP status code; 0 for a document that was not fetched over HTTP (the
    /// default), as CSP reports' `statusCode` has it.
    pub status: u16,
    /// The kind of address it came from, if that is known (else the URL and then the internet
    /// count). A policy with a [`bmux_web_fetch::PrivateNetworkRule`] keeps the document's
    /// scripts from nearer ones.
    pub address: Option<AddressKind>,
}

impl DocumentResponse {
    /// A response with `status` and `headers`.
    #[must_use]
    pub const fn new(status: u16, headers: Vec<(String, String)>) -> Self {
        Self {
            headers,
            status,
            address: None,
        }
    }

    /// This response from an `address` of that kind.
    #[must_use]
    pub const fn with_address(mut self, address: Option<AddressKind>) -> Self {
        self.address = address;
        self
    }
}

/// The document's directory: the base URL up to its last `/`, without query or fragment.
fn directory(base: &Url) -> String {
    let text = base.without_fragment();
    let text = text.split('?').next().unwrap_or(text);
    text.rfind('/')
        .map_or_else(|| text.to_string(), |at| text[..=at].to_string())
}

/// The asset request for `url`: under the document's directory, with its relative path.
fn local_request(directory: &str, url: &Url) -> Option<AssetRequest> {
    let rest = url.as_str().strip_prefix(directory)?;
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    Some(AssetRequest {
        url: url.as_str().to_string(),
        relative_path: Some(percent_decode(path)),
        network: false,
    })
}

/// The MIME type a local asset is served with, from its extension (as browsers do for
/// `file:`).
fn extension_type(url: &Url) -> Option<&'static str> {
    let path = url.path().to_ascii_lowercase();
    let extension = path.rsplit_once('.')?.1;
    Some(match extension {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "json" | "map" => "application/json",
        "svg" | "svgz" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "wasm" => "application/wasm",
        _ => return None,
    })
}

fn local_response(url: &Url, bytes: Vec<u8>) -> Response {
    let mut response = Response::new(200);
    response.status_message = b"OK".to_vec();
    if let Some(mime) = extension_type(url) {
        response.header_list.append("Content-Type", mime);
    }
    response.body = Some(bmux_web_fetch::Body::Bytes(bytes));
    response
}

/// Whether fetch hands `url` to a scheme hook (rather than doing it itself).
fn is_local_scheme(url: &Url) -> bool {
    !matches!(url.scheme(), "http" | "https" | "data" | "blob" | "about")
}

/// The fetch host for one document: page assets from the resolver, the rest from the
/// host's own [`FetchHost`].
struct PageHost {
    directory: String,
    resolver: Arc<dyn AssetResolver>,
    inner: Option<Arc<dyn FetchHost>>,
    blobs: BlobStore,
    violations: Arc<Violations>,
    refused_address: RefusedAddress,
}

/// The first request that was refused because of its address, of a page and its frames.
type RefusedAddress = Arc<OnceLock<AddressRefusal>>;

/// The most CSP violations a document reports (events and reports); browsers rate-limit
/// reports similarly.
const MAX_VIOLATIONS: usize = 100;

/// CSP violations not yet delivered: `securitypolicyviolation` events for the document to
/// fire, and reports for it to send (both bounded; repeats of a report are dropped).
#[derive(Default)]
struct ViolationQueue {
    /// Where violations happen (the document URL, the user agent, report endpoints).
    context: Option<(ReportContext, ReportingEndpoints)>,
    /// Events to fire, with the element that caused each (`None`: the document).
    events: Vec<(ViolationDetail, Option<u64>)>,
    reports: Vec<ReportDelivery>,
    sent: BTreeSet<(String, String)>,
    recorded: usize,
}

/// The queue, and whether it holds anything (read without locking after every dispatch
/// and tick).
#[derive(Default)]
struct Violations {
    queue: Mutex<ViolationQueue>,
    pending: AtomicBool,
}

impl Violations {
    fn record(&self, violation: &Violation, origin: &ViolationOrigin) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(violation, origin);
        self.pending.store(true, Ordering::Release);
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, ViolationQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ViolationQueue {
    fn record(&mut self, violation: &Violation, origin: &ViolationOrigin) {
        if self.recorded >= MAX_VIOLATIONS {
            return;
        }
        self.recorded += 1;
        let Some((document, endpoints)) = &self.context else {
            return;
        };
        let mut context = document.clone();
        if let Some(location) = &origin.location {
            context.source_file = Url::parse(&location.file).ok();
            context.line_number = location.line;
            context.column_number = location.column;
        } else if origin.element.is_some() {
            // Inline content: the document is its source.
            context.source_file = Some(context.document_url.clone());
        }
        let context = &context;
        let event = ViolationEvent::new(violation, context);
        for delivery in report_requests(violation, context, endpoints) {
            // The same report to the same endpoint once per document.
            if self
                .sent
                .insert((delivery.url.as_str().to_string(), delivery.body.clone()))
            {
                self.reports.push(delivery);
            }
        }
        self.events.push((
            ViolationDetail {
                document_uri: event.document_uri,
                referrer: event.referrer,
                blocked_uri: event.blocked_uri,
                effective_directive: event.effective_directive,
                original_policy: event.original_policy,
                source_file: event.source_file,
                sample: event.sample,
                disposition: event.disposition.to_string(),
                status_code: event.status_code,
                line_number: event.line_number,
                column_number: event.column_number,
            },
            origin.element,
        ));
    }
}

/// What caused a violation: the element (inline content, attributes, a form) and the script
/// position (`eval`, a string timer), when known.
#[derive(Debug, Clone, Default)]
pub struct ViolationOrigin {
    /// The element (node id bits); its event is fired there while it is connected.
    pub element: Option<u64>,
    /// Where the script that caused it was running.
    pub location: Option<ScriptLocation>,
}

/// A position in a script, as CSP reports carry it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptLocation {
    /// The script's URL.
    pub file: String,
    /// 1-based line.
    pub line: u32,
    /// 1-based column.
    pub column: u32,
}

/// The document's blob URL store (`URL.createObjectURL`), by URL without its fragment.
type BlobStore = Arc<Mutex<BTreeMap<String, BlobEntry>>>;

/// A blob URL without its fragment (the store's key).
fn blob_key(url: &str) -> &str {
    url.split_once('#').map_or(url, |(key, _)| key)
}

impl PageHost {
    fn local(&self, url: &Url) -> Option<Vec<u8>> {
        self.resolver.resolve(&local_request(&self.directory, url)?)
    }
}

impl FetchHost for PageHost {
    fn now(&self) -> SystemTime {
        self.inner
            .as_ref()
            .map_or_else(|| StaticHost::default().now(), |inner| inner.now())
    }

    fn blob(&self, url: &Url) -> Option<BlobEntry> {
        let own = self
            .blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(blob_key(url.as_str()))
            .cloned();
        own.or_else(|| self.inner.as_ref()?.blob(url))
    }

    fn read_file(&self, url: &Url) -> Result<FileData, String> {
        if let Some(bytes) = self.local(url) {
            return Ok(FileData {
                bytes,
                mime_type: extension_type(url).and_then(MimeType::parse),
            });
        }
        if url.as_str().starts_with(&self.directory) {
            return Err(format!("no asset for {url}"));
        }
        // Outside the document's directory only a host that reads files may answer.
        self.inner.as_ref().map_or_else(
            || {
                Err(format!(
                    "{url} is outside the document's directory; the page policy does not permit it"
                ))
            },
            |inner| inner.read_file(url),
        )
    }

    fn custom_scheme(&self, request: &Request) -> Option<Response> {
        let url = request.current_url();
        if let Some(bytes) = self.local(url) {
            return Some(local_response(url, bytes));
        }
        self.inner.as_ref()?.custom_scheme(request)
    }

    fn report_violation(&self, violation: &bmux_web_fetch::csp::Violation) {
        self.violations
            .record(violation, &ViolationOrigin::default());
        if let Some(inner) = &self.inner {
            inner.report_violation(violation);
        }
    }

    fn report_refused_address(&self, refusal: &AddressRefusal) {
        self.refused_address.get_or_init(|| refusal.clone());
        if let Some(inner) = &self.inner {
            inner.report_refused_address(refusal);
        }
    }
}

/// The transport when the host supplies none: the resolver answers permitted `http(s)`
/// `GET` requests, as `bmux_html` did before fetch.
struct ResolverTransport {
    directory: String,
    resolver: Arc<dyn AssetResolver>,
}

impl BlockingTransport for ResolverTransport {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let origin = request.headers.get("origin");
        let mut headers = HeaderList::new();
        // The resolver's bytes carry no headers; as the host's own loader they are treated
        // as permitted for CORS.
        if let Some(origin) = origin {
            headers.append("Access-Control-Allow-Origin", origin);
            headers.append("Access-Control-Allow-Credentials", "true");
        } else {
            headers.append("Access-Control-Allow-Origin", "*");
        }
        if request.method == "OPTIONS" {
            if let Some(method) = request.headers.get("access-control-request-method") {
                headers.append("Access-Control-Allow-Methods", method);
            }
            if let Some(names) = request.headers.get("access-control-request-headers") {
                headers.append("Access-Control-Allow-Headers", names);
            }
            return Ok(HttpResponse::new(204, headers, Vec::new()));
        }
        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return Err(NetworkError::new(
                NetworkErrorKind::Transport,
                format!(
                    "{} {}: the host's asset resolver answers only GET requests",
                    request.method, request.url
                ),
            ));
        }
        let asset = local_request(&self.directory, &request.url).unwrap_or_else(|| AssetRequest {
            url: request.url.as_str().to_string(),
            relative_path: None,
            network: true,
        });
        let bytes = self.resolver.resolve(&asset).ok_or_else(|| {
            NetworkError::new(
                NetworkErrorKind::Transport,
                format!("no asset for {}", request.url),
            )
        })?;
        if let Some(mime) = extension_type(&request.url) {
            headers.append("Content-Type", mime);
        }
        let mut response = HttpResponse::new(200, headers, bytes);
        response.status_message = b"OK".to_vec();
        Ok(response)
    }
}

/// The transport fetch uses for one document.
#[derive(Clone)]
struct SharedTransport(Arc<dyn BlockingTransport>);

impl BlockingTransport for SharedTransport {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        self.0.send_blocking(request)
    }
}

/// What a script's `fetch()` / XHR receives (see [`AssetLoader::fetch_script`]).
pub use bmux_web_fetch::page::ScriptResponse;

/// Resolves and fetches references for one document under its policy.
#[derive(Clone)]
pub struct AssetLoader {
    base: Url,
    directory: String,
    policy: PagePolicy,
    resolver: Arc<dyn AssetResolver>,
    fetchers: Arc<Mutex<Fetchers>>,
    /// What the document has said about itself so far (shared by every clone).
    document: Arc<Mutex<DocumentState>>,
    /// Where CSP violations of inline content, `eval`, `<base>` and form actions go.
    reports: Option<Arc<dyn FetchHost>>,
    /// The document's blob URL store (`URL.createObjectURL`).
    blobs: BlobStore,
    /// CSP violations not yet delivered as events and reports.
    violations: Arc<Violations>,
    refused_address: RefusedAddress,
    /// The network the loader was made with (frames' documents load through it too).
    network: NetworkHooks,
    /// What loads beside the page.
    ahead: Option<Arc<Ahead>>,
    /// What time it is in the page (the same in its frames).
    time: Arc<PageTime>,
    /// How many requests are on their way that nobody waits for.
    asides: Arc<AtomicUsize>,
}

/// The most requests of a document that nobody waits for at once. Others hold the page.
const MAX_ASIDES: usize = 64;

/// One of the requests that nobody waits for.
struct Aside(Arc<AtomicUsize>);

impl Aside {
    /// `None` if there are too many.
    fn begin(all: &Arc<AtomicUsize>) -> Option<Self> {
        all.try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < MAX_ASIDES).then_some(count + 1)
        })
        .ok()?;
        Some(Self(Arc::clone(all)))
    }
}

impl Drop for Aside {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Document state the CSP checks share: `<meta>` policies already applied, the frozen base
/// URL a `<base href>` set, and style attribute values scripts wrote through the CSSOM
/// (which `style-src` does not govern).
#[derive(Debug, Default)]
struct DocumentState {
    meta_seen: BTreeSet<u64>,
    /// The `<meta name=referrer>` elements that were applied.
    meta_referrers: BTreeSet<u64>,
    /// Trusted Types policies created so far (`trusted-types` duplicate checks).
    trusted_types_policies: Vec<String>,
    base: Option<Url>,
    /// The version ([`crate::seams::Page::metadata_version`]) of the document whose metadata all
    /// applies.
    metadata_version: Option<u64>,
    cssom_styles: BTreeMap<u64, String>,
    /// Increases whenever a policy is added.
    csp_generation: u64,
}

/// Bodies that one document may have open at once; further requests wait. (More than load beside
/// the page at a time, see `ahead`, as those of scripts count too and none has precedence here.)
pub const MAX_OPEN_BODIES: usize = 128;

/// One document's fetchers: page assets on the host's own schemes (`file:`, `bmux-page:`),
/// whose origins are opaque so every such fetch would count as cross-origin, skip opaque
/// response blocking; everything else gets the configured fetch.
struct Fetchers {
    network: PageFetcher<SharedTransport>,
    local: PageFetcher<SharedTransport>,
    /// What `network` fetches for scripts that read while it comes.
    // (Only scripts open requests.)
    #[cfg_attr(not(any(feature = "bmux_js", feature = "quickjs")), allow(dead_code))]
    streaming: Option<Fetcher<Streaming>>,
    #[cfg_attr(not(any(feature = "bmux_js", feature = "quickjs")), allow(dead_code))]
    sockets: Option<Arc<Sockets>>,
}

impl Fetchers {
    fn new(
        network: PageFetcher<SharedTransport>,
        local: PageFetcher<SharedTransport>,
        hooks: &NetworkHooks,
    ) -> Self {
        let streaming = hooks.streaming.clone().map(|transport| {
            let fetcher = network.fetcher().as_async();
            fetcher.streaming(Streaming(transport), MAX_OPEN_BODIES)
        });
        Self {
            network,
            local,
            streaming,
            sockets: hooks
                .sockets
                .clone()
                .map(|hook| Arc::new(Sockets::new(hook))),
        }
    }

    fn for_url(&self, url: &str, base: &Url) -> &PageFetcher<SharedTransport> {
        let local = Url::parse_with_base(url, Some(base)).is_ok_and(|url| is_local_scheme(&url));
        if local { &self.local } else { &self.network }
    }

    /// A copy for one fetch, so that nothing waits for the fetchers meanwhile.
    fn fetcher_for(&self, url: &str, base: &Url) -> PageFetcher<SharedTransport> {
        self.for_url(url, base).clone()
    }

    const fn clients_mut(&mut self) -> [&mut FetchClient; 2] {
        [self.network.client_mut(), self.local.client_mut()]
    }
}

/// The page policy's network rule as a fetch request filter: assets under the document's
/// directory are page assets, not network requests, so they pass whatever the network
/// policy says; other `http(s)` requests need a permitted host.
struct PagePolicyFilter {
    directory: String,
    network: crate::models::NetworkPolicy,
}

impl RequestFilter for PagePolicyFilter {
    fn decide(&self, request: &Request) -> PolicyDecision {
        let url = request.current_url();
        if !matches!(url.scheme(), "http" | "https") || url.as_str().starts_with(&self.directory) {
            return PolicyDecision::Allow;
        }
        if self.network.permits_host(url.hostname()) {
            PolicyDecision::Allow
        } else {
            PolicyDecision::Block(format!(
                "the page policy does not permit requesting {}",
                url.hostname()
            ))
        }
    }
}

impl std::fmt::Debug for AssetLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetLoader")
            .field("base", &self.base.as_str())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

fn error(url: &str, error: &NetworkError) -> HtmlError {
    let kind = match error.kind {
        NetworkErrorKind::Policy | NetworkErrorKind::Limit => ErrorKind::Limit,
        _ => ErrorKind::NotFound,
    };
    HtmlError::new(kind, format!("{url}: {}", error.message))
}

/// The network of a document at `base` (its frames get the same), and its fetch configuration.
fn hooks_in(
    outer: &NetworkHooks,
    base: &Url,
    address: Option<AddressKind>,
) -> (NetworkHooks, FetchConfig) {
    let mut config = outer.config.clone().unwrap_or_default();
    config.cache_partition = cache_partition(&config.cache_partition, base, address);
    let hooks = NetworkHooks {
        config: Some(config.clone()),
        ..outer.clone()
    };
    (hooks, config)
}

/// Whose entries of a shared HTTP cache a document uses: its site's, in pages of the site at the
/// top. `outer` is the partition of the page that a frame is in (empty for a page). A site that
/// answers from this machine or its network is another one than the same site on the internet.
fn cache_partition(outer: &str, base: &Url, address: Option<AddressKind>) -> String {
    let site = bmux_web_fetch::site::site(&base.origin());
    let own = format!(
        "{}/{address:?}",
        site.unwrap_or_else(|| base.scheme().to_string())
    );
    match outer.split(' ').next() {
        None | Some("") => own,
        Some(top) if top == own => own,
        Some(top) => format!("{top} {own}"),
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
        Self::with_network(
            base,
            policy,
            resolver,
            &NetworkHooks::default(),
            &DocumentResponse::default(),
        )
    }

    /// Create a loader whose network goes through `hooks`, for a document whose response
    /// carried `response` (its CSP and referrer policy apply to every fetch).
    ///
    /// # Errors
    ///
    /// * As [`Self::new`].
    pub fn with_network(
        base: Option<&str>,
        policy: PagePolicy,
        resolver: Arc<dyn AssetResolver>,
        hooks: &NetworkHooks,
        response: &DocumentResponse,
    ) -> Result<Self, HtmlError> {
        Self::in_page(
            base,
            policy,
            resolver,
            hooks,
            response,
            RefusedAddress::default(),
        )
    }

    /// [`Self::with_network`] for a document of a page that has `refused_address`.
    fn in_page(
        base: Option<&str>,
        policy: PagePolicy,
        resolver: Arc<dyn AssetResolver>,
        hooks: &NetworkHooks,
        response: &DocumentResponse,
        refused_address: RefusedAddress,
    ) -> Result<Self, HtmlError> {
        let base = Url::parse(base.unwrap_or(DEFAULT_BASE)).map_err(|error| {
            HtmlError::new(ErrorKind::Load, format!("invalid base URL: {error:?}"))
        })?;
        if base.has_opaque_path() {
            return Err(HtmlError::new(
                ErrorKind::Load,
                format!("base URL cannot resolve relative references: {base}"),
            ));
        }
        let directory = directory(&base);
        let (hooks, mut config) = hooks_in(hooks, &base, response.address);
        let hooks = &hooks;
        let page_policy = ResourcePolicy::from_page_policy(&policy);
        let host_filter = config.policy.filter.take();
        let filter: Arc<dyn RequestFilter> = Arc::new(PagePolicyFilter {
            directory: directory.clone(),
            network: policy.network.clone(),
        });
        config.policy = ResourcePolicy {
            // The page policy's network rule runs as a filter (see `PagePolicyFilter`).
            network: bmux_web_fetch::NetworkAccess::Any,
            limits: page_policy.limits,
            // `file:` requests reach the page host, which serves the document's directory
            // and refers everything else to the host's own `FetchHost`.
            allow_file: true,
            filter: Some(with_host_filter(filter, host_filter)),
            ..config.policy
        };
        let blobs = BlobStore::default();
        let violations = Arc::new(Violations::default());
        let host: Arc<dyn FetchHost> = Arc::new(PageHost {
            directory: directory.clone(),
            resolver: Arc::clone(&resolver),
            inner: hooks.host.clone(),
            blobs: Arc::clone(&blobs),
            violations: Arc::clone(&violations),
            refused_address: Arc::clone(&refused_address),
        });
        let transport = hooks.transport.clone().unwrap_or_else(|| {
            Arc::new(ResolverTransport {
                directory: directory.clone(),
                resolver: Arc::clone(&resolver),
            })
        });
        let mut client = FetchClient::new(base.clone());
        client.address = response.address;
        let headers: HeaderList = response
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes().to_vec()))
            .collect();
        client.policy_container.csp_list = CspList::from_headers(&headers);
        {
            let mut context = ReportContext::new(base.clone());
            context.status_code = response.status;
            context.user_agent = config.user_agent.clone().unwrap_or_default();
            let endpoints = ReportingEndpoints::from_headers(&headers, &base);
            violations.queue().context = Some((context, endpoints));
        }
        if let Some(policy) = headers.get("referrer-policy").and_then(|value| {
            String::from_utf8_lossy(&value)
                .split(',')
                .filter_map(|token| ReferrerPolicy::parse(token.trim()))
                .rfind(|policy| *policy != ReferrerPolicy::Empty)
        }) {
            client.policy_container.referrer_policy = policy;
        }
        let transport = SharedTransport(transport);
        let local = PageFetcher::new(
            transport.clone(),
            Arc::clone(&host),
            FetchConfig {
                orb: false,
                ..config.clone()
            },
            client.clone(),
        );
        let network = PageFetcher::new(transport, host, config, client);
        Ok(Self {
            base,
            directory,
            policy,
            resolver,
            fetchers: Arc::new(Mutex::new(Fetchers::new(network, local, hooks))),
            document: Arc::new(Mutex::new(DocumentState::default())),
            reports: hooks.host.clone(),
            ahead: loads_beside(hooks),
            time: Arc::new(PageTime::new(hooks.live_time)),
            asides: Arc::default(),
            network: hooks.clone(),
            blobs,
            violations,
            refused_address,
        })
    }

    /// Add a `blob:` URL to the document's blob URL store (`URL.createObjectURL`); fetches
    /// of it (images, styles, scripts) answer with `bytes` as `content_type`.
    pub fn register_blob(&self, url: &str, bytes: Vec<u8>, content_type: &str) {
        self.blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                blob_key(url).to_string(),
                BlobEntry {
                    bytes,
                    content_type: content_type.to_string(),
                },
            );
    }

    /// Remove a `blob:` URL from the store (`URL.revokeObjectURL`).
    pub fn revoke_blob(&self, url: &str) {
        self.blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(blob_key(url));
    }

    /// The document URL (the base URL before any `<base href>`): the origin, storage and
    /// history key.
    #[must_use]
    pub fn base(&self) -> &str {
        self.base.as_str()
    }

    /// The document base URL relative references resolve against: the frozen base URL of
    /// the first `<base href>` the document's CSP allowed, else the document URL.
    #[must_use]
    pub fn document_base(&self) -> String {
        self.state().base.as_ref().map_or_else(
            || self.base.as_str().to_string(),
            |url| url.as_str().to_string(),
        )
    }

    fn effective_base(&self) -> Url {
        self.state()
            .base
            .clone()
            .unwrap_or_else(|| self.base.clone())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, DocumentState> {
        self.document.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn origin(&self) -> bmux_web_fetch::Origin {
        self.fetchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .network
            .client()
            .origin
            .clone()
    }

    /// Report a decision's violations to the host and answer whether it allowed the thing.
    fn allowed(&self, decision: &CspDecision) -> bool {
        self.allowed_from(decision, &ViolationOrigin::default())
    }

    /// [`Self::allowed`] for a check `origin` caused (the event goes to its element).
    fn allowed_from(&self, decision: &CspDecision, origin: &ViolationOrigin) -> bool {
        for violation in &decision.violations {
            self.violations.record(violation, origin);
        }
        if let Some(reports) = &self.reports {
            for violation in &decision.violations {
                reports.report_violation(violation);
            }
        }
        !decision.blocked
    }

    /// The CSP violations since the last call, as `securitypolicyviolation` events to fire
    /// (at most [`MAX_VIOLATIONS`] per document).
    #[must_use]
    pub fn take_csp_violations(&self) -> Vec<(ViolationDetail, Option<u64>)> {
        if !self.violations.pending.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        std::mem::take(&mut self.violations.queue().events)
    }

    /// Send the violation reports queued since the last call to their `report-uri` /
    /// `report-to` endpoints, through the document's fetch (so the page policy applies).
    /// Failures are ignored, as browsers ignore them.
    pub fn send_csp_reports(&self) {
        let reports = std::mem::take(&mut self.violations.queue().reports);
        if reports.is_empty() {
            return;
        }
        for report in &reports {
            if !self.send_aside(|network, streaming| {
                let sending = network.send_report_with(streaming, report);
                Box::pin(async move { drop(sending.await) })
            }) {
                let _ = self.network_fetcher().send_report(report);
            }
        }
    }

    /// Runs what `send` makes beside the page, for nobody: it goes on without the document.
    /// Whether the host can do that and there are not too many already.
    fn send_aside(
        &self,
        send: impl FnOnce(&PageFetcher<SharedTransport>, &Fetcher<Streaming>) -> crate::ahead::Task,
    ) -> bool {
        let Some(spawn) = &self.network.spawn else {
            return false;
        };
        let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(streaming) = &fetchers.streaming else {
            return false;
        };
        let Some(aside) = Aside::begin(&self.asides) else {
            return false;
        };
        let task = send(&fetchers.network, streaming);
        drop(fetchers);
        spawn(Box::pin(async move {
            task.await;
            drop(aside);
        }));
        true
    }

    /// Sends a script's request, of which nobody reads the response, beside the page (see
    /// [`Self::open_script`]). Whether that can be done.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    #[must_use]
    pub fn send_script(&self, request: &ScriptRequest) -> bool {
        self.send_aside(|network, streaming| {
            let sending = network.open_script(streaming, request);
            Box::pin(async move { drop(sending.await) })
        })
    }

    /// Apply the first `<base href>` of the document (HTML "set the frozen base URL"):
    /// `href` resolved against the document URL, unless it does not parse, is a `data:` or
    /// `javascript:` URL, or the CSP's `base-uri` refuses it (then the document URL stays).
    /// `None` when the document has no such element.
    pub fn set_base_href(&self, href: Option<&str>) {
        let frozen = href.and_then(|href| {
            let url = Url::parse_with_base(href.trim(), Some(&self.base)).ok()?;
            if matches!(url.scheme(), "data" | "javascript") {
                return None;
            }
            let decision = self.csp_list().check_base_uri(&url, &self.origin());
            self.allowed(&decision).then_some(url)
        });
        self.state().base = frozen;
    }

    /// The version of the document whose metadata was applied to its end.
    pub(crate) fn metadata_version(&self) -> Option<u64> {
        self.state().metadata_version
    }

    pub(crate) fn note_metadata(&self, version: Option<u64>) {
        self.state().metadata_version = version;
    }

    /// Add the policy of a `<meta http-equiv="Content-Security-Policy">` element `node`
    /// once, from the time it is inserted on.
    pub fn add_meta_csp_element(&self, node: u64, content: &str) {
        if self.state().meta_seen.insert(node) {
            self.add_meta_csp(content);
        }
    }

    /// Apply the referrer policy of a `<meta name=referrer>` element `node` once, to the requests
    /// from now on.
    pub fn add_meta_referrer_element(&self, node: u64, content: &str) {
        if !self.state().meta_referrers.insert(node) {
            return;
        }
        if let Some(policy) = meta_referrer(content) {
            let mut fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
            for client in fetchers.clients_mut() {
                client.policy_container.referrer_policy = policy;
            }
        }
    }

    /// Increases whenever a policy is added to the document's CSP list.
    #[must_use]
    pub fn csp_generation(&self) -> u64 {
        self.state().csp_generation
    }

    /// "Should element's inline type behavior be blocked?" answered for the document:
    /// whether inline content of `inline` type with `nonce` and `source` may apply.
    /// Violations are reported.
    #[must_use]
    pub fn allows_inline(&self, inline: InlineType, nonce: &str, source: &str) -> bool {
        self.allows_inline_in(None, inline, nonce, source)
    }

    /// [`Self::allows_inline`] for the content of `element` (node id bits): its
    /// `securitypolicyviolation` event fires at the element.
    #[must_use]
    pub fn allows_inline_in(
        &self,
        element: Option<u64>,
        inline: InlineType,
        nonce: &str,
        source: &str,
    ) -> bool {
        let list = self.csp_list();
        list.is_empty()
            || self.allowed_from(
                &list.check_inline(inline, nonce, source),
                &ViolationOrigin {
                    element,
                    location: None,
                },
            )
    }

    /// [`Self::allows_inline`] without reporting violations, for a pass that only decides
    /// whether to run something another pass checks (and reports) again.
    #[must_use]
    pub fn permits_inline(&self, inline: InlineType, nonce: &str, source: &str) -> bool {
        let list = self.csp_list();
        list.is_empty() || !list.check_inline(inline, nonce, source).blocked
    }

    /// Whether the CSP lets scripts compile strings (`eval`, `new Function`, string timers).
    #[must_use]
    pub fn allows_eval(&self) -> bool {
        self.allows_eval_at(None)
    }

    /// [`Self::allows_eval`] for code compiled at `location` (the calling script's position,
    /// which the violation report carries). Enforced and report-only violations are both
    /// reported.
    #[must_use]
    pub fn allows_eval_at(&self, location: Option<ScriptLocation>) -> bool {
        let list = self.csp_list();
        list.is_empty()
            || self.allowed_from(
                &list.check_eval(),
                &ViolationOrigin {
                    element: None,
                    location,
                },
            )
    }

    /// Whether any CSP policy applies to the document.
    #[must_use]
    pub fn has_csp(&self) -> bool {
        !self
            .fetchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .network
            .client()
            .policy_container
            .csp_list
            .is_empty()
    }

    /// Whether the CSP requires Trusted Types for script sinks (enforced or report-only).
    #[must_use]
    pub fn trusted_types_required(&self) -> bool {
        self.fetchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .network
            .client()
            .policy_container
            .csp_list
            .trusted_types_requirement()
            .any()
    }

    /// Whether the CSP's `trusted-types` lets the document create a Trusted Types policy
    /// named `name` (reporting a violation otherwise); an allowed one is remembered for
    /// later duplicate checks.
    #[must_use]
    pub fn create_trusted_types_policy(&self, name: &str) -> bool {
        let list = self.csp_list();
        if list.is_empty() {
            self.state().trusted_types_policies.push(name.to_string());
            return true;
        }
        let created = self.state().trusted_types_policies.clone();
        let allowed = self.allowed(&list.check_trusted_types_policy(name, &created));
        if allowed {
            self.state().trusted_types_policies.push(name.to_string());
        }
        allowed
    }

    /// A plain string `sample` reached the Trusted Types sink `sink`: report it, and answer
    /// whether an enforced `require-trusted-types-for` blocks it.
    #[must_use]
    pub fn trusted_types_sink_blocked(&self, sink: &str, sample: &str) -> bool {
        let list = self.csp_list();
        !list.is_empty() && !self.allowed(&list.check_trusted_types_sink(sink, sample))
    }

    /// Whether the CSP's `form-action` lets a form submit to `action` (resolved against the
    /// document base).
    #[must_use]
    pub fn allows_form_action(&self, action: &str) -> bool {
        self.allows_form_action_of(None, action)
    }

    /// [`Self::allows_form_action`] for the form `form` (node id bits), at which the
    /// violation's event fires.
    #[must_use]
    pub fn allows_form_action_of(&self, form: Option<u64>, action: &str) -> bool {
        let list = self.csp_list();
        if list.sandbox_flags().contains(SandboxFlags::FORMS) {
            // A sandboxed document submits no forms (HTML "form submission algorithm").
            return false;
        }
        if list.is_empty() {
            return true;
        }
        let Ok(url) = Url::parse_with_base(action, Some(&self.effective_base())) else {
            return true;
        };
        self.allowed_from(
            &list.check_form_action(&url, &self.origin()),
            &ViolationOrigin {
                element: form,
                location: None,
            },
        )
    }

    /// Record a style attribute value a script wrote through the CSSOM
    /// (`element.style`), which `style-src` does not govern.
    pub fn allow_cssom_style(&self, node: u64, text: &str) {
        self.state().cssom_styles.insert(node, text.to_string());
    }

    /// Whether `text` is the style attribute value a script last wrote through the CSSOM
    /// on `node`.
    #[must_use]
    pub fn is_cssom_style(&self, node: u64, text: &str) -> bool {
        self.state()
            .cssom_styles
            .get(&node)
            .is_some_and(|written| written == text)
    }

    /// The page policy.
    #[must_use]
    pub const fn policy(&self) -> &PagePolicy {
        &self.policy
    }

    /// Add a `<meta http-equiv="Content-Security-Policy">` policy; later fetches obey it.
    pub fn add_meta_csp(&self, content: &str) {
        let mut fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        for client in fetchers.clients_mut() {
            client.policy_container.csp_list.add_meta(content);
        }
        drop(fetchers);
        self.state().csp_generation += 1;
    }

    /// Whether this document runs scripts: the page policy allows them and no CSP
    /// `sandbox` directive (without `allow-scripts`) forbids them.
    #[must_use]
    pub fn runs_scripts(&self) -> bool {
        self.policy.script == crate::models::ScriptPolicy::On
            && !self
                .fetchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .network
                .client()
                .policy_container
                .csp_list
                .sandbox_flags()
                .contains(SandboxFlags::SCRIPTS)
    }

    /// A loader for the document of a frame at `base`, under the same page policy, resolver
    /// and network. With `inherit` (a `srcdoc` or `about:blank` frame, whose policy container
    /// is its parent's), this document's CSP list governs it too, and it counts as from the same
    /// address. What keeps this document from mixed content does so there, too.
    ///
    /// # Errors
    ///
    /// * `base` is not a URL relative references can resolve against.
    pub fn frame(
        &self,
        base: &str,
        inherit: bool,
        response: &DocumentResponse,
    ) -> Result<Self, HtmlError> {
        let mut loader = Self::in_page(
            Some(base),
            self.policy.clone(),
            Arc::clone(&self.resolver),
            &self.network,
            response,
            Arc::clone(&self.refused_address),
        )?;
        loader.time = Arc::clone(&self.time);
        if self.prohibits_mixed_content() {
            let mut fetchers = loader
                .fetchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for client in fetchers.clients_mut() {
                client.prohibits_mixed_content = Some(true);
            }
        }
        if inherit {
            let csp = self.csp_list();
            let referrer = self
                .network_fetcher()
                .client()
                .policy_container
                .referrer_policy;
            let address = self.address_kind();
            let mut fetchers = loader
                .fetchers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for client in fetchers.clients_mut() {
                client.policy_container.csp_list = csp.clone();
                client.policy_container.referrer_policy = referrer;
                client.address = Some(address);
            }
        }
        Ok(loader)
    }

    /// Fetch a frame's document (`src` of an `<iframe>`, CSP `frame-src`): its final URL,
    /// body, and response (status and header fields, which govern the frame's document).
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch_for`].
    pub fn fetch_frame(&self, url: &str) -> Result<(String, Vec<u8>, DocumentResponse), HtmlError> {
        let url = self.resolve_href(url);
        let result = self.fetcher_for(&url).fetch_frame_document(&url);
        let (asset, headers) = result.map_err(|e| error(&url, &e))?;
        let final_url = if asset.url.is_empty() { url } else { asset.url };
        Ok((
            final_url,
            asset.bytes,
            DocumentResponse {
                headers,
                status: asset.status,
                address: asset.address,
            },
        ))
    }

    /// The first request of a script in this page or its frames that was refused because of
    /// where it went (see [`bmux_web_fetch::PrivateNetworkRule`]).
    #[must_use]
    pub fn refused_address(&self) -> Option<AddressRefusal> {
        self.refused_address.get().cloned()
    }

    fn prohibits_mixed_content(&self) -> bool {
        let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        bmux_web_fetch::mixed_content::prohibits_mixed_content(fetchers.network.client())
    }

    fn address_kind(&self) -> AddressKind {
        let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        fetchers.network.client().address_kind()
    }

    /// The document's CSP list (response headers and `<meta>` policies so far).
    #[must_use]
    pub fn csp_list(&self) -> CspList {
        self.fetchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .network
            .client()
            .policy_container
            .csp_list
            .clone()
    }

    /// Resolve `href` against the base. Fragment-only and unparsable references
    /// are returned unchanged.
    #[must_use]
    pub fn resolve_href(&self, href: &str) -> String {
        if href.starts_with('#') {
            return href.to_string();
        }
        Url::parse_with_base(href, Some(&self.effective_base()))
            .map_or_else(|_| href.to_string(), Url::into_string)
    }

    /// Fetch a URL (absolute, or relative to the base) as a subresource with no particular
    /// destination.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch_for`].
    pub fn fetch(&self, url: &str) -> Result<Vec<u8>, HtmlError> {
        self.fetch_for(url, Destination::Empty)
    }

    /// Fetch a URL as an element's subresource for `destination` (`no-cors`, as an element
    /// without a `crossorigin` attribute fetches).
    ///
    /// # Errors
    ///
    /// * The page policy, CSP or mixed content blocks it (`ErrorKind::Limit` for the
    ///   policy and the size bound).
    /// * The resolver or transport has no such resource.
    /// * The resource exceeds the policy's size bound.
    /// * A `data:` URL is malformed.
    pub fn fetch_for(&self, url: &str, destination: Destination) -> Result<Vec<u8>, HtmlError> {
        self.fetch_element(url, destination, None)
    }

    /// Fetch a URL as an element's subresource with the element's `crossorigin` attribute
    /// (HTML 2.5.4 CORS settings): absent is `no-cors`; present is `cors`, with credentials
    /// for `use-credentials` and same-origin credentials for `anonymous` or any other value.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch_for`], and for a cross-origin response without CORS permission.
    pub fn fetch_element(
        &self,
        url: &str,
        destination: Destination,
        crossorigin: Option<&str>,
    ) -> Result<Vec<u8>, HtmlError> {
        let url = self.resolve_href(url);
        let cors = crossorigin.map(cors_mode);
        if let Some(asset) = self.take_ahead(&url, destination, cors) {
            return (asset.result)
                .map(|asset| asset.bytes)
                .map_err(|e| error(&url, &e));
        }
        let fetcher = self.fetcher_for(&url);
        let result = cors.map_or_else(
            || fetcher.fetch_asset(&url, destination),
            |credentials| fetcher.fetch_cors_asset(&url, destination, credentials),
        );
        result.map(|asset| asset.bytes).map_err(|e| error(&url, &e))
    }

    /// The image at `url` as [`Self::fetch_element`] fetches it, prepared if that did not happen
    /// beside the page.
    #[cfg(feature = "native")]
    pub(crate) fn image(&self, url: &str, crossorigin: Option<&str>) -> crate::native::Image {
        use crate::native::Image;
        let url = self.resolve_href(url);
        let loaded = self.take_ahead(&url, Destination::Image, crossorigin.map(cors_mode));
        let bytes = match loaded {
            Some(Loaded {
                image: Some(image), ..
            }) => return *image,
            Some(loaded) => loaded.result.ok().map(|asset| asset.bytes),
            None => self
                .fetch_element(&url, Destination::Image, crossorigin)
                .ok(),
        };
        bytes.map_or(Image::Failed, |bytes| Image::prepare(&bytes))
    }

    fn fetcher_for(&self, url: &str) -> PageFetcher<SharedTransport> {
        self.fetchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fetcher_for(url, &self.base)
    }

    fn network_fetcher(&self) -> PageFetcher<SharedTransport> {
        self.fetchers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .network
            .clone()
    }

    /// The load of an element's subresource that went ahead of it, as long as the policies the
    /// document added since would have let it through.
    fn take_ahead(
        &self,
        url: &str,
        destination: Destination,
        cors: Option<bmux_web_fetch::CredentialsMode>,
    ) -> Option<Loaded> {
        let ahead = self.ahead.as_ref()?;
        let key = Key {
            url: url.to_string(),
            destination,
            cors,
        };
        let loaded = ahead.take(&key)?;
        if loaded.generation != self.csp_generation() {
            let redirected = loaded
                .result
                .as_ref()
                .is_ok_and(|asset| asset.url != url.split('#').next().unwrap_or(url));
            if redirected || !self.network_fetcher().admits_asset(url, destination, cors) {
                return None;
            }
        }
        Some(loaded)
    }

    /// What time it is in the page.
    pub(crate) fn time(&self) -> &PageTime {
        &self.time
    }

    /// Whether subresources load beside the page (see [`NetworkHooks::spawn`]).
    #[must_use]
    pub const fn loads_ahead(&self) -> bool {
        self.ahead.is_some()
    }

    /// Starts to load an element's subresource beside the page, unless it did already or cannot.
    /// Whether [`Self::fetch_element`] gives it without waiting for the network, as far as that
    /// is known here: what cannot go ahead (other schemes, what a policy refuses, a host
    /// without [`NetworkHooks::spawn`]) counts as such.
    #[must_use]
    pub fn load_ahead(
        &self,
        url: &str,
        destination: Destination,
        crossorigin: Option<&str>,
    ) -> bool {
        self.load_ahead_with(url, destination, crossorigin, Priority::Auto)
    }

    /// [`Self::load_ahead`] for an element that says how much the page needs it.
    pub(crate) fn load_ahead_with(
        &self,
        url: &str,
        destination: Destination,
        crossorigin: Option<&str>,
        priority: Priority,
    ) -> bool {
        let Some(ahead) = &self.ahead else {
            return true;
        };
        let how = How {
            priority,
            ..How::default()
        };
        let key = self.ahead_key(url, destination, crossorigin);
        if ahead.knows(&key) {
            return ahead.is_here(&key);
        }
        !self.ahead_of().is_some_and(|loads| loads.start(&key, how)) || ahead.is_here(&key)
    }

    /// Starts to load what a scan of the source found (a module: with what it imports), under
    /// what the document says before it, too.
    #[cfg(feature = "native")]
    pub(crate) fn scan_found(
        &self,
        before: &Arc<MetaPolicies>,
        url: &str,
        destination: Destination,
        crossorigin: Option<&str>,
        how: How,
    ) {
        if let Some(mut loads) = self.ahead_of() {
            loads.before = Arc::clone(before);
            loads.start(&self.ahead_key(url, destination, crossorigin), how);
        }
    }

    /// Connects to the server at `href`, where the page says it will ask for something.
    #[cfg(feature = "native")]
    pub(crate) fn preconnect(&self, href: &str) {
        let streaming = {
            let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
            fetchers.streaming.clone()
        };
        if let (Some(streaming), Ok(url)) = (streaming, Url::parse(href)) {
            streaming.preconnect(&url);
        }
    }

    /// Whether the policies let the document have `base` as its base URL. Nothing is reported.
    #[cfg(feature = "native")]
    pub(crate) fn admits_base(&self, before: &MetaPolicies, base: &Url) -> bool {
        let mut network = self.network_fetcher();
        before.apply(network.client_mut());
        let client = network.client();
        let list = &client.policy_container.csp_list;
        !list.check_base_uri(base, &client.origin).blocked
    }

    fn ahead_key(&self, url: &str, destination: Destination, crossorigin: Option<&str>) -> Key {
        Key {
            url: self.resolve_href(url),
            destination,
            cors: crossorigin.map(cors_mode),
        }
    }

    /// [`Self::load_ahead`] for a script, and for the static imports of a module.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    #[must_use]
    pub(crate) fn load_script_ahead(&self, url: &str, crossorigin: Option<&str>, how: How) -> bool {
        let Some(ahead) = &self.ahead else {
            return true;
        };
        let key = self.ahead_key(url, Destination::Script, crossorigin);
        if ahead.knows(&key) {
            return ahead.is_here(&key);
        }
        !self.ahead_of().is_some_and(|loads| loads.start(&key, how))
    }

    /// What a module that went ahead imports statically, as it is written there.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    #[must_use]
    pub fn module_imports(&self, url: &str, crossorigin: Option<&str>) -> Option<Arc<[String]>> {
        self.ahead
            .as_ref()?
            .imports(&self.ahead_key(url, Destination::Script, crossorigin))
    }

    /// The key [`Self::load_ahead`] keeps a load under, to ask [`Self::is_here`] with.
    #[must_use]
    #[cfg(feature = "native")]
    pub(crate) fn awaited(
        &self,
        url: &str,
        destination: Destination,
        crossorigin: Option<&str>,
    ) -> Key {
        self.ahead_key(url, destination, crossorigin)
    }

    #[cfg(feature = "native")]
    pub(crate) fn is_here(&self, key: &Key) -> bool {
        self.ahead.as_ref().is_none_or(|ahead| ahead.is_here(key))
    }

    /// Whether `url` would load beside the page and nothing asked for it yet, so that the page can
    /// put it off.
    #[cfg(feature = "native")]
    pub(crate) fn can_load_later(
        &self,
        url: &str,
        destination: Destination,
        crossorigin: Option<&str>,
    ) -> bool {
        url.starts_with("http")
            && self.ahead.as_ref().is_some_and(|ahead| {
                let key = self.ahead_key(url, destination, crossorigin);
                !ahead.waits.load(Ordering::Acquire) && !ahead.knows(&key)
            })
    }

    /// Whether the page is to wait for each load beside it now, instead of going on without.
    #[cfg(feature = "native")]
    pub(crate) fn wait_for_loads(&self, waits: bool) {
        if let Some(ahead) = &self.ahead {
            ahead.waits.store(waits, Ordering::Release);
        }
    }

    /// How many loads for `destination` go on beside the page.
    #[must_use]
    pub fn outstanding(&self, destination: Destination) -> usize {
        self.ahead
            .as_ref()
            .map_or(0, |ahead| ahead.outstanding(destination))
    }

    /// More of the document's source came: whoever waits for an arrival looks again.
    pub(crate) fn source_came(&self) {
        if let Some(ahead) = &self.ahead {
            ahead.source_came();
        }
    }

    /// How many loads beside the page have ended, and pieces of its source came.
    #[must_use]
    pub fn arrivals(&self) -> u64 {
        self.ahead.as_ref().map_or(0, |ahead| ahead.arrivals())
    }

    /// Waits until more loads than `seen` ended, `limit` at most. Whether they did.
    #[must_use]
    pub fn wait_for_arrival(&self, seen: u64, limit: std::time::Duration) -> bool {
        self.ahead
            .as_ref()
            .is_some_and(|ahead| ahead.wait_past(seen, limit))
    }

    fn ahead_of(&self) -> Option<LoadsAhead> {
        Some(LoadsAhead {
            ahead: Arc::downgrade(self.ahead.as_ref()?),
            fetchers: Arc::downgrade(&self.fetchers),
            document: Arc::downgrade(&self.document),
            before: Arc::default(),
        })
    }

    /// Run a script's `fetch()` / XHR request.
    ///
    /// `http(s)`, `data:` and `blob:` URLs follow the Fetch Standard (the request header
    /// guard, CORS, CSP `connect-src`, mixed content and the page policy). Page assets
    /// under the document's directory on the host's own schemes (`bmux-page:`, `file:`)
    /// are same-origin to the page and answered by the resolver directly.
    ///
    /// # Errors
    ///
    /// * The network error, as a message (scripts see `TypeError: Failed to fetch`).
    pub fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        let url = Url::parse_with_base(&request.url, Some(&self.effective_base()))
            .map_err(|e| format!("{}: {e:?}", request.url))?;
        if is_local_scheme(&url) {
            return self.fetch_local_script(request, &url);
        }
        let request = ScriptRequest {
            url: url.as_str().to_string(),
            ..request.clone()
        };
        self.network_fetcher()
            .fetch_script(&request)
            .map_err(|e| format!("{}: {}", request.url, e.message))
    }

    /// Opens a script's request beside the page, if the host can and it is one for the network.
    /// The checks are those of [`Self::fetch_script`], and all are done when the head comes.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    pub fn open_script(
        &self,
        request: &ScriptRequest,
    ) -> Option<crate::quickjs::requests::Opening> {
        let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        let streaming = fetchers.streaming.as_ref()?;
        let url = Url::parse_with_base(&request.url, Some(&self.effective_base())).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let request = ScriptRequest {
            url: url.as_str().to_string(),
            ..request.clone()
        };
        let opening = fetchers.network.open_script(streaming, &request);
        drop(fetchers);
        Some(self.opened_beside(Box::pin(async move {
            opening.await.map_err(|error| EventsRefused {
                message: format!("{}: {}", request.url, error.message),
                is_final: false,
            })
        })))
    }

    /// Goes on with `opening` while the page does something else, if the host can. (It takes
    /// several steps to send a request, and the script that asked for it can go on for long.)
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    fn opened_beside(
        &self,
        opening: crate::quickjs::requests::Opening,
    ) -> crate::quickjs::requests::Opening {
        let Some(spawn) = &self.network.spawn_lasting else {
            return opening;
        };
        let opened = crate::handed::beside(spawn, opening);
        Box::pin(async move {
            opened.await.unwrap_or_else(|| {
                Err(EventsRefused {
                    message: "the host ended the request".to_string(),
                    is_final: false,
                })
            })
        })
    }

    /// Opens the event stream at `url` beside the page, if the host can.
    ///
    /// # Errors
    ///
    /// * Why this one cannot be opened; refusals of the network and of the policies come later.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    pub fn open_events(
        &self,
        request: &bmux_web_api::EventsRequest,
    ) -> Result<crate::quickjs::requests::Opening, String> {
        let url = &request.url;
        let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(streaming) = &fetchers.streaming else {
            return Err(format!(
                "{url}: this host gives no responses while they come"
            ));
        };
        let resolved = Url::parse_with_base(url, Some(&self.effective_base()))
            .map_err(|error| format!("{url}: {error:?}"))?;
        if !matches!(resolved.scheme(), "http" | "https") {
            return Err(format!("{url}: only http and https have event streams"));
        }
        let opening = fetchers.network.open_events(
            streaming,
            resolved.as_str(),
            request.with_credentials,
            &request.last_event_id,
        );
        drop(fetchers);
        Ok(self.opened_beside(Box::pin(async move {
            opening.await.map_err(|refused| EventsRefused {
                message: format!("{resolved}: {}", refused.message),
                ..refused
            })
        })))
    }

    /// Opens a `WebSocket` beside the page, if the host can.
    ///
    /// # Errors
    ///
    /// * Why this one cannot be opened; refusals of the network and of the policies come later.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    pub fn open_socket(
        &self,
        request: bmux_web_api::SocketRequest,
    ) -> Result<crate::quickjs::sockets::Opening, String> {
        let fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(sockets) = &fetchers.sockets else {
            return Err("this host has no sockets".to_string());
        };
        let network = &fetchers.network;
        let opening = network.open_socket(sockets, &request.url, request.protocols);
        drop(fetchers);
        Ok(Box::pin(opening))
    }

    /// What the host wants called when something came for a script.
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    #[must_use]
    pub fn wake_host(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.network.wake.clone()
    }

    fn fetch_local_script(
        &self,
        request: &ScriptRequest,
        url: &Url,
    ) -> Result<ScriptResponse, String> {
        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return Err(format!(
                "{} {url}: page assets answer only GET requests",
                request.method
            ));
        }
        let local = local_request(&self.directory, url).ok_or_else(|| {
            format!("{url} is outside the document's directory; the page policy does not permit it")
        })?;
        let body = self
            .resolver
            .resolve(&local)
            .ok_or_else(|| format!("no asset for {url}"))?;
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > self.policy.limits.max_asset_bytes {
            return Err(format!(
                "{url} exceeds {} bytes",
                self.policy.limits.max_asset_bytes
            ));
        }
        let headers = extension_type(url)
            .map_or_default(|mime| vec![("content-type".to_string(), mime.to_string())]);
        Ok(ScriptResponse {
            response_type: "basic",
            url: url.without_fragment().to_string(),
            redirected: false,
            status: 200,
            status_text: "OK".to_string(),
            headers,
            body,
        })
    }
}

/// The credentials of a `cors` request for a `crossorigin` attribute; `None` without one
/// (`no-cors`).
fn cors_mode(crossorigin: &str) -> bmux_web_fetch::CredentialsMode {
    if crossorigin.trim().eq_ignore_ascii_case("use-credentials") {
        bmux_web_fetch::CredentialsMode::Include
    } else {
        bmux_web_fetch::CredentialsMode::SameOrigin
    }
}

/// The referrer policy of a `<meta name=referrer>`'s `content`, with its older names.
fn meta_referrer(content: &str) -> Option<ReferrerPolicy> {
    let content = content.to_ascii_lowercase();
    match content.as_str() {
        "" => None,
        "never" => Some(ReferrerPolicy::NoReferrer),
        "default" => Some(ReferrerPolicy::StrictOriginWhenCrossOrigin),
        "always" => Some(ReferrerPolicy::UnsafeUrl),
        "origin-when-crossorigin" => Some(ReferrerPolicy::OriginWhenCrossOrigin),
        content => ReferrerPolicy::parse(content),
    }
}

/// The policies in the `<meta>` elements of a source that is read ahead of its document.
#[derive(Debug, Clone, Default)]
pub struct MetaPolicies {
    csp: Vec<String>,
    referrer: Option<ReferrerPolicy>,
}

#[cfg_attr(not(feature = "native"), allow(dead_code))]
impl MetaPolicies {
    pub(crate) fn add_csp(&mut self, content: &str) {
        self.csp.push(content.to_string());
    }

    pub(crate) fn add_referrer(&mut self, content: &str) {
        self.referrer = meta_referrer(content).or(self.referrer);
    }

    fn apply(&self, client: &mut FetchClient) {
        for content in &self.csp {
            client.policy_container.csp_list.add_meta(content);
        }
        if let Some(referrer) = self.referrer {
            client.policy_container.referrer_policy = referrer;
        }
    }
}

/// What loads a document's subresources beside its page, if the host can run them.
fn loads_beside(hooks: &NetworkHooks) -> Option<Arc<Ahead>> {
    let spawn = hooks.spawn.clone().filter(|_| hooks.streaming.is_some())?;
    Some(Arc::new(Ahead::new(spawn, hooks.wake.clone())))
}

/// How something loads beside the page.
#[derive(Debug, Clone, Copy)]
pub struct How {
    /// Whether it is a module script, which what it imports follows.
    #[cfg_attr(not(any(feature = "bmux_js", feature = "quickjs")), allow(dead_code))]
    pub is_module: bool,
    /// How much the page needs it, as far as the element says.
    pub priority: Priority,
}

impl Default for How {
    fn default() -> Self {
        Self {
            is_module: false,
            priority: Priority::Auto,
        }
    }
}

/// The priority of an image whose element says `fetchpriority`. One that `is_lazy` leaves the
/// bandwidth to what the page needs.
#[cfg(feature = "native")]
pub fn image_priority(fetchpriority: Option<&str>, is_lazy: bool) -> Priority {
    let says =
        |word: &str| fetchpriority.is_some_and(|value| value.trim().eq_ignore_ascii_case(word));
    if says("high") {
        Priority::High
    } else if is_lazy || says("low") {
        Priority::Low
    } else {
        Priority::Auto
    }
}

/// The priority of a script whose element says `fetchpriority`. Nothing waits for one that
/// `is_async`.
#[cfg(any(feature = "native", feature = "bmux_js", feature = "quickjs"))]
pub fn script_priority(fetchpriority: Option<&str>, is_async: bool) -> Priority {
    match fetchpriority.map(|value| value.trim().to_ascii_lowercase()) {
        Some(value) if value == "low" => Priority::Low,
        Some(value) if value == "high" && !is_async => Priority::High,
        Some(value) if value == "high" => Priority::Auto,
        _ if is_async => Priority::Low,
        _ => Priority::Auto,
    }
}

/// What a load beside the page needs of its document. The document does not live longer for it.
#[derive(Clone)]
struct LoadsAhead {
    ahead: std::sync::Weak<Ahead>,
    fetchers: std::sync::Weak<Mutex<Fetchers>>,
    document: std::sync::Weak<Mutex<DocumentState>>,
    /// What the source says before the element, if the document may not know it yet.
    before: Arc<MetaPolicies>,
}

impl LoadsAhead {
    /// Starts to load `key` (for a module, then what it imports). Whether it did, or is.
    fn start(&self, key: &Key, how: How) -> bool {
        let (Some(ahead), Some(fetchers), Some(document)) = (
            self.ahead.upgrade(),
            self.fetchers.upgrade(),
            self.document.upgrade(),
        ) else {
            return false;
        };
        if ahead.knows(key) {
            return true;
        }
        let is_network =
            Url::parse(&key.url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
        if !is_network {
            return false;
        }
        let (mut network, streaming) = {
            let fetchers = fetchers.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(streaming) = fetchers.streaming.clone() else {
                return false;
            };
            (fetchers.network.clone(), streaming)
        };
        self.before.apply(network.client_mut());
        // What a policy refuses (or reports) is left to the element, which causes it.
        if !network.admits_asset(&key.url, key.destination, key.cors) {
            return false;
        }
        let generation = document
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .csp_generation;
        let load = network.open_asset(
            &streaming,
            &key.url,
            key.destination,
            key.cors,
            how.priority,
        );
        let loads = self.clone();
        ahead.load(key, load, move |key, result| {
            let followed = result
                .as_ref()
                .ok()
                .and_then(|asset| loads.follow(&key, how, &asset.bytes));
            let ahead = loads.ahead.clone();
            #[cfg(feature = "native")]
            let source = result
                .as_ref()
                .ok()
                .filter(|asset| asset.status < 400 && ahead.strong_count() > 0)
                .filter(|_| {
                    key.destination == Destination::Style
                        || cfg!(feature = "bmux_js") && key.destination == Destination::Script
                })
                .map(|asset| text_of(&asset.bytes).into_owned());
            #[cfg(feature = "native")]
            let (is_style, name) = (key.destination == Destination::Style, key.url.clone());
            #[cfg(feature = "native")]
            if key.destination == Destination::Image
                && let Ok(asset) = &result
            {
                let bytes = asset.bytes.clone();
                let is_wanted = ahead.clone();
                let prepare = move || {
                    (is_wanted.strong_count() > 0).then(|| crate::native::Image::prepare(&bytes))
                };
                return crate::beside::prepare(prepare, move |image| {
                    if let Some(ahead) = ahead.upgrade() {
                        let image = image.map(Box::new);
                        let loaded = Loaded {
                            result,
                            generation,
                            image,
                        };
                        ahead.finish(&key, loaded, None);
                    }
                });
            }
            let finish = move || {
                if let Some(ahead) = ahead.upgrade() {
                    let loaded = Loaded {
                        result,
                        generation,
                        #[cfg(feature = "native")]
                        image: None,
                    };
                    ahead.finish(&key, loaded, followed);
                }
            };
            #[cfg(feature = "native")]
            match source {
                Some(source) if is_style => return crate::beside::parse(source, finish),
                #[cfg(feature = "bmux_js")]
                Some(source) => return crate::beside::compile(source, name, how.is_module, finish),
                _ => drop(name),
            }
            finish();
        })
    }

    /// Starts to load what a stylesheet or module needs at once. What a module imports.
    fn follow(&self, key: &Key, how: How, bytes: &[u8]) -> Option<Vec<String>> {
        let join = |href: &str| {
            let base = Url::parse(&key.url).ok()?;
            Some(base.join(href).ok()?.into_string())
        };
        if key.destination == Destination::Style {
            for url in crate::ahead::style_imports(&text_of(bytes)) {
                if let Some(url) = join(&url) {
                    self.start(
                        &Key {
                            url,
                            cors: None,
                            ..key.clone()
                        },
                        how,
                    );
                }
            }
        }
        #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
        if how.is_module {
            let imports = bmux_web_api::static_imports(&text_of(bytes));
            for specifier in &imports {
                // (The page resolves the others with its import map.)
                if ["/", "./", "../"]
                    .iter()
                    .any(|start| specifier.starts_with(start))
                    && let Some(url) = join(specifier)
                {
                    self.start(
                        &Key {
                            url,
                            cors: None,
                            ..key.clone()
                        },
                        how,
                    );
                }
            }
            return Some(imports);
        }
        None
    }
}

/// A [`ScriptRequest`] from its parts as a script binding received them (`mode` and
/// `credentials` as their IDL strings; unknown values take `fetch()`'s defaults).
#[cfg(any(feature = "bmux_js", feature = "quickjs"))]
#[must_use]
pub fn script_request(
    method: &str,
    url: &str,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    mode: &str,
    credentials: &str,
    integrity: &str,
) -> ScriptRequest {
    ScriptRequest {
        method: method.to_string(),
        url: url.to_string(),
        headers,
        body,
        mode: match mode {
            "no-cors" => bmux_web_fetch::Mode::NoCors,
            "same-origin" => bmux_web_fetch::Mode::SameOrigin,
            "navigate" => bmux_web_fetch::Mode::Navigate,
            _ => bmux_web_fetch::Mode::Cors,
        },
        credentials: match credentials {
            "omit" => bmux_web_fetch::CredentialsMode::Omit,
            "include" => bmux_web_fetch::CredentialsMode::Include,
            _ => bmux_web_fetch::CredentialsMode::SameOrigin,
        },
        integrity: integrity.to_string(),
    }
}

/// `bytes` as text, with U+FFFD for what is none. (Most are valid, which is told much faster than
/// errors are found.)
pub fn text_of(bytes: &[u8]) -> Cow<'_, str> {
    std::str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NetworkPolicy;

    fn loader_at(
        base: &str,
        policy: PagePolicy,
        seen: Arc<Mutex<Vec<AssetRequest>>>,
    ) -> AssetLoader {
        AssetLoader::new(
            Some(base),
            policy,
            Arc::new(move |request: &AssetRequest| {
                seen.lock().unwrap().push(request.clone());
                Some(b"asset".to_vec())
            }),
        )
        .unwrap()
    }

    fn loader(policy: PagePolicy, seen: Arc<Mutex<Vec<AssetRequest>>>) -> AssetLoader {
        loader_at("file:///pages/one/", policy, seen)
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
    fn file_documents_load_siblings_relative_to_their_directory() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let loader = loader_at(
            "file:///pages/one/index.html",
            PagePolicy::default(),
            Arc::clone(&seen),
        );
        assert_eq!(
            loader.fetch_for("red.png", Destination::Image).unwrap(),
            b"asset"
        );
        assert_eq!(
            loader
                .fetch_for("css/site.css", Destination::Style)
                .unwrap(),
            b"asset"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url, "file:///pages/one/red.png");
        assert_eq!(seen[0].relative_path.as_deref(), Some("red.png"));
        assert_eq!(seen[1].relative_path.as_deref(), Some("css/site.css"));
        drop(seen);
        // Outside the document's directory, file: URLs are refused.
        assert!(loader.fetch("../two/secret.txt").is_err());
        assert!(loader.fetch("file:///etc/passwd").is_err());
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
        assert!(allowed.fetch("https://example.com/x").is_ok());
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

    #[test]
    fn meta_csp_blocks_later_fetches() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let loader = loader_at(
            "https://a.test/",
            PagePolicy {
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
            Arc::clone(&seen),
        );
        assert!(
            loader
                .fetch_for("https://b.test/x", Destination::Image)
                .is_ok()
        );
        loader.add_meta_csp("img-src 'self'");
        assert!(
            loader
                .fetch_for("https://b.test/x", Destination::Image)
                .is_err()
        );
        assert!(
            loader
                .fetch_for("https://a.test/x", Destination::Image)
                .is_ok()
        );
    }

    #[test]
    fn response_header_csp_applies_to_script_fetches() {
        let resolver: Arc<dyn AssetResolver> = Arc::new(|_: &AssetRequest| Some(b"{}".to_vec()));
        let loader = AssetLoader::with_network(
            Some("https://a.test/"),
            PagePolicy {
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
            resolver,
            &NetworkHooks::default(),
            &DocumentResponse {
                headers: vec![(
                    "Content-Security-Policy".to_string(),
                    "connect-src 'self'".to_string(),
                )],
                ..DocumentResponse::default()
            },
        )
        .unwrap();
        let ok = loader
            .fetch_script(&ScriptRequest::get("https://a.test/data.json"))
            .unwrap();
        assert_eq!(ok.response_type, "basic");
        assert_eq!(ok.body, b"{}");
        assert!(
            loader
                .fetch_script(&ScriptRequest::get("https://b.test/data.json"))
                .is_err()
        );
    }

    #[test]
    fn scripts_fetch_page_assets_on_the_host_scheme() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let loader = loader_at(DEFAULT_BASE, PagePolicy::default(), Arc::clone(&seen));
        let response = loader
            .fetch_script(&ScriptRequest::get("data.json"))
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"asset");
        assert_eq!(
            response.headers,
            [("content-type".to_string(), "application/json".to_string())]
        );
        let mut post = ScriptRequest::get("data.json");
        post.method = "POST".to_string();
        assert!(loader.fetch_script(&post).is_err());
    }

    #[test]
    fn a_host_transport_answers_network_requests() {
        struct Echo;
        impl BlockingTransport for Echo {
            fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
                let headers: HeaderList =
                    std::iter::once(("Access-Control-Allow-Origin", "*")).collect();
                Ok(HttpResponse::new(
                    200,
                    headers,
                    format!("{} {}", request.method, request.url).into_bytes(),
                ))
            }
        }
        let loader = AssetLoader::with_network(
            Some("https://a.test/"),
            PagePolicy {
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
            Arc::new(NoAssets),
            &NetworkHooks {
                transport: Some(Arc::new(Echo)),
                ..NetworkHooks::default()
            },
            &DocumentResponse::default(),
        )
        .unwrap();
        let mut post = ScriptRequest::get("https://b.test/api");
        post.method = "POST".to_string();
        post.body = Some(b"x".to_vec());
        let response = loader.fetch_script(&post).unwrap();
        assert_eq!(response.response_type, "cors");
        assert_eq!(response.body, b"POST https://b.test/api");
    }
}
