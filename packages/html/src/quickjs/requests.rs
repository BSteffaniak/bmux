//! The requests of a document's scripts that go on beside the page: they are futures, which the
//! document's thread polls when their wakers ask for it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use bmux_web_api::{
    BodyRead, FetchAnswer, FetchResponse, ServerEvent, ServerEvents, SocketMessage,
};
use bmux_web_fetch::event_stream::EventStream;
use bmux_web_fetch::page::{EventsRefused, ScriptResponse};
use bmux_web_fetch::{Body, NetworkError};

use super::sockets::{self, MAX_SOCKETS, PageSocket};
use crate::assets::MAX_OPEN_BODIES;

/// How much of a body waits here for a script at most, besides the piece that filled it. Bodies
/// up to it come to their end, and their connection is free, also when nobody reads them.
const HELD_BYTES: usize = 64 * 1024;

/// How much of a body that a script wants as a whole is taken before other things have a turn.
const TURN_BYTES: usize = 1024 * 1024;

/// What a request costs besides its strings and body.
const REQUEST_BYTES: usize = 2048;

/// How many events a script gets at once at most.
const EVENTS_AT_ONCE: usize = 64;

/// How many bytes such events have before no other is added. Each has the last ID, which can be
/// long.
const EVENT_BYTES_AT_ONCE: usize = 1024 * 1024;

/// How many event streams a document may have. They have no end, and `fetch` needs bodies, too.
const MAX_EVENT_STREAMS: usize = MAX_OPEN_BODIES / 2;

/// The call of a host that has to tick its document.
pub type WakeHost = Arc<dyn Fn() + Send + Sync>;

/// The head of a response, and its body.
pub type Opening =
    Pin<Box<dyn Future<Output = Result<ScriptResponse<Option<Body>>, EventsRefused>> + Send>>;

type Chunk = Result<Option<Vec<u8>>, NetworkError>;

/// The requests that have something to do, in the order in which it came.
struct Ready {
    ids: Mutex<VecDeque<u32>>,
    wake: Option<WakeHost>,
}

impl Ready {
    fn ids(&self) -> std::sync::MutexGuard<'_, VecDeque<u32>> {
        self.ids.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Queues one request or socket when something came for it.
pub struct RequestWaker {
    id: u32,
    pub is_queued: AtomicBool,
    ready: Arc<Ready>,
}

impl RequestWaker {
    /// Has the request polled. Whether it was not going to be anyway.
    pub fn queue(&self) -> bool {
        let is_new = !self.is_queued.swap(true, Ordering::AcqRel);
        if is_new {
            self.ready.ids().push_back(self.id);
        }
        is_new
    }
}

impl Wake for RequestWaker {
    fn wake(self: Arc<Self>) {
        if self.queue()
            && let Some(wake) = &self.ready.wake
        {
            wake();
        }
    }
}

enum State {
    Head(Opening),
    /// The next chunk, with the body after it.
    Body(Pin<Box<dyn Future<Output = (Body, Chunk)> + Send>>),
    Over(Result<(), String>),
}

fn next_chunk(mut body: Body) -> State {
    State::Body(Box::pin(async move {
        let chunk = match &mut body {
            Body::Bytes(bytes) => {
                let bytes = std::mem::take(bytes);
                Ok((!bytes.is_empty()).then_some(bytes))
            }
            Body::Stream(stream) => stream.next_chunk().await,
        };
        (body, chunk)
    }))
}

struct Request {
    waker: Arc<RequestWaker>,
    state: State,
    /// What came of the body and was not given yet.
    held: VecDeque<Vec<u8>>,
    held_bytes: usize,
    /// How much of it the script keeps.
    kept_bytes: u64,
    /// What the script waits for.
    read: Option<BodyRead>,
    /// What it takes until its head is there.
    sent_bytes: usize,
    /// Reads the body of an event stream.
    events: Option<EventStream>,
}

impl Request {
    fn bytes(&self) -> usize {
        let events = self.events.as_ref().map_or(0, EventStream::held_bytes);
        self.held_bytes + self.sent_bytes + events
    }

    /// Goes on as far as it can without waiting. `limit` bounds a whole body.
    fn poll(&mut self, limit: u64) -> Option<FetchAnswer> {
        let waker = Waker::from(Arc::clone(&self.waker));
        let mut cx = Context::from_waker(&waker);
        if let State::Head(opening) = &mut self.state {
            let Poll::Ready(opened) = opening.as_mut().poll(&mut cx) else {
                return None;
            };
            self.sent_bytes = 0;
            let mut response = match opened {
                Ok(response) => response,
                Err(EventsRefused { message, is_final }) => {
                    self.state = State::Over(Ok(()));
                    return Some(if is_final {
                        FetchAnswer::Refused(message)
                    } else {
                        FetchAnswer::Failed(message)
                    });
                }
            };
            let body = response.body.take();
            let has_body = body.is_some();
            self.state = body.map_or(State::Over(Ok(())), next_chunk);
            // The body may be there, too.
            self.waker.queue();
            return Some(FetchAnswer::Head(Box::new(head(response)), has_body));
        }
        let mut taken = 0;
        while self.wants_more()
            && let State::Body(next) = &mut self.state
        {
            if taken >= TURN_BYTES {
                self.waker.queue();
                break;
            }
            let Poll::Ready((body, chunk)) = next.as_mut().poll(&mut cx) else {
                break;
            };
            self.state = match chunk {
                Ok(Some(chunk)) => {
                    taken += chunk.len();
                    self.held_bytes += chunk.len();
                    if !chunk.is_empty() {
                        self.held.push_back(chunk);
                    }
                    if self.read == Some(BodyRead::Whole) && self.held_bytes as u64 > limit {
                        self.held.clear();
                        self.held_bytes = 0;
                        State::Over(Err(too_long(limit)))
                    } else {
                        next_chunk(body)
                    }
                }
                Ok(None) => State::Over(Ok(())),
                Err(error) => State::Over(Err(error.message)),
            };
        }
        self.answer(limit)
    }

    fn wants_more(&self) -> bool {
        match self.read {
            Some(BodyRead::Whole) => true,
            Some(BodyRead::Piece | BodyRead::Kept | BodyRead::Events) if self.held.is_empty() => {
                true
            }
            _ => self.held_bytes < HELD_BYTES,
        }
    }

    /// What the script asked for, if it is there.
    fn answer(&mut self, limit: u64) -> Option<FetchAnswer> {
        if self.read == Some(BodyRead::Events) {
            let answer = self.events_answer();
            if answer.is_some() {
                self.read = None;
            }
            return answer;
        }
        let answer = match (self.read?, &self.state) {
            (how @ (BodyRead::Piece | BodyRead::Kept), _) if !self.held.is_empty() => {
                let piece = self.held.pop_front().unwrap_or_default();
                self.held_bytes -= piece.len();
                if how == BodyRead::Kept {
                    self.kept_bytes += piece.len() as u64;
                    if self.kept_bytes > limit {
                        return Some(FetchAnswer::Failed(too_long(limit)));
                    }
                }
                // There is room for another.
                self.waker.queue();
                FetchAnswer::Piece(piece)
            }
            (BodyRead::Piece | BodyRead::Kept, State::Over(Ok(()))) => FetchAnswer::End,
            (BodyRead::Whole, State::Over(Ok(()))) => {
                let mut whole = self.held.pop_front().unwrap_or_default();
                whole.reserve_exact(self.held_bytes - whole.len());
                // (Each goes as soon as it is copied.)
                for piece in self.held.drain(..) {
                    whole.extend_from_slice(&piece);
                }
                self.held_bytes = 0;
                FetchAnswer::Whole(whole)
            }
            (_, State::Over(Err(message))) => FetchAnswer::Failed(message.clone()),
            _ => return None,
        };
        self.read = None;
        Some(answer)
    }

    /// The next events, or that there are no more.
    fn events_answer(&mut self) -> Option<FetchAnswer> {
        let stream = self.events.as_mut()?;
        let before = stream.last_event_id().to_string();
        let mut events = Vec::new();
        let mut size = 0;
        let mut result = Ok(());
        while events.len() < EVENTS_AT_ONCE && size < EVENT_BYTES_AT_ONCE {
            match stream.next_event() {
                Ok(Some(event)) => {
                    size += event.event_type.len() + event.data.len() + event.last_event_id.len();
                    events.push(ServerEvent {
                        event_type: event.event_type,
                        data: event.data,
                        last_event_id: event.last_event_id,
                    });
                }
                Ok(None) => {
                    let Some(piece) = self.held.pop_front() else {
                        break;
                    };
                    self.held_bytes -= piece.len();
                    stream.push(&piece);
                    // There is room for another.
                    self.waker.queue();
                }
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        let retry = stream.take_retry();
        if !events.is_empty() || retry.is_some() || stream.last_event_id() != before {
            return Some(FetchAnswer::Events(ServerEvents {
                events,
                last_event_id: stream.last_event_id().to_string(),
                retry,
            }));
        }
        if let Err(error) = result {
            return Some(FetchAnswer::Refused(error.to_string()));
        }
        match &self.state {
            State::Over(Ok(())) => Some(FetchAnswer::End),
            State::Over(Err(message)) => Some(FetchAnswer::Failed(message.clone())),
            _ => None,
        }
    }

    /// (Event streams are not something that a page loads.)
    const fn is_loading(&self) -> bool {
        self.events.is_none() && matches!(self.state, State::Head(_))
            || matches!(self.read, Some(BodyRead::Whole | BodyRead::Kept))
    }

    /// Whether it may have no end.
    const fn is_connected(&self) -> bool {
        self.is_receiving() && !self.is_loading()
    }

    const fn is_receiving(&self) -> bool {
        matches!(self.state, State::Head(_)) || self.read.is_some()
    }
}

fn too_long(limit: u64) -> String {
    format!("the response has more than {limit} bytes")
}

fn head(response: ScriptResponse<Option<Body>>) -> FetchResponse {
    FetchResponse {
        response_type: response.response_type.to_string(),
        url: response.url,
        redirected: response.redirected,
        status: response.status,
        status_text: response.status_text,
        headers: response.headers,
        body: Vec::new(),
    }
}

/// Whether nothing comes after `answer`.
const fn is_last(answer: &FetchAnswer) -> bool {
    matches!(
        answer,
        FetchAnswer::Whole(_)
            | FetchAnswer::End
            | FetchAnswer::Failed(_)
            | FetchAnswer::Refused(_)
            | FetchAnswer::SocketEnd(_)
            | FetchAnswer::Head(_, false)
    )
}

/// The open requests of one document.
pub struct Requests {
    ready: Arc<Ready>,
    open: RefCell<BTreeMap<u32, Request>>,
    /// The sockets, and what of `bytes` is theirs.
    sockets: RefCell<BTreeMap<u32, (PageSocket, usize)>>,
    answer: RefCell<Option<(u32, FetchAnswer)>>,
    last_id: Cell<u32>,
    limit: u64,
    /// What they all hold.
    bytes: Cell<usize>,
    /// A request may have to wait for others that only garbage has (shared with the page's
    /// frames).
    is_crowded: Rc<Cell<bool>>,
    /// How many bodies nobody read when garbage was last collected for that.
    idle: Cell<usize>,
}

impl Requests {
    /// No requests. Whole bodies have at most `limit` bytes; `wake` is called, on any thread,
    /// when something came.
    pub fn new(limit: u64, wake: Option<WakeHost>, is_crowded: Rc<Cell<bool>>) -> Self {
        Self {
            ready: Arc::new(Ready {
                ids: Mutex::default(),
                wake,
            }),
            open: RefCell::default(),
            sockets: RefCell::default(),
            answer: RefCell::default(),
            last_id: Cell::new(0),
            limit,
            bytes: Cell::new(0),
            is_crowded,
            idle: Cell::new(0),
        }
    }

    /// The bytes they hold.
    pub const fn bytes(&self) -> usize {
        self.bytes.get()
    }

    pub const fn crowded(&self) -> &Rc<Cell<bool>> {
        &self.is_crowded
    }

    /// Adds a request that sends `sent` bytes.
    pub fn open(&self, opening: Opening, sent: usize) -> u32 {
        self.add(opening, sent, None)
    }

    /// Whether there may be another event stream.
    ///
    /// # Errors
    ///
    /// * There are too many.
    pub fn admit_events(&self) -> Result<(), String> {
        let open = self.open.borrow();
        let count = open.values().filter(|one| one.events.is_some()).count();
        if count < MAX_EVENT_STREAMS {
            return Ok(());
        }
        Err(format!(
            "the document has {MAX_EVENT_STREAMS} event streams already"
        ))
    }

    /// Adds an event stream that goes on from `last_event_id`.
    pub fn open_events(&self, opening: Opening, sent: usize, last_event_id: &str) -> u32 {
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        self.add(opening, sent, Some(EventStream::new(limit, last_event_id)))
    }

    /// The waker of a new request or socket, with its number.
    fn new_waker(&self) -> Arc<RequestWaker> {
        let id = self.last_id.get().wrapping_add(1);
        self.last_id.set(id);
        Arc::new(RequestWaker {
            id,
            is_queued: AtomicBool::new(false),
            ready: Arc::clone(&self.ready),
        })
    }

    /// Whether there may be another socket.
    ///
    /// # Errors
    ///
    /// * There are too many.
    pub fn admit_socket(&self) -> Result<(), String> {
        if self.sockets.borrow().len() < MAX_SOCKETS {
            return Ok(());
        }
        Err(format!("the document has {MAX_SOCKETS} sockets already"))
    }

    /// Adds a socket.
    pub fn open_socket(&self, opening: sockets::Opening) -> u32 {
        let waker = self.new_waker();
        let id = waker.id;
        waker.queue();
        let socket = PageSocket::new(waker, opening);
        self.sockets.borrow_mut().insert(id, (socket, 0));
        self.on_socket(id, |_| ());
        id
    }

    /// Does something with socket `id`, if there is one, and counts what it holds then.
    fn on_socket<T>(&self, id: u32, work: impl FnOnce(&mut PageSocket) -> T) -> Option<T> {
        let mut sockets = self.sockets.borrow_mut();
        let (socket, counted) = sockets.get_mut(&id)?;
        let result = work(socket);
        let before = std::mem::replace(counted, socket.bytes());
        self.bytes.set(self.bytes.get() - before + *counted);
        drop(sockets);
        Some(result)
    }

    pub fn send_message(&self, id: u32, message: SocketMessage) {
        self.on_socket(id, |socket| socket.send(message));
    }

    pub fn close_socket(&self, id: u32, reason: Option<(u16, String)>) {
        self.on_socket(id, |socket| socket.close(reason));
    }

    pub fn unsent(&self, id: u32) -> usize {
        let sockets = self.sockets.borrow();
        sockets.get(&id).map_or(0, |(socket, _)| socket.unsent())
    }

    fn add(&self, opening: Opening, sent: usize, events: Option<EventStream>) -> u32 {
        let waker = self.new_waker();
        let id = waker.id;
        let request = Request {
            waker,
            state: State::Head(opening),
            held: VecDeque::new(),
            held_bytes: 0,
            kept_bytes: 0,
            read: None,
            sent_bytes: sent + REQUEST_BYTES,
            events,
        };
        self.bytes.set(self.bytes.get() + request.bytes());
        request.waker.queue();
        self.open.borrow_mut().insert(id, request);
        self.idle.set(self.idle.get().min(MAX_OPEN_BODIES / 2));
        self.look_for_garbage();
        id
    }

    /// Asks for a collection if requests have to wait for bodies that nobody reads, and there are
    /// clearly more of those than last time.
    fn look_for_garbage(&self) {
        let open = self.open.borrow();
        if open.len() <= MAX_OPEN_BODIES {
            return;
        }
        let count = |is: fn(&Request) -> bool| open.values().filter(|one| is(one)).count();
        let idle = count(|one| matches!(one.state, State::Body(_)) && one.read.is_none());
        if idle < self.idle.get() + MAX_OPEN_BODIES / 4 {
            self.idle.set(self.idle.get().min(idle));
        } else if count(|one| !matches!(one.state, State::Over(_))) > MAX_OPEN_BODIES {
            self.idle.set(idle);
            self.is_crowded.set(true);
        }
    }

    pub fn read(&self, id: u32, how: BodyRead) {
        if let Some(request) = self.open.borrow_mut().get_mut(&id) {
            request.read = Some(how);
            request.waker.queue();
        }
    }

    pub fn close(&self, id: u32) {
        let closed = self.open.borrow_mut().remove(&id);
        if let Some(request) = closed {
            self.bytes.set(self.bytes.get() - request.bytes());
        }
        let closed = self.sockets.borrow_mut().remove(&id);
        if let Some((_, counted)) = closed {
            self.bytes.set(self.bytes.get() - counted);
        }
    }

    pub fn close_all(&self) {
        let closed = std::mem::take(&mut *self.open.borrow_mut());
        drop(closed);
        let closed = std::mem::take(&mut *self.sockets.borrow_mut());
        drop(closed);
        self.answer.take();
        self.bytes.set(0);
        self.ready.ids().clear();
    }

    pub fn poll(&self) -> bool {
        if self.answer.borrow().is_some() {
            return true;
        }
        // What comes back into the queue has its turn next time.
        let count = self.ready.ids().len();
        for _ in 0..count {
            let Some(id) = self.ready.ids().pop_front() else {
                break;
            };
            let mut open = self.open.borrow_mut();
            let Some(request) = open.get_mut(&id) else {
                drop(open);
                // (Counted before a message goes to the page, too: many may have come.)
                self.on_socket(id, |_| ());
                if let Some(answer) = self.on_socket(id, PageSocket::poll).flatten() {
                    if is_last(&answer) {
                        self.close(id);
                    }
                    *self.answer.borrow_mut() = Some((id, answer));
                    return true;
                }
                continue;
            };
            request.waker.is_queued.store(false, Ordering::Release);
            let before = request.bytes();
            let answer = request.poll(self.limit);
            let after = request.bytes();
            drop(open);
            self.bytes.set(self.bytes.get() - before + after);
            if let Some(answer) = answer {
                if is_last(&answer) {
                    self.close(id);
                } else if matches!(answer, FetchAnswer::Head(..)) {
                    self.look_for_garbage();
                }
                *self.answer.borrow_mut() = Some((id, answer));
                return true;
            }
        }
        false
    }

    pub fn take(&self) -> Option<(u32, FetchAnswer)> {
        self.answer.take()
    }

    pub fn is_due(&self) -> bool {
        self.answer.borrow().is_some() || self.is_crowded.get() || !self.ready.ids().is_empty()
    }

    pub fn is_loading(&self) -> bool {
        self.open.borrow().values().any(Request::is_loading)
    }

    pub fn is_receiving(&self) -> bool {
        self.open.borrow().values().any(Request::is_receiving) || !self.sockets.borrow().is_empty()
    }

    pub fn is_connected(&self) -> bool {
        self.open.borrow().values().any(Request::is_connected) || !self.sockets.borrow().is_empty()
    }
}
