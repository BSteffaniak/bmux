//! Connections and servers, for `net`.
//!
//! Both sides of a connection are used through a lock that is only held for one attempt to read
//! or write, so that the script's thread can close it at once: a port is then free again.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs as _};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker, ready};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockRef, Type};
use switchy_async::io::{AsyncRead as _, AsyncWrite as _, ReadBuf};
use switchy_async::net::TcpStream;
use switchy_async::net_runtime::task::JoinHandle;
use switchy_async::net_runtime::time::sleep;

use super::sharing::Shared;
use super::streams::{Addresses, Door, Stream, Way};
use super::tasks::{Reply, Signal};
use super::worker::Worker;

/// The most of one read.
const PIECE: usize = 64 * 1024;
/// Connections that wait for the script; more wait in the system's queue.
const QUEUE: usize = 128;
/// How long a server waits when the system has no room for a connection (no file handles left).
const PAUSE: Duration = Duration::from_millis(100);

thread_local! {
    /// What a read fills. All connections share it, so that quiet ones take no memory.
    static ROOM: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Takes what is locked. Nothing panics while it holds one of these.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The addresses of a name, or why there are none, in the words of the system.
pub type Found = Result<Vec<IpAddr>, String>;

/// The addresses of a name, in the system's order.
pub fn addresses(host: &str) -> io::Result<Vec<IpAddr>> {
    let mut all = Vec::new();
    for address in (host, 0).to_socket_addrs()? {
        if !all.contains(&address.ip()) {
            all.push(address.ip());
        }
    }
    Ok(all)
}

/// Whether `error` is of a name that has no address. (Windows has numbers for them.)
pub fn is_of_name(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(11_001..=11_004))
}

/// Why a name has no address, for `look-up.js`: it looks for "temporary", which the system may
/// say in another language.
pub fn why_no_address(error: &io::Error) -> String {
    // (`WSATRY_AGAIN`)
    if is_of_name(error) && error.raw_os_error() == Some(11_002) {
        return "temporary".to_string();
    }
    error.to_string()
}

/// How much of `bytes` to hand to the system at once. Windows takes any number of bytes as long as
/// it has few: all would count as sent, and none as held, before the other side reads.
pub const fn portion(bytes: &[u8]) -> &[u8] {
    match bytes.split_at_checked(PIECE) {
        Some((first, _)) if cfg!(windows) => first,
        _ => bytes,
    }
}

/// Connects to `address`.
#[cfg(not(windows))]
async fn connect(address: SocketAddr) -> io::Result<TcpStream> {
    TcpStream::connect(address).await
}

/// Connects to `address`. Where nobody listens on this machine, that is told at once, as in Node:
/// Windows otherwise tries again for two seconds.
#[cfg(windows)]
async fn connect(address: SocketAddr) -> io::Result<TcpStream> {
    if !address.ip().is_loopback() {
        return TcpStream::connect(address).await;
    }
    let connecting = switchy_async::net_runtime::task::spawn_blocking(move || {
        let kind = Domain::for_address(address);
        let socket = socket2::Socket::new(kind, Type::STREAM, Some(Protocol::TCP))?;
        super::os::connect_in_one_attempt(&socket);
        socket.connect(&address.into())?;
        // Tokio, on which bmux runs here, would wait in its own threads otherwise.
        socket.set_nonblocking(true)?;
        Ok::<_, io::Error>(socket.into())
    });
    TcpStream::from_std(connecting.await.map_err(io::Error::other)??)
}

/// What sockets are made with.
#[derive(Clone)]
pub struct Sockets {
    worker: Rc<Worker>,
    /// The bytes that wait to be sent.
    held: Held,
}

impl Sockets {
    pub fn new(worker: Rc<Worker>) -> Self {
        Self {
            worker,
            held: Arc::default(),
        }
    }

    /// How many bytes wait to be sent, outside of the script's memory.
    pub fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    /// A socket that is not connected.
    pub fn socket(&self) -> Socket {
        self.socket_of(None)
    }

    pub fn socket_of(&self, stream: Option<Stream>) -> Socket {
        let line = Line {
            stream,
            ..Line::default()
        };
        Socket {
            sockets: self.clone(),
            line: Arc::new(Mutex::new(line)),
            tasks: Mutex::default(),
        }
    }

    pub fn worker(&self) -> &Worker {
        &self.worker
    }

    pub const fn held_bytes(&self) -> &Held {
        &self.held
    }

    /// Opens a port of `address`, or of all if there is none.
    pub fn door(&self, address: Option<IpAddr>, port: u16, options: Listening) -> io::Result<Door> {
        let socket = open_port(address, port, options)?;
        self.worker.within(|| Door::tcp(socket))
    }

    /// Takes who comes to `door`; `signal` tells of each connection.
    pub fn listen(&self, door: Door, signal: Signal) -> io::Result<Listener> {
        let address = door.address()?;
        let waiting = Arc::new(Mutex::new(Waiting {
            door: Some(door),
            accepted: VecDeque::new(),
            room: None,
        }));
        let task = self.worker.spawn(accept(Arc::clone(&waiting), signal));
        Ok(Listener {
            sockets: self.clone(),
            address,
            waiting,
            task,
        })
    }
}

/// The socket of a port of `address`, or of all if there is none.
pub fn open_port(
    address: Option<IpAddr>,
    port: u16,
    options: Listening,
) -> io::Result<socket2::Socket> {
    let listen = |address: IpAddr| listener(SocketAddr::new(address, port), options);
    if let Some(address) = address {
        return listen(address);
    }
    // As Node: the addresses of both kinds, if the system has the newer one.
    match listen(Ipv6Addr::UNSPECIFIED.into()) {
        Err(error) if error.kind() != io::ErrorKind::AddrInUse => {
            listen(Ipv4Addr::UNSPECIFIED.into()).map_err(|_| error)
        }
        listener => listener,
    }
}

/// How a server listens.
#[derive(Clone, Copy, Debug)]
pub struct Listening {
    /// The most connections in the system's queue.
    pub backlog: i32,
    /// On all addresses, only those of IPv6.
    pub ipv6_only: bool,
}

/// Where a server listens.
#[derive(Clone)]
pub enum Spot {
    /// On a port of an address, or of all if there is none.
    Port(Option<IpAddr>, u16),
    Path(PathBuf, Modes),
    /// With a socket that others have, too.
    Shared(Rc<Shared>),
}

/// What everybody may do with the path of a server. Without, that is what the system says.
#[derive(Clone, Copy, Debug)]
pub struct Modes {
    pub readable: bool,
    pub writable: bool,
}

impl Modes {
    /// As the system says.
    pub const OWN: Self = Self {
        readable: false,
        writable: false,
    };
}

fn listener(address: SocketAddr, options: Listening) -> io::Result<socket2::Socket> {
    let kind = Domain::for_address(address);
    let socket = socket2::Socket::new(kind, Type::STREAM, Some(Protocol::TCP))?;
    if address.is_ipv6() {
        socket.set_only_v6(options.ipv6_only)?;
    }
    // An address is free again as soon as its server is gone. (On Windows it is anyway, and this
    // would let others take it from a server.)
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.bind(&address.into())?;
    socket.listen(options.backlog)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// What the script and the task of a server share.
struct Waiting {
    /// `None` when it is closed.
    door: Option<Door>,
    accepted: VecDeque<Stream>,
    /// Whom to wake when there is room for another.
    room: Option<Waker>,
}

impl Waiting {
    /// Takes one connection from the system: `Ready(None)` if the server is closed.
    fn accept(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<()>>> {
        let Some(door) = &mut self.door else {
            return Poll::Ready(None);
        };
        // (What others could take does not wait here.)
        let most = if door.is_shared() { 1 } else { QUEUE };
        if self.accepted.len() >= most {
            self.room = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let accepted = ready!(door.poll_accept(cx));
        Poll::Ready(Some(accepted.map(|one| self.accepted.push_back(one))))
    }
}

async fn accept(waiting: Arc<Mutex<Waiting>>, signal: Signal) {
    while let Some(accepted) = poll_fn(|cx| lock(&waiting).accept(cx)).await {
        match accepted {
            Ok(()) => signal.send(),
            // It went away before anybody saw it.
            Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => {}
            Err(_) => {
                if !pause().await {
                    return;
                }
            }
        }
    }
}

/// Waits until the system may have room for a connection again. `false` if the thread ends:
/// nothing can be accepted or waited for any more then, and it would wait for who goes on.
pub async fn pause() -> bool {
    let start = Instant::now();
    sleep(PAUSE).await;
    start.elapsed() >= PAUSE / 2
}

/// A server. It ends when this goes.
pub struct Listener {
    sockets: Sockets,
    address: Option<SocketAddr>,
    waiting: Arc<Mutex<Waiting>>,
    task: JoinHandle<()>,
}

impl Listener {
    /// `None` if it has a path.
    pub const fn address(&self) -> Option<SocketAddr> {
        self.address
    }

    /// Takes no more connections. If others share the socket, it returns those that nobody has seen
    /// yet, which are lost for them.
    pub fn shut(&self) -> Vec<Socket> {
        let mut waiting = lock(&self.waiting);
        let (door, accepted) = (waiting.door.take(), std::mem::take(&mut waiting.accepted));
        drop(waiting);
        let is_shared = door.as_ref().is_some_and(Door::is_shared);
        let late = door.and_then(|door| self.sockets.worker.within(|| door.finish()));
        let sockets = accepted.into_iter().filter(|_| is_shared).chain(late);
        sockets
            .map(|stream| self.sockets.socket_of(Some(stream)))
            .collect()
    }

    /// The socket for another program, which takes connections as well from then on.
    pub fn share(&self) -> io::Result<socket2::Socket> {
        Door::share(&mut lock(&self.waiting).door)
    }

    /// The connection that came first.
    pub fn next(&self) -> Option<Socket> {
        let mut waiting = lock(&self.waiting);
        let stream = waiting.accepted.pop_front()?;
        let room = waiting.room.take();
        drop(waiting);
        if let Some(room) = room {
            room.wake();
        }
        Some(self.sockets.socket_of(Some(stream)))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        let mut waiting = lock(&self.waiting);
        let gone = (waiting.door.take(), std::mem::take(&mut waiting.accepted));
        drop(waiting);
        // The address is free from here on.
        drop(gone);
    }
}

/// A side of a connection.
#[derive(Clone, Copy)]
enum Side {
    /// Also connecting.
    Read,
    Write,
}

/// How long nothing may come over a pipe until its end is taken for the end of both sides, as in
/// Node.
const QUIET: Duration = Duration::from_millis(50);

/// What the script and the tasks of a connection share.
#[derive(Default)]
struct Line {
    /// `None` while it is not connected, and when it is over.
    stream: Option<Stream>,
    /// Both sides were ended together.
    is_over: bool,
    /// How many pieces came, and who waits for the next, if one side cannot end alone.
    came: usize,
    reader: Option<Waker>,
}

/// A connection. It is closed when this goes.
pub struct Socket {
    sockets: Sockets,
    line: Arc<Mutex<Line>>,
    tasks: Mutex<[Option<JoinHandle<()>>; 2]>,
}

/// Tries something with a stream, once.
fn attempt<T>(
    line: &Mutex<Line>,
    act: impl FnOnce(Pin<&mut Stream>) -> Poll<io::Result<T>>,
) -> Poll<io::Result<T>> {
    lock(line).stream.as_mut().map_or_else(
        || Poll::Ready(Err(io::ErrorKind::NotConnected.into())),
        |stream| act(Pin::new(stream)),
    )
}

/// Reads what comes next; nothing at the end.
fn receive(line: &Mutex<Line>, cx: &mut Context<'_>) -> Poll<io::Result<Vec<u8>>> {
    let mut line = lock(line);
    if line.is_over {
        return Poll::Ready(Ok(Vec::new()));
    }
    let Some(stream) = &mut line.stream else {
        return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
    };
    let has_sides = stream.has_sides();
    let piece = ROOM.with_borrow_mut(|room| {
        room.resize(PIECE, 0);
        let mut room = ReadBuf::new(room);
        ready!(Pin::new(stream).poll_read(cx, &mut room))?;
        Poll::Ready(Ok(room.filled().to_vec()))
    });
    if !has_sides {
        line.came += usize::from(piece.is_ready());
        line.reader = piece.is_pending().then(|| cx.waker().clone());
    }
    drop(line);
    piece
}

/// Closes a connection that has no sides, once nothing comes any more.
async fn close_when_quiet(line: &Mutex<Line>) {
    let mut came = lock(line).came;
    loop {
        sleep(QUIET).await;
        let mut now = lock(line);
        if now.came == came {
            now.is_over = true;
            let gone = (now.stream.take(), now.reader.take());
            drop(now);
            let (stream, reader) = gone;
            drop(stream);
            if let Some(reader) = reader {
                reader.wake();
            }
            return;
        }
        came = now.came;
    }
}

impl Socket {
    fn work(&self, side: Side, work: impl Future<Output = ()> + Send + 'static) {
        let task = self.sockets.worker.spawn(work);
        let before = lock(&self.tasks)[side as usize].replace(task);
        // (It is over: the script does one thing after the other.)
        drop(before);
    }

    /// Connects it, and tells `reply` when it is.
    pub fn connect(&self, address: SocketAddr, reply: Reply<()>) {
        self.connect_by(
            async move { connect(address).await.map(Stream::Tcp) },
            reply,
        );
    }

    /// The same with what has a path.
    pub fn connect_to(&self, way: Way, reply: Reply<()>) {
        self.connect_by(way.connect(), reply);
    }

    fn connect_by(
        &self,
        connecting: impl Future<Output = io::Result<Stream>> + Send + 'static,
        reply: Reply<()>,
    ) {
        let line = Arc::clone(&self.line);
        self.work(Side::Read, async move {
            reply.send(connecting.await.map(|stream| {
                lock(&line).stream = Some(stream);
            }));
        });
    }

    /// Tells `reply` what came next, which is nothing at the end.
    pub fn read(&self, reply: Reply<Vec<u8>>) {
        let line = Arc::clone(&self.line);
        self.work(Side::Read, async move {
            let result = poll_fn(|cx| receive(&line, cx)).await;
            drop(line);
            reply.send(result);
        });
    }

    /// Reads no more. Who waits for what comes next hears of it, or of an error if nothing came.
    pub fn stop_reading(&self) {
        let task = lock(&self.tasks)[Side::Read as usize].take();
        if let Some(task) = task {
            task.abort();
        }
    }

    /// The same connection for another program. What was not read yet is there for who reads first.
    pub fn share(&self) -> io::Result<socket2::Socket> {
        let gone = || Err(io::ErrorKind::NotConnected.into());
        lock(&self.line)
            .stream
            .as_ref()
            .map_or_else(gone, Stream::copy)
    }

    /// Sends `bytes`, and tells `reply` when the system has them all.
    pub fn write(&self, bytes: Vec<u8>, reply: Reply<()>) {
        let line = Arc::clone(&self.line);
        let bytes = Weighed::new(bytes, &self.sockets.held);
        self.work(Side::Write, async move {
            let mut at = 0;
            let write = poll_fn(|cx| {
                while let Some(rest) = bytes.bytes.get(at..).filter(|rest| !rest.is_empty()) {
                    let rest = portion(rest);
                    let written = attempt(&line, |stream| stream.poll_write(cx, rest));
                    match ready!(written)? {
                        0 => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                        written => at += written,
                    }
                }
                Poll::Ready(Ok(()))
            });
            let result = write.await;
            drop((bytes, line));
            reply.send(result);
        });
    }

    /// Ends this side, and tells `reply` when that is done. The other side may still send.
    pub fn end(&self, reply: Reply<()>) {
        let line = Arc::clone(&self.line);
        self.work(Side::Write, async move {
            let result = poll_fn(|cx| attempt(&line, |stream| stream.poll_shutdown(cx))).await;
            let has_sides = lock(&line).stream.as_ref().is_none_or(Stream::has_sides);
            reply.send(result);
            if !has_sides {
                close_when_quiet(&line).await;
            }
        });
    }

    /// Its own address, and the other side's. `None` if it is not connected, or has a path.
    pub fn addresses(&self) -> Addresses {
        let line = lock(&self.line);
        line.stream.as_ref()?.addresses().ok()?
    }

    /// Sets what only TCP has.
    fn with(&self, act: impl FnOnce(&TcpStream) -> io::Result<()>) -> io::Result<()> {
        let line = lock(&self.line);
        line.stream
            .as_ref()
            .and_then(Stream::tcp)
            .map_or(Ok(()), act)
    }

    /// Whether small pieces are sent at once.
    pub fn set_no_delay(&self, is_on: bool) -> io::Result<()> {
        self.with(|stream| stream.set_nodelay(is_on))
    }

    /// Whether a silent other side is asked if it is still there, and after how long.
    pub fn set_keep_alive(&self, is_on: bool, after: Duration) -> io::Result<()> {
        self.with(|stream| {
            let socket = SockRef::from(stream);
            socket.set_keepalive(is_on)?;
            if !is_on || after < Duration::from_secs(1) {
                return Ok(());
            }
            let probes = socket2::TcpKeepalive::new()
                .with_time(after)
                .with_interval(Duration::from_secs(1));
            socket.set_tcp_keepalive(&probes)
        })
    }

    /// From now on, closing it resets the connection.
    pub fn reset_at_end(&self) -> io::Result<()> {
        self.with(|stream| SockRef::from(stream).set_linger(Some(Duration::ZERO)))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let tasks = std::mem::take(&mut *lock(&self.tasks));
        for task in tasks.into_iter().flatten() {
            task.abort();
        }
        let stream = lock(&self.line).stream.take();
        // It is closed here, though its tasks may still have to notice.
        drop(stream);
    }
}

/// How many bytes wait to be sent.
pub type Held = Arc<AtomicUsize>;

/// Bytes that count as held.
pub struct Weighed {
    bytes: Vec<u8>,
    held: Held,
}

impl Weighed {
    pub fn new(bytes: Vec<u8>, held: &Held) -> Self {
        held.fetch_add(bytes.len(), Ordering::Relaxed);
        Self {
            bytes,
            held: Arc::clone(held),
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// They count as held no more.
    pub fn into_bytes(mut self) -> Vec<u8> {
        self.held.fetch_sub(self.bytes.len(), Ordering::Relaxed);
        std::mem::take(&mut self.bytes)
    }
}

impl Drop for Weighed {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes.len(), Ordering::Relaxed);
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types)] // The clients of tests.
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::tasks::Pool;
    use super::{Listener, Listening, Sockets, Worker};

    /// Longer than any of it takes.
    const LONG: Duration = Duration::from_secs(60);

    fn listen(sockets: &Sockets, port: u16) -> Listener {
        let options = Listening {
            backlog: 511,
            ipv6_only: false,
        };
        let signal = Pool::default().signal(1);
        let local = Some(Ipv4Addr::LOCALHOST.into());
        let door = sockets.door(local, port, options).unwrap();
        sockets.listen(door, signal).unwrap()
    }

    /// Runs `test`, which must end.
    fn in_time(test: impl FnOnce() + Send + 'static) {
        let (done, is_done) = mpsc::channel();
        let thread = thread::spawn(move || {
            test();
            done.send(()).unwrap();
        });
        let result = is_done.recv_timeout(LONG);
        assert_ne!(result, Err(mpsc::RecvTimeoutError::Timeout), "it hangs");
        thread.join().unwrap();
    }

    #[test]
    fn a_closed_server_frees_its_port_though_nobody_connected() {
        in_time(|| {
            let sockets = Sockets::new(Rc::new(Worker::new().unwrap()));
            let port = listen(&sockets, 0).address().unwrap().port();
            for round in 0..20 {
                let server = listen(&sockets, port);
                if round % 2 == 0 {
                    // Its task waits for a connection by now.
                    thread::sleep(Duration::from_millis(5));
                }
                drop(server);
            }
        });
    }

    #[test]
    fn connections_from_before_the_first_accept_are_all_there() {
        const CONNECTIONS: usize = 60;
        in_time(|| {
            let worker = Rc::new(Worker::new().unwrap());
            let sockets = Sockets::new(Rc::clone(&worker));
            let (go, may_go) = mpsc::channel::<()>();
            // Nothing is accepted while the thread for it waits here.
            worker.spawn(async move { may_go.recv().unwrap() });
            let server = listen(&sockets, 0);
            let clients: Vec<_> = (0..CONNECTIONS)
                .map(|_| TcpStream::connect(server.address().unwrap()).unwrap())
                .collect();
            assert!(server.next().is_none());
            go.send(()).unwrap();
            let start = Instant::now();
            let mut accepted = Vec::new();
            while accepted.len() < CONNECTIONS {
                match server.next() {
                    Some(connection) => accepted.push(connection),
                    None => thread::sleep(Duration::from_millis(1)),
                }
                assert!(start.elapsed() < LONG, "{} came", accepted.len());
            }
            let sorted = |mut all: Vec<SocketAddr>| {
                all.sort();
                all
            };
            assert_eq!(
                sorted(
                    accepted
                        .iter()
                        .map(|one| one.addresses().unwrap()[1])
                        .collect()
                ),
                sorted(
                    clients
                        .iter()
                        .map(|one| one.local_addr().unwrap())
                        .collect()
                )
            );
        });
    }

    #[test]
    fn servers_and_their_thread_end_while_connections_arrive() {
        in_time(|| {
            for round in 0..20 {
                let worker = Rc::new(Worker::new().unwrap());
                let sockets = Sockets::new(Rc::clone(&worker));
                let server = listen(&sockets, 0);
                let address = server.address().unwrap();
                let is_over = Arc::new(AtomicBool::new(false));
                let clients: Vec<_> = (0..4)
                    .map(|_| {
                        let is_over = Arc::clone(&is_over);
                        thread::spawn(move || {
                            while !is_over.load(Ordering::Relaxed) {
                                // (It fails once the server is gone.)
                                let limit = Duration::from_millis(100);
                                drop(TcpStream::connect_timeout(&address, limit));
                            }
                        })
                    })
                    .collect();
                thread::sleep(Duration::from_millis(round % 5));
                if round % 2 == 0 {
                    // The server first, then the thread.
                    drop(server);
                    drop((sockets, worker));
                } else {
                    // As when the program ends: the thread goes with what it works on. (The server
                    // holds the worker, so that this ends it by hand.)
                    worker.end();
                    drop((server, sockets, worker));
                }
                is_over.store(true, Ordering::Relaxed);
                for client in clients {
                    client.join().unwrap();
                }
            }
        });
    }
}
