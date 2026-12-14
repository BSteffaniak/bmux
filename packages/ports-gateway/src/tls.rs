//! HTTP and HTTPS on one port.
//!
//! A TLS connection's first byte is a handshake record (`0x16`), which no
//! HTTP request starts with, so [`serve_any`] reads one byte, hands it back
//! ([`Prefixed`]), and serves the connection as HTTPS (through
//! `switchy_rustls`, with the embedder's server configuration) or as HTTP.
//! Either way the request's `Host` header routes it, and the page links use
//! the scheme the client spoke.
use crate::{HEAD_TIMEOUT, Listening, Router, Stream, serve_by, within};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};
use switchy_async::time::Instant;

/// The first byte of a TLS handshake record.
const HANDSHAKE: u8 = 0x16;

/// A stream that yields `prefix` before the rest of `inner`: bytes already
/// read to decide what the connection is, given back.
pub struct Prefixed<S> {
    prefix: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S> Prefixed<S> {
    pub const fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            at: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.at < this.prefix.len() {
            let rest = &this.prefix[this.at..];
            let taken = rest.len().min(buf.remaining());
            buf.put_slice(&rest[..taken]);
            this.at += taken;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Serve one client connection on a port that speaks both HTTP and, when
/// `tls` is given, HTTPS: see [`serve`] (`peer` is where the connection
/// came from).
///
/// # Errors
///
/// As [`serve`], and fails when a TLS handshake fails (a client that
/// doesn't trust the certificate, say).
pub async fn serve_any<C: Stream>(
    mut client: C,
    router: &dyn Router,
    port: u16,
    tls: Option<&Arc<rustls::ServerConfig>>,
    peer: Option<SocketAddr>,
) -> io::Result<()> {
    let deadline = Instant::now() + HEAD_TIMEOUT;
    let mut first = [0; 1];
    if within(deadline, client.read(&mut first)).await?? == 0 {
        return Ok(());
    }
    let client = Prefixed::new(first.to_vec(), client);
    match tls {
        Some(config) if first[0] == HANDSHAKE => {
            let stream =
                within(deadline, switchy_rustls::accept(Arc::clone(config), client)).await??;
            serve_by(
                stream,
                router,
                Listening { port, secure: true },
                peer,
                deadline,
            )
            .await
        }
        _ => {
            serve_by(
                client,
                router,
                Listening {
                    port,
                    secure: false,
                },
                peer,
                deadline,
            )
            .await
        }
    }
}
