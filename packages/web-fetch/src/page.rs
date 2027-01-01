//! An adapter for page engines: one document's fetches (subresources for an asset
//! loader, and `fetch()` / XHR for script bindings) with the document as the client.
//!
//! `bmux_html`'s `AssetLoader` and `bmux_web_api`'s `WebHost::fetch` can adopt it
//! without depending on anything else here: see the crate README.

use std::sync::{Arc, PoisonError};

use switchy_url::Url;

use crate::address::AddressKind;
use crate::blocking::BlockingFetcher;
use crate::body::Body;
use crate::error::{NetworkError, NetworkErrorKind};
use crate::fetch::{FetchConfig, Fetcher};
use crate::headers::{HeaderList, isomorphic_decode};
use crate::host::FetchHost;
use crate::mime::{MimeType, SniffContext, SniffInput, sniff_in_context};
use crate::request::{
    CacheMode, CredentialsMode, Destination, FetchClient, Mode, Priority, RedirectMode, Referrer,
    Request,
};
use crate::response::{Response, ResponseType};
use crate::socket::{Handshake, Opened, Socket, Sockets};
use crate::transport::{BlockingTransport, Transport};

/// A loaded subresource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    /// The final URL (after redirects).
    pub url: String,
    /// The status (0 for opaque cross-origin responses).
    pub status: u16,
    /// The kind of address it came from, if that is known.
    pub address: Option<AddressKind>,
    /// The computed MIME type for the destination (sniffed where the spec sniffs).
    pub mime_type: Option<MimeType>,
    /// The body.
    pub bytes: Vec<u8>,
}

/// What a script's `fetch()` / XHR receives: with its whole body, or one still to be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptResponse<B = Vec<u8>> {
    /// `Response.type`.
    pub response_type: &'static str,
    /// `Response.url`.
    pub url: String,
    /// `Response.redirected`.
    pub redirected: bool,
    /// `Response.status`.
    pub status: u16,
    /// `Response.statusText`.
    pub status_text: String,
    /// The visible headers in `Headers` iteration order (sorted, combined).
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: B,
}

/// A script request: what `new Request(input, init)` resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRequest {
    /// The method.
    pub method: String,
    /// The URL, resolved against the document base.
    pub url: String,
    /// Header pairs from `init.headers`.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Option<Vec<u8>>,
    /// `mode` (default `cors`).
    pub mode: Mode,
    /// `credentials` (default `same-origin`).
    pub credentials: CredentialsMode,
    /// `integrity`.
    pub integrity: String,
}

impl ScriptRequest {
    /// A `GET` of `url` with `fetch()`'s defaults.
    #[must_use]
    pub fn get(url: &str) -> Self {
        Self {
            method: "GET".to_string(),
            url: url.to_string(),
            headers: Vec::new(),
            body: None,
            mode: Mode::Cors,
            credentials: CredentialsMode::SameOrigin,
            integrity: String::new(),
        }
    }
}

/// The longest last event ID that goes out as a header. Servers seldom take more than this for
/// all headers together.
const MAX_LAST_EVENT_ID: usize = 8 * 1024;

/// Why an `EventSource` got no stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsRefused {
    /// The reason, for diagnostics.
    pub message: String,
    /// Another attempt would not help. Otherwise the connection failed, and the next may not.
    pub is_final: bool,
}

impl From<NetworkError> for EventsRefused {
    fn from(error: NetworkError) -> Self {
        Self {
            message: error.message,
            is_final: !matches!(
                error.kind,
                NetworkErrorKind::Transport
                    | NetworkErrorKind::Timeout
                    | NetworkErrorKind::Address(_)
            ),
        }
    }
}

/// One document's fetches.
#[derive(Debug, Clone)]
pub struct PageFetcher<B> {
    fetcher: BlockingFetcher<B>,
    client: FetchClient,
}

/// The asset `response` with `bytes` is for `destination`.
fn asset(response: &Response, bytes: Vec<u8>, destination: Destination) -> Asset {
    let internal = response.internal_response();
    let context = match destination {
        Destination::Image => SniffContext::Image,
        Destination::Audio | Destination::Video => SniffContext::AudioVideo,
        Destination::Font => SniffContext::Font,
        Destination::Style => SniffContext::Style,
        d if d.is_script_like() => SniffContext::Script,
        Destination::Track => SniffContext::TextTrack,
        _ => SniffContext::Browsing,
    };
    let mime_type = sniff_in_context(
        context,
        &SniffInput::from_headers(&internal.header_list),
        &bytes,
    );
    Asset {
        url: internal
            .url()
            .map_or_else(String::new, |u| u.as_str().to_string()),
        status: response.status,
        address: internal.address,
        mime_type,
        bytes,
    }
}

impl<B: BlockingTransport> PageFetcher<B> {
    /// Fetches for the document at `document_url` (its client), over `transport`.
    #[must_use]
    pub fn new(
        transport: B,
        host: Arc<dyn FetchHost>,
        config: FetchConfig,
        client: FetchClient,
    ) -> Self {
        Self {
            fetcher: BlockingFetcher::new(transport, host, config),
            client,
        }
    }

    /// The document client (its CSP list and referrer policy live here).
    #[must_use]
    pub const fn client(&self) -> &FetchClient {
        &self.client
    }

    /// The document client, mutably (to add `<meta>` CSP policies, for example).
    pub const fn client_mut(&mut self) -> &mut FetchClient {
        &mut self.client
    }

    /// The fetcher.
    #[must_use]
    pub const fn fetcher(&self) -> &BlockingFetcher<B> {
        &self.fetcher
    }

    fn resolve(&self, href: &str) -> Result<Url, NetworkError> {
        Url::parse_with_base(href, Some(&self.client.creation_url))
            .map_err(|e| NetworkError::new(NetworkErrorKind::BadRequest, format!("{href}: {e:?}")))
    }

    /// Fetch a subresource as an element would without a `crossorigin` attribute
    /// (`no-cors`, credentials included), and compute its MIME type for `destination`.
    ///
    /// # Errors
    ///
    /// * The network error (policy, CSP, mixed content, ORB, transport, ...).
    pub fn fetch_asset(&self, href: &str, destination: Destination) -> Result<Asset, NetworkError> {
        self.load(self.asset_request(href, destination, None)?, destination)
    }

    /// Fetch a subresource with a `crossorigin` attribute (`cors`).
    ///
    /// # Errors
    ///
    /// * The network error.
    pub fn fetch_cors_asset(
        &self,
        href: &str,
        destination: Destination,
        credentials: CredentialsMode,
    ) -> Result<Asset, NetworkError> {
        self.load(
            self.asset_request(href, destination, Some(credentials))?,
            destination,
        )
    }

    /// The request of an element for `href`: `no-cors` with credentials, or `cors` with
    /// `cors` credentials (its `crossorigin` attribute).
    fn asset_request(
        &self,
        href: &str,
        destination: Destination,
        cors: Option<CredentialsMode>,
    ) -> Result<Request, NetworkError> {
        Ok(Request::new(self.resolve(href)?)
            .with_destination(destination)
            .with_mode(cors.map_or(Mode::NoCors, |_| Mode::Cors))
            .with_credentials(cors.unwrap_or(CredentialsMode::Include))
            .with_client(self.client.clone()))
    }

    /// [`Self::fetch_asset`] (or, with `cors`, [`Self::fetch_cors_asset`]) over `fetcher`,
    /// for a host that lets the document go on meanwhile.
    ///
    /// The document's policies are taken as they are now.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch_asset`], in the future.
    pub fn open_asset<U: Transport + 'static>(
        &self,
        fetcher: &Fetcher<U>,
        href: &str,
        destination: Destination,
        cors: Option<CredentialsMode>,
        priority: Priority,
    ) -> impl Future<Output = Result<Asset, NetworkError>> + Send + use<U, B> {
        let request = self
            .asset_request(href, destination, cors)
            .map(|request| Request {
                priority,
                ..request
            });
        let fetcher = fetcher.clone();
        async move {
            let (response, bytes) = fetcher.fetch_bytes(request?).await?;
            Ok(asset(&response, bytes, destination))
        }
    }

    /// Whether the document's CSP has nothing to say against an element's request for `href`,
    /// not even in a report. Nothing is reported here: for a host that loads ahead of the
    /// element, which must not cause what the element itself did not.
    #[must_use]
    pub fn admits_asset(
        &self,
        href: &str,
        destination: Destination,
        cors: Option<CredentialsMode>,
    ) -> bool {
        self.asset_request(href, destination, cors)
            .is_ok_and(|request| {
                self.client
                    .policy_container
                    .csp_list
                    .check_request(&request, &self.client.origin, None)
                    .violations
                    .is_empty()
            })
    }

    /// Fetch the document of a frame (`destination` `iframe`): the asset and its response
    /// header fields, whose CSP, `Referrer-Policy` and `X-Frame-Options` govern the frame.
    ///
    /// # Errors
    ///
    /// * The network error.
    pub fn fetch_frame_document(
        &self,
        href: &str,
    ) -> Result<(Asset, Vec<(String, String)>), NetworkError> {
        let url = self.resolve(href)?;
        // A navigation (not a no-cors subresource, which opaque-response blocking would
        // refuse for HTML), following redirects.
        let request = Request::new(url)
            .with_destination(Destination::IFrame)
            .with_mode(Mode::Navigate)
            .with_credentials(CredentialsMode::Include)
            .with_client(self.client.clone());
        let mut headers = Vec::new();
        let asset = self.load_with(request, Destination::IFrame, Some(&mut headers))?;
        Ok((asset, headers))
    }

    fn load(&self, request: Request, destination: Destination) -> Result<Asset, NetworkError> {
        self.load_with(request, destination, None)
    }

    fn load_with(
        &self,
        request: Request,
        destination: Destination,
        headers: Option<&mut Vec<(String, String)>>,
    ) -> Result<Asset, NetworkError> {
        let (response, bytes) = self.fetcher.fetch_bytes(request)?;
        if let Some(headers) = headers {
            let internal = response.internal_response();
            headers.extend(internal.header_list.iter().map(|(name, value)| {
                (
                    name.to_string(),
                    String::from_utf8_lossy(value).into_owned(),
                )
            }));
        }
        Ok(asset(&response, bytes, destination))
    }

    /// Send a CSP violation report (see [`crate::csp_report`]) as this document's client.
    ///
    /// # Errors
    ///
    /// * The network error (policy, mixed content, transport, ...).
    pub fn send_report(
        &self,
        report: &crate::csp_report::ReportDelivery,
    ) -> Result<u16, NetworkError> {
        let request = report.request().with_client(self.client.clone());
        let (response, _) = self.fetcher.fetch_bytes(request)?;
        Ok(response.status)
    }

    /// As [`Self::send_report`], over `fetcher` and beside the page.
    ///
    /// # Errors
    ///
    /// * As [`Self::send_report`], in the future.
    pub fn send_report_with<U: Transport + 'static>(
        &self,
        fetcher: &Fetcher<U>,
        report: &crate::csp_report::ReportDelivery,
    ) -> impl Future<Output = Result<u16, NetworkError>> + Send + use<U, B> {
        let request = report.request().with_client(self.client.clone());
        let fetcher = fetcher.clone();
        async move {
            let mut response = fetcher.fetch(request).await;
            response.error.take().map_or(Ok(response.status), Err)
        }
    }

    /// Run a script's `fetch()` / XHR request, and read its whole body.
    ///
    /// # Errors
    ///
    /// * The network error (`TypeError: Failed to fetch` in script).
    pub fn fetch_script(&self, script: &ScriptRequest) -> Result<ScriptResponse, NetworkError> {
        let request = self.script_request(script)?;
        let (response, body) = self.fetcher.fetch_bytes(request)?;
        Ok(script_response(&response, body))
    }

    /// Run a script's `fetch()` / XHR request over `fetcher` (see [`Fetcher::streaming`]) up to
    /// the response's head, which a script may see: every check has passed. There is no body
    /// where scripts get none (`opaque` responses, `HEAD`, 204).
    ///
    /// The document's policies are taken as they are now.
    ///
    /// # Errors
    ///
    /// * As [`Self::fetch_script`], in the future.
    pub fn open_script<U: Transport + 'static>(
        &self,
        fetcher: &Fetcher<U>,
        script: &ScriptRequest,
    ) -> impl Future<Output = Result<ScriptResponse<Option<Body>>, NetworkError>> + Send + use<U, B>
    {
        let request = self.script_request(script);
        let fetcher = fetcher.clone();
        async move {
            let mut response = fetcher.fetch(request?).await;
            if let Some(error) = response.error.take() {
                return Err(error);
            }
            let body = response.body.take();
            Ok(script_response(&response, body))
        }
    }

    /// Requests the event stream at `url` for an `EventSource` over `fetcher` (HTML section
    /// 9.2.2), up to its head. Such a request has no preflight, whatever its headers are.
    ///
    /// # Errors
    ///
    /// * [`EventsRefused`], in the future.
    pub fn open_events<U: Transport + 'static>(
        &self,
        fetcher: &Fetcher<U>,
        url: &str,
        with_credentials: bool,
        last_event_id: &str,
    ) -> impl Future<Output = Result<ScriptResponse<Option<Body>>, EventsRefused>> + Send + use<U, B>
    {
        let request = self.resolve(url).map(|url| {
            let mut request = Request::new(url)
                .with_mode(Mode::Cors)
                .with_credentials(if with_credentials {
                    CredentialsMode::Include
                } else {
                    CredentialsMode::SameOrigin
                })
                .with_client(self.client.clone())
                .with_header("Accept", "text/event-stream");
            request.cache_mode = CacheMode::NoStore;
            request.is_by_script = true;
            if !last_event_id.is_empty() {
                request = request.with_header("Last-Event-ID", last_event_id);
            }
            request
        });
        let fetcher = fetcher.clone();
        let id_length = last_event_id.len();
        async move {
            let refused = |message: String| {
                Err(EventsRefused {
                    message,
                    is_final: true,
                })
            };
            if id_length > MAX_LAST_EVENT_ID {
                return refused(format!(
                    "the last event ID has {id_length} bytes, too many for a header"
                ));
            }
            let mut response = fetcher.fetch(request?).await;
            if let Some(error) = response.error.take() {
                return Err(error.into());
            }
            if response.status != 200 {
                return refused(format!("the server answered with {}", response.status));
            }
            let mime_type = (response.header_list.extract_mime_type())
                .map_or_else(String::new, |mime| mime.essence());
            if mime_type != "text/event-stream" {
                return refused(format!("\"{mime_type}\" is not text/event-stream"));
            }
            let body = response.body.take();
            Ok(script_response(&response, body))
        }
    }

    /// Opens a connection for a `WebSocket` with `sockets` (`WebSockets` standard, "establish a
    /// WebSocket connection"), over the caches and with the checks of this document's fetches.
    ///
    /// `url` has the scheme `ws` or `wss`.
    ///
    /// # Errors
    ///
    /// * The network error, also if the server refused the connection or chose none of
    ///   `protocols`, in the future.
    pub fn open_socket(
        &self,
        sockets: &Arc<Sockets>,
        url: &str,
        protocols: Vec<String>,
    ) -> impl Future<Output = Result<(Socket, String), NetworkError>> + Send + use<B> {
        let request = (url.strip_prefix("ws"))
            .and_then(|rest| Url::parse(&format!("http{rest}")).ok())
            .ok_or_else(|| {
                let message = format!("{url} is not a URL for a socket");
                NetworkError::new(NetworkErrorKind::Scheme, message)
            })
            .map(|url| {
                let mut request = Request::new(url)
                    .with_mode(Mode::WebSocket)
                    .with_credentials(CredentialsMode::Include)
                    .with_client(self.client.clone());
                request.referrer = Referrer::NoReferrer;
                request.cache_mode = CacheMode::NoStore;
                request.redirect_mode = RedirectMode::Error;
                request.use_url_credentials = true;
                request.is_by_script = true;
                request
            });
        let has_protocols = !protocols.is_empty();
        let opened = Opened::default();
        let handshake = Handshake {
            sockets: Arc::clone(sockets),
            protocols,
            opened: Arc::clone(&opened),
        };
        let fetcher = self.fetcher.as_async().streaming(handshake, 1);
        async move {
            let mut response = fetcher.fetch(request?).await;
            if let Some(error) = response.error.take() {
                return Err(error);
            }
            let refused = |message| Err(NetworkError::new(NetworkErrorKind::Transport, message));
            let opened = opened.lock().unwrap_or_else(PoisonError::into_inner).take();
            let Some((socket, protocol)) = opened.filter(|_| response.status == 101) else {
                return refused(format!("the server answered with {}", response.status));
            };
            if has_protocols && protocol.is_none() {
                return refused("the server chose none of the protocols".to_owned());
            }
            Ok((socket, protocol.unwrap_or_default()))
        }
    }

    fn script_request(&self, script: &ScriptRequest) -> Result<Request, NetworkError> {
        let url = self.resolve(&script.url)?;
        let mut request =
            Request::from_script(url, self.client.clone()).with_method(&script.method);
        request.mode = script.mode;
        request.credentials_mode = script.credentials;
        request.integrity.clone_from(&script.integrity);
        request.is_by_script = true;
        let mut headers = crate::headers::Headers::new(if script.mode == Mode::NoCors {
            crate::headers::Guard::RequestNoCors
        } else {
            crate::headers::Guard::Request
        });
        for (name, value) in &script.headers {
            headers.append(name, value.as_bytes()).map_err(|e| {
                NetworkError::new(NetworkErrorKind::BadRequest, format!("{name}: {e:?}"))
            })?;
        }
        request.header_list = headers.into_list();
        if let Some(body) = &script.body {
            if matches!(request.method.as_str(), "GET" | "HEAD") {
                return Err(NetworkError::new(
                    NetworkErrorKind::BadRequest,
                    "GET and HEAD requests cannot have a body",
                ));
            }
            request.body = Some(Body::Bytes(body.clone()));
        }
        Ok(request)
    }
}

fn script_response<B>(response: &Response, body: B) -> ScriptResponse<B> {
    let visible: HeaderList = response
        .header_list
        .iter()
        .map(|(n, v)| (n.to_string(), v.to_vec()))
        .collect();
    let headers = visible
        .sort_and_combine()
        .into_iter()
        .map(|(n, v)| (n, isomorphic_decode(&v)))
        .collect();
    ScriptResponse {
        response_type: response.response_type.as_str(),
        url: if response.response_type == ResponseType::Opaque {
            String::new()
        } else {
            response
                .url()
                .map_or_else(String::new, |u| u.without_fragment().to_string())
        },
        redirected: response.url_list.len() > 1,
        status: response.status,
        status_text: isomorphic_decode(&response.status_message),
        headers,
        body,
    }
}
