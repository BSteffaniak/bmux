//! The requests of a page's scripts that go on beside the page.
//!
//! A host whose network can do it opens a request at once and moves it on when it is polled, on
//! the document's thread. What came waits there until [`crate::WebPlatform::tick`] hands it to
//! the page, each answer as a task of its own.

use crate::{FetchRequest, FetchResponse};

/// How a script reads a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyRead {
    /// The next piece.
    Piece,
    /// The next piece, which the script keeps: all of them together have the bound of a whole
    /// body.
    Kept,
    /// Everything at once, when all of it is there.
    Whole,
    /// The next events of a stream that [`PageRequests::open_events`] opened.
    Events,
}

/// The request of an `EventSource`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsRequest {
    /// The URL, resolved against the document.
    pub url: String,
    /// Whether another origin gets cookies.
    pub with_credentials: bool,
    /// The last event ID, empty if there is none.
    pub last_event_id: String,
}

/// An event of an event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEvent {
    /// Its type.
    pub event_type: String,
    /// Its data.
    pub data: String,
    /// The last event ID when it was dispatched.
    pub last_event_id: String,
}

/// What came of an event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEvents {
    /// The events, which can be none.
    pub events: Vec<ServerEvent>,
    /// The last event ID after them.
    pub last_event_id: String,
    /// The pause before another connection in milliseconds, if the stream gave a new one.
    pub retry: Option<u64>,
}

/// A `WebSocket` that a script opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketRequest {
    /// The URL (`ws` or `wss`).
    pub url: String,
    /// The subprotocols it offers.
    pub protocols: Vec<String>,
}

/// A message of a `WebSocket`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketMessage {
    /// Text.
    Text(String),
    /// Bytes.
    Binary(Vec<u8>),
}

/// How a `WebSocket` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketEnd {
    /// Both sides closed it.
    pub was_clean: bool,
    /// The close code.
    pub code: u16,
    /// The reason that the server gave.
    pub reason: String,
    /// What went wrong, for the console.
    pub error: Option<String>,
    /// How many bytes of messages were never sent.
    pub unsent: usize,
}

/// What came for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchAnswer {
    /// The head of the response, whose `body` is empty: whether there is one to read.
    Head(Box<FetchResponse>, bool),
    /// The next piece of the body, which is not empty.
    Piece(Vec<u8>),
    /// The rest of the body. The request is over.
    Whole(Vec<u8>),
    /// The next events.
    Events(ServerEvents),
    /// A `WebSocket` is open, with this subprotocol.
    SocketOpen(String),
    /// A message for a `WebSocket`.
    Message(SocketMessage),
    /// A `WebSocket` is over.
    SocketEnd(SocketEnd),
    /// The body has no more pieces. The request is over.
    End,
    /// The network failed. The request is over.
    Failed(String),
    /// An event stream is over, and asking again would not help.
    Refused(String),
}

/// The open requests of one document (see [`crate::WebHost::requests`]), by numbers that are
/// not used again.
pub trait PageRequests {
    /// Opens `request`, whose head will be its first answer. `None`: this one cannot go on
    /// beside the page, and [`crate::WebHost::fetch_request`] has to do it.
    fn open(&self, request: &FetchRequest) -> Option<u32>;

    /// Sends `request`, whose response nobody reads (a beacon), beside the page and without it:
    /// it goes on when the document is closed. Whether this host does that; if not,
    /// [`crate::WebHost::fetch_request`] has to do it.
    fn send(&self, request: &FetchRequest) -> bool {
        let _ = request;
        false
    }

    /// Opens an event stream, which is read with [`BodyRead::Events`]. Its head comes only if it
    /// is one.
    ///
    /// # Errors
    ///
    /// * This host cannot do it, or the document has too many. The message is for the console.
    fn open_events(&self, request: &EventsRequest) -> Result<u32, String> {
        Err(format!("no way to get the events of {}", request.url))
    }

    /// Opens a `WebSocket`: [`FetchAnswer::SocketOpen`] or [`FetchAnswer::Failed`], then what
    /// comes without being asked for, up to [`FetchAnswer::SocketEnd`].
    ///
    /// # Errors
    ///
    /// * This host cannot do it, or the document has too many. The message is for the console.
    fn open_socket(&self, request: &SocketRequest) -> Result<u32, String> {
        Err(format!("no way to connect to {}", request.url))
    }

    /// Sends `message` over socket `id`.
    fn send_message(&self, _id: u32, _message: SocketMessage) {}

    /// Closes socket `id` with a code and a reason or without them, once all is sent.
    fn close_socket(&self, _id: u32, _reason: Option<(u16, String)>) {}

    /// How many bytes of messages socket `id` did not send yet.
    fn unsent(&self, _id: u32) -> usize {
        0
    }

    /// Asks for the body of request `id`, once its head came: one answer for one call.
    fn read(&self, id: u32, how: BodyRead);

    /// Closes request `id`: nothing more comes for it.
    fn close(&self, id: u32);

    /// Closes all of them: the document is gone or its scripts stopped.
    fn close_all(&self);

    /// Moves the requests on, without waiting, until there is an answer. Whether there is.
    fn poll(&self) -> bool;

    /// The answer that [`Self::poll`] found.
    fn take(&self) -> Option<(u32, FetchAnswer)>;

    /// Whether something came since the last poll.
    fn is_due(&self) -> bool;

    /// Whether the page waits for a head or for a whole body. Bodies that are read in pieces,
    /// or not at all, do not count: they may have no end.
    fn is_loading(&self) -> bool;

    /// Whether the page waits for anything of its requests, the next piece of a body included.
    fn is_receiving(&self) -> bool;

    /// Whether the page has something open that may have no end: a socket, a source of events, or
    /// a body that it reads in pieces.
    fn is_connected(&self) -> bool;
}
