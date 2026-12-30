//! The network seam: one HTTP exchange, no redirects, cookies or caching (fetch does
//! those itself so it can apply the spec's checks at every hop).

use std::future::Future;
use std::time::Duration;

use switchy_url::Url;

use crate::address::AddressKind;
use crate::body::{Body, BoxFuture};
use crate::error::NetworkError;
use crate::headers::HeaderList;

/// A request as the transport sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// The method.
    pub method: String,
    /// The URL (`http` or `https`).
    pub url: Url,
    /// The header fields (the transport adds `Host`, `Content-Length` and the like).
    pub headers: HeaderList,
    /// The body.
    pub body: Option<Vec<u8>>,
    /// The deadline for the exchange.
    pub timeout: Option<Duration>,
    /// The nearest kind of address that it may connect to, also over a connection that was kept.
    /// Where the host is found only nearer, a transport sends nothing and gives
    /// [`NetworkErrorKind::Address`](crate::NetworkErrorKind::Address). A proxy finds the host
    /// itself, so this is not for connections to one.
    ///
    /// [`AddressKind::Loopback`] allows all.
    pub nearest: AddressKind,
}

/// A response head and body from the transport (content-decoded).
#[derive(Debug)]
pub struct HttpResponse {
    /// The status.
    pub status: u16,
    /// The reason phrase.
    pub status_message: Vec<u8>,
    /// The header fields.
    pub headers: HeaderList,
    /// The body.
    pub body: Body,
    /// The kind of address it came from, if that is known (it is not behind a proxy).
    pub address: Option<AddressKind>,
}

impl HttpResponse {
    /// A response with a byte body.
    #[must_use]
    pub fn new(status: u16, headers: HeaderList, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            status_message: Vec::new(),
            headers,
            body: Body::Bytes(body.into()),
            address: None,
        }
    }
}

/// Performs single HTTP exchanges asynchronously.
pub trait Transport: Send + Sync {
    /// Send `request` and return the response head (and body).
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, NetworkError>> + Send;

    /// Connect to the server of `url`, as requests to it are likely to come soon. A transport
    /// may do nothing. It returns at once, and nobody hears how it went.
    fn preconnect(&self, url: &Url) {
        let _ = url;
    }
}

/// Performs single HTTP exchanges whose bodies are read while they come.
///
/// What it gives does its work elsewhere (on the host's network thread) and may be polled on
/// any thread: it only waits there. Dropping the future or the body closes the exchange.
pub trait StreamingTransport: Send + Sync {
    /// Send `request` and return the response head, with its body as a [`Body::Stream`]. The
    /// request's `timeout` is for the head: a body may take as long as it likes.
    ///
    /// Bodies hold little: a transport takes no more from the network than a few pieces ahead
    /// of what was read.
    fn open(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, NetworkError>>;

    /// As [`Transport::preconnect`].
    fn preconnect(&self, url: &Url) {
        let _ = url;
    }
}

/// Adapts a [`StreamingTransport`] to [`Transport`].
#[derive(Clone)]
pub struct Streaming(pub std::sync::Arc<dyn StreamingTransport>);

impl Transport for Streaming {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, NetworkError>> + Send {
        self.0.open(request)
    }

    fn preconnect(&self, url: &Url) {
        self.0.preconnect(url);
    }
}

/// Performs single HTTP exchanges synchronously.
pub trait BlockingTransport: Send + Sync {
    /// Send `request` and return the response.
    ///
    /// # Errors
    ///
    /// * A [`NetworkError`] when the exchange fails.
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError>;
}

/// Adapts a [`BlockingTransport`] to [`Transport`]: its futures are always ready.
#[derive(Debug, Clone, Default)]
pub struct Blocking<B>(pub B);

impl<B: BlockingTransport> Transport for Blocking<B> {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, NetworkError>> + Send {
        std::future::ready(self.0.send_blocking(request))
    }
}

impl<T: Transport> Transport for std::sync::Arc<T> {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, NetworkError>> + Send {
        (**self).send(request)
    }
}

/// A transport that refuses everything (for hosts that serve only local schemes).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoNetwork;

impl BlockingTransport for NoNetwork {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        Err(NetworkError::new(
            crate::error::NetworkErrorKind::Transport,
            format!("no network transport for {}", request.url),
        ))
    }
}
