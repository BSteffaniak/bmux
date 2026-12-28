//! What is behind a page's `WebSocket`: its connection as the page and the network each have it.
//!
//! [`pair`] gives both ends. The page's, a [`Socket`], is polled on the document's thread and only
//! waits there. The network's, a [`NetworkEnd`], belongs to whoever has the connection (see
//! `switchy_socket`, or a test). Between them wait messages in both directions, no more than the
//! limits here.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::body::BoxFuture;
use crate::error::NetworkError;
use crate::limits::Semaphore;
use crate::transport::{HttpRequest, HttpResponse, Transport};

use switchy_url::Url;

/// The longest message or frame that a page gets. A longer one ends the connection with the
/// close code 1009.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// How much waits for a page before nothing more is taken from the network, besides the message
/// that filled it.
pub const MAX_WAITING_BYTES: usize = 1024 * 1024;

/// How much a page may give to a socket that the network did not take yet. A socket that gets
/// more fails.
pub const MAX_UNSENT_BYTES: usize = 64 * 1024 * 1024;

/// What a message costs besides its data.
const MESSAGE_BYTES: usize = 64;

/// How long the server has to answer a close, besides the time for what is sent before it.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many bytes a second a server has to take when its connection is about to end.
const SLOWEST: u64 = 64 * 1024;

/// How long the goodbye of a page that is gone may take.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(2);

/// A message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketMessage {
    /// Text.
    Text(String),
    /// Bytes.
    Binary(Vec<u8>),
}

impl SocketMessage {
    /// How many bytes its data has.
    #[must_use]
    pub const fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Binary(data) => data.len(),
        }
    }

    /// Whether it has no data.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    const fn cost(&self) -> usize {
        self.len() + MESSAGE_BYTES
    }
}

/// The code and the reason of a close; `None` is a close without them.
pub type CloseReason = Option<(u16, String)>;

/// How a connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketEnd {
    /// Both sides said that they close it.
    pub was_clean: bool,
    /// The close code: what the server sent, 1005 if that had none, 1006 without a close.
    pub code: u16,
    /// The reason that the server gave.
    pub reason: String,
    /// What went wrong, for the console.
    pub error: Option<String>,
}

impl SocketEnd {
    /// The end by a close of the server, or by its answer to one.
    #[must_use]
    pub fn clean(close: CloseReason) -> Self {
        let (code, reason) = close.unwrap_or((1005, String::new()));
        Self {
            was_clean: true,
            code,
            reason,
            error: None,
        }
    }

    /// An end without a close, because of `error` if there was one.
    #[must_use]
    pub const fn unclean(error: Option<String>) -> Self {
        Self {
            was_clean: false,
            code: 1006,
            reason: String::new(),
            error,
        }
    }
}

/// What comes of a socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketEvent {
    /// A message.
    Message(SocketMessage),
    /// The end, after all messages.
    End(SocketEnd),
}

/// What the network has to send next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToSend {
    /// A message; [`NetworkEnd::sent`] has to be told when it is written.
    Message(SocketMessage),
    /// The answer to a ping.
    Pong(Vec<u8>),
    /// A close, after which nothing is sent.
    Close(CloseReason),
}

#[derive(Default)]
struct State {
    received: VecDeque<SocketMessage>,
    /// What `received` costs.
    received_bytes: usize,
    to_send: VecDeque<SocketMessage>,
    /// The data that is not sent, with that of the message being written.
    unsent: usize,
    /// The last ping that has no answer yet: older ones need none.
    pong: Option<Vec<u8>>,
    /// The page wants to close, after what it sent before.
    close: Option<CloseReason>,
    /// What the network says before it goes: the answer to a close, or a violation of the rules.
    farewell: Option<CloseReason>,
    /// The close was given to the network.
    is_close_sent: bool,
    /// The network can send nothing any more.
    is_mute: bool,
    end: Option<SocketEnd>,
    /// One of the ends is gone.
    is_over: bool,
    page: Option<Waker>,
    network: Option<Waker>,
}

impl State {
    /// What it all costs.
    fn bytes(&self) -> usize {
        let messages = self.to_send.len() * MESSAGE_BYTES;
        self.received_bytes + self.unsent + messages + self.pong.as_ref().map_or(0, Vec::len)
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Changes the state, and then wakes the end that `waker` is of.
fn change<T>(
    shared: &Shared,
    waker: fn(&mut State) -> &mut Option<Waker>,
    change: impl FnOnce(&mut State) -> T,
) -> T {
    let mut state = lock(shared);
    let result = change(&mut state);
    let waker = waker(&mut state).take();
    drop(state);
    if let Some(waker) = waker {
        waker.wake();
    }
    result
}

/// Both ends of a connection that is open.
#[must_use]
pub fn pair() -> (Socket, NetworkEnd) {
    let shared = Shared::default();
    (Socket(Arc::clone(&shared)), NetworkEnd(shared))
}

/// The page's end. Dropping it closes the connection.
pub struct Socket(Shared);

impl std::fmt::Debug for Socket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Socket")
            .field("bytes", &self.bytes())
            .finish_non_exhaustive()
    }
}

impl Socket {
    /// The next message, or the end, after which nothing comes.
    pub fn poll_event(&self, cx: &Context<'_>) -> Poll<SocketEvent> {
        let mut state = lock(&self.0);
        if let Some(message) = state.received.pop_front() {
            state.received_bytes -= message.cost();
            // There is room for another.
            let network = state.network.take();
            drop(state);
            if let Some(network) = network {
                network.wake();
            }
            return Poll::Ready(SocketEvent::Message(message));
        }
        if let Some(end) = state.end.take() {
            return Poll::Ready(SocketEvent::End(end));
        }
        state.page = Some(cx.waker().clone());
        drop(state);
        Poll::Pending
    }

    /// Sends `message` after those before it, unless the socket is closing. One that has too
    /// many fails.
    pub fn send(&self, message: SocketMessage) {
        let is_full = change(
            &self.0,
            |state| &mut state.network,
            |state| {
                if state.close.is_some() || state.is_over {
                    return false;
                }
                state.unsent += message.len();
                state.to_send.push_back(message);
                let waiting = state.unsent + state.to_send.len() * MESSAGE_BYTES;
                if waiting <= MAX_UNSENT_BYTES {
                    return false;
                }
                state.to_send.clear();
                state.is_over = true;
                state.end = Some(SocketEnd::unclean(Some(format!(
                    "more than {MAX_UNSENT_BYTES} bytes wait to be sent"
                ))));
                true
            },
        );
        if is_full {
            change(&self.0, |state| &mut state.page, |_| ());
        }
    }

    /// Closes the connection once all is sent. No message comes any more, only the end.
    pub fn close(&self, reason: CloseReason) {
        change(
            &self.0,
            |state| &mut state.network,
            |state| {
                if state.close.is_none() {
                    state.close = Some(reason);
                    state.received.clear();
                    state.received_bytes = 0;
                }
            },
        );
    }

    /// How many bytes of messages the network did not take yet.
    #[must_use]
    pub fn unsent(&self) -> usize {
        lock(&self.0).unsent
    }

    /// The bytes that wait in both directions.
    #[must_use]
    pub fn bytes(&self) -> usize {
        lock(&self.0).bytes()
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        change(
            &self.0,
            |state| &mut state.network,
            |state| {
                state.is_over = true;
                state.received.clear();
                state.to_send.clear();
                state.page = None;
            },
        );
    }
}

/// The network's end, for one task. If it is dropped, the connection is gone.
pub struct NetworkEnd(Shared);

impl std::fmt::Debug for NetworkEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkEnd")
    }
}

impl NetworkEnd {
    /// Waits until the page took enough of what came.
    pub fn poll_room(&self, cx: &Context<'_>) -> Poll<()> {
        let mut state = lock(&self.0);
        if state.received_bytes < MAX_WAITING_BYTES || state.is_over {
            return Poll::Ready(());
        }
        state.network = Some(cx.waker().clone());
        drop(state);
        Poll::Pending
    }

    /// A message came. (A page that closes the connection gets no more.)
    pub fn push(&self, message: SocketMessage) {
        change(
            &self.0,
            |state| &mut state.page,
            |state| {
                if state.close.is_none() && !state.is_over {
                    state.received_bytes += message.cost();
                    state.received.push_back(message);
                }
            },
        );
    }

    /// A ping came, which [`Self::poll_send`] answers.
    pub fn ping(&self, data: Vec<u8>) {
        lock(&self.0).pong = Some(data);
    }

    /// What to send next: nothing after a close.
    pub fn poll_send(&self, cx: &Context<'_>) -> Poll<ToSend> {
        let mut state = lock(&self.0);
        if !state.is_close_sent {
            let close = if state.farewell.is_some() {
                state.farewell.take()
            } else if state.is_over {
                Some(Some((1001, String::new())))
            } else {
                if let Some(data) = state.pong.take() {
                    return Poll::Ready(ToSend::Pong(data));
                }
                if let Some(message) = state.to_send.pop_front() {
                    return Poll::Ready(ToSend::Message(message));
                }
                state.close.clone()
            };
            if let Some(reason) = close {
                state.is_close_sent = true;
                return Poll::Ready(ToSend::Close(reason));
            }
        }
        state.network = Some(cx.waker().clone());
        drop(state);
        Poll::Pending
    }

    /// `bytes` of a message's data are written.
    pub fn sent(&self, bytes: usize) {
        let mut state = lock(&self.0);
        state.unsent = state.unsent.saturating_sub(bytes);
    }

    /// Says `farewell` before anything else that waits.
    pub fn say_farewell(&self, farewell: CloseReason) {
        lock(&self.0).farewell = Some(farewell);
    }

    /// The network can send nothing more, but what it received may still come.
    pub fn mute(&self) {
        lock(&self.0).is_mute = true;
    }

    /// Waits until the connection is about to end, and gives the time that is left for it.
    pub fn poll_closing(&self, cx: &Context<'_>) -> Poll<Duration> {
        let mut state = lock(&self.0);
        if state.is_over {
            return Poll::Ready(LEAVE_TIMEOUT);
        }
        if state.is_mute || state.is_close_sent || state.farewell.is_some() || state.close.is_some()
        {
            let unsent = u64::try_from(state.unsent).unwrap_or(u64::MAX);
            return Poll::Ready(CLOSE_TIMEOUT + Duration::from_secs(unsent / SLOWEST));
        }
        state.network = Some(cx.waker().clone());
        drop(state);
        Poll::Pending
    }

    /// Whether nobody wants the connection any more.
    #[must_use]
    pub fn is_over(&self) -> bool {
        lock(&self.0).is_over
    }

    /// Whether the page closes the connection.
    #[must_use]
    pub fn is_closing(&self) -> bool {
        lock(&self.0).close.is_some()
    }

    /// The connection is over.
    pub fn end(self, end: SocketEnd) {
        self.put_end(end);
    }

    fn put_end(&self, end: SocketEnd) {
        change(
            &self.0,
            |state| &mut state.page,
            |state| {
                if !state.is_over {
                    state.end = Some(end);
                    state.is_over = true;
                }
            },
        );
    }
}

impl Drop for NetworkEnd {
    fn drop(&mut self) {
        // (After `end` this does nothing.)
        self.put_end(SocketEnd::unclean(Some(
            "the network thread stopped".to_owned(),
        )));
    }
}

/// The opening handshake of a socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketRequest {
    /// Its request, with an `http` or `https` URL, without the fields that make it a handshake.
    pub request: HttpRequest,
    /// The subprotocols that the page offers.
    pub protocols: Vec<String>,
}

/// What a server answered to a handshake.
#[derive(Debug)]
pub struct SocketAnswer {
    /// The head, whose body is empty.
    pub head: HttpResponse,
    /// The open connection, if the status is 101.
    pub socket: Option<Socket>,
    /// The subprotocol that the server chose.
    pub protocol: Option<String>,
}

/// Opens connections for pages' `WebSocket`s.
///
/// What it gives does its work elsewhere, as with [`StreamingTransport`]. Dropping the future
/// ends the handshake, and dropping the socket its connection.
///
/// [`StreamingTransport`]: crate::StreamingTransport
pub trait SocketTransport: Send + Sync {
    /// Asks the server for a connection, once, within the `timeout` of the request and only at
    /// addresses that its `nearest` allows. The transport checks the answer to its handshake.
    fn connect(
        &self,
        request: SocketRequest,
    ) -> BoxFuture<'static, Result<SocketAnswer, NetworkError>>;
}

/// How long a handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The sockets of one document, as far as they depend on each other: at each host and port only
/// one handshake goes on at a time.
pub struct Sockets {
    transport: Arc<dyn SocketTransport>,
    /// The turns at each host, and how many handshakes have or want one.
    turns: Mutex<BTreeMap<String, (Semaphore, usize)>>,
}

impl Sockets {
    /// No sockets yet; `transport` opens them.
    #[must_use]
    pub fn new(transport: Arc<dyn SocketTransport>) -> Self {
        Self {
            transport,
            turns: Mutex::default(),
        }
    }

    fn turns(&self) -> MutexGuard<'_, BTreeMap<String, (Semaphore, usize)>> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A place in the line at one host.
struct Place {
    sockets: Arc<Sockets>,
    host: String,
    turn: Semaphore,
}

impl Place {
    fn new(sockets: &Arc<Sockets>, url: &Url) -> Self {
        let host = format!(
            "{}:{}",
            url.host_str(),
            url.port_or_known_default().unwrap_or_default()
        );
        let mut turns = sockets.turns();
        let (turn, count) = (turns.entry(host.clone())).or_insert_with(|| (Semaphore::new(1), 0));
        *count += 1;
        let turn = turn.clone();
        drop(turns);
        Self {
            sockets: Arc::clone(sockets),
            host,
            turn,
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut turns = self.sockets.turns();
        if let Some((_, count)) = turns.get_mut(&self.host) {
            *count -= 1;
            if *count == 0 {
                turns.remove(&self.host);
            }
        }
    }
}

/// The connection that a handshake opened, and its subprotocol.
pub(crate) type Opened = Arc<Mutex<Option<(Socket, Option<String>)>>>;

/// One handshake as fetch's transport, so that all checks of fetch are those of sockets, too.
pub(crate) struct Handshake {
    pub sockets: Arc<Sockets>,
    pub protocols: Vec<String>,
    /// Gets the connection.
    pub opened: Opened,
}

impl Transport for Handshake {
    async fn send(&self, mut request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let place = Place::new(&self.sockets, &request.url);
        let turn = place.turn.acquire().await;
        let timeout = request.timeout.unwrap_or(HANDSHAKE_TIMEOUT);
        request.timeout = Some(timeout.min(HANDSHAKE_TIMEOUT));
        let protocols = self.protocols.clone();
        let connecting = (self.sockets.transport).connect(SocketRequest { request, protocols });
        let answer = connecting.await?;
        drop(turn);
        let opened = answer.socket.map(|socket| (socket, answer.protocol));
        *self.opened.lock().unwrap_or_else(PoisonError::into_inner) = opened;
        Ok(answer.head)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLOSE_TIMEOUT, MAX_UNSENT_BYTES, MAX_WAITING_BYTES, MESSAGE_BYTES, NetworkEnd, Socket,
        SocketEnd, SocketEvent, SocketMessage, ToSend, pair,
    };
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    const NONE: Context<'static> = Context::from_waker(Waker::noop());

    fn text(text: &str) -> SocketMessage {
        SocketMessage::Text(text.to_owned())
    }

    fn event(socket: &Socket) -> Poll<SocketEvent> {
        socket.poll_event(&NONE)
    }

    fn send(end: &NetworkEnd) -> Poll<ToSend> {
        end.poll_send(&NONE)
    }

    #[test]
    fn messages_come_before_the_end() {
        let (socket, end) = pair();
        assert_eq!(event(&socket), Poll::Pending);
        end.push(text("a"));
        end.push(text(""));
        let close = Some((3000, "bye".to_owned()));
        end.end(SocketEnd::clean(close.clone()));
        assert_eq!(event(&socket), Poll::Ready(SocketEvent::Message(text("a"))));
        assert_eq!(event(&socket), Poll::Ready(SocketEvent::Message(text(""))));
        let over = SocketEvent::End(SocketEnd::clean(close));
        assert_eq!(event(&socket), Poll::Ready(over));
        assert_eq!(event(&socket), Poll::Pending);
        assert_eq!(socket.bytes(), 0);
    }

    #[test]
    fn the_network_waits_for_the_page() {
        let (socket, end) = pair();
        let piece = SocketMessage::Binary(vec![0; MAX_WAITING_BYTES / 2]);
        for _ in 0..2 {
            assert_eq!(end.poll_room(&NONE), Poll::Ready(()));
            end.push(piece.clone());
        }
        assert_eq!(end.poll_room(&NONE), Poll::Pending);
        assert_eq!(socket.bytes(), MAX_WAITING_BYTES + 2 * MESSAGE_BYTES);
        assert!(event(&socket).is_ready());
        assert_eq!(end.poll_room(&NONE), Poll::Ready(()));
        // Messages without data take room, too.
        for _ in 0..MAX_WAITING_BYTES / MESSAGE_BYTES {
            end.push(text(""));
        }
        assert_eq!(end.poll_room(&NONE), Poll::Pending);
        // A page that closes takes nothing any more, so all has room.
        socket.close(None);
        assert_eq!(end.poll_room(&NONE), Poll::Ready(()));
        end.push(piece);
        assert_eq!(socket.bytes(), 0);
        assert_eq!(event(&socket), Poll::Pending);
    }

    #[test]
    fn a_close_goes_after_messages_and_a_farewell_before_them() {
        let (socket, end) = pair();
        socket.send(text("one"));
        socket.close(Some((1000, String::new())));
        socket.send(text("late"));
        socket.close(None);
        end.ping(vec![1]);
        end.ping(vec![2]);
        assert_eq!(send(&end), Poll::Ready(ToSend::Pong(vec![2])));
        assert_eq!(send(&end), Poll::Ready(ToSend::Message(text("one"))));
        assert_eq!(socket.unsent(), 3);
        end.sent(3);
        assert_eq!(socket.unsent(), 0);
        let close = ToSend::Close(Some((1000, String::new())));
        assert_eq!(send(&end), Poll::Ready(close));
        assert_eq!(send(&end), Poll::Pending);

        let (socket, end) = pair();
        socket.send(text("one"));
        end.say_farewell(None);
        assert_eq!(send(&end), Poll::Ready(ToSend::Close(None)));
        assert_eq!(send(&end), Poll::Pending);
    }

    #[test]
    fn a_socket_with_too_much_to_send_fails() {
        let (socket, end) = pair();
        let half = SocketMessage::Binary(vec![0; MAX_UNSENT_BYTES / 2 - MESSAGE_BYTES]);
        socket.send(half.clone());
        socket.send(half);
        assert_eq!(event(&socket), Poll::Pending);
        socket.send(text("x"));
        let Poll::Ready(SocketEvent::End(over)) = event(&socket) else {
            panic!("it goes on")
        };
        assert!(!over.was_clean && over.code == 1006 && over.error.is_some());
        assert_eq!(
            socket.unsent(),
            MAX_UNSENT_BYTES - 2 * MESSAGE_BYTES + "x".len()
        );
        assert!(end.is_over());
        drop(end);
        assert_eq!(event(&socket), Poll::Pending);
    }

    #[test]
    fn pages_that_go_say_so() {
        let (socket, end) = pair();
        socket.send(text("one"));
        assert_eq!(end.poll_closing(&NONE), Poll::Pending);
        drop(socket);
        assert!(end.is_over() && end.poll_closing(&NONE).is_ready());
        let away = ToSend::Close(Some((1001, String::new())));
        assert_eq!(send(&end), Poll::Ready(away));
        end.push(text("lost"));
    }

    #[test]
    fn the_time_for_a_close_depends_on_what_is_sent_before() {
        let (socket, end) = pair();
        socket.send(SocketMessage::Binary(vec![0; 640 * 1024]));
        assert_eq!(end.poll_closing(&NONE), Poll::Pending);
        socket.close(None);
        let time = CLOSE_TIMEOUT + Duration::from_secs(10);
        assert_eq!(end.poll_closing(&NONE), Poll::Ready(time));
    }

    #[test]
    fn a_network_that_stops_ends_its_sockets() {
        let (socket, end) = pair();
        end.push(text("a"));
        drop(end);
        assert_eq!(event(&socket), Poll::Ready(SocketEvent::Message(text("a"))));
        assert!(matches!(event(&socket), Poll::Ready(SocketEvent::End(_))));
    }
}
