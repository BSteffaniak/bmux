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

    /// Opens an event stream, which is read with [`BodyRead::Events`]. Its head comes only if it
    /// is one.
    ///
    /// # Errors
    ///
    /// * This host cannot do it, or the document has too many. The message is for the console.
    fn open_events(&self, request: &EventsRequest) -> Result<u32, String> {
        Err(format!("no way to get the events of {}", request.url))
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
}
