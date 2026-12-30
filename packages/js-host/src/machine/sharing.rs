//! Ports that a program shares with those it started, for `cluster`: it listens, and hands the
//! socket over their channel, so that each takes connections by itself.
//!
//! On Unix a socket goes along with the bytes of a message. On Windows the system describes it for
//! one other process, and the description is text in the message.

use std::cell::Cell;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use socket2::{Socket, Type};

use super::sockets::Spot;

/// What goes along with bytes over a channel.
#[cfg(unix)]
pub type Guest = Option<std::os::fd::OwnedFd>;
/// Nothing can.
#[cfg(not(unix))]
pub type Guest = Option<std::convert::Infallible>;

/// The socket of a port or a path, before somebody accepts connections with it.
pub struct Shared {
    socket: Cell<Option<Socket>>,
    /// Where scripts asked for it: that has to be allowed also when it is used.
    pub(super) spot: Spot,
    /// The file of a path, which goes with this.
    #[cfg(unix)]
    _made: Option<super::socket_files::Made>,
}

impl Shared {
    #[cfg(unix)]
    pub(super) const fn at_path(
        socket: Socket,
        made: Option<super::socket_files::Made>,
        spot: Spot,
    ) -> Self {
        Self {
            socket: Cell::new(Some(socket)),
            spot,
            _made: made,
        }
    }

    pub(super) const fn new(socket: Socket, spot: Spot) -> Self {
        Self {
            socket: Cell::new(Some(socket)),
            spot,
            #[cfg(unix)]
            _made: None,
        }
    }

    /// The socket, for who accepts connections. Only the first gets it.
    pub(super) fn take(&self) -> io::Result<Socket> {
        self.socket
            .take()
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    fn with<T>(&self, act: impl FnOnce(&Socket) -> io::Result<T>) -> io::Result<T> {
        let socket = self.take()?;
        let result = act(&socket);
        self.socket.set(Some(socket));
        result
    }

    /// One for another process, which goes along with bytes.
    #[cfg(unix)]
    pub fn guest(&self) -> io::Result<Guest> {
        self.with(|socket| socket.try_clone().map(|socket| Some(socket.into())))
    }

    /// Makes sure that it is what was asked for: a socket that listens, at that address.
    fn checked(socket: Socket, spot: Spot) -> io::Result<Self> {
        let address = socket.local_addr()?;
        let is_there = match &spot {
            Spot::Port(ip, port) => address.as_socket().is_some_and(|own: SocketAddr| {
                (*port == 0 || own.port() == *port) && ip.is_none_or(|ip| ip == own.ip())
            }),
            #[cfg(unix)]
            Spot::Path(..) => address.is_unix(),
            _ => false,
        };
        if !is_there || socket.r#type()? != Type::STREAM || !listens(&socket)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // (It is so already, for all that have it.)
        socket.set_nonblocking(true)?;
        Ok(Self::new(socket, spot))
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn listens(socket: &Socket) -> io::Result<bool> {
    Ok(rustix::net::sockopt::socket_acceptconn(socket)?)
}

/// There the system does not tell. One that is connected cannot listen, and any other that has an
/// address listens from here on.
#[cfg(target_vendor = "apple")]
fn listens(socket: &Socket) -> io::Result<bool> {
    if socket.peer_addr().is_ok() {
        return Ok(false);
    }
    socket.listen(BACKLOG).map(|()| true)
}

/// What Node has.
#[cfg(target_vendor = "apple")]
const BACKLOG: i32 = 511;

#[cfg(unix)]
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What came over a channel for scripts that asked for it.
#[derive(Default)]
pub struct Guests {
    wanted: AtomicUsize,
    #[cfg(unix)]
    here: std::sync::Mutex<std::collections::VecDeque<std::os::fd::OwnedFd>>,
}

impl Guests {
    /// Another one may come from now on.
    pub fn want(&self) {
        self.wanted.fetch_add(1, Ordering::AcqRel);
    }

    /// One comes no more.
    pub fn want_no_more(&self) {
        let less = |count: usize| count.checked_sub(1);
        let _ = self
            .wanted
            .try_update(Ordering::AcqRel, Ordering::Acquire, less);
    }

    #[cfg(unix)]
    fn wants(&self) -> bool {
        self.wanted.load(Ordering::Acquire) > 0
    }

    /// The socket that came first, which was asked for as `spot`. `text` describes it on Windows.
    pub(super) fn next(&self, text: &str, spot: Spot) -> io::Result<Shared> {
        #[cfg(unix)]
        let socket = {
            let _ = text;
            lock(&self.here).pop_front().map(Socket::from)
        };
        #[cfg(windows)]
        let socket = {
            // Also if nobody asked for it: it is closed only once it is here.
            let socket = windows::described(text)?;
            (self.wanted.load(Ordering::Acquire) > 0).then_some(socket)
        };
        #[cfg(not(any(unix, windows)))]
        let socket: Option<Socket> = None;
        self.want_no_more();
        Shared::checked(socket.ok_or(io::ErrorKind::NotConnected)?, spot)
    }
}

#[cfg(unix)]
#[allow(clippy::disallowed_types)] // The channel, which is there already.
mod unix {
    use std::io::{self, IoSlice, IoSliceMut};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd as _, OwnedFd};
    use std::os::unix::net::UnixStream;

    use rustix::net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    };

    use super::Guests;

    /// So many may come with one message to be looked at. What is more, the system closes.
    const MOST: usize = 16;

    /// Writes as [`io::Write::write`], with `guest` along.
    pub(in crate::machine) fn write_with(
        channel: &UnixStream,
        bytes: &[u8],
        guest: &OwnedFd,
    ) -> io::Result<usize> {
        let mut room = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut along = SendAncillaryBuffer::new(&mut room);
        let guest = [guest.as_fd()];
        if !along.push(SendAncillaryMessage::ScmRights(&guest)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let bytes = [IoSlice::new(bytes)];
        Ok(sendmsg(channel, &bytes, &mut along, SendFlags::empty())?)
    }

    impl Guests {
        /// Reads as [`io::Read::read`] and keeps the sockets that come along, if somebody asked for
        /// them. All others are closed at once: by the system if nobody asked for any, and
        /// else here.
        pub(in crate::machine) fn read(
            &self,
            mut channel: &UnixStream,
            piece: &mut [u8],
        ) -> io::Result<usize> {
            if !self.wants() {
                return io::Read::read(&mut channel, piece);
            }
            let mut room = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST))];
            let mut along = RecvAncillaryBuffer::new(&mut room);
            let mut bytes = [IoSliceMut::new(piece)];
            #[cfg(not(target_vendor = "apple"))]
            let count = {
                let flags = RecvFlags::CMSG_CLOEXEC;
                recvmsg(channel, &mut bytes, &mut along, flags)?.bytes
            };
            // There they are closed for programs only in a second step, and none may start before.
            #[cfg(target_vendor = "apple")]
            let starts = super::super::children::alone();
            #[cfg(target_vendor = "apple")]
            let count = recvmsg(channel, &mut bytes, &mut along, RecvFlags::empty())?.bytes;
            for message in along.drain() {
                let RecvAncillaryMessage::ScmRights(all) = message else {
                    continue;
                };
                for one in all {
                    #[cfg(target_vendor = "apple")]
                    rustix::io::fcntl_setfd(&one, rustix::io::FdFlags::CLOEXEC)?;
                    let mut here = super::lock(&self.here);
                    if here.len() < self.wanted.load(super::Ordering::Acquire) {
                        here.push_back(one);
                    }
                }
            }
            #[cfg(target_vendor = "apple")]
            drop(starts);
            Ok(count)
        }
    }
}

#[cfg(unix)]
pub(super) use unix::write_with;

#[cfg(windows)]
#[allow(unsafe_code)] // The functions of the system that describe sockets.
mod windows {
    use std::io;
    use std::mem::{MaybeUninit, size_of};
    use std::os::windows::io::{AsRawSocket as _, FromRawSocket as _, OwnedSocket};

    use socket2::{Socket, Type};
    use windows_sys::Win32::Networking::WinSock::{
        INVALID_SOCKET, SO_ACCEPTCONN, SOCKET_ERROR, SOL_SOCKET, WSA_FLAG_NO_HANDLE_INHERIT,
        WSA_FLAG_OVERLAPPED, WSADuplicateSocketW, WSAGetLastError, WSAPROTOCOL_INFOW, WSASocketW,
        getsockopt,
    };

    use super::Shared;

    const SIZE: usize = size_of::<WSAPROTOCOL_INFOW>();
    /// Take the values from the description.
    const FROM_IT: i32 = -1;

    fn last_error() -> io::Error {
        // SAFETY: It only reads a number of this thread.
        io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
    }

    pub(super) fn listens(socket: &Socket) -> io::Result<bool> {
        let socket = usize::try_from(socket.as_raw_socket()).map_err(io::Error::other)?;
        let mut answer = 0_u32;
        let mut size = 4;
        // SAFETY: The socket is open, and there are as many bytes for the answer as is said.
        let failed = unsafe {
            getsockopt(
                socket,
                SOL_SOCKET,
                SO_ACCEPTCONN,
                (&raw mut answer).cast(),
                &raw mut size,
            )
        };
        if failed == SOCKET_ERROR {
            return Err(last_error());
        }
        Ok(answer != 0)
    }

    impl Shared {
        /// Describes it for the process `id`, which has to take it while this one has it.
        pub fn describe(&self, id: u32) -> io::Result<String> {
            use std::fmt::Write as _;
            let mut about = MaybeUninit::<WSAPROTOCOL_INFOW>::zeroed();
            self.with(|socket| {
                let socket = usize::try_from(socket.as_raw_socket()).map_err(io::Error::other)?;
                // SAFETY: The socket is open, and the system writes the description.
                match unsafe { WSADuplicateSocketW(socket, id, about.as_mut_ptr()) } {
                    SOCKET_ERROR => Err(last_error()),
                    _ => Ok(()),
                }
            })?;
            // SAFETY: All of it was set to zero, also what is between its fields.
            let bytes = unsafe { std::slice::from_raw_parts(about.as_ptr().cast::<u8>(), SIZE) };
            Ok(bytes.iter().fold(String::new(), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            }))
        }
    }

    /// The socket that another process described for this one.
    pub(super) fn described(text: &str) -> io::Result<Socket> {
        let wrong = || io::Error::from(io::ErrorKind::InvalidInput);
        let digits = text.as_bytes();
        if digits.len() != SIZE * 2 || !digits.iter().all(u8::is_ascii_hexdigit) {
            return Err(wrong());
        }
        let mut bytes = [0; SIZE];
        for (byte, digits) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
            let digits = std::str::from_utf8(digits).map_err(|_| wrong())?;
            *byte = u8::from_str_radix(digits, 16).map_err(|_| wrong())?;
        }
        // The system wants to be asked for sockets first, which this does.
        drop(Socket::new(socket2::Domain::IPV4, Type::DGRAM, None)?);
        // SAFETY: It has numbers only, which can be any, and there are as many bytes.
        let about: WSAPROTOCOL_INFOW = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) };
        let flags = WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT;
        // SAFETY: The call only reads the description, and says so if it is none.
        let socket = unsafe { WSASocketW(FROM_IT, FROM_IT, FROM_IT, &raw const about, 0, flags) };
        if socket == INVALID_SOCKET {
            return Err(last_error());
        }
        let socket = u64::try_from(socket).map_err(io::Error::other)?;
        // SAFETY: It is new, and nobody else in this process has it.
        Ok(unsafe { OwnedSocket::from_raw_socket(socket) }.into())
    }
}

#[cfg(windows)]
use windows::listens;

#[cfg(not(any(unix, windows)))]
fn listens(_socket: &Socket) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
#[allow(clippy::disallowed_types)] // Files of a test.
mod tests {
    use std::io::Read as _;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;

    use super::super::sockets::{Listening, Spot, open_port};
    use super::{Guests, Shared, write_with};

    const OPTIONS: Listening = Listening {
        backlog: 5,
        ipv6_only: false,
    };

    fn port(port: u16) -> Spot {
        Spot::Port(Some(Ipv4Addr::LOCALHOST.into()), port)
    }

    /// What a program gets that sent `guest` to one that asked for a socket at `spot`.
    fn hand(guest: impl Into<OwnedFd>, spot: Spot) -> std::io::Result<Shared> {
        let (here, there) = UnixStream::pair().unwrap();
        let guests = Guests::default();
        guests.want();
        assert_eq!(write_with(&here, b"abc", &guest.into()).unwrap(), 3);
        let mut piece = [0; 9];
        assert_eq!(guests.read(&there, &mut piece).unwrap(), 3);
        assert_eq!(&piece[..3], b"abc");
        guests.next("", spot)
    }

    #[test]
    fn a_socket_is_taken_if_it_is_what_was_asked_for() {
        let open = || open_port(Some(Ipv4Addr::LOCALHOST.into()), 0, OPTIONS).unwrap();
        let socket = open();
        let own = socket.local_addr().unwrap().as_socket().unwrap();
        let copy = || socket.try_clone().unwrap();
        for spot in [port(0), port(own.port())] {
            let shared = hand(copy(), spot).unwrap();
            let flags = rustix::io::fcntl_getfd(shared.take().unwrap()).unwrap();
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
            assert!(shared.take().is_err(), "only one gets it");
        }
        let path = || {
            Spot::Path(
                PathBuf::from("/x"),
                super::super::sockets::Modes {
                    readable: false,
                    writable: false,
                },
            )
        };
        let wrong = |shared: std::io::Result<Shared>| {
            assert!(shared.is_err());
        };
        // Another port or address, or none.
        wrong(hand(copy(), port(own.port() ^ 1)));
        wrong(hand(
            copy(),
            Spot::Port(Some(Ipv4Addr::new(127, 0, 0, 2).into()), 0),
        ));
        wrong(hand(copy(), path()));
        // A connection, a pipe, and a file.
        let client = TcpStream::connect(own).unwrap();
        wrong(hand(client, port(0)));
        wrong(hand(UnixStream::pair().unwrap().0, path()));
        wrong(hand(std::io::pipe().unwrap().0, port(0)));
        wrong(hand(
            std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
            port(0),
        ));
        drop(TcpListener::from(copy()));
    }

    /// All that nobody asked for is closed as soon as it comes.
    #[test]
    fn what_nobody_asked_for_is_closed() {
        for wanted in [0, 1] {
            let (here, there) = UnixStream::pair().unwrap();
            let guests = Guests::default();
            for _ in 0..wanted {
                guests.want();
            }
            // The other end says when all copies of this one are gone.
            let mut ends = Vec::new();
            for _ in 0..3 {
                let (reader, writer) = std::io::pipe().unwrap();
                write_with(&here, b"x", &writer.into()).unwrap();
                ends.push(reader);
            }
            drop(here);
            let mut count = 0;
            loop {
                match guests.read(&there, &mut [0; 9]).unwrap() {
                    0 => break,
                    more => count += more,
                }
            }
            assert_eq!(count, 3);
            for mut end in ends.into_iter().skip(wanted) {
                assert_eq!(end.read(&mut [0; 1]).unwrap(), 0);
            }
            drop(guests);
        }
    }
}
