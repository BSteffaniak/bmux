//! Plugin-side handles to host IO objects behind an installed [`PlugRtV1`].
//!
//! Every poll lends the caller's waker to the host, which polls its own
//! socket, pipe or child with it: readiness wakes the plugin task directly,
//! nothing repolls. Reads copy straight into the caller's buffer and writes
//! straight from it. Dropping a handle releases the host object.
use super::abi::{
    PlugRtV1, RT_CLOSED, RT_DENIED, RT_INVALID, RT_IO_ERROR, RT_PENDING, RT_READY, RT_TOO_SMALL,
    RtIoError, RtStatus,
};
use super::io::{ObjectInfo, OpenRequest, import_error};
use super::waker;
use std::{
    fmt, io,
    task::{Context, Poll},
};

fn status_error(status: RtStatus, error: &RtIoError) -> io::Error {
    match status {
        RT_IO_ERROR | RT_DENIED => import_error(error),
        RT_CLOSED => io::Error::new(
            io::ErrorKind::NotConnected,
            "host IO object closed (its plugin scope ended)",
        ),
        other => io::Error::other(format!("host refused the IO operation (status {other})")),
    }
}

/// The error for a QUIC request the host cannot parse: it predates
/// `rt::quic`.
pub(crate) fn lacks_quic() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "the host lacks QUIC: its plug-rt predates rt::quic (update bmux)",
    )
}

/// One host IO object.
pub(crate) struct RemoteObject {
    table: &'static PlugRtV1,
    matched: bool,
    id: u64,
}
impl fmt::Debug for RemoteObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteObject")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl RemoteObject {
    // Used by the `rt::quic` facade only.
    #[cfg_attr(not(feature = "quic"), allow(dead_code))]
    pub(crate) const fn id(&self) -> u64 {
        self.id
    }

    /// Give up this handle without closing the host object (its new owner
    /// closes it).
    pub(crate) fn release(self) -> u64 {
        let id = self.id;
        std::mem::forget(self);
        id
    }

    pub(crate) const fn adopt(table: &'static PlugRtV1, matched: bool, id: u64) -> Self {
        Self { table, matched, id }
    }

    /// Ask the host to open `request` in `scope`. `Ok(true)` when the object
    /// is open already, `Ok(false)` when it is opening ([`Self::poll_open`]).
    pub(crate) fn open(
        table: &'static PlugRtV1,
        matched: bool,
        scope: u64,
        request: &OpenRequest,
    ) -> io::Result<(Self, bool)> {
        let mut bytes = serde_json::to_vec(request).map_err(io::Error::other)?;
        let mut id = 0;
        let mut error = RtIoError::empty();
        let status = unsafe {
            (table.io_open)(
                table.host,
                scope,
                bytes.as_ptr(),
                bytes.len(),
                &raw mut id,
                &raw mut error,
            )
        };
        if matches!(request, OpenRequest::QuicBind(_)) {
            // The request carried an endpoint secret key.
            for byte in &mut bytes {
                // SAFETY: `byte` is a valid, aligned byte of the buffer.
                unsafe { std::ptr::write_volatile(byte, 0) };
            }
        }
        match status {
            RT_READY => Ok((Self::adopt(table, matched, id), true)),
            RT_PENDING => Ok((Self::adopt(table, matched, id), false)),
            // A host from before a request kind cannot parse it.
            RT_INVALID if matches!(request.capability(), Some(super::io::HostIo::Quic)) => {
                Err(lacks_quic())
            }
            other => Err(status_error(other, &error)),
        }
    }

    /// Open and wait until the host settles the open.
    pub(crate) async fn open_settled(
        table: &'static PlugRtV1,
        matched: bool,
        scope: u64,
        request: &OpenRequest,
    ) -> io::Result<Self> {
        let (object, ready) = Self::open(table, matched, scope, request)?;
        if !ready {
            std::future::poll_fn(|cx| object.poll_open(cx)).await?;
        }
        Ok(object)
    }

    pub(crate) fn poll_open(&self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        let mut error = RtIoError::empty();
        let table = self.table;
        let status = waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
            (table.io_open_poll)(table.host, self.id, rtcx, &raw mut error)
        });
        match status {
            RT_READY => Poll::Ready(Ok(())),
            RT_PENDING => Poll::Pending,
            other => Poll::Ready(Err(status_error(other, &error))),
        }
    }

    pub(crate) fn info(&self) -> io::Result<ObjectInfo> {
        serde_json::from_slice(&self.info_bytes()?).map_err(io::Error::other)
    }

    /// The host's serialized description of the object.
    pub(crate) fn info_bytes(&self) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0_u8; 512];
        loop {
            let mut length = 0;
            let status = unsafe {
                (self.table.io_info)(
                    self.table.host,
                    self.id,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &raw mut length,
                )
            };
            match status {
                RT_READY => {
                    buffer.truncate(length);
                    return Ok(buffer);
                }
                RT_TOO_SMALL => buffer.resize(length, 0),
                other => return Err(status_error(other, &RtIoError::empty())),
            }
        }
    }

    pub(crate) fn poll_accept(&self, cx: &Context<'_>) -> Poll<io::Result<Self>> {
        let mut id = 0;
        let mut error = RtIoError::empty();
        let table = self.table;
        let status = waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
            (table.io_accept)(table.host, self.id, rtcx, &raw mut id, &raw mut error)
        });
        match status {
            RT_READY => Poll::Ready(Ok(Self::adopt(self.table, self.matched, id))),
            RT_PENDING => Poll::Pending,
            other => Poll::Ready(Err(status_error(other, &error))),
        }
    }

    pub(crate) fn poll_read(
        &self,
        cx: &Context<'_>,
        buf: &mut switchy_async::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut error = RtIoError::empty();
        let mut length = 0;
        let table = self.table;
        // SAFETY: the host only writes initialized bytes into the unfilled
        // region and reports how many it wrote.
        let unfilled = unsafe { buf.unfilled_mut() };
        let status = waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
            (table.io_read)(
                table.host,
                self.id,
                rtcx,
                unfilled.as_mut_ptr().cast(),
                unfilled.len(),
                &raw mut length,
                &raw mut error,
            )
        });
        match status {
            RT_READY => {
                let length = length.min(buf.remaining());
                // SAFETY: the host initialized `length` bytes of the region.
                unsafe { buf.assume_init(length) };
                buf.advance(length);
                Poll::Ready(Ok(()))
            }
            RT_PENDING => Poll::Pending,
            other => Poll::Ready(Err(status_error(other, &error))),
        }
    }

    pub(crate) fn poll_write(&self, cx: &Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let mut error = RtIoError::empty();
        let mut written = 0;
        let table = self.table;
        let status = waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
            (table.io_write)(
                table.host,
                self.id,
                rtcx,
                data.as_ptr(),
                data.len(),
                &raw mut written,
                &raw mut error,
            )
        });
        match status {
            RT_READY => Poll::Ready(Ok(written.min(data.len()))),
            RT_PENDING => Poll::Pending,
            other => Poll::Ready(Err(status_error(other, &error))),
        }
    }

    fn poll_unit(
        &self,
        cx: &Context<'_>,
        call: unsafe extern "C" fn(
            *const std::ffi::c_void,
            u64,
            *const super::abi::RtCx,
            *mut RtIoError,
        ) -> RtStatus,
    ) -> Poll<io::Result<()>> {
        let mut error = RtIoError::empty();
        let host = self.table.host;
        let status = waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
            call(host, self.id, rtcx, &raw mut error)
        });
        match status {
            RT_READY => Poll::Ready(Ok(())),
            RT_PENDING => Poll::Pending,
            other => Poll::Ready(Err(status_error(other, &error))),
        }
    }

    pub(crate) fn poll_flush(&self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        self.poll_unit(cx, self.table.io_flush)
    }

    pub(crate) fn poll_shutdown(&self, cx: &Context<'_>) -> Poll<io::Result<()>> {
        self.poll_unit(cx, self.table.io_shutdown)
    }

    /// Poll the child's exit; `cx = None` only checks.
    pub(crate) fn poll_wait(
        &self,
        cx: Option<&Context<'_>>,
    ) -> Poll<io::Result<std::process::ExitStatus>> {
        let mut raw = 0_i64;
        let mut error = RtIoError::empty();
        let table = self.table;
        let status = match cx {
            Some(cx) => waker::with_cx(cx.waker(), self.matched, |rtcx| unsafe {
                (table.io_wait)(table.host, self.id, rtcx, &raw mut raw, &raw mut error)
            }),
            None => unsafe {
                (table.io_wait)(
                    table.host,
                    self.id,
                    std::ptr::null(),
                    &raw mut raw,
                    &raw mut error,
                )
            },
        };
        match status {
            RT_READY => Poll::Ready(exit_status_from_raw(raw)),
            RT_PENDING => Poll::Pending,
            other => Poll::Ready(Err(status_error(other, &error))),
        }
    }

    pub(crate) fn kill(&self) -> io::Result<()> {
        let mut error = RtIoError::empty();
        match unsafe { (self.table.io_kill)(self.table.host, self.id, &raw mut error) } {
            RT_READY => Ok(()),
            other => Err(status_error(other, &error)),
        }
    }
}

impl Drop for RemoteObject {
    fn drop(&mut self) {
        unsafe { (self.table.io_close)(self.table.host, self.id) };
    }
}

/// The platform's raw wait status, as the host reported it.
pub(crate) fn exit_status_from_raw(raw: i64) -> io::Result<std::process::ExitStatus> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid raw exit status");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        i32::try_from(raw)
            .map(std::process::ExitStatus::from_raw)
            .map_err(|_| invalid())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        u32::try_from(raw)
            .map(std::process::ExitStatus::from_raw)
            .map_err(|_| invalid())
    }
}

/// The raw wait status the host reports for `status`.
pub(crate) fn exit_status_to_raw(status: std::process::ExitStatus) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        i64::from(status.into_raw())
    }
    #[cfg(windows)]
    {
        // Windows has no wait status: the raw value is the exit code, which
        // `code` always reports (as the same 32 bits, signed).
        status
            .code()
            .map_or(0, |code| i64::from(code.cast_unsigned()))
    }
}
