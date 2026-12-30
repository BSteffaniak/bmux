//! Taking connections from a socket on which other programs listen as well, on Windows.
//!
//! `accept` cannot be used for it, also when the socket is set not to block: the system looks
//! whether somebody is there, and takes the connection in a second step. If another program was
//! faster, the call waits for the next one, and all that its thread does waits with it. The call
//! here goes on beside the thread, and can be taken back.
#![allow(unsafe_code)] // The functions of the system for such calls.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle as _, AsRawSocket as _, FromRawHandle as _, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use socket2::{Domain, Protocol, SockAddrStorage, Socket, Type};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Networking::WinSock::{
    AcceptEx, SO_UPDATE_ACCEPT_CONTEXT, SOCKET, SOL_SOCKET, WSA_IO_INCOMPLETE, WSA_IO_PENDING,
    WSAGetLastError, WSAGetOverlappedResult, setsockopt,
};
use windows_sys::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEINWAITTHREAD,
    WT_EXECUTEONLYONCE, WaitForSingleObject,
};

/// The bytes for an address: the system wants 16 more than the longest has.
const ADDRESS: usize = size_of::<SockAddrStorage>() + 16;

fn last_error() -> io::Error {
    // SAFETY: It only reads a number of this thread.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

fn number(socket: &Socket) -> io::Result<SOCKET> {
    usize::try_from(socket.as_raw_socket()).map_err(io::Error::other)
}

/// What the system uses while a call goes on.
struct Room {
    call: UnsafeCell<OVERLAPPED>,
    addresses: UnsafeCell<[u8; ADDRESS * 2]>,
    /// Whom to wake when the call is over.
    waker: Mutex<Option<Waker>>,
}

// SAFETY: What has no lock is only given to the system, as pointers. The handle in it is one of the
// whole process.
#[allow(clippy::non_send_fields_in_send_ty)] // The pointer in `OVERLAPPED` is that handle.
unsafe impl Send for Room {}
// SAFETY: As above.
unsafe impl Sync for Room {}

/// A call that was started. It is over when this is gone.
struct Call {
    room: Arc<Room>,
    /// It is set when the call is over, and stays so.
    over: OwnedHandle,
    /// What wakes. Null if there is nothing.
    waiting: HANDLE,
    listener: Arc<Socket>,
    /// The connection, once there is one. `None` when it was given away.
    socket: Option<Socket>,
}

// SAFETY: `waiting` is of the whole process, and any thread may end it.
unsafe impl Send for Call {}

/// Runs in a thread of the system when a call is over.
unsafe extern "system" fn wake(room: *mut c_void, _: bool) {
    // SAFETY: It is the room of a `Call`, which waits for the end of this before it lets go of it.
    // Only the lock is used.
    let waker = unsafe { &(*room.cast::<Room>()).waker };
    let waker = waker.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(waker) = waker {
        waker.wake();
    }
}

impl Call {
    fn start(listener: &Arc<Socket>, kind: Domain) -> io::Result<Self> {
        // SAFETY: The pointers are empty, which stands for what is usual.
        let over = unsafe { CreateEventW(null(), 1, 0, null()) };
        if over.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: It is new, and nobody else has it.
        let over = unsafe { OwnedHandle::from_raw_handle(over) };
        let socket = Socket::new(kind, Type::STREAM, Some(Protocol::TCP))?;
        let (door, place) = (number(listener)?, number(&socket)?);
        let call = OVERLAPPED {
            // (The lowest bit: a queue that another program has for the socket hears nothing.)
            hEvent: over.as_raw_handle().map_addr(|at| at | 1),
            ..OVERLAPPED::default()
        };
        let room = Arc::new(Room {
            call: UnsafeCell::new(call),
            addresses: UnsafeCell::new([0; ADDRESS * 2]),
            waker: Mutex::default(),
        });
        let length = u32::try_from(ADDRESS).map_err(io::Error::other)?;
        let mut received = 0;
        // SAFETY: Both sockets are open and of one kind. The system writes to the room, which has
        // the bytes that are named and stays where it is until the call is over: from here on a
        // `Call` has it, which waits for that. If the call does not start, nobody uses the room.
        let is_over = unsafe {
            AcceptEx(
                door,
                place,
                room.addresses.get().cast(),
                0,
                length,
                length,
                &raw mut received,
                room.call.get(),
            )
        } != 0;
        if !is_over {
            let error = last_error();
            if error.raw_os_error() != Some(WSA_IO_PENDING) {
                return Err(error);
            }
        }
        let mut this = Self {
            room,
            over,
            waiting: null_mut(),
            listener: Arc::clone(listener),
            socket: Some(socket),
        };
        let mut waiting = null_mut();
        // SAFETY: The event is open and the room is there until `Drop` has ended the waiting.
        let waits = unsafe {
            RegisterWaitForSingleObject(
                &raw mut waiting,
                this.over.as_raw_handle(),
                Some(wake),
                Arc::as_ptr(&this.room).cast(),
                INFINITE,
                WT_EXECUTEONLYONCE | WT_EXECUTEINWAITTHREAD,
            )
        } != 0;
        if !waits {
            // (This takes the call back.)
            return Err(io::Error::last_os_error());
        }
        this.waiting = waiting;
        Ok(this)
    }

    /// The connection, or why there is none, if the call is over.
    fn outcome(&mut self) -> Poll<io::Result<Socket>> {
        let (mut bytes, mut flags) = (0, 0);
        // SAFETY: The socket is open, and the call is one of it that was started.
        let is_there = unsafe {
            WSAGetOverlappedResult(
                number(&self.listener)?,
                self.room.call.get(),
                &raw mut bytes,
                0,
                &raw mut flags,
            )
        } != 0;
        if is_there {
            return Poll::Ready(self.connection());
        }
        let error = last_error();
        if error.raw_os_error() == Some(WSA_IO_INCOMPLETE) {
            return Poll::Pending;
        }
        Poll::Ready(Err(error))
    }

    fn connection(&mut self) -> io::Result<Socket> {
        let socket = self.socket.take().ok_or(io::ErrorKind::NotConnected)?;
        let listener = number(&self.listener)?;
        let size = i32::try_from(size_of::<SOCKET>()).map_err(io::Error::other)?;
        // SAFETY: Both sockets are open, and there are as many bytes as is said. (Without this the
        // connection does not know its addresses, and its sides cannot be shut down.)
        let failed = unsafe {
            setsockopt(
                number(&socket)?,
                SOL_SOCKET,
                SO_UPDATE_ACCEPT_CONTEXT,
                (&raw const listener).cast(),
                size,
            )
        } != 0;
        if failed {
            return Err(last_error());
        }
        Ok(socket)
    }

    /// Takes it back, unless it is over. The system does not use the room any more then.
    fn end(&self) {
        // SAFETY: The socket is open, and only this call of it is meant. It is no trouble if there
        // is nothing to take back.
        unsafe {
            CancelIoEx(
                self.listener.as_raw_socket() as HANDLE,
                self.room.call.get(),
            )
        };
        // SAFETY: The event is open. The system sets it at the end of each call that was started.
        unsafe { WaitForSingleObject(self.over.as_raw_handle(), INFINITE) };
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.end();
        if !self.waiting.is_null() {
            // SAFETY: It was registered, and only this ends it. It returns when `wake` does not run
            // and will not.
            unsafe { UnregisterWaitEx(self.waiting, INVALID_HANDLE_VALUE) };
        }
    }
}

/// Whether a client was gone before anybody saw it.
fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

/// Takes connections from a socket that others have, too.
pub struct Taker {
    listener: Arc<Socket>,
    kind: Domain,
    call: Option<Call>,
}

impl Taker {
    pub fn new(listener: Socket) -> io::Result<Self> {
        let kind = listener.local_addr()?.domain();
        Ok(Self {
            listener: Arc::new(listener),
            kind,
            call: None,
        })
    }

    pub fn socket(&self) -> &Socket {
        &self.listener
    }

    /// The next connection. Once this was asked for, the system may have one for this program:
    /// [`Self::finish`] gives it if nobody asks again.
    pub fn poll(&mut self, cx: &Context<'_>) -> Poll<io::Result<Socket>> {
        loop {
            let mut call = match self.call.take() {
                Some(call) => call,
                None => Call::start(&self.listener, self.kind)?,
            };
            let waker = Some(cx.waker().clone());
            *call
                .room
                .waker
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = waker;
            // (It is asked only now: if the call ends after that, the waker is there.)
            match call.outcome() {
                Poll::Pending => {
                    self.call = Some(call);
                    return Poll::Pending;
                }
                Poll::Ready(Err(error)) if is_gone(&error) => {}
                taken @ Poll::Ready(_) => return taken,
            }
        }
    }

    /// Takes no more. A connection that is there already is returned: the others do not get it.
    pub fn finish(&mut self) -> Option<Socket> {
        let mut call = self.call.take()?;
        call.end();
        match call.outcome() {
            Poll::Ready(taken) => taken.ok(),
            Poll::Pending => None,
        }
    }
}
