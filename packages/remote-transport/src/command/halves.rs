//! A stream's two halves, for tasks that read and write it at once.
//!
//! As `switchy_async::io::split`, but behind a lock the simulator knows: a
//! forwarded stream counts its bytes in atomics, where another simulated task
//! may get its turn. If that one waited for a plain lock, it would wait forever.
use bmux_plugin_runtime::rt::io::Duplex;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use switchy_async::io::{AsyncRead, AsyncWrite, ReadBuf};
use switchy_thread::sync::{Arc, Mutex, PoisonError};

/// Reads the stream. It stays open until both halves are gone.
pub struct Reading<S>(Arc<Mutex<S>>);

/// Writes the stream.
pub struct Writing<S>(Arc<Mutex<S>>);

pub fn split<S: Duplex>(stream: S) -> (Reading<S>, Writing<S>) {
    let stream = Arc::new(Mutex::new(stream));
    (Reading(Arc::clone(&stream)), Writing(stream))
}

fn with<S: Unpin, T>(stream: &Mutex<S>, poll: impl FnOnce(Pin<&mut S>) -> T) -> T {
    let mut stream = stream.lock().unwrap_or_else(PoisonError::into_inner);
    poll(Pin::new(&mut *stream))
}

impl<S: Duplex> AsyncRead for Reading<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        with(&self.0, |stream| stream.poll_read(cx, buffer))
    }
}

impl<S: Duplex> AsyncWrite for Writing<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        with(&self.0, |stream| stream.poll_write(cx, bytes))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        with(&self.0, |stream| stream.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        with(&self.0, |stream| stream.poll_shutdown(cx))
    }
}
