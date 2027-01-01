//! Requests (Fetch section 2.2.5) and the environment they come from.

use switchy_url::{Origin, Url};

use crate::address::AddressKind;
use crate::body::Body;
use crate::csp::CspList;
use crate::headers::HeaderList;
use crate::referrer::ReferrerPolicy;

macro_rules! string_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant),+
        }

        impl $name {
            /// The spec's string for this value.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            /// Parse the spec's string (case-sensitive).
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

string_enum! {
    /// A request's mode.
    Mode {
        /// Only same-origin URLs.
        SameOrigin => "same-origin",
        /// CORS.
        Cors => "cors",
        /// Cross-origin responses are opaque.
        NoCors => "no-cors",
        /// A navigation.
        Navigate => "navigate",
        /// A WebSocket handshake.
        WebSocket => "websocket",
    }
}

string_enum! {
    /// A request's credentials mode.
    CredentialsMode {
        /// Never send or store credentials.
        Omit => "omit",
        /// Credentials for same-origin requests only.
        SameOrigin => "same-origin",
        /// Always include credentials.
        Include => "include",
    }
}

string_enum! {
    /// A request's cache mode.
    CacheMode {
        /// Normal HTTP caching.
        Default => "default",
        /// Bypass the cache entirely.
        NoStore => "no-store",
        /// Go to the network, then update the cache.
        Reload => "reload",
        /// Revalidate any stored response.
        NoCache => "no-cache",
        /// Use any stored response, fresh or stale.
        ForceCache => "force-cache",
        /// Only use a stored response; never the network.
        OnlyIfCached => "only-if-cached",
    }
}

string_enum! {
    /// A request's redirect mode.
    RedirectMode {
        /// Follow redirects.
        Follow => "follow",
        /// A redirect is a network error.
        Error => "error",
        /// Return redirects (opaque-redirect filtered, outside navigations).
        Manual => "manual",
    }
}

string_enum! {
    /// A request's destination.
    Destination {
        /// No destination (`fetch()`, XHR).
        Empty => "",
        /// Audio.
        Audio => "audio",
        /// An audio worklet.
        AudioWorklet => "audioworklet",
        /// A document.
        Document => "document",
        /// `<embed>`.
        Embed => "embed",
        /// A font.
        Font => "font",
        /// `<frame>`.
        Frame => "frame",
        /// `<iframe>`.
        IFrame => "iframe",
        /// An image.
        Image => "image",
        /// A JSON module.
        Json => "json",
        /// A web app manifest.
        Manifest => "manifest",
        /// `<object>`.
        Object => "object",
        /// A paint worklet.
        PaintWorklet => "paintworklet",
        /// A report.
        Report => "report",
        /// A script.
        Script => "script",
        /// A service worker.
        ServiceWorker => "serviceworker",
        /// A shared worker.
        SharedWorker => "sharedworker",
        /// A stylesheet.
        Style => "style",
        /// A text track.
        Track => "track",
        /// A video.
        Video => "video",
        /// Federated identity.
        WebIdentity => "webidentity",
        /// A dedicated worker.
        Worker => "worker",
        /// An XSLT stylesheet.
        Xslt => "xslt",
    }
}

impl Destination {
    /// Whether the destination is script-like.
    #[must_use]
    pub const fn is_script_like(self) -> bool {
        matches!(
            self,
            Self::AudioWorklet
                | Self::PaintWorklet
                | Self::Script
                | Self::ServiceWorker
                | Self::SharedWorker
                | Self::Worker
        )
    }

    /// Whether a request with this destination is a navigation request.
    #[must_use]
    pub const fn is_navigation(self) -> bool {
        matches!(
            self,
            Self::Document | Self::Embed | Self::Frame | Self::IFrame | Self::Object
        )
    }

    /// Whether this is a non-subresource destination.
    #[must_use]
    pub const fn is_non_subresource(self) -> bool {
        matches!(
            self,
            Self::Document
                | Self::Embed
                | Self::Frame
                | Self::IFrame
                | Self::Object
                | Self::Report
                | Self::ServiceWorker
                | Self::SharedWorker
                | Self::Worker
        )
    }

    /// The default `Accept` value for this destination.
    #[must_use]
    pub const fn default_accept(self) -> &'static str {
        match self {
            Self::Document | Self::Frame | Self::IFrame => {
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
            }
            Self::Image => "image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            Self::Json => "application/json,*/*;q=0.5",
            Self::Style => "text/css,*/*;q=0.1",
            _ => "*/*",
        }
    }
}

string_enum! {
    /// A request's initiator.
    Initiator {
        /// None.
        Empty => "",
        /// A download.
        Download => "download",
        /// `<img srcset>` / `<picture>`.
        ImageSet => "imageset",
        /// A manifest.
        Manifest => "manifest",
        /// A prefetch.
        Prefetch => "prefetch",
        /// A prerender.
        Prerender => "prerender",
        /// XSLT.
        Xslt => "xslt",
    }
}

string_enum! {
    /// A request's priority.
    Priority {
        /// High.
        High => "high",
        /// Low.
        Low => "low",
        /// Automatic.
        Auto => "auto",
    }
}

string_enum! {
    /// A request's parser metadata (for CSP `'strict-dynamic'`).
    ParserMetadata {
        /// Not applicable.
        None => "",
        /// Inserted by the HTML parser.
        ParserInserted => "parser-inserted",
        /// Inserted by script.
        NotParserInserted => "not-parser-inserted",
    }
}

string_enum! {
    /// A request's response tainting.
    ResponseTainting {
        /// Basic.
        Basic => "basic",
        /// CORS.
        Cors => "cors",
        /// Opaque.
        Opaque => "opaque",
    }
}

/// A request's referrer.
#[derive(Debug, Clone)]
pub enum Referrer {
    /// No referrer.
    NoReferrer,
    /// The client's URL (computed during fetch).
    Client,
    /// A specific URL.
    Url(Url),
}

/// A request's origin.
#[derive(Debug, Clone)]
pub enum RequestOrigin {
    /// The client's origin (resolved at the start of fetch).
    Client,
    /// A specific origin.
    Origin(Origin),
}

/// A policy container (HTML section 7.1.6): the policies a document enforces.
#[derive(Debug, Clone, Default)]
pub struct PolicyContainer {
    /// The CSP list.
    pub csp_list: CspList,
    /// The referrer policy.
    pub referrer_policy: ReferrerPolicy,
}

/// The environment a request is made from (an environment settings object).
#[derive(Debug, Clone)]
pub struct FetchClient {
    /// The client's origin.
    pub origin: Origin,
    /// The document's URL (or a worker's creation URL), used as the `client` referrer.
    pub creation_url: Url,
    /// The client's policies.
    pub policy_container: PolicyContainer,
    /// The top-level document's origin, for "site for cookies" and third-party checks.
    /// `None` when the client is the top-level document.
    pub top_level_origin: Option<Origin>,
    /// The origins of the client's ancestor documents (parent first). Any ancestor that
    /// is not same-site with the top level makes the site for cookies null.
    pub ancestor_origins: Vec<Origin>,
    /// Whether the client (or an ancestor) is a secure context that prohibits mixed
    /// content. `None` derives it from the origin.
    pub prohibits_mixed_content: Option<bool>,
    /// The kind of address the document came from, if that is known (see
    /// [`Self::address_kind`]).
    pub address: Option<AddressKind>,
    /// The hosts whose insecure navigations `upgrade-insecure-requests` upgrades
    /// (the client's own host is always included).
    pub upgrade_insecure_navigations: Vec<String>,
}

impl FetchClient {
    /// A top-level client at `url`.
    #[must_use]
    pub fn new(url: Url) -> Self {
        Self {
            origin: url.origin(),
            creation_url: url,
            policy_container: PolicyContainer::default(),
            top_level_origin: None,
            ancestor_origins: Vec::new(),
            prohibits_mixed_content: None,
            address: None,
            upgrade_insecure_navigations: Vec::new(),
        }
    }

    /// Where the document is from: if that is not known, what its URL says, and else the
    /// internet.
    #[must_use]
    pub fn address_kind(&self) -> AddressKind {
        self.address
            .or_else(|| AddressKind::of_host(&self.creation_url))
            .unwrap_or(AddressKind::Public)
    }

    /// The top-level origin (this client's own when it is top-level).
    #[must_use]
    pub fn top_level(&self) -> &Origin {
        self.top_level_origin.as_ref().unwrap_or(&self.origin)
    }

    /// "Site for cookies" (RFC 6265bis section 5.2): the top-level origin, or `None`
    /// when an ancestor is cross-site with it.
    #[must_use]
    pub fn site_for_cookies(&self) -> Option<Origin> {
        let top = self.top_level();
        let chain = std::iter::once(&self.origin).chain(self.ancestor_origins.iter());
        for origin in chain {
            if !crate::site::same_site(origin, top) {
                return None;
            }
        }
        Some(top.clone())
    }
}

/// A request.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct Request {
    /// The method.
    pub method: String,
    /// The URL list; the last entry is the current URL.
    pub url_list: Vec<Url>,
    /// Only local URLs (`about:`, `blob:`, `data:`) may be fetched.
    pub local_urls_only: bool,
    /// The header list.
    pub header_list: HeaderList,
    /// Set for requests made by `fetch()` / XHR (enables the CORS-unsafe checks).
    pub unsafe_request: bool,
    /// The body.
    pub body: Option<Body>,
    /// The client.
    pub client: Option<FetchClient>,
    /// A script asked for it, not an element or a navigation.
    pub is_by_script: bool,
    /// Keep the request alive past the client.
    pub keepalive: bool,
    /// The initiator.
    pub initiator: Initiator,
    /// The destination.
    pub destination: Destination,
    /// The priority.
    pub priority: Priority,
    /// The origin.
    pub origin: RequestOrigin,
    /// The referrer.
    pub referrer: Referrer,
    /// The referrer policy (`Empty` until fetch fills it from the client).
    pub referrer_policy: ReferrerPolicy,
    /// The mode.
    pub mode: Mode,
    /// Always preflight (set by upload listeners).
    pub use_cors_preflight: bool,
    /// The credentials mode.
    pub credentials_mode: CredentialsMode,
    /// Use credentials embedded in the URL.
    pub use_url_credentials: bool,
    /// The cache mode.
    pub cache_mode: CacheMode,
    /// The redirect mode.
    pub redirect_mode: RedirectMode,
    /// Subresource integrity metadata.
    pub integrity: String,
    /// The cryptographic nonce metadata (for CSP nonces).
    pub cryptographic_nonce: String,
    /// The parser metadata.
    pub parser_metadata: ParserMetadata,
    /// A reload navigation.
    pub reload_navigation: bool,
    /// A history navigation.
    pub history_navigation: bool,
    /// Made with transient user activation.
    pub user_activation: bool,
    /// A navigation that is a form submission (CSP `form-action`).
    pub form_submission: bool,
    /// The response tainting (set by fetch).
    pub response_tainting: ResponseTainting,
    /// Do not add `Cache-Control: max-age=0` for `no-cache`.
    pub prevent_no_cache_cache_control_header_modification: bool,
    /// The redirect count.
    pub redirect_count: u32,
    /// The origin was tainted by a cross-origin redirect (serializes as `null`).
    pub tainted_origin: bool,
}

impl Request {
    /// How urgent the response is, for the server: a `Priority` field (RFC 9218 section 5), with
    /// `i` for what is of use before all of it came. A server that sends many responses over one
    /// connection sends the most urgent first.
    #[must_use]
    pub const fn urgency(&self) -> &'static str {
        match (self.priority, self.destination) {
            (_, Destination::Document) => "u=0, i",
            (_, Destination::Style) | (Priority::High, Destination::Script) => "u=0",
            // (Before images, which are of use in part: nothing waits for it, but it runs.)
            (Priority::Low, Destination::Script) => "u=3",
            (Priority::Low, _) => "u=4, i",
            (_, Destination::Script | Destination::Font) => "u=1",
            (_, Destination::Image) if !matches!(self.priority, Priority::High) => "u=3, i",
            (_, Destination::Audio | Destination::Video | Destination::Track) => "u=3, i",
            _ => "u=1, i",
        }
    }

    /// A `GET` request for `url` with the spec's defaults.
    #[must_use]
    pub fn new(url: Url) -> Self {
        Self {
            method: "GET".to_string(),
            url_list: vec![url],
            local_urls_only: false,
            header_list: HeaderList::new(),
            unsafe_request: false,
            body: None,
            client: None,
            is_by_script: false,
            keepalive: false,
            initiator: Initiator::Empty,
            destination: Destination::Empty,
            priority: Priority::Auto,
            origin: RequestOrigin::Client,
            referrer: Referrer::Client,
            referrer_policy: ReferrerPolicy::Empty,
            mode: Mode::NoCors,
            use_cors_preflight: false,
            credentials_mode: CredentialsMode::SameOrigin,
            use_url_credentials: false,
            cache_mode: CacheMode::Default,
            redirect_mode: RedirectMode::Follow,
            integrity: String::new(),
            cryptographic_nonce: String::new(),
            parser_metadata: ParserMetadata::None,
            reload_navigation: false,
            history_navigation: false,
            user_activation: false,
            form_submission: false,
            response_tainting: ResponseTainting::Basic,
            prevent_no_cache_cache_control_header_modification: false,
            redirect_count: 0,
            tainted_origin: false,
        }
    }

    /// A request as the `fetch()` API constructs one: mode `cors`, credentials
    /// `same-origin`, the unsafe-request flag set, from `client`.
    #[must_use]
    pub fn from_script(url: Url, client: FetchClient) -> Self {
        let mut request = Self::new(url);
        request.mode = Mode::Cors;
        request.unsafe_request = true;
        request.client = Some(client);
        request
    }

    /// A navigation request for a document.
    #[must_use]
    pub fn navigation(url: Url, client: Option<FetchClient>) -> Self {
        let mut request = Self::new(url);
        request.mode = Mode::Navigate;
        request.destination = Destination::Document;
        request.credentials_mode = CredentialsMode::Include;
        request.redirect_mode = RedirectMode::Manual;
        request.client = client;
        request
    }

    /// Set the method (normalized).
    #[must_use]
    pub fn with_method(mut self, method: &str) -> Self {
        self.method = crate::headers::normalize_method(method);
        self
    }

    /// Set the mode.
    #[must_use]
    pub const fn with_mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// Set the destination.
    #[must_use]
    pub const fn with_destination(mut self, destination: Destination) -> Self {
        self.destination = destination;
        self
    }

    /// Set the credentials mode.
    #[must_use]
    pub const fn with_credentials(mut self, credentials: CredentialsMode) -> Self {
        self.credentials_mode = credentials;
        self
    }

    /// Set the client.
    #[must_use]
    pub fn with_client(mut self, client: FetchClient) -> Self {
        self.client = Some(client);
        self
    }

    /// Append a header.
    #[must_use]
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.header_list.append(name, value.as_bytes().to_vec());
        self
    }

    /// Set the body.
    #[must_use]
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(Body::Bytes(body.into()));
        self
    }

    /// The current URL.
    ///
    /// # Panics
    ///
    /// Never: the URL list always has an entry.
    #[must_use]
    pub fn current_url(&self) -> &Url {
        self.url_list.last().expect("a request always has a URL")
    }

    /// The request's origin, resolved against its client (opaque without one).
    #[must_use]
    pub fn resolved_origin(&self) -> Origin {
        match &self.origin {
            RequestOrigin::Origin(origin) => origin.clone(),
            RequestOrigin::Client => self
                .client
                .as_ref()
                .map_or(Origin::Opaque, |client| client.origin.clone()),
        }
    }

    /// "Byte-serializing a request origin": `null` when the origin is tainted.
    #[must_use]
    pub fn serialized_origin(&self) -> String {
        if self.tainted_origin {
            "null".to_string()
        } else {
            self.resolved_origin().ascii_serialization()
        }
    }

    /// Whether this is a navigation request.
    #[must_use]
    pub const fn is_navigation_request(&self) -> bool {
        self.destination.is_navigation()
    }

    /// Whether this is a subresource request.
    #[must_use]
    pub const fn is_subresource_request(&self) -> bool {
        !self.destination.is_non_subresource()
    }
}
