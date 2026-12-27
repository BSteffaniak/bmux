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
    /// The body has no more pieces. The request is over.
    End,
    /// The network failed. The request is over.
    Failed(String),
}

/// The open requests of one document (see [`crate::WebHost::requests`]), by numbers that are
/// not used again.
pub trait PageRequests {
    /// Opens `request`, whose head will be its first answer. `None`: this one cannot go on
    /// beside the page, and [`crate::WebHost::fetch_request`] has to do it.
    fn open(&self, request: &FetchRequest) -> Option<u32>;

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
