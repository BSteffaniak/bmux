//! Servers of HTTP. Each connection is a task on the network's thread, which speaks HTTP by itself:
//! the script hears of requests, not of bytes, and a client that is slow or wrong does not wake it.
//!
//! With TLS, the task also speaks that: a connection is told once its handshake is done.
//!
//! What the script answers comes as bytes, head and chunks included. A server's connections share
//! one queue to the script. Only so many requests wait in it; the clients of others wait.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker, ready};
use std::time::{Duration, Instant};

use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
use switchy_async::net_runtime::task::{JoinHandle, spawn};
use switchy_async::net_runtime::time::{Sleep, sleep};

use super::disk;
use super::exchange::{After, Event, Exchange, PIECE, Rules};
use super::feed::{Fed, Feed};
use super::sockets::{Held, Socket, Sockets, Weighed, pause, portion};
use super::streams::{self, Addresses, Stream};
use super::tasks::Signal;
use super::tls::{Facts, Session, Side};
use super::wire::{Handshake, Wire};

/// The events that wait for the script; requests beyond them wait with their connections.
const QUEUE: usize = 128;
/// How long and for how many bytes a connection is still read after its last answer. A client that
/// is still sending would otherwise lose the answer when the system resets the connection.
const LINGER: (Duration, usize) = (Duration::from_secs(1), 1024 * 1024);

thread_local! {
    /// What a read fills. All connections share it, so that quiet ones take no memory.
    static ROOM: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Takes what is locked. Nothing panics while it holds one of these.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the script hears of a connection.
#[derive(Debug)]
pub enum Said {
    /// The client asks for this name, and waits for [`Line::choose`].
    Hello(String),
    /// There is no connection, as the handshake failed. This is the last.
    Failed(io::Error),
    /// It is there: its own address, and the client's; and what TLS tells of the client.
    Open(Addresses, Option<Box<Facts>>),
    Came(Event),
    /// The system has all that was written.
    Sent,
    /// What the script feeds was read, so that there is room for more.
    Room,
    /// It speaks HTTP no more, as the script asked: the connection, unless it is the script's own,
    /// and what came after the request. This is the last.
    Freed(Option<Stream>, Option<Box<Session>>, Vec<u8>),
    /// It is closed, by an error or not. This is the last.
    Closed(Option<io::Error>),
    /// The server has a socket that others have, too, and was closed: no other connection comes.
    Shut,
}

/// What the script and the connections of a server share.
pub struct Desk {
    said: Mutex<Queue>,
    lines: Mutex<Lines>,
    signal: Signal,
}

/// The connections that are open, by number.
#[derive(Default)]
struct Lines {
    open: BTreeMap<u64, Arc<Line>>,
    next: u64,
    /// Who waits until there are fewer.
    waiting: Option<Waker>,
}

#[derive(Default)]
struct Queue {
    said: VecDeque<(u64, Said)>,
    /// Who waits for room, by the number of the connection.
    waiting: BTreeMap<u64, Waker>,
}

impl Desk {
    pub fn new(signal: Signal) -> Self {
        Self {
            said: Mutex::default(),
            lines: Mutex::default(),
            signal,
        }
    }

    /// The script's end of a connection that is open.
    pub fn line(&self, id: u64) -> Option<Arc<Line>> {
        lock(&self.lines).open.get(&id).cloned()
    }

    fn open(&self, feed: Option<Arc<Feed>>) -> (u64, Arc<Line>) {
        let line = Arc::new(Line {
            orders: Mutex::default(),
            feed,
        });
        let mut lines = lock(&self.lines);
        let id = lines.next;
        lines.next += 1;
        lines.open.insert(id, Arc::clone(&line));
        drop(lines);
        (id, line)
    }

    fn close(&self, id: u64) {
        let mut lines = lock(&self.lines);
        let closed = lines.open.remove(&id);
        let waiting = lines.waiting.take();
        drop((lines, closed));
        if let Some(waiting) = waiting {
            waiting.wake();
        }
    }

    /// Whether there are fewer than `most` connections. If not, it wakes `cx` when one closes.
    fn poll_fewer(&self, most: usize, cx: &Context<'_>) -> Poll<()> {
        let mut lines = lock(&self.lines);
        if lines.open.len() < most {
            return Poll::Ready(());
        }
        lines.waiting = Some(cx.waker().clone());
        Poll::Pending
    }

    /// What was said first, with the number of its connection.
    pub fn next(&self) -> Option<(u64, Said)> {
        let mut queue = lock(&self.said);
        let first = queue.said.pop_front()?;
        // (Not at each one that is heard, as only one more would find room.)
        let waiting = if queue.said.len() <= QUEUE / 2 {
            std::mem::take(&mut queue.waiting)
        } else {
            BTreeMap::new()
        };
        drop(queue);
        for waker in waiting.into_values() {
            waker.wake();
        }
        Some(first)
    }

    fn say(&self, id: u64, said: Said) {
        lock(&self.said).said.push_back((id, said));
        self.signal.send();
    }

    /// Whether there is room for another request of a connection, or another connection. If not, it
    /// wakes `cx` when there is.
    ///
    /// All else that is said comes at most once for each connection that is open, or that the
    /// script still hears of, or if the script asks for it: so the queue is bounded.
    fn poll_room(&self, id: u64, most: usize, cx: &Context<'_>) -> Poll<()> {
        let mut queue = lock(&self.said);
        if queue.said.len() < most {
            return Poll::Ready(());
        }
        queue.waiting.insert(id, cx.waker().clone());
        Poll::Pending
    }
}

/// What the script asks of a connection.
#[derive(Default)]
struct Orders {
    writes: VecDeque<Weighed>,
    /// The script wants to hear when all is sent.
    tells: bool,
    /// The next piece of the body.
    reads: bool,
    /// The answer is complete; whether the connection may stay.
    answered: Option<bool>,
    ending: Option<Ending>,
    /// The connection is to speak something else after what is written.
    frees: Option<Freeing>,
    /// How to speak TLS with this client, or that it is refused.
    side: Option<Choice>,
    /// The task, if it waits.
    waker: Option<Waker>,
}

/// What the script gets of a connection that is free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freeing {
    /// What came after the last request.
    Rest,
    /// All that came. Only for a connection of which it took no request.
    All,
}

/// How to speak TLS with a client.
enum Choice {
    Side(Arc<Side>),
    Refused,
}

/// How the script ends a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// If it is between two requests.
    Idle,
    /// When all is sent.
    Sent,
    /// At once.
    Now,
}

/// The script's end of a connection.
#[derive(Default)]
pub struct Line {
    orders: Mutex<Orders>,
    /// Where the bytes come from if the connection is a stream of the script's own. It then also
    /// writes by itself.
    feed: Option<Arc<Feed>>,
}

impl Line {
    pub fn feed(&self) -> Option<&Feed> {
        self.feed.as_deref()
    }

    fn order(&self, order: impl FnOnce(&mut Orders)) {
        let mut orders = lock(&self.orders);
        order(&mut orders);
        let waker = orders.waker.take();
        drop(orders);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Sends `bytes`, which count as held until the system has them, and `tells` when it does.
    pub fn write(&self, bytes: Vec<u8>, held: &Held, tells: bool) {
        self.order(|orders| {
            orders.writes.push_back(Weighed::new(bytes, held));
            orders.tells |= tells;
        });
    }

    /// Asks for one more piece of the body, or its end.
    pub fn read(&self) {
        self.order(|orders| orders.reads = true);
    }

    /// The answer to the last request is complete with what was written.
    pub fn answered(&self, stays: bool) {
        self.order(|orders| orders.answered = Some(stays));
    }

    /// Asks for the connection itself: after a request without a body, or as it came.
    pub fn free(&self, what: Freeing) {
        self.order(|orders| orders.frees = Some(what));
    }

    /// Goes on with a handshake as `side`, or ends it.
    pub fn choose(&self, side: Option<Arc<Side>>) {
        self.order(|orders| orders.side = Some(side.map_or(Choice::Refused, Choice::Side)));
    }

    /// What [`Self::choose`] was told. `Ready(None)` if there is to be no connection.
    pub fn poll_side(&self, cx: &Context<'_>) -> Poll<Option<Arc<Side>>> {
        let mut orders = lock(&self.orders);
        if orders.ending == Some(Ending::Now) {
            return Poll::Ready(None);
        }
        orders.waker = Some(cx.waker().clone());
        match orders.side.take() {
            None => Poll::Pending,
            Some(Choice::Refused) => Poll::Ready(None),
            Some(Choice::Side(side)) => Poll::Ready(Some(side)),
        }
    }

    pub fn end(&self, ending: Ending) {
        self.order(|orders| {
            let is_more = |now: Ending| (now as u8) < ending as u8;
            if orders.ending.is_none_or(is_more) {
                orders.ending = Some(ending);
            }
        });
    }
}

/// How far a connection is with closing.
enum Closing {
    No,
    /// Once all is sent.
    Sent,
    /// Not at all, but the script gets it once all is sent.
    Free(Freeing),
    /// The client still sends: for so many more bytes, and until then.
    Lingering(usize, Pin<Box<Sleep>>),
}

/// The task of a connection.
pub struct Connection<S> {
    id: u64,
    stream: S,
    line: Arc<Line>,
    desk: Arc<Desk>,
    exchange: Exchange,
    start: Instant,
    /// What is sent, and how much of its first piece is.
    writes: VecDeque<Weighed>,
    written: usize,
    /// The script wants to hear when all is sent.
    tells: bool,
    reads: bool,
    /// The script was told of the end, and has the last word.
    is_told: bool,
    /// See [`LINGER`]. `None` if it is over with its last answer.
    linger: Option<(Duration, usize)>,
    /// A request that waits for room.
    request: Option<Event>,
    /// All that came, until the script takes a request.
    first: Option<Vec<u8>>,
    closing: Closing,
    /// Wakes for the deadline it is set to.
    timer: Option<(Duration, Pin<Box<Sleep>>)>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    pub fn new(id: u64, stream: S, line: Arc<Line>, desk: Arc<Desk>, rules: Rules) -> Self {
        Self {
            id,
            stream,
            line,
            desk,
            exchange: Exchange::new(rules, Duration::ZERO),
            start: Instant::now(),
            writes: VecDeque::new(),
            written: 0,
            tells: false,
            reads: false,
            is_told: false,
            linger: Some(LINGER),
            request: None,
            first: Some(Vec::new()),
            closing: Closing::No,
            timer: None,
        }
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    /// Does what the script asked for. `Ready` if it is to end at once.
    fn obey(&mut self, cx: &Context<'_>) -> Poll<()> {
        let mut orders = lock(&self.line.orders);
        orders.waker = Some(cx.waker().clone());
        let writes = std::mem::take(&mut orders.writes);
        self.reads |= std::mem::take(&mut orders.reads);
        let answered = orders.answered.take();
        self.tells |= std::mem::take(&mut orders.tells);
        let ending = orders.ending.take();
        let frees = orders.frees.take();
        drop(orders);
        self.writes.extend(writes);
        if self.reads || answered.is_some() {
            self.first = None;
        }
        if let (Some(what), Closing::No) = (frees, &self.closing) {
            self.closing = Closing::Free(what);
        }
        if let Some(stays) = answered {
            // What is left of a body goes without the script.
            self.reads = false;
            if self.exchange.answered(stays, self.now()) == After::Close {
                self.close();
            }
        }
        match ending {
            // The client had its last answer before: nothing is lost with the connection.
            Some(Ending::Idle)
                if self.exchange.is_idle() && self.writes.is_empty() && answered.is_none() =>
            {
                return Poll::Ready(());
            }
            Some(Ending::Idle) if self.exchange.is_idle() => {
                self.exchange.leave();
                self.close();
            }
            None | Some(Ending::Idle) => {}
            Some(Ending::Sent) => {
                self.exchange.leave();
                self.close();
            }
            Some(Ending::Now) => {
                self.closing = Closing::Sent;
                return Poll::Ready(());
            }
        }
        Poll::Pending
    }

    fn close(&mut self) {
        if matches!(self.closing, Closing::No) {
            self.closing = Closing::Sent;
        }
    }

    /// Sends what there is. `Ready` when all is sent.
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while let Some(first) = self.writes.front() {
            let rest = first.bytes().get(self.written..).unwrap_or_default();
            if rest.is_empty() {
                self.writes.pop_front();
                self.written = 0;
                continue;
            }
            match ready!(Pin::new(&mut self.stream).poll_write(cx, portion(rest)))? {
                0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                written => self.written += written,
            }
        }
        // (TLS keeps what the system did not take.)
        ready!(Pin::new(&mut self.stream).poll_flush(cx))?;
        if std::mem::take(&mut self.tells) {
            self.desk.say(self.id, Said::Sent);
        }
        Poll::Ready(Ok(()))
    }

    /// Reads at most `most` bytes for `take`, which are none at the end.
    fn poll_receive(
        &mut self,
        cx: &mut Context<'_>,
        most: usize,
        take: impl FnOnce(&mut Self, &[u8]),
    ) -> Poll<io::Result<()>> {
        ROOM.with_borrow_mut(|room| {
            room.resize(PIECE, 0);
            let most = most.min(PIECE);
            let mut room = ReadBuf::new(room.get_mut(..most).unwrap_or_default());
            ready!(Pin::new(&mut self.stream).poll_read(cx, &mut room))?;
            take(self, room.filled());
            Poll::Ready(Ok(()))
        })
    }

    /// Tells the script what came. Whether anything did.
    fn hear(&mut self, cx: &Context<'_>) -> bool {
        let mut heard = false;
        loop {
            if self.request.is_some() {
                if self.desk.poll_room(self.id, QUEUE, cx).is_pending() {
                    return heard;
                }
                if let Some(request) = self.request.take() {
                    self.desk.say(self.id, Said::Came(request));
                }
            }
            let Some(event) = self.exchange.next(self.reads) else {
                return heard;
            };
            heard = true;
            if matches!(event, Event::Request(_)) {
                self.request = Some(event);
                continue;
            }
            self.is_told |= matches!(event, Event::Trouble(_) | Event::Left);
            // (One piece for each time the script asks.)
            self.reads = false;
            self.desk.say(self.id, Said::Came(event));
        }
    }

    /// Ends what took too long. `Pending` until then; whoever sends something puts it off.
    fn poll_time(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let Some(deadline) = self.exchange.deadline() else {
            self.timer = None;
            return Poll::Pending;
        };
        let now = self.now();
        let (_, timer) = match &mut self.timer {
            Some(timer) if timer.0 == deadline => timer,
            timer => timer.insert((deadline, Box::pin(sleep(deadline.saturating_sub(now))))),
        };
        ready!(timer.as_mut().poll(cx));
        self.timer = None;
        // (A timer may be early by less than the clock shows.)
        if let Some(event) = self.exchange.late(deadline.max(now)) {
            self.is_told = true;
            self.desk.say(self.id, Said::Came(event));
        }
        Poll::Ready(())
    }

    /// `Ready` when the connection is over.
    fn poll_all(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.obey(cx).is_ready() {
            return Poll::Ready(Ok(()));
        }
        loop {
            if let Closing::Lingering(left, timer) = &mut self.closing {
                let left = *left;
                if left == 0 || timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Ok(()));
                }
                let mut got = 0;
                // (An error after the answer is none of the script's.)
                let received = self.poll_receive(cx, left, |_, bytes| got = bytes.len());
                if ready!(received).is_err() || got == 0 {
                    return Poll::Ready(Ok(()));
                }
                if let Closing::Lingering(left, _) = &mut self.closing {
                    *left -= got;
                }
                continue;
            }
            let is_sent = self.poll_send(cx)?.is_ready();
            if matches!(self.closing, Closing::Free(_)) {
                return if is_sent {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                };
            }
            if matches!(self.closing, Closing::Sent) {
                if !is_sent {
                    return Poll::Pending;
                }
                ready!(Pin::new(&mut self.stream).poll_shutdown(cx))?;
                let (time, bytes) = match self.linger {
                    Some(linger) if !self.exchange.has_ended() => linger,
                    _ => return Poll::Ready(Ok(())),
                };
                self.closing = Closing::Lingering(bytes, Box::pin(sleep(time)));
                continue;
            }
            let mut goes_on = self.hear(cx);
            if self.exchange.is_over() && self.request.is_none() && !self.is_told {
                self.close();
                continue;
            }
            let room = self.exchange.room();
            if room > 0 {
                let now = self.now();
                let received = self.poll_receive(cx, room, |this, bytes| {
                    if bytes.is_empty() {
                        this.exchange.end();
                    } else {
                        if let Some(first) = &mut this.first {
                            first.extend_from_slice(bytes);
                        }
                        this.exchange.take(bytes, now);
                    }
                });
                match received {
                    Poll::Ready(Ok(())) => goes_on = true,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => {}
                }
            }
            if !goes_on && self.poll_time(cx).is_pending() {
                return Poll::Pending;
            }
        }
    }
}

/// Speaks HTTP until the connection is closed, or free for something else.
async fn connection(mut connection: Connection<Wire>) {
    if !connection.stream.has_sides() {
        connection.linger = None;
    }
    let result = std::future::poll_fn(|cx| connection.poll_all(cx)).await;
    let Connection {
        id,
        stream,
        desk,
        writes,
        closing,
        first,
        mut exchange,
        ..
    } = connection;
    if let (Ok(()), Closing::Free(what)) = (&result, closing) {
        desk.close(id);
        let (stream, session, unread) = stream.apart();
        let mut rest = match what {
            Freeing::Rest => exchange.leave(),
            Freeing::All => first.unwrap_or_default(),
        };
        rest.extend(unread);
        desk.say(id, Said::Freed(stream, session, rest));
        return;
    }
    // What was not sent is no longer held, and the client hears of the end before the script.
    drop((stream, writes));
    desk.close(id);
    desk.say(id, Said::Closed(result.err()));
}

/// How the server of `https` speaks TLS.
#[derive(Clone)]
pub struct Secure {
    pub side: Arc<Side>,
    /// The script chooses the certificates by the name that a client asks for.
    pub asks: bool,
    /// How long a handshake may take.
    pub time: Duration,
}

/// What a server listens with, and the rules of new connections.
struct Door {
    /// `None` when it is closed.
    listener: Option<streams::Door>,
    rules: Rules,
    secure: Option<Secure>,
    /// If the socket is shared, what the clients have that are greeted: who has taken a
    /// connection has to serve it.
    last: Option<Arc<Last>>,
}

/// Says that no other connection comes, when all are gone that had this.
struct Last(Arc<Desk>);

impl Drop for Last {
    fn drop(&mut self) {
        self.0.say(0, Said::Shut);
    }
}

/// A connection that nobody has heard of.
struct Visitor {
    id: u64,
    line: Arc<Line>,
    addresses: Addresses,
    rules: Rules,
    last: Option<Arc<Last>>,
}

/// Greets a client in TLS; then it is a connection like others.
async fn greet(
    visitor: Visitor,
    stream: Stream,
    secure: Secure,
    desk: Arc<Desk>,
    door: Arc<Mutex<Door>>,
) {
    let Visitor {
        id,
        line,
        addresses,
        rules,
        last,
    } = visitor;
    let mut handshake = Handshake::new(stream, secure.asks);
    let mut asked = false;
    let mut late = Box::pin(sleep(secure.time));
    let done = std::future::poll_fn(|cx| {
        let chosen = line.poll_side(cx);
        if let Poll::Ready(side) = chosen {
            match side {
                None => return Poll::Ready(Ok(None)),
                Some(side) => handshake.choose(&side),
            }
        }
        if late.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        loop {
            match ready!(handshake.poll(cx, &secure.side))? {
                None if handshake.is_done() => return Poll::Ready(Ok(Some(()))),
                None => return Poll::Pending,
                // (Who asks for no name gets what is usual.)
                Some(name) if name.is_empty() => handshake.choose(&secure.side),
                Some(name) => {
                    if !std::mem::replace(&mut asked, true) {
                        desk.say(id, Said::Hello(name));
                    }
                    return Poll::Pending;
                }
            }
        }
    })
    .await;
    let is_open = last.is_some() || lock(&door).listener.is_some();
    let wire = match done {
        // Nobody hears of those that come after the server closed.
        Ok(Some(())) if is_open => handshake.wire(),
        Ok(_) => None,
        Err(error) => {
            drop(handshake);
            desk.close(id);
            if is_open {
                desk.say(id, Said::Failed(error));
            }
            return;
        }
    };
    let Some((wire, facts)) = wire else {
        desk.close(id);
        return;
    };
    // (A connection is told of only while there is room.)
    std::future::poll_fn(|cx| desk.poll_room(id, QUEUE, cx)).await;
    desk.say(id, Said::Open(addresses, Some(Box::new(facts))));
    drop(last);
    let one = Connection::new(id, wire, line, desk, rules);
    connection(one).await;
}

/// A server of HTTP. It ends with its connections when this goes.
pub struct Server {
    address: Option<SocketAddr>,
    door: Arc<Mutex<Door>>,
    desk: Arc<Desk>,
    sockets: Sockets,
    /// Accepts connections.
    task: Option<JoinHandle<()>>,
}

impl Server {
    /// Listens at `listener`; `signal` tells of what is said. It speaks TLS if
    /// `secure` says how.
    pub fn new(
        sockets: &Sockets,
        listener: streams::Door,
        rules: Rules,
        secure: Option<Secure>,
        signal: Signal,
    ) -> io::Result<Self> {
        let address = listener.address()?;
        let desk = Arc::new(Desk::new(signal));
        let last = listener
            .is_shared()
            .then(|| Arc::new(Last(Arc::clone(&desk))));
        let door = Arc::new(Mutex::new(Door {
            listener: Some(listener),
            rules,
            secure,
            last,
        }));
        let accepting = accept(Arc::clone(&door), Arc::clone(&desk), disk::most_open() / 2);
        let task = sockets.worker().spawn(accepting);
        Ok(Self {
            address,
            door,
            desk,
            sockets: sockets.clone(),
            task: Some(task),
        })
    }

    /// One that takes no connections, but streams of the script with [`Self::take`].
    pub fn without_door(sockets: &Sockets, rules: Rules, signal: Signal) -> Self {
        Self {
            address: None,
            door: Arc::new(Mutex::new(Door {
                listener: None,
                rules,
                secure: None,
                last: None,
            })),
            desk: Arc::new(Desk::new(signal)),
            sockets: sockets.clone(),
            task: None,
        }
    }

    /// Serves a stream of the script's own: the number of its connection, whose [`Line::feed`]
    /// gets what comes.
    pub fn take(&self) -> u64 {
        let feed = Arc::new(Feed::default());
        let (id, line) = self.desk.open(Some(Arc::clone(&feed)));
        let rules = lock(&self.door).rules;
        let desk = Arc::clone(&self.desk);
        let tell = Box::new(move || desk.say(id, Said::Room));
        let stream = Wire::Fed(Fed { feed, tell });
        let one = Connection::new(id, stream, line, Arc::clone(&self.desk), rules);
        drop(self.sockets.worker().spawn(connection(one)));
        id
    }

    /// `None` if it has a path, or no door.
    pub const fn address(&self) -> Option<SocketAddr> {
        self.address
    }

    pub const fn held(&self) -> &Held {
        self.sockets.held_bytes()
    }

    /// A connection that is free, for `net`.
    pub fn socket(&self, stream: Stream) -> Socket {
        self.sockets.socket_of(Some(stream))
    }

    pub fn next(&self) -> Option<(u64, Said)> {
        self.desk.next()
    }

    pub fn line(&self, id: u64) -> Option<Arc<Line>> {
        self.desk.line(id)
    }

    /// Sets the rules of connections that come from now on.
    pub fn set_rules(&self, rules: Rules) {
        lock(&self.door).rules = rules;
    }

    /// Sets how it speaks TLS with those that come from now on. A server without stays so.
    pub fn set_secure(&self, secure: Secure) {
        let mut door = lock(&self.door);
        if door.secure.is_some() {
            door.secure = Some(secure);
        }
    }

    /// The socket for another program, which takes connections as well from then on.
    pub fn share(&self) -> io::Result<socket2::Socket> {
        let mut door = lock(&self.door);
        let socket = streams::Door::share(&mut door.listener)?;
        door.last
            .get_or_insert_with(|| Arc::new(Last(Arc::clone(&self.desk))));
        drop(door);
        Ok(socket)
    }

    /// Takes no more connections. The address is free again. If the socket is shared,
    /// [`Said::Shut`] follows.
    pub fn close(&self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        let mut door = lock(&self.door);
        let (listener, last) = (door.listener.take(), door.last.take());
        let (rules, secure) = (door.rules, door.secure.clone());
        drop(door);
        // (Who has taken a connection has to serve it.)
        self.sockets.worker().within(|| {
            if let Some(stream) = listener.and_then(streams::Door::finish) {
                welcome(stream, rules, secure, last, &self.desk, &self.door);
            }
        });
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.close();
        let open = std::mem::take(&mut lock(&self.desk.lines).open);
        for line in open.into_values() {
            line.end(Ending::Now);
        }
    }
}

/// Starts a task for a connection that came.
fn welcome(
    stream: Stream,
    rules: Rules,
    secure: Option<Secure>,
    last: Option<Arc<Last>>,
    desk: &Arc<Desk>,
    door: &Arc<Mutex<Door>>,
) {
    let Ok(addresses) = stream.addresses() else {
        // It went away before anybody saw it.
        return;
    };
    // (Without it, answers are slower, not wrong.)
    if let Some(stream) = stream.tcp() {
        let _ = stream.set_nodelay(true);
    }
    let (id, line) = desk.open(None);
    if let Some(secure) = secure {
        let visitor = Visitor {
            id,
            line,
            addresses,
            rules,
            last,
        };
        let (desk, door) = (Arc::clone(desk), Arc::clone(door));
        drop(spawn(greet(visitor, stream, secure, desk, door)));
        return;
    }
    desk.say(id, Said::Open(addresses, None));
    drop(last);
    let stream = Wire::Plain(stream);
    let one = Connection::new(id, stream, line, Arc::clone(desk), rules);
    drop(spawn(connection(one)));
}

/// Who waits for room to accept connections, among their numbers.
const ACCEPTS: u64 = u64::MAX;

/// Starts a task for each connection, for `most` at once.
async fn accept(door: Arc<Mutex<Door>>, desk: Arc<Desk>, most: usize) {
    loop {
        let accepted = std::future::poll_fn(|cx| {
            ready!(desk.poll_fewer(most, cx));
            let is_shared = lock(&door).last.is_some();
            // (What others could take does not wait here.)
            ready!(desk.poll_room(ACCEPTS, if is_shared { 1 } else { QUEUE }, cx));
            let mut door = lock(&door);
            let Some(listener) = &mut door.listener else {
                return Poll::Ready(None);
            };
            let accepted = ready!(listener.poll_accept(cx));
            let (rules, secure, last) = (door.rules, door.secure.clone(), door.last.clone());
            drop(door);
            Poll::Ready(Some(accepted.map(|stream| (stream, rules, secure, last))))
        });
        let error = match accepted.await {
            None => return,
            Some(Err(error)) => error,
            Some(Ok((stream, rules, secure, last))) => {
                welcome(stream, rules, secure, last, &desk, &door);
                continue;
            }
        };
        if error.kind() != io::ErrorKind::ConnectionAborted && !pause().await {
            return;
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types)] // The clients of tests.
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::machine::wire::Wire;
    use switchy_async::net;
    use switchy_http_wire::Limits;

    use super::super::exchange::{Event, PIECE, Rules, Trouble};
    use super::super::sockets::{Held, Listening, Sockets};
    use super::super::streams::{self, Stream};
    use super::super::tasks::Pool;
    use super::super::worker::Worker;
    use super::{
        Connection, Desk, Door, Ending, Freeing, Line, QUEUE, Said, Server, accept, connection,
    };

    /// Longer than any of it takes.
    const LONG: Duration = Duration::from_secs(30);

    struct Site {
        worker: Rc<Worker>,
        listener: TcpListener,
        desk: Arc<Desk>,
        held: Held,
        rules: Rules,
    }

    impl Site {
        fn new() -> Self {
            let long = Duration::from_secs(60);
            Self {
                worker: Rc::new(Worker::new().unwrap()),
                listener: TcpListener::bind("127.0.0.1:0").unwrap(),
                desk: Arc::new(Desk::new(Pool::default().signal(1))),
                held: Held::default(),
                rules: Rules {
                    limits: Limits::DEFAULT,
                    head_time: long,
                    request_time: long,
                    idle_time: long,
                    is_host_optional: false,
                },
            }
        }

        /// A client, and its connection.
        fn connect(&self, id: u64) -> (TcpStream, Arc<Line>) {
            let client = TcpStream::connect(self.listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(LONG)).unwrap();
            let (stream, _) = self.listener.accept().unwrap();
            stream.set_nonblocking(true).unwrap();
            let line = Arc::new(Line::default());
            let desk = Arc::clone(&self.desk);
            self.worker.within(|| {
                let stream = Wire::Plain(Stream::Tcp(net::TcpStream::from_std(stream).unwrap()));
                let one = Connection::new(id, stream, Arc::clone(&line), desk, self.rules);
                self.worker.spawn(connection(one));
            });
            (client, line)
        }

        fn hear(&self) -> (u64, Said) {
            let start = Instant::now();
            loop {
                if let Some(said) = self.desk.next() {
                    return said;
                }
                assert!(start.elapsed() < LONG, "nothing is said");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn target(&self) -> String {
            match self.hear() {
                (_, Said::Came(Event::Request(head))) => head.request.target,
                said => panic!("{said:?}"),
            }
        }
    }

    fn rest(mut client: &TcpStream) -> String {
        let mut text = String::new();
        client.read_to_string(&mut text).unwrap();
        text
    }

    const GET: &[u8] = b"GET /1 HTTP/1.1\r\nHost: a\r\n\r\nGET /2 HTTP/1.1\r\nHost: a\r\n\r\n";

    #[test]
    fn requests_are_answered_one_after_the_other() {
        let site = Site::new();
        let (mut client, line) = site.connect(7);
        client.write_all(GET).unwrap();
        assert_eq!(site.target(), "/1");
        thread::sleep(Duration::from_millis(20));
        assert!(site.desk.next().is_none());
        line.write(b"one".to_vec(), &site.held, true);
        line.answered(true);
        assert!(matches!(site.hear(), (7, Said::Sent)));
        assert_eq!(site.target(), "/2");
        // It is not idle.
        line.end(Ending::Idle);
        line.write(b"two".to_vec(), &site.held, true);
        line.answered(true);
        assert!(matches!(site.hear(), (7, Said::Sent)));
        line.end(Ending::Idle);
        assert_eq!(rest(&client), "onetwo");
        drop(client);
        while !matches!(site.hear(), (7, Said::Closed(None))) {}
        assert_eq!(site.held.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn a_body_comes_as_it_is_asked_for() {
        let site = Site::new();
        let (client, line) = site.connect(1);
        let length = 40 * PIECE;
        let sender = thread::spawn(move || {
            let mut client = &client;
            write!(
                client,
                "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: {length}\r\n\r\n"
            )
            .unwrap();
            client.write_all(&vec![b'x'; length]).unwrap();
            rest(client)
        });
        assert_eq!(site.target(), "/");
        let mut got = 0;
        loop {
            thread::sleep(Duration::from_millis(1));
            assert!(site.desk.next().is_none(), "it was not asked for");
            line.read();
            match site.hear() {
                (_, Said::Came(Event::Body(piece))) => {
                    assert!(piece.len() <= PIECE);
                    got += piece.len();
                }
                (_, Said::Came(Event::End(_))) => break,
                said => panic!("{said:?}"),
            }
        }
        assert_eq!(got, length);
        line.write(b"ok".to_vec(), &site.held, true);
        line.answered(false);
        assert_eq!(sender.join().unwrap(), "ok");
    }

    #[test]
    fn an_answer_reaches_a_client_that_still_sends() {
        let site = Site::new();
        let (mut client, line) = site.connect(1);
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 300000\r\n\r\n")
            .unwrap();
        assert_eq!(site.target(), "/");
        line.write(b"too much".to_vec(), &site.held, true);
        line.answered(false);
        client.write_all(&vec![0; 300_000]).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(rest(&client), "too much");
    }

    #[test]
    fn who_is_wrong_or_leaves_is_told_apart() {
        let site = Site::new();
        let (mut client, line) = site.connect(1);
        client.write_all(b"nonsense\r\n\r\n").unwrap();
        let (_, Said::Came(Event::Trouble(trouble))) = site.hear() else {
            panic!("no trouble");
        };
        assert_eq!(trouble.status(), 400);
        // The script has the last word.
        line.write(b"no".to_vec(), &site.held, true);
        line.end(Ending::Sent);
        assert_eq!(rest(&client), "no");
        drop(client);
        while !matches!(site.hear(), (1, Said::Closed(_))) {}

        let (mut client, line) = site.connect(2);
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
            .unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(site.target(), "/");
        assert!(matches!(site.hear(), (2, Said::Came(Event::Left))));
        line.write(b"still".to_vec(), &site.held, true);
        line.end(Ending::Sent);
        assert_eq!(rest(&client), "still");
        while !matches!(site.hear(), (2, Said::Closed(None))) {}

        // One that said nothing.
        let (client, _line) = site.connect(3);
        drop(client);
        assert!(matches!(site.hear(), (3, Said::Closed(None))));

        // One that the script does not want.
        let (client, line) = site.connect(4);
        line.end(Ending::Now);
        assert_eq!(rest(&client), "");
        assert!(matches!(site.hear(), (4, Said::Closed(None))));
    }

    #[test]
    fn times_end_connections() {
        let mut site = Site::new();
        site.rules.head_time = Duration::from_millis(50);
        site.rules.idle_time = Duration::from_millis(50);
        let (mut client, line) = site.connect(1);
        client.write_all(b"GET / HT").unwrap();
        let late = Trouble::Late;
        assert!(matches!(site.hear(), (1, Said::Came(Event::Trouble(trouble))) if trouble == late));
        line.end(Ending::Now);
        assert!(matches!(site.hear(), (1, Said::Closed(None))));

        let (mut client, line) = site.connect(2);
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
            .unwrap();
        assert_eq!(site.target(), "/");
        // No time runs while the script works.
        thread::sleep(Duration::from_millis(150));
        line.answered(true);
        assert_eq!(rest(&client), "");
        drop(client);
        assert!(matches!(site.hear(), (2, Said::Closed(None))));
    }

    #[test]
    fn only_so_many_requests_wait_for_the_script() {
        let site = Site::new();
        let clients: Vec<_> = (0..QUEUE as u64 + 40).map(|id| site.connect(id)).collect();
        for (client, _) in &clients {
            let mut client = client;
            client.write_all(&GET[..28]).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        assert!(super::lock(&site.desk.said).said.len() <= QUEUE);
        for _ in &clients {
            assert_eq!(site.target(), "/1");
        }
    }

    #[test]
    fn a_connection_is_free_when_all_is_sent() {
        const SIZE: usize = 8 << 20;
        let site = Site::new();
        let (client, line) = site.connect(4);
        (&client).write_all(GET).unwrap();
        assert_eq!(site.target(), "/1");
        line.write(vec![b'x'; SIZE], &site.held, false);
        line.answered(true);
        assert_eq!(site.target(), "/2");
        line.free(Freeing::Rest);
        (&client).write_all(b"rest").unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(site.desk.next().is_none());
        (&client).read_exact(&mut vec![0; SIZE]).unwrap();
        let (4, Said::Freed(stream, None, rest)) = site.hear() else {
            panic!("it is not free");
        };
        // (Or it is still in the connection.)
        assert!(rest.is_empty() || rest == b"rest");
        drop(stream);
    }

    #[test]
    fn only_so_many_connections_are_open() {
        let site = Site::new();
        let listener = site.listener.try_clone().unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = site.worker.within(|| streams::Door::tcp(listener.into()));
        let listener = listener.unwrap();
        let door = Arc::new(Mutex::new(Door {
            listener: Some(listener),
            rules: site.rules,
            secure: None,
            last: None,
        }));
        site.worker.spawn(accept(door, Arc::clone(&site.desk), 2));
        let address = site.listener.local_addr().unwrap();
        let connect = || TcpStream::connect(address).unwrap();
        let clients = [connect(), connect()];
        assert!(matches!(site.hear(), (0, Said::Open(..))));
        assert!(matches!(site.hear(), (1, Said::Open(..))));
        let third = connect();
        thread::sleep(Duration::from_millis(100));
        assert!(site.desk.next().is_none());
        drop(clients);
        assert!(matches!(site.hear(), (0 | 1, Said::Closed(None))));
        let mut others = [site.hear(), site.hear()];
        others.sort_by_key(|(id, _)| *id);
        assert!(matches!(
            others,
            [(0 | 1, Said::Closed(None)), (2, Said::Open(..))]
        ));
        drop(third);
        assert!(matches!(site.hear(), (2, Said::Closed(None))));
    }

    /// The script hears of all that come and go while it does something else, but not at once.
    #[test]
    fn only_so_many_connections_wait_for_the_script() {
        const ALL: usize = 600;
        let site = Site::new();
        let sockets = Sockets::new(Rc::clone(&site.worker));
        let options = Listening {
            // (Who finds the queue of the system full tries again only after a second.)
            backlog: 1024,
            ipv6_only: false,
        };
        let local = Some(Ipv4Addr::LOCALHOST.into());
        let signal = Pool::default().signal(1);
        let door = sockets.door(local, 0, options).unwrap();
        let server = Server::new(&sockets, door, site.rules, None, signal).unwrap();
        let address = server.address().unwrap();
        let clients = thread::spawn(move || {
            for _ in 0..ALL {
                drop(TcpStream::connect(address).unwrap());
            }
        });
        let waiting = || super::lock(&server.desk.said).said.len();
        // Until it is full, and then for a while.
        let start = Instant::now();
        while waiting() < QUEUE {
            assert!(start.elapsed() < LONG, "nobody comes");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(300));
        assert!(waiting() <= 2 * QUEUE, "{} wait", waiting());
        let (mut open, mut closed) = (0, 0);
        while closed < ALL {
            assert!(start.elapsed() < LONG, "{open} came, {closed} went");
            match server.next() {
                Some((_, Said::Open(..))) => open += 1,
                Some((_, Said::Closed(_))) => closed += 1,
                Some(said) => panic!("{said:?}"),
                None => thread::sleep(Duration::from_millis(1)),
            }
            assert!(waiting() <= 2 * QUEUE);
        }
        assert_eq!(open, ALL);
        clients.join().unwrap();
    }
}
