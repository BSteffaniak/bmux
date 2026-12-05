//! One forwarded stream offered to a local program as a loopback TCP port.
//!
//! [`offer`] binds an ephemeral port on `127.0.0.1` for a stream already
//! opened with [`super::forward::open`], and returns the port, a random token,
//! and the relay to run. The relay accepts one connection; its first
//! [`TOKEN_LEN`] bytes must be the token (another local process that finds
//! the port gets nothing), then bytes are copied both ways until either side
//! closes. A port nobody connects to within the wait closes, and so does the
//! stream.
//!
//! Opening the stream before the port exists means a caller hears the
//! host's refusal (no such target, not allowed) as an answer, not as a
//! connection that closes.
use super::forward::ForwardStream;
use bmux_error::{Context, Result};
use bmux_plugin_runtime::rt;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Bytes of the token a connection must send first.
pub const TOKEN_LEN: usize = 16;

/// How long the relay waits for the token once a connection is accepted.
const TOKEN_WAIT: Duration = Duration::from_secs(5);

/// Where to connect, once, and what to send first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub address: SocketAddr,
    pub token: [u8; TOKEN_LEN],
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
    let mut token = [0; TOKEN_LEN];
    switchy_random::os_fill_bytes(&mut token)
        .map_err(|_| bmux_error::err!("no secure randomness for a tunnel token"))?;
    let listener = rt::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("bind a loopback tunnel port")?;
    let address = listener.local_addr()?;
    let relay = async move {
        if let Err(error) = relay(listener, stream, token, wait).await {
            switchy_log::debug!(error = %format!("{error:#}"), "remote.tunnel.ended");
        }
    };
    Ok((Offer { address, token }, relay))
}

async fn relay<S>(
    listener: rt::net::TcpListener,
    stream: S,
    token: [u8; TOKEN_LEN],
    wait: Duration,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let deadline = rt::time::Instant::now() + wait;
    let mut client = loop {
        let (mut client, _) = rt::time::timeout_at(deadline, listener.accept())
            .await
            .context("nobody connected to the tunnel")??;
        let mut sent = [0; TOKEN_LEN];
        let read = rt::time::timeout(TOKEN_WAIT, client.read_exact(&mut sent)).await;
        // Compare every byte, so timing says nothing about a wrong token.
        let matches = sent
            .iter()
            .zip(token)
            .fold(0, |differ, (a, b)| differ | (a ^ b))
            == 0;
        if matches!(read, Ok(Ok(_))) && matches {
            break client;
        }
        // A stranger, or a connection that never sent the token: keep
        // waiting for the one that does.
    };
    // The port served its one connection.
    drop(listener);
    join(&mut client, stream).await.context("tunnel")
}

/// Copy both ways between `client` and `stream` until both directions
/// ended; finishing one direction shuts down writing on the other side.
async fn join<S>(client: &mut rt::net::TcpStream, stream: S) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut from_client, mut to_client) = switchy_async::io::split(client);
    let (mut from_stream, mut to_stream) = switchy_async::io::split(stream);
    let outbound = async {
        switchy_async::io::copy(&mut from_client, &mut to_stream).await?;
        to_stream.shutdown().await
    };
    let inbound = async {
        switchy_async::io::copy(&mut from_stream, &mut to_client).await?;
        to_client.shutdown().await
    };
    switchy_async::try_join!(outbound, inbound).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_runtime::rt::io::{HostIo, HostIoSet};

    /// Bind a loopback listener in a scope granted `tcp-listen`.
    async fn bind_loopback() -> rt::net::TcpListener {
        bmux_plugin_runtime::background::BackgroundTasks::new()
            .with_host_io(HostIoSet::NONE.with(HostIo::TcpListen))
            .scoped(rt::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap()
    }

    /// A forward stream's stand-in: the far half of an in-memory pipe, joined
    /// the way [`ForwardStream`] joins a QUIC stream's halves.
    async fn relay_over_pipe(
        wait: Duration,
    ) -> (Offer, tokio::task::JoinHandle<()>, tokio::io::DuplexStream) {
        let (near, far) = tokio::io::duplex(1024);
        let listener = bind_loopback().await;
        let address = listener.local_addr().unwrap();
        let token = [7; TOKEN_LEN];
        let task = tokio::spawn(async move {
            let _ = relay(listener, near, token, wait).await;
        });
        (Offer { address, token }, task, far)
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
