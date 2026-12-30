//! The connections of `WebSocket`.

use std::sync::{Arc, Mutex, PoisonError};

use switchy_async::net_runtime::task::JoinHandle;
use switchy_http::native::{Transport, WsConnectError};
pub use switchy_http::ws::Message;
use switchy_http::ws::{CloseFrame, Error, Reader, Writer};
use switchy_http_wire::{Headers, Url};

use super::network::{Network, Trouble, trouble};
use super::tasks::Reply;

/// What a connection is opened with.
#[derive(Debug, Default)]
pub struct Opening {
    pub url: String,
    pub protocols: Vec<String>,
    pub headers: Vec<(String, String)>,
    /// The most bytes of a message that comes.
    pub limit: usize,
}

/// A connection. It ends when this goes.
#[derive(Default)]
pub struct Line {
    shared: Arc<Ends>,
    tasks: Mutex<[Option<JoinHandle<()>>; 2]>,
}

/// The two ends, while nobody uses them.
#[derive(Default)]
struct Ends {
    reader: Mutex<Option<Reader<Transport>>>,
    writer: Mutex<Option<Writer<Transport>>>,
}

fn put<T>(place: &Mutex<Option<T>>, value: Option<T>) -> Option<T> {
    let mut place = place.lock().unwrap_or_else(PoisonError::into_inner);
    std::mem::replace(&mut place, value)
}

impl Line {
    /// Keeps what works for `at`: 0 reads, 1 writes.
    fn work(&self, at: usize, task: JoinHandle<()>) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(place) = tasks.get_mut(at) {
            *place = Some(task);
        }
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let tasks = self.tasks.get_mut().unwrap_or_else(PoisonError::into_inner);
        for task in tasks.iter_mut().filter_map(Option::take) {
            task.abort();
        }
    }
}

/// What came.
pub enum Heard {
    Message(Message),
    /// The server broke the rules: the code for its close, and what is wrong.
    Violation(u16, String),
    /// The connection ended without a close.
    End,
}

/// Why the server's answer is none for a `WebSocket`.
fn refused(error: &WsConnectError) -> Trouble {
    match error {
        WsConnectError::Http(error) => trouble(error, "connecting"),
        error => Trouble::new("other", error.to_string()),
    }
}

impl Network {
    /// Connects, and tells `reply` which protocol the server chose.
    pub fn connect_line(
        &self,
        line: &Line,
        opening: Opening,
        reply: Reply<Result<String, Trouble>>,
    ) {
        let url = match Url::parse(&opening.url) {
            Ok(url) => url,
            Err(error) => {
                return reply.send(Ok(Err(Trouble::new("other", error.to_string()))));
            }
        };
        let mut headers = Headers::new();
        for (name, value) in &opening.headers {
            if let Err(error) = headers.append(name, value) {
                return reply.send(Ok(Err(Trouble::new("other", error.to_string()))));
            }
        }
        let mut builder = self
            .client()
            .websocket_builder(&url)
            .headers(headers)
            .timeout(self.times().head)
            .limits(opening.limit, opening.limit);
        for protocol in opening.protocols {
            builder = builder.protocol(protocol);
        }
        let shared = Arc::clone(&line.shared);
        line.work(
            0,
            self.worker().spawn(async move {
                let opened = match builder.open().await {
                    Ok(opened) => opened,
                    Err(error) => return reply.send(Ok(Err(refused(&error)))),
                };
                let protocol = opened.socket.protocol().unwrap_or_default().to_string();
                let (reader, writer) = opened.socket.split();
                put(&shared.reader, Some(reader));
                put(&shared.writer, Some(writer));
                drop(shared);
                reply.send(Ok(Ok(protocol)));
            }),
        );
    }

    /// Tells `reply` the next message. Nothing is read before somebody asks.
    pub fn hear_line(&self, line: &Line, reply: Reply<Result<Heard, Trouble>>) {
        let Some(mut reader) = put(&line.shared.reader, None) else {
            return reply.send(Ok(Ok(Heard::End)));
        };
        let shared = Arc::clone(&line.shared);
        line.work(
            0,
            self.worker().spawn(async move {
                let heard = match reader.next().await {
                    None => Ok(Heard::End),
                    Some(Ok(message)) => Ok(Heard::Message(message)),
                    Some(Err(Error::Protocol(error))) => {
                        Ok(Heard::Violation(error.close_code(), error.to_string()))
                    }
                    Some(Err(error)) => Err(broken(&error)),
                };
                put(&shared.reader, Some(reader));
                drop(shared);
                reply.send(Ok(heard));
            }),
        );
    }

    /// Sends `message`. The one before must have been sent.
    pub fn tell_line(&self, line: &Line, message: Message, reply: Reply<Result<(), Trouble>>) {
        let Some(mut writer) = put(&line.shared.writer, None) else {
            return reply.send(Ok(Err(Trouble::new("closed", ""))));
        };
        let shared = Arc::clone(&line.shared);
        line.work(
            1,
            self.worker().spawn(async move {
                let sent = writer.send(&message).await;
                put(&shared.writer, Some(writer));
                drop(shared);
                reply.send(Ok(sent.map_err(|error| broken(&error))));
            }),
        );
    }
}

fn broken(error: &Error) -> Trouble {
    match error {
        Error::Io(error) => super::network::of_system("read", error),
        error => Trouble::new("closed", error.to_string()),
    }
}

/// The message with this number of its kind of frame, if there is such.
pub fn message(kind: u32, bytes: Vec<u8>) -> Option<Message> {
    Some(match kind {
        1 => Message::Text(String::from_utf8(bytes).ok()?),
        2 => Message::Binary(bytes),
        8 => Message::Close(match bytes.split_first_chunk::<2>() {
            None => None,
            Some((code, reason)) => Some(CloseFrame {
                code: u16::from_be_bytes(*code),
                reason: String::from_utf8(reason.to_vec()).ok()?,
            }),
        }),
        10 => Message::Pong(bytes),
        _ => return None,
    })
}
