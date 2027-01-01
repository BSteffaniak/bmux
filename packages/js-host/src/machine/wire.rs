//! What the connections of a server go over: a stream, or TLS over it.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use rustls::server::{Accepted, AcceptedAlert, Acceptor, ServerConnection};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::feed::Fed;
use super::streams::Stream;
use super::tls::{Facts, Session, Side, no_hello};

/// The most of one read in a handshake.
const PIECE: usize = 4096;

pub enum Wire {
    Plain(Stream),
    Secure(Box<Tls>),
    /// A stream of the script's own.
    Fed(Fed),
}

/// TLS after its handshake.
pub struct Tls {
    stream: Stream,
    connection: ServerConnection,
    side: Arc<Side>,
    is_shut: bool,
}

impl Wire {
    /// See [`Stream::has_sides`].
    pub const fn has_sides(&self) -> bool {
        match self {
            Self::Plain(stream) => stream.has_sides(),
            Self::Secure(tls) => tls.stream.has_sides(),
            Self::Fed(_) => false,
        }
    }

    /// What it is made of, unless that is the script's, and what nobody read of it. All that was
    /// written has to be sent.
    pub fn apart(self) -> (Option<Stream>, Option<Box<Session>>, Vec<u8>) {
        match self {
            Self::Plain(stream) => (Some(stream), None, Vec::new()),
            Self::Fed(fed) => (None, None, fed.rest()),
            Self::Secure(tls) => {
                let mut connection = tls.connection;
                connection.set_buffer_limit(None);
                let session = Session::there(connection, tls.side);
                (Some(tls.stream), Some(Box::new(session)), Vec::new())
            }
        }
    }
}

fn invalid(error: rustls::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// Sends what `connection` has to send.
fn poll_sealed(
    stream: &mut Stream,
    connection: &mut ServerConnection,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while connection.wants_write() {
        ready!(waiting(connection.write_tls(&mut Way { stream, cx })))?;
    }
    Poll::Ready(Ok(()))
}

/// Takes what came. How many bytes that were: none at the end.
fn poll_came(
    stream: &mut Stream,
    connection: &mut ServerConnection,
    cx: &mut Context<'_>,
) -> Poll<io::Result<usize>> {
    let read = ready!(waiting(connection.read_tls(&mut Way { stream, cx })))?;
    if let Err(error) = connection.process_new_packets() {
        // The client is told, if there is room for it.
        let _ = poll_sealed(stream, connection, cx);
        return Poll::Ready(Err(invalid(error)));
    }
    Poll::Ready(Ok(read))
}

fn waiting<T>(result: io::Result<T>) -> Poll<io::Result<T>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
        result => Poll::Ready(result),
    }
}

/// The stream, as rustls reads and writes it.
struct Way<'a, 'b> {
    stream: &'a mut Stream,
    cx: &'a mut Context<'b>,
}

fn now<T>(poll: Poll<io::Result<T>>) -> io::Result<T> {
    match poll {
        Poll::Ready(result) => result,
        Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
    }
}

impl io::Read for Way<'_, '_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let mut room = ReadBuf::new(bytes);
        now(Pin::new(&mut *self.stream).poll_read(self.cx, &mut room))?;
        Ok(room.filled().len())
    }
}

impl io::Write for Way<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        now(Pin::new(&mut *self.stream).poll_write(self.cx, bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsyncRead for Wire {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        room: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let tls = match self.get_mut() {
            Self::Plain(stream) => return Pin::new(stream).poll_read(cx, room),
            Self::Fed(fed) => return Pin::new(fed).poll_read(cx, room),
            Self::Secure(tls) => tls,
        };
        loop {
            match io::Read::read(&mut tls.connection.reader(), room.initialize_unfilled()) {
                Ok(read) => {
                    room.advance(read);
                    return Poll::Ready(Ok(()));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                // It left without a word. That cuts no request off unnoticed: each has a length.
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    return Poll::Ready(Ok(()));
                }
                Err(error) => return Poll::Ready(Err(error)),
            }
            // (What the client wants to know goes out also when nothing is written.)
            if let Poll::Ready(Err(error)) = poll_sealed(&mut tls.stream, &mut tls.connection, cx) {
                return Poll::Ready(Err(error));
            }
            ready!(poll_came(&mut tls.stream, &mut tls.connection, cx))?;
        }
    }
}

impl AsyncWrite for Wire {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, bytes),
            Self::Fed(fed) => Pin::new(fed).poll_write(cx, bytes),
            Self::Secure(tls) => {
                // (So nothing is held twice but for one piece.)
                ready!(poll_sealed(&mut tls.stream, &mut tls.connection, cx))?;
                let written = io::Write::write(&mut tls.connection.writer(), bytes)?;
                if let Poll::Ready(Err(error)) =
                    poll_sealed(&mut tls.stream, &mut tls.connection, cx)
                {
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok(written))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Fed(fed) => Pin::new(fed).poll_flush(cx),
            Self::Secure(tls) => {
                ready!(poll_sealed(&mut tls.stream, &mut tls.connection, cx))?;
                Pin::new(&mut tls.stream).poll_flush(cx)
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Fed(fed) => Pin::new(fed).poll_shutdown(cx),
            Self::Secure(tls) => {
                if !std::mem::replace(&mut tls.is_shut, true) {
                    tls.connection.send_close_notify();
                }
                ready!(poll_sealed(&mut tls.stream, &mut tls.connection, cx))?;
                Pin::new(&mut tls.stream).poll_shutdown(cx)
            }
        }
    }
}

enum Stage {
    /// It is not known yet which name the client asks for.
    Hello(Box<Acceptor>),
    Named(Box<Accepted>),
    On(Box<ServerConnection>, Arc<Side>),
    /// The client is still to hear why there is no connection.
    Refused(Box<(rustls::Error, AcceptedAlert)>),
    Over,
}

/// A handshake with a client.
pub struct Handshake {
    stream: Stream,
    stage: Stage,
    /// Somebody chooses the side by name.
    asks: bool,
}

impl Handshake {
    pub fn new(stream: Stream, asks: bool) -> Self {
        Self {
            stream,
            stage: Stage::Hello(Box::default()),
            asks,
        }
    }

    pub fn is_done(&self) -> bool {
        matches!(&self.stage, Stage::On(connection, _)
            if !connection.is_handshaking() && !connection.wants_write())
    }

    /// Goes on. `Some` if [`Self::choose`] has to be called first, for this name, which is empty if
    /// the client asked for none; `None` when it is done.
    pub fn poll(
        &mut self,
        cx: &mut Context<'_>,
        usual: &Arc<Side>,
    ) -> Poll<io::Result<Option<String>>> {
        loop {
            match &mut self.stage {
                Stage::Hello(acceptor) => {
                    let stream = &mut self.stream;
                    // (So little at once that no piece is lost.)
                    let mut bytes = [0; PIECE];
                    let read =
                        ready!(waiting(io::Read::read(&mut Way { stream, cx }, &mut bytes)))?;
                    if read == 0 {
                        return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                    }
                    let mut came = bytes.get(..read).unwrap_or_default();
                    while !came.is_empty() {
                        if acceptor.read_tls(&mut came)? == 0 {
                            break;
                        }
                    }
                    match acceptor.accept() {
                        Ok(None) => {}
                        Ok(Some(accepted)) => {
                            self.stage = Stage::Named(Box::new(accepted));
                            if !self.asks {
                                self.choose(usual);
                            }
                        }
                        Err((error, alert)) => {
                            let error = no_hello(error, bytes.get(..read).unwrap_or_default());
                            self.stage = Stage::Refused(Box::new((error, alert)));
                        }
                    }
                }
                Stage::Named(accepted) => {
                    let name = accepted
                        .client_hello()
                        .server_name()
                        .unwrap_or_default()
                        .to_string();
                    return Poll::Ready(Ok(Some(name)));
                }
                Stage::On(connection, _) => {
                    ready!(poll_sealed(&mut self.stream, connection, cx))?;
                    if !connection.is_handshaking() {
                        return Poll::Ready(Ok(None));
                    }
                    if ready!(poll_came(&mut self.stream, connection, cx))? == 0 {
                        return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                    }
                }
                Stage::Refused(refusal) => {
                    let (error, alert) = &mut **refusal;
                    let stream = &mut self.stream;
                    // (It is a few bytes, the first to be sent: there is room, or nobody hears.)
                    let _ = alert.write(&mut Way { stream, cx });
                    let error = invalid(error.clone());
                    self.stage = Stage::Over;
                    return Poll::Ready(Err(error));
                }
                Stage::Over => {
                    return Poll::Ready(Err(invalid(rustls::Error::General(
                        "the handshake cannot go on".to_string(),
                    ))));
                }
            }
        }
    }

    /// Speaks as `side`, or as it does for the name, with a client that waits for it.
    pub fn choose(&mut self, side: &Arc<Side>) {
        self.stage = match std::mem::replace(&mut self.stage, Stage::Over) {
            Stage::Named(accepted) => match side.accept(*accepted) {
                Ok((connection, side)) => Stage::On(Box::new(connection), side),
                Err(refusal) => Stage::Refused(Box::new(refusal)),
            },
            stage => stage,
        };
    }

    /// The connection, if it is done.
    pub fn wire(self) -> Option<(Wire, Facts)> {
        let is_done = self.is_done();
        let Stage::On(connection, side) = self.stage else {
            return None;
        };
        let facts = side.facts(&connection);
        let tls = Tls {
            stream: self.stream,
            connection: *connection,
            side,
            is_shut: false,
        };
        is_done.then(|| (Wire::Secure(Box::new(tls)), facts))
    }
}
