//! An in-process loopback network.
//!
//! It routes requests to handler functions by origin and path, records every
//! exchange, and needs no sockets or runtime. It is deterministic, so tests (and
//! simulations) can drive fetch through it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::{NetworkError, NetworkErrorKind};
use crate::headers::HeaderList;
use crate::transport::{BlockingTransport, HttpRequest, HttpResponse};

type Handler = Arc<dyn Fn(&HttpRequest) -> HttpResponse + Send + Sync>;

/// A simulated network of HTTP servers.
#[derive(Clone, Default)]
pub struct LoopbackNetwork {
    routes: Arc<Mutex<BTreeMap<String, Handler>>>,
    log: Arc<Mutex<Vec<HttpRequest>>>,
}

impl std::fmt::Debug for LoopbackNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let routes: Vec<String> = self
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        f.debug_struct("LoopbackNetwork")
            .field("routes", &routes)
            .finish_non_exhaustive()
    }
}

impl LoopbackNetwork {
    /// An empty network.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Route `origin` + `path` (for example `"https://a.test"`, `"/x"`) to `handler`.
    /// A path ending in `*` matches every path with that prefix.
    pub fn route(
        &self,
        origin: &str,
        path: &str,
        handler: impl Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static,
    ) {
        self.routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(format!("{origin}{path}"), Arc::new(handler));
    }

    /// Route to a fixed response.
    pub fn serve(
        &self,
        origin: &str,
        path: &str,
        status: u16,
        headers: &[(&str, &str)],
        body: &[u8],
    ) {
        let headers: HeaderList = headers
            .iter()
            .map(|(n, v)| (n.to_string(), v.as_bytes().to_vec()))
            .collect();
        let body = body.to_vec();
        self.route(origin, path, move |_| {
            HttpResponse::new(status, headers.clone(), body.clone())
        });
    }

    /// Every request sent so far.
    #[must_use]
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Forget the recorded requests.
    pub fn clear_log(&self) {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn handler_for(&self, request: &HttpRequest) -> Option<Handler> {
        let key = format!(
            "{}{}",
            request.url.origin().ascii_serialization(),
            request.url.path()
        );
        let routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handler) = routes.get(&key) {
            return Some(Arc::clone(handler));
        }
        routes
            .iter()
            .filter(|(route, _)| route.ends_with('*') && key.starts_with(&route[..route.len() - 1]))
            .max_by_key(|(route, _)| route.len())
            .map(|(_, handler)| Arc::clone(handler))
    }
}

impl BlockingTransport for LoopbackNetwork {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        let handler = self.handler_for(&request).ok_or_else(|| {
            NetworkError::new(
                NetworkErrorKind::Transport,
                format!("connection refused: {}", request.url),
            )
        })?;
        Ok(handler(&request))
    }
}
