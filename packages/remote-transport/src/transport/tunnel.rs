//! One forwarded stream offered to a local program as a loopback TCP port.
//!
//! [`offer`] binds an ephemeral port on `127.0.0.1` for a stream already
//! opened with [`super::forward::open`], and returns the port, a random token,
//! and the relay to run: `switchy_connect`'s
//! ([`switchy_connect::forward::tunnel::offer`]). The relay accepts one
//! connection; its first [`TOKEN_LEN`] bytes must be the token (another
//! local process that finds the port gets nothing), then bytes are copied
//! both ways until either side closes. A port nobody connects to within the
//! wait closes, and so does the stream.
//!
//! Opening the stream before the port exists means a caller hears the
//! host's refusal (no such target, not allowed) as an answer, not as a
//! connection that closes.
use super::forward::ForwardStream;
use async_trait::async_trait;
use bmux_error::{Context, Result};
use bmux_plugin_runtime::rt;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

pub use switchy_connect::forward::tunnel::{Offer, TOKEN_LEN};

/// A loopback port bound through the host runtime (in a dynamic plugin, by
/// the host, under the calling scope's `tcp-listen` grant).
struct Loopback(rt::net::TcpListener);

#[async_trait]
impl switchy_connect::forward::tunnel::Listener for Loopback {
    type Stream = rt::net::TcpStream;

    async fn accept(&self) -> std::io::Result<rt::net::TcpStream> {
        self.0.accept().await.map(|(stream, _)| stream)
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

/// Offer `stream` on a fresh loopback port for `wait`.
///
/// Returns the offer and the relay, which the caller spawns; the relay ends
/// when the connection ends, or after `wait` without a connection that sent
/// the token.
///
/// # Errors
///
/// Fails when no loopback port can be bound (the calling scope needs the
/// `tcp-listen` host IO grant) or no secure randomness is available for the
/// token.
pub async fn offer(
    stream: ForwardStream,
    wait: Duration,
) -> Result<(Offer, impl Future<Output = ()> + Send + 'static)> {
    let listener = rt::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("bind a loopback tunnel port")?;
    let (offer, relay) = switchy_connect::forward::tunnel::offer(Loopback(listener), stream, wait)
        .map_err(bmux_error::Error::new)?;
    let relay = async move {
        if let Err(error) = relay.await {
            switchy_log::debug!(error = %error, "remote.tunnel.ended");
        }
    };
    Ok((offer, relay))
}

// Not in simulator builds: its tests use real sockets (`cargo sim remote` runs this code there).
#[cfg(all(test, not(feature = "simulator")))]
mod tests {
    use super::*;
    use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};
    use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// Bind a loopback listener in a scope granted `tcp-listen`.
    async fn bind_loopback() -> rt::net::TcpListener {
        bmux_plugin_runtime::background::BackgroundTasks::new()
            .with_host_io(HostIoSet::NONE.with(HostIo::TcpListen))
            .scoped(rt::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap()
    }

    /// A forward stream's stand-in: the far half of an in-memory pipe.
    async fn relay_over_pipe(
        wait: Duration,
    ) -> (Offer, tokio::task::JoinHandle<()>, tokio::io::DuplexStream) {
        let (near, far) = tokio::io::duplex(1024);
        let listener = bind_loopback().await;
        let (offer, relay) =
            switchy_connect::forward::tunnel::offer(Loopback(listener), near, wait).unwrap();
        let task = tokio::spawn(async move {
            let _ = relay.await;
        });
        (offer, task, far)
    }

    #[tokio::test]
    async fn the_connection_with_the_token_is_relayed() {
        let (offer, task, mut far) = relay_over_pipe(Duration::from_secs(5)).await;
        // A stranger without the token gets nothing.
        let mut stranger = tokio::net::TcpStream::connect(offer.address).await.unwrap();
        stranger.write_all(&[0; TOKEN_LEN]).await.unwrap();
        let mut buffer = [0; 1];
        assert_eq!(stranger.read(&mut buffer).await.unwrap(), 0);

        let mut client = tokio::net::TcpStream::connect(offer.address).await.unwrap();
        client.write_all(&offer.token).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut got = [0; 4];
        far.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
        far.write_all(b"pong").await.unwrap();
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"pong");
        drop(client);
        drop(far);
        task.await.unwrap();
        // One connection only: the port is gone.
        assert!(tokio::net::TcpStream::connect(offer.address).await.is_err());
    }

    #[tokio::test]
    async fn an_unused_offer_closes() {
        let (offer, task, _far) = relay_over_pipe(Duration::from_millis(100)).await;
        task.await.unwrap();
        assert!(tokio::net::TcpStream::connect(offer.address).await.is_err());
    }
}
