//! Datagrams, for `dgram`.
//!
//! As with connections, a socket is used through a lock that is held for one attempt only, so that
//! the script's thread can close it at once.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use socket2::{Domain, Protocol, SockRef, Type};
use switchy_async::io::ReadBuf;
use switchy_async::net::UdpSocket;
use switchy_async::net_runtime::task::JoinHandle;

use super::sockets::{Held, Sockets, Weighed, pause};
use super::tasks::{Reply, Signal};

/// More than any datagram has.
const LONGEST: usize = 64 * 1024;
/// What may wait for the script: when it is that much, nothing more is read, and the system drops
/// what it has no room for.
const UNREAD: usize = 256;
const UNREAD_BYTES: usize = 256 * 1024;
/// How many of those that a socket sent to it goes on hearing, if it hears no others.
const KNOWN: usize = 1024;
/// How much is done before others have their turn on the thread.
const TURNS: usize = 64;

thread_local! {
    /// What is read into. All sockets share it, so that quiet ones take no memory.
    static ROOM: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn lock(line: &Mutex<Line>) -> MutexGuard<'_, Line> {
    line.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How a socket is made.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Others may have the same port, if they say so, too.
    pub reuse_address: bool,
    /// The same, and the system spreads what comes among them.
    pub reuse_port: bool,
    /// On all addresses, only those of IPv6.
    pub ipv6_only: bool,
    /// The sizes of the system's buffers.
    pub receive_buffer: Option<usize>,
    pub send_buffer: Option<usize>,
}

/// Where a socket is opened.
#[derive(Clone, Copy, Debug)]
pub enum Berth {
    /// The script says where; it hears everybody.
    At(SocketAddr),
    /// The script only sends: the system picks a port for a socket of IPv6 or IPv4.
    Any { is_v6: bool },
}

impl Berth {
    /// The port that the script asks for; 0 if the system picks it.
    pub const fn port(&self) -> u16 {
        match self {
            Self::At(address) => address.port(),
            Self::Any { .. } => 0,
        }
    }

    const fn address(self) -> SocketAddr {
        match self {
            Self::At(address) => address,
            Self::Any { is_v6: true } => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            Self::Any { is_v6: false } => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        }
    }
}

/// What a number sets.
#[derive(Clone, Copy, Debug)]
pub enum Setting {
    /// How many computers may pass a datagram on.
    Hops,
    /// The same for a group.
    GroupHops,
    /// Whether what goes to a group is heard here, too.
    Loopback,
    Broadcast,
}

/// A group of addresses, and the network it is joined in: an address of this computer there, for
/// IPv6 the number of the network. Of `source` alone, if there is one.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    pub address: IpAddr,
    pub network: Option<IpAddr>,
    pub scope: u32,
    pub source: Option<IpAddr>,
}

/// An address that may name its network after a `%`, whose number comes second. `None` also if
/// there is no such network. (Systems differ there: macOS takes any name, and then uses no network
/// at all, or that of another number.)
pub fn scoped(text: &str) -> Option<(IpAddr, u32)> {
    let Some((address, network)) = text.split_once('%') else {
        return text.parse().ok().map(|address| (address, 0));
    };
    let address = address.parse::<Ipv6Addr>().ok()?;
    let is_number = network.bytes().all(|byte| byte.is_ascii_digit());
    let number = || network.parse().ok().filter(|_| is_number);
    let scope = super::os::network_number(network).or_else(number)?;
    Some((address.into(), scope))
}

/// `address`, with the number of its network if it needs one.
pub const fn at((address, scope): (IpAddr, u32), port: u16) -> SocketAddr {
    match address {
        IpAddr::V6(address) => SocketAddr::V6(SocketAddrV6::new(address, port, 0, scope)),
        IpAddr::V4(_) => SocketAddr::new(address, port),
    }
}

/// An address as scripts see it.
pub fn shown(address: &SocketAddr) -> String {
    match address {
        SocketAddr::V6(address) if address.scope_id() != 0 => {
            let scope = address.scope_id();
            let name = super::os::network_name(scope).unwrap_or_else(|| scope.to_string());
            format!("{}%{name}", address.ip())
        }
        _ => address.ip().to_string(),
    }
}

/// One form for all ways to write an address and a port.
type Who = (IpAddr, u32, u16);

fn who(address: &SocketAddr) -> Who {
    let (ip, scope) = match address {
        SocketAddr::V4(address) => (IpAddr::V4(*address.ip()), 0),
        SocketAddr::V6(address) => {
            let ip = address.ip();
            let scope = if ip.is_unicast_link_local() {
                address.scope_id()
            } else {
                0
            };
            (ip.to_canonical(), scope)
        }
    };
    // What is sent to no address goes to this computer, which answers with its own.
    let ip = match ip {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    (ip, scope, address.port())
}

/// Those that a socket sent to last.
#[derive(Default)]
struct Known {
    /// When each was sent to.
    all: BTreeMap<Who, u64>,
    order: BTreeMap<u64, Who>,
    next: u64,
}

impl Known {
    fn add(&mut self, address: &SocketAddr) {
        let who = who(address);
        let now = self.next;
        self.next += 1;
        if let Some(before) = self.all.insert(who, now) {
            self.order.remove(&before);
        }
        self.order.insert(now, who);
        if self.all.len() > KNOWN
            && let Some((_, oldest)) = self.order.pop_first()
        {
            self.all.remove(&oldest);
        }
    }

    fn has(&self, address: &SocketAddr) -> bool {
        self.all.contains_key(&who(address))
    }
}

/// What came.
pub enum Came {
    Datagram(Vec<u8>, SocketAddr),
    Failed(io::Error),
}

struct Leaving {
    bytes: Weighed,
    /// `None` for the one it is connected to.
    to: Option<SocketAddr>,
    reply: Reply<()>,
}

/// What the script and the task of a socket share.
struct Line {
    /// `None` when it is closed.
    socket: Option<UdpSocket>,
    /// `None` if it hears everybody.
    known: Option<Known>,
    is_connected: bool,
    unread: VecDeque<Result<(Weighed, SocketAddr), io::Error>>,
    unread_bytes: usize,
    leaving: VecDeque<Leaving>,
    /// The task, while it waits.
    task: Option<Waker>,
}

/// What an attempt to go on did.
enum Step {
    Closed,
    /// Something is there for the script.
    Came,
    /// The same, and the socket may fail again at once.
    Failed,
    Sent(Reply<()>, io::Result<()>),
    /// Others have their turn.
    Yielded,
}

/// Whether nobody listened where something was sent to, which came back.
fn is_unreachable(error: &io::Error) -> bool {
    use io::ErrorKind::{ConnectionRefused, ConnectionReset, HostUnreachable, NetworkUnreachable};
    matches!(
        error.kind(),
        ConnectionRefused | ConnectionReset | HostUnreachable | NetworkUnreachable
    )
}

impl Line {
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<Step> {
        let (Some(socket), Some(first)) = (&self.socket, self.leaving.front()) else {
            return Poll::Pending;
        };
        let bytes = first.bytes.bytes();
        let sent = match first.to {
            Some(to) => socket.poll_send_to(cx, bytes, to),
            None => socket.poll_send(cx, bytes),
        };
        sent.map(|sent| {
            self.leaving.pop_front().map_or(Step::Yielded, |first| {
                Step::Sent(first.reply, sent.map(|_| ()))
            })
        })
    }

    fn poll_receive(
        &mut self,
        cx: &mut Context<'_>,
        room: &mut [u8],
        held: &Held,
        turns: &mut usize,
    ) -> Poll<Step> {
        while let Some(socket) = &self.socket {
            if self.unread.len() >= UNREAD || self.unread_bytes >= UNREAD_BYTES {
                return Poll::Pending;
            }
            *turns += 1;
            if *turns > TURNS {
                return Poll::Ready(Step::Yielded);
            }
            let mut room = ReadBuf::new(room);
            match socket.poll_recv_from(cx, &mut room) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(from)) => {
                    if self.known.as_ref().is_some_and(|known| !known.has(&from)) {
                        continue;
                    }
                    let bytes = Weighed::new(room.filled().to_vec(), held);
                    self.unread_bytes += bytes.bytes().len();
                    self.unread.push_back(Ok((bytes, from)));
                    return Poll::Ready(Step::Came);
                }
                // Windows says so without saying whom it is about; there, Node never tells.
                Poll::Ready(Err(error))
                    if is_unreachable(&error) && (cfg!(windows) || !self.is_connected) => {}
                Poll::Ready(Err(error)) => {
                    let is_told = is_unreachable(&error);
                    self.unread.push_back(Err(error));
                    return Poll::Ready(if is_told { Step::Came } else { Step::Failed });
                }
            }
        }
        Poll::Ready(Step::Closed)
    }

    fn poll(&mut self, cx: &mut Context<'_>, held: &Held, turns: &mut usize) -> Poll<Step> {
        if self.socket.is_some()
            && let Poll::Ready(step) = self.poll_send(cx)
        {
            return Poll::Ready(step);
        }
        let step = ROOM.with_borrow_mut(|room| {
            room.resize(LONGEST, 0);
            self.poll_receive(cx, room, held, turns)
        });
        if step.is_pending() {
            self.task = Some(cx.waker().clone());
        }
        step
    }
}

/// Lets others go on.
async fn rest() {
    let mut is_rested = false;
    poll_fn(|cx| {
        if is_rested {
            return Poll::Ready(());
        }
        is_rested = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

async fn work(line: Arc<Mutex<Line>>, held: Held, signal: Signal) {
    let mut turns = 0;
    loop {
        match poll_fn(|cx| lock(&line).poll(cx, &held, &mut turns)).await {
            Step::Closed => return,
            Step::Came => signal.send(),
            Step::Failed => {
                signal.send();
                if !pause().await {
                    return;
                }
            }
            Step::Sent(reply, result) => {
                turns += 1;
                reply.send(result);
            }
            Step::Yielded => {}
        }
        if turns > TURNS {
            turns = 0;
            rest().await;
        }
    }
}

fn socket_at(address: SocketAddr, options: Options) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    if address.is_ipv6() {
        socket.set_only_v6(options.ipv6_only)?;
    }
    if options.reuse_address {
        socket.set_reuse_address(true)?;
        // There, that is what lets two have the same address.
        #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
        socket.set_reuse_port(true)?;
    }
    if options.reuse_port {
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        #[cfg(not(unix))]
        return Err(io::ErrorKind::Unsupported.into());
    }
    if let Some(size) = options.receive_buffer {
        socket.set_recv_buffer_size(size)?;
    }
    if let Some(size) = options.send_buffer {
        socket.set_send_buffer_size(size)?;
    }
    socket.bind(&address.into())?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Has the system forget whom a socket is connected to.
fn disconnect(socket: &UdpSocket) -> io::Result<()> {
    #[cfg(unix)]
    match rustix::net::connect_unspec(socket) {
        // Systems other than Linux say so though they did it.
        Err(rustix::io::Errno::AFNOSUPPORT | rustix::io::Errno::INVAL)
            if !cfg!(any(target_os = "linux", target_os = "android")) => {}
        result => result?,
    }
    #[cfg(windows)]
    {
        let nobody = match socket.local_addr()? {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        SockRef::from(socket).connect(&SocketAddr::new(nobody, 0).into())?;
    }
    Ok(())
}

/// A socket for datagrams. It is closed when this goes.
pub struct Datagrams {
    line: Arc<Mutex<Line>>,
    task: JoinHandle<()>,
    held: Held,
    is_v6: bool,
    /// The port that the script asked for; 0 if the system picked it.
    pub(super) port: u16,
}

impl Datagrams {
    /// Opens one, which hears everybody or only those it has sent to. `signal` tells of each
    /// thing that comes.
    pub(super) fn open(
        sockets: &Sockets,
        berth: Berth,
        hears_all: bool,
        options: Options,
        signal: Signal,
    ) -> io::Result<Self> {
        let address = berth.address();
        let socket = socket_at(address, options)?;
        let worker = sockets.worker();
        let socket = worker.within(|| UdpSocket::from_std(socket.into()))?;
        let line = Arc::new(Mutex::new(Line {
            socket: Some(socket),
            known: (!hears_all).then(Known::default),
            is_connected: false,
            unread: VecDeque::new(),
            unread_bytes: 0,
            leaving: VecDeque::new(),
            task: None,
        }));
        let held = Arc::clone(sockets.held_bytes());
        let task = worker.spawn(work(Arc::clone(&line), Arc::clone(&held), signal));
        Ok(Self {
            line,
            task,
            held,
            is_v6: address.is_ipv6(),
            port: berth.port(),
        })
    }

    /// What came first.
    pub fn next(&self) -> Option<Came> {
        let mut line = lock(&self.line);
        let first = line.unread.pop_front()?;
        if let Ok((bytes, _)) = &first {
            line.unread_bytes -= bytes.bytes().len();
        }
        let task = line.task.take();
        drop(line);
        // There may be room again.
        if let Some(task) = task {
            task.wake();
        }
        Some(match first {
            Ok((bytes, from)) => Came::Datagram(bytes.into_bytes(), from),
            Err(error) => Came::Failed(error),
        })
    }

    fn with<T>(&self, act: impl FnOnce(&UdpSocket) -> io::Result<T>) -> io::Result<T> {
        lock(&self.line)
            .socket
            .as_ref()
            .map_or_else(|| Err(io::ErrorKind::NotConnected.into()), act)
    }

    /// Fails for what is no address for this socket.
    fn check(&self, address: &SocketAddr) -> io::Result<()> {
        if address.is_ipv6() == self.is_v6 {
            Ok(())
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    }

    /// Sends `bytes`, to the one it is connected to if there is no address, and tells `reply`
    /// when the system has them.
    fn send(&self, bytes: Vec<u8>, to: Option<SocketAddr>, reply: Reply<()>) {
        if let Some(Err(error)) = to.map(|to| self.check(&to)) {
            reply.send(Err(error));
            return;
        }
        let mut line = lock(&self.line);
        if let (Some(known), Some(to)) = (&mut line.known, &to) {
            known.add(to);
        }
        let sent = match &line.socket {
            None => Err(io::ErrorKind::NotConnected.into()),
            Some(_) if !line.leaving.is_empty() => Err(io::ErrorKind::WouldBlock.into()),
            // (Not by `try_send`: that first waits to hear that there is room.)
            Some(socket) => {
                let socket = SockRef::from(socket);
                to.map_or_else(
                    || socket.send(&bytes),
                    |to| socket.send_to(&bytes, &to.into()),
                )
            }
        };
        let is_full = |error: &io::Error| error.kind() == io::ErrorKind::WouldBlock;
        if !sent.as_ref().is_err_and(is_full) {
            drop(line);
            reply.send(sent.map(|_| ()));
            return;
        }
        let bytes = Weighed::new(bytes, &self.held);
        line.leaving.push_back(Leaving { bytes, to, reply });
        let task = line.task.take();
        drop(line);
        if let Some(task) = task {
            task.wake();
        }
    }

    /// From now on it sends to `address`, and hears nobody else.
    pub(super) fn connect(&self, address: SocketAddr) -> io::Result<()> {
        self.check(&address)?;
        let mut line = lock(&self.line);
        if let Some(socket) = &line.socket {
            SockRef::from(socket).connect(&address.into())?;
            line.is_connected = true;
            if let Some(known) = &mut line.known {
                known.add(&address);
            }
        }
        drop(line);
        Ok(())
    }

    pub fn disconnect(&self) -> io::Result<()> {
        self.with(disconnect)?;
        lock(&self.line).is_connected = false;
        Ok(())
    }

    /// How many bytes wait to be sent, in how many datagrams.
    pub fn leaving(&self) -> (usize, usize) {
        let line = lock(&self.line);
        let bytes = line.leaving.iter().map(|one| one.bytes.bytes().len());
        (bytes.sum(), line.leaving.len())
    }

    /// Its own address, or that of the one it is connected to.
    pub fn address(&self, is_other: bool) -> io::Result<SocketAddr> {
        self.with(|socket| {
            if is_other {
                socket.peer_addr()
            } else {
                socket.local_addr()
            }
        })
    }

    pub(super) fn set(&self, what: Setting, value: u32) -> io::Result<()> {
        let is_hops = matches!(what, Setting::Hops | Setting::GroupHops);
        if is_hops && value > 255 || matches!(what, Setting::Hops) && value == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.with(|socket| {
            let socket = SockRef::from(socket);
            match (what, self.is_v6) {
                (Setting::Hops, false) => socket.set_ttl_v4(value),
                (Setting::Hops, true) => socket.set_unicast_hops_v6(value),
                (Setting::GroupHops, false) => socket.set_multicast_ttl_v4(value),
                (Setting::GroupHops, true) => socket.set_multicast_hops_v6(value),
                (Setting::Loopback, false) => socket.set_multicast_loop_v4(value != 0),
                (Setting::Loopback, true) => socket.set_multicast_loop_v6(value != 0),
                (Setting::Broadcast, _) => socket.set_broadcast(value != 0),
            }
        })
    }

    /// The network that datagrams for groups go to.
    pub fn set_group_network(&self, (address, scope): (IpAddr, u32)) -> io::Result<()> {
        self.with(|socket| match (address, self.is_v6) {
            (IpAddr::V4(address), false) => SockRef::from(socket).set_multicast_if_v4(&address),
            (IpAddr::V6(_), true) => SockRef::from(socket).set_multicast_if_v6(scope),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        })
    }

    /// Joins a group, or leaves it.
    pub(super) fn join(&self, group: &Group, joins: bool) -> io::Result<()> {
        let invalid = || Err(io::ErrorKind::InvalidInput.into());
        if !group.address.is_multicast() || group.address.is_ipv6() != self.is_v6 {
            return invalid();
        }
        let network = match group.network {
            None => Ipv4Addr::UNSPECIFIED,
            Some(IpAddr::V4(network)) if !self.is_v6 => network,
            Some(IpAddr::V6(_)) if self.is_v6 => Ipv4Addr::UNSPECIFIED,
            Some(_) => return invalid(),
        };
        self.with(|socket| {
            let socket = SockRef::from(socket);
            match (group.address, group.source, joins) {
                (IpAddr::V4(all), None, true) => socket.join_multicast_v4(&all, &network),
                (IpAddr::V4(all), None, false) => socket.leave_multicast_v4(&all, &network),
                (IpAddr::V6(all), None, true) => socket.join_multicast_v6(&all, group.scope),
                (IpAddr::V6(all), None, false) => socket.leave_multicast_v6(&all, group.scope),
                (IpAddr::V4(all), Some(IpAddr::V4(source)), true) => {
                    socket.join_ssm_v4(&source, &all, &network)
                }
                (IpAddr::V4(all), Some(IpAddr::V4(source)), false) => {
                    socket.leave_ssm_v4(&source, &all, &network)
                }
                (IpAddr::V6(_), Some(IpAddr::V6(_)), _) => Err(io::ErrorKind::Unsupported.into()),
                _ => invalid(),
            }
        })
    }

    /// The size of the system's buffer for what comes, or for what leaves, after it was set to
    /// `size` if there is one.
    pub fn buffer(&self, is_receiving: bool, size: Option<usize>) -> io::Result<usize> {
        self.with(|socket| {
            let socket = SockRef::from(socket);
            match (is_receiving, size) {
                (true, Some(size)) => socket.set_recv_buffer_size(size)?,
                (false, Some(size)) => socket.set_send_buffer_size(size)?,
                _ => {}
            }
            if is_receiving {
                socket.recv_buffer_size()
            } else {
                socket.send_buffer_size()
            }
        })
    }
}

impl Drop for Datagrams {
    fn drop(&mut self) {
        self.task.abort();
        let mut line = lock(&self.line);
        let gone = (
            line.socket.take(),
            std::mem::take(&mut line.leaving),
            std::mem::take(&mut line.unread),
        );
        drop(line);
        // The port is free from here on.
        drop(gone);
    }
}

/// A socket that may send.
pub struct Sending(pub(super) Rc<Datagrams>);

impl Sending {
    /// See [`Datagrams::send`].
    pub fn send(&self, bytes: Vec<u8>, to: Option<SocketAddr>, reply: Reply<()>) {
        self.0.send(bytes, to, reply);
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types)] // The other sides of tests.
mod tests {
    use std::net::SocketAddr;
    use std::rc::Rc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::tasks::Pool;
    use super::super::worker::Worker;
    use super::{
        Berth, Came, Datagrams, KNOWN, Known, LONGEST, Options, Sockets, UNREAD_BYTES, lock,
        scoped, shown,
    };

    fn open(sockets: &Sockets, berth: Berth, hears_all: bool) -> Datagrams {
        let signal = Pool::default().signal(1);
        Datagrams::open(sockets, berth, hears_all, Options::default(), signal).unwrap()
    }

    fn wait(what: impl Fn() -> bool) {
        let start = Instant::now();
        while !what() {
            assert!(start.elapsed() < Duration::from_secs(60), "it hangs");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn what_nobody_reads_is_dropped() {
        let sockets = Sockets::new(Rc::new(Worker::new().unwrap()));
        let socket = open(&sockets, Berth::At(at("127.0.0.1:0")), true);
        let address = socket.address(false).unwrap();
        let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        wait(|| {
            // (The system drops what comes faster than it is taken.)
            for _ in 0..50 {
                other.send_to(&[1; 8000], address).unwrap();
            }
            lock(&socket.line).unread_bytes >= UNREAD_BYTES
        });
        assert!(lock(&socket.line).unread_bytes < UNREAD_BYTES + LONGEST);
        assert_eq!(sockets.held(), lock(&socket.line).unread_bytes);
        // It goes on when there is room.
        while socket.next().is_some() {}
        wait(|| {
            while socket.next().is_some() {}
            // (The system may drop this one as well.)
            other.send_to(b"last", address).unwrap();
            thread::sleep(Duration::from_millis(1));
            matches!(socket.next(), Some(Came::Datagram(bytes, _)) if bytes == b"last")
        });
        drop(socket);
        assert_eq!(sockets.held(), 0);
        std::net::UdpSocket::bind(address).unwrap();
    }

    #[test]
    fn strangers_take_no_memory() {
        let sockets = Sockets::new(Rc::new(Worker::new().unwrap()));
        let socket = open(&sockets, Berth::Any { is_v6: false }, false);
        let mut address = socket.address(false).unwrap();
        address.set_ip([127, 0, 0, 1].into());
        let [stranger, friend] =
            [(); 2].map(|()| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        for _ in 0..500 {
            stranger.send_to(&[1; 1000], address).unwrap();
        }
        lock(&socket.line)
            .known
            .as_mut()
            .unwrap()
            .add(&friend.local_addr().unwrap());
        wait(|| {
            friend.send_to(b"friend", address).unwrap();
            thread::sleep(Duration::from_millis(1));
            match socket.next() {
                Some(Came::Datagram(bytes, from)) => {
                    assert_eq!(
                        (&*bytes, from),
                        (&b"friend"[..], friend.local_addr().unwrap())
                    );
                    true
                }
                _ => false,
            }
        });
    }

    fn at(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    #[test]
    fn all_forms_of_an_address_are_the_same() {
        for (sent, came, is_known) in [
            ("1.2.3.4:5", "1.2.3.4:5", true),
            ("1.2.3.4:5", "1.2.3.4:6", false),
            ("1.2.3.4:5", "1.2.3.5:5", false),
            ("[::ffff:1.2.3.4]:5", "1.2.3.4:5", true),
            ("1.2.3.4:5", "[::ffff:1.2.3.4]:5", true),
            ("0.0.0.0:5", "127.0.0.1:5", true),
            ("[::]:5", "[::1]:5", true),
            ("[fe80::1%2]:5", "[fe80::1%2]:5", true),
            ("[fe80::1%2]:5", "[fe80::1%3]:5", false),
            ("[2001:db8::1]:5", "[2001:db8::1%3]:5", true),
        ] {
            let mut known = Known::default();
            known.add(&at(sent));
            assert_eq!(known.has(&at(came)), is_known, "{sent} {came}");
        }
    }

    #[test]
    fn the_last_are_known() {
        let one = |number: usize| at(&format!("10.0.{}.{}:7", number / 256, number % 256));
        let mut known = Known::default();
        for number in 0..KNOWN {
            known.add(&one(number));
        }
        // It is one of the last again.
        known.add(&one(0));
        known.add(&one(KNOWN));
        assert!(known.has(&one(0)) && known.has(&one(KNOWN)) && !known.has(&one(1)));
        assert_eq!((known.all.len(), known.order.len()), (KNOWN, KNOWN));
    }

    #[test]
    fn a_network_may_be_named() {
        let (address, scope) = scoped("fe80::1%7").unwrap();
        assert_eq!((address.to_string().as_str(), scope), ("fe80::1", 7));
        for wrong in [
            "1.2.3.4%1",
            "name%1",
            "name",
            "",
            "%",
            "::1%",
            "::1%no-such-network",
            "fe80::1%no-such-network",
            "fe80::1%1x",
            "fe80::1%+1",
            "fe80::1%4294967296",
        ] {
            assert!(scoped(wrong).is_none(), "{wrong}");
        }
        #[cfg(unix)]
        {
            let name = super::super::os::network_name(1).unwrap();
            let named = scoped(&format!("fe80::1%{name}"));
            assert_eq!(named, Some((address, 1)), "{name}");
        }
        assert_eq!(shown(&at("[::1]:1")), "::1");
        assert_eq!(shown(&at("[fe80::1%4000000]:1")), "fe80::1%4000000");
    }
}
