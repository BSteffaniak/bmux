//! The `WebSocket`s of a document's scripts, which go on beside the page as its requests do.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};

use bmux_web_api::{FetchAnswer, SocketEnd, SocketMessage};
use bmux_web_fetch::socket::{self, SocketEvent};
use bmux_web_fetch::{NetworkError, Socket};

use super::requests::RequestWaker;

/// How many sockets a document may have.
pub const MAX_SOCKETS: usize = 64;

/// What a socket costs besides its messages.
const SOCKET_BYTES: usize = 2048;

/// The connection and the subprotocol of a socket.
pub type Opening = Pin<Box<dyn Future<Output = Result<(Socket, String), NetworkError>> + Send>>;

enum State {
    Opening(Opening),
    Open(Socket),
    Over,
}

/// One of them.
pub struct PageSocket {
    waker: Arc<RequestWaker>,
    state: State,
}

impl PageSocket {
    pub const fn new(waker: Arc<RequestWaker>, opening: Opening) -> Self {
        Self {
            waker,
            state: State::Opening(opening),
        }
    }

    /// The bytes it holds.
    pub fn bytes(&self) -> usize {
        SOCKET_BYTES
            + match &self.state {
                State::Open(socket) => socket.bytes(),
                State::Opening(_) | State::Over => 0,
            }
    }

    /// What came next, if something did. It is asked again after an answer.
    pub fn poll(&mut self) -> Option<FetchAnswer> {
        self.waker.is_queued.store(false, Ordering::Release);
        let waker = Waker::from(Arc::clone(&self.waker));
        let mut cx = Context::from_waker(&waker);
        let answer = match &mut self.state {
            State::Opening(opening) => match opening.as_mut().poll(&mut cx) {
                Poll::Ready(Ok((socket, protocol))) => {
                    self.state = State::Open(socket);
                    FetchAnswer::SocketOpen(protocol)
                }
                Poll::Ready(Err(error)) => {
                    self.state = State::Over;
                    FetchAnswer::Failed(error.message)
                }
                Poll::Pending => return None,
            },
            State::Open(socket) => match socket.poll_event(&cx) {
                Poll::Ready(SocketEvent::Message(message)) => FetchAnswer::Message(match message {
                    socket::SocketMessage::Text(text) => SocketMessage::Text(text),
                    socket::SocketMessage::Binary(data) => SocketMessage::Binary(data),
                }),
                Poll::Ready(SocketEvent::End(end)) => {
                    let unsent = socket.unsent();
                    self.state = State::Over;
                    FetchAnswer::SocketEnd(SocketEnd {
                        was_clean: end.was_clean,
                        code: end.code,
                        reason: end.reason,
                        error: end.error,
                        unsent,
                    })
                }
                Poll::Pending => return None,
            },
            State::Over => return None,
        };
        // There may be more.
        self.waker.queue();
        Some(answer)
    }

    pub fn send(&self, message: SocketMessage) {
        if let State::Open(socket) = &self.state {
            socket.send(match message {
                SocketMessage::Text(text) => socket::SocketMessage::Text(text),
                SocketMessage::Binary(data) => socket::SocketMessage::Binary(data),
            });
        }
    }

    pub fn close(&self, reason: Option<(u16, String)>) {
        if let State::Open(socket) = &self.state {
            socket.close(reason);
        }
    }

    pub fn unsent(&self) -> usize {
        match &self.state {
            State::Open(socket) => socket.unsent(),
            State::Opening(_) | State::Over => 0,
        }
    }
}
