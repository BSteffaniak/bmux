//! A [`Transport`] over `switchy_http`'s native async client.
//!
//! Enabled by the `switchy-http` feature (or `switchy-http-simulator` for the
//! simulator's TCP). Redirects, cookies and caching are turned off in the client: fetch
//! does them itself.

use std::future::Future;

use crate::address::AddressKind;
use crate::body::{BodyStream, BoxFuture};
use crate::error::{NetworkError, NetworkErrorKind};
use crate::headers::HeaderList;
use crate::transport::{HttpRequest, HttpResponse, Transport};

use switchy_http::native::{Client, Error, Response};

/// `switchy_http`'s native client as a fetch transport.
#[derive(Debug, Clone)]
pub struct SwitchyTransport {
    client: Client,
}

impl SwitchyTransport {
    /// A transport with a client that follows no redirects.
    ///
    /// # Errors
    ///
    /// * The client's TLS setup failed.
    pub fn new() -> Result<Self, NetworkError> {
        let client = Client::builder()
            .redirect_limit(0)
            .build()
            .map_err(|e| map_error(&e))?;
        Ok(Self { client })
    }

    /// Use a configured client. It must not follow redirects (`redirect_limit(0)`) or
    /// keep cookies, or fetch's per-hop checks are bypassed.
    #[must_use]
    pub const fn from_client(client: Client) -> Self {
        Self { client }
    }
}

pub(crate) fn map_error(error: &Error) -> NetworkError {
    let kind = match error {
        Error::Timeout => NetworkErrorKind::Timeout,
        Error::Address(address) => NetworkErrorKind::Address(AddressKind::of(*address)),
        _ => NetworkErrorKind::Transport,
    };
    NetworkError::new(kind, error.to_string())
}

struct ResponseStream(std::sync::Mutex<Response>);

impl BodyStream for ResponseStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, NetworkError>> {
        let response = self
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Box::pin(async move { response.chunk().await.map_err(|e| map_error(&e)) })
    }
}

impl Transport for SwitchyTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, NetworkError>> + Send {
        let client = self.client.clone();
        async move {
            let mut builder = client.request(&request.method, request.url.as_str());
            for (name, value) in request.headers.iter() {
                builder = builder.header(name, &String::from_utf8_lossy(value));
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            if let Some(timeout) = request.timeout {
                builder = builder.timeout(timeout);
            }
            let nearest = request.nearest;
            if nearest > AddressKind::Loopback {
                builder = builder.connect_to(move |address| AddressKind::of(address) >= nearest);
            }
            let response = builder.send().await.map_err(|e| map_error(&e))?;
            let headers = HeaderList::from_wire(response.headers());
            Ok(HttpResponse {
                status: response.status(),
                status_message: Vec::new(),
                address: response
                    .remote_addr()
                    .map(|address| AddressKind::of(address.ip())),
                headers,
                body: crate::body::Body::Stream(Box::new(ResponseStream(std::sync::Mutex::new(
                    response,
                )))),
            })
        }
    }
}
