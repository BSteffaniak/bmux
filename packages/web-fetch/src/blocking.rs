//! The blocking front end: a [`Fetcher`] over a [`BlockingTransport`], driven to
//! completion on the calling thread.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use crate::error::NetworkError;
use crate::fetch::{FetchConfig, Fetcher};
use crate::host::FetchHost;
use crate::request::Request;
use crate::response::Response;
use crate::transport::{Blocking, BlockingTransport};

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Run `future` to completion on this thread, parking while it is pending.
///
/// Fetches over a [`BlockingTransport`] never actually wait here: their transport
/// futures are always ready, so this only loops when another thread holds a
/// concurrency permit.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    // simulation-safe: parks only the caller's own thread until a waker fires.
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        // simulation-safe: see above.
        std::thread::park();
    }
}

/// A fetcher with a synchronous API.
#[derive(Debug, Clone)]
pub struct BlockingFetcher<B> {
    inner: Fetcher<Blocking<B>>,
}

impl<B: BlockingTransport> BlockingFetcher<B> {
    /// A fetcher over `transport`.
    #[must_use]
    pub fn new(transport: B, host: Arc<dyn FetchHost>, config: FetchConfig) -> Self {
        Self {
            inner: Fetcher::new(Blocking(transport), host, config),
        }
    }

    /// The async fetcher underneath (sharing caches and limits).
    #[must_use]
    pub const fn as_async(&self) -> &Fetcher<Blocking<B>> {
        &self.inner
    }

    /// Fetch `request`.
    #[must_use]
    pub fn fetch(&self, request: Request) -> Response {
        block_on(self.inner.fetch(request))
    }

    /// Fetch `request` and read the whole body.
    ///
    /// # Errors
    ///
    /// * The network error, or a body read failure.
    pub fn fetch_bytes(&self, request: Request) -> Result<(Response, Vec<u8>), NetworkError> {
        block_on(self.inner.fetch_bytes(request))
    }
}

/// Read a response's whole body on this thread.
///
/// # Errors
///
/// * The body stream's error.
pub fn read_body(response: &mut Response) -> Result<Vec<u8>, NetworkError> {
    block_on(response.bytes())
}
