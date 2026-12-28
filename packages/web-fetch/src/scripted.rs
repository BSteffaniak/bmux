//! A transport whose exchanges go on when a test says so.
//!
//! It needs no sockets, threads or clock: what arrives, and in which order, is only what the test
//! did.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use crate::body::{Body, BodyStream, BoxFuture};
use crate::error::{NetworkError, NetworkErrorKind};
use crate::headers::HeaderList;
use crate::socket::{NetworkEnd, SocketAnswer, SocketRequest, SocketTransport, pair};
use crate::transport::{HttpRequest, HttpResponse, StreamingTransport};

/// What comes next in an exchange.
type Pieces = VecDeque<Result<Option<Vec<u8>>, NetworkError>>;

struct Exchange {
    request: HttpRequest,
    head: Option<Result<(u16, HeaderList), NetworkError>>,
    /// The head came, whether it was taken or not.
    has_head: bool,
    pieces: Pieces,
    waker: Option<Waker>,
    is_open: bool,
}

fn fields(headers: &[(&str, &str)]) -> HeaderList {
    headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
        .collect()
}

/// A [`StreamingTransport`] for tests. Clones are the same transport; exchanges are numbered in
/// the order they were opened, from 0.
#[derive(Clone, Default)]
pub struct ScriptedTransport {
    exchanges: Arc<Mutex<Vec<Exchange>>>,
}

impl std::fmt::Debug for ScriptedTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedTransport")
            .field("requests", &self.requests().len())
            .finish_non_exhaustive()
    }
}

impl ScriptedTransport {
    /// A transport that was asked for nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn all(&self) -> MutexGuard<'_, Vec<Exchange>> {
        self.exchanges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every request sent so far.
    #[must_use]
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.all()
            .iter()
            .map(|exchange| exchange.request.clone())
            .collect()
    }

    /// Whether somebody still wants the rest of exchange `index`.
    #[must_use]
    pub fn is_open(&self, index: usize) -> bool {
        self.all()
            .get(index)
            .is_some_and(|exchange| exchange.is_open)
    }

    /// How many pieces of exchange `index` came and were not read.
    #[must_use]
    pub fn unread(&self, index: usize) -> usize {
        self.all()
            .get(index)
            .map_or(0, |exchange| exchange.pieces.len())
    }

    /// Changes exchange `index`, and then wakes who waits for it.
    fn go_on(&self, index: usize, change: impl FnOnce(&mut Exchange)) {
        let waker = self.all().get_mut(index).and_then(|exchange| {
            change(exchange);
            exchange.waker.take()
        });
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// The head of exchange `index` comes.
    pub fn head(&self, index: usize, status: u16, headers: &[(&str, &str)]) {
        let headers = fields(headers);
        self.go_on(index, |exchange| {
            exchange.head = Some(Ok((status, headers)));
            exchange.has_head = true;
        });
    }

    /// A piece of the body of exchange `index` comes.
    pub fn piece(&self, index: usize, bytes: &[u8]) {
        self.go_on(index, |exchange| {
            exchange.pieces.push_back(Ok(Some(bytes.to_vec())));
        });
    }

    /// The body of exchange `index` ends.
    pub fn end(&self, index: usize) {
        self.go_on(index, |exchange| exchange.pieces.push_back(Ok(None)));
    }

    /// The connection of exchange `index` breaks, before its head or after what came.
    pub fn fail(&self, index: usize, message: &str) {
        self.fail_with(
            index,
            NetworkError::new(NetworkErrorKind::Transport, message),
        );
    }

    /// As [`Self::fail`], with an error of any kind.
    pub fn fail_with(&self, index: usize, error: NetworkError) {
        self.go_on(index, |exchange| {
            if exchange.has_head {
                exchange.pieces.push_back(Err(error));
            } else {
                exchange.head = Some(Err(error));
            }
        });
    }
}

/// One exchange as its reader has it.
struct Reader {
    transport: ScriptedTransport,
    index: usize,
}

impl Reader {
    /// Waits until `take` finds something.
    async fn wait<T>(&self, take: impl Fn(&mut Exchange) -> Option<T> + Send + Sync) -> T {
        poll_fn(|cx| {
            let mut all = self.transport.all();
            // Exchanges are never removed.
            let exchange = &mut all[self.index];
            if let Some(found) = take(exchange) {
                return Poll::Ready(found);
            }
            exchange.waker = Some(cx.waker().clone());
            drop(all);
            Poll::Pending
        })
        .await
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.transport.go_on(self.index, |exchange| {
            exchange.is_open = false;
            exchange.waker = None;
        });
    }
}

impl BodyStream for Reader {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, NetworkError>> {
        Box::pin(self.wait(|exchange| exchange.pieces.pop_front()))
    }
}

impl StreamingTransport for ScriptedTransport {
    fn open(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse, NetworkError>> {
        let mut all = self.all();
        let index = all.len();
        all.push(Exchange {
            request,
            head: None,
            has_head: false,
            pieces: Pieces::new(),
            waker: None,
            is_open: true,
        });
        drop(all);
        let reader = Reader {
            transport: self.clone(),
            index,
        };
        Box::pin(async move {
            let (status, headers) = reader.wait(|exchange| exchange.head.take()).await?;
            Ok(HttpResponse {
                body: Body::Stream(Box::new(reader)),
                ..HttpResponse::new(status, headers, Vec::new())
            })
        })
    }
}

struct Handshake {
    request: SocketRequest,
    answer: Option<Result<SocketAnswer, NetworkError>>,
    waker: Option<Waker>,
    is_open: bool,
}

/// A [`SocketTransport`] for tests. Clones are the same transport; handshakes are numbered in the
/// order they came, from 0.
#[derive(Clone, Default)]
pub struct ScriptedSockets {
    handshakes: Arc<Mutex<Vec<Handshake>>>,
}

impl std::fmt::Debug for ScriptedSockets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedSockets")
            .field("requests", &self.requests().len())
            .finish_non_exhaustive()
    }
}

impl ScriptedSockets {
    /// A transport that was asked for nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn all(&self) -> MutexGuard<'_, Vec<Handshake>> {
        self.handshakes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every handshake so far.
    #[must_use]
    pub fn requests(&self) -> Vec<SocketRequest> {
        let all = self.all();
        all.iter().map(|one| one.request.clone()).collect()
    }

    /// Whether somebody waits for the answer to handshake `index`.
    #[must_use]
    pub fn is_open(&self, index: usize) -> bool {
        self.all().get(index).is_some_and(|one| one.is_open)
    }

    fn answer(&self, index: usize, answer: Result<SocketAnswer, NetworkError>) {
        let waker = self.all().get_mut(index).and_then(|one| {
            one.answer = Some(answer);
            one.waker.take()
        });
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// The server agrees to handshake `index`, with these fields, and chooses `protocol`. Gives
    /// its end of the connection.
    #[must_use]
    pub fn accept(
        &self,
        index: usize,
        protocol: Option<&str>,
        headers: &[(&str, &str)],
    ) -> NetworkEnd {
        let (socket, end) = pair();
        self.answer(
            index,
            Ok(SocketAnswer {
                head: HttpResponse::new(101, fields(headers), Vec::new()),
                socket: Some(socket),
                protocol: protocol.map(ToOwned::to_owned),
            }),
        );
        end
    }

    /// The server answers handshake `index` with another status.
    pub fn refuse(&self, index: usize, status: u16, headers: &[(&str, &str)]) {
        self.answer(
            index,
            Ok(SocketAnswer {
                head: HttpResponse::new(status, fields(headers), Vec::new()),
                socket: None,
                protocol: None,
            }),
        );
    }

    /// Handshake `index` fails.
    pub fn fail(&self, index: usize, error: NetworkError) {
        self.answer(index, Err(error));
    }
}

/// The wait for the answer to one handshake.
struct Waiting {
    transport: ScriptedSockets,
    index: usize,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(one) = self.transport.all().get_mut(self.index) {
            one.is_open = false;
        }
    }
}

impl SocketTransport for ScriptedSockets {
    fn connect(
        &self,
        request: SocketRequest,
    ) -> BoxFuture<'static, Result<SocketAnswer, NetworkError>> {
        let mut all = self.all();
        let index = all.len();
        all.push(Handshake {
            request,
            answer: None,
            waker: None,
            is_open: true,
        });
        drop(all);
        let waiting = Waiting {
            transport: self.clone(),
            index,
        };
        Box::pin(poll_fn(move |cx| {
            let mut all = waiting.transport.all();
            // (Handshakes are never removed.)
            let one = &mut all[waiting.index];
            if let Some(answer) = one.answer.take() {
                return Poll::Ready(answer);
            }
            one.waker = Some(cx.waker().clone());
            drop(all);
            Poll::Pending
        }))
    }
}
