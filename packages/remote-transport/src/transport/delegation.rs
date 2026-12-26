//! Session delegation, the `bmux/session/2` admission.
//!
//! Every connecting process has an endpoint key of its own. A relay serves one
//! connection per endpoint id: two processes sharing the device key as their
//! endpoint key (two attaches to two hosts, say) would keep displacing each
//! other there, and each displaced connection goes silent until it times out.
//!
//! The device key proves the device instead. On a new `bmux/session/2`
//! connection the device opens one stream and sends a [`Delegation`]: the device
//! key, signing the host key and this connection's endpoint key (which the QUIC
//! handshake has proven). The host admits the connection as that device, or
//! closes it with the same refusal codes as `bmux/session/1`, and answers an
//! admitted one with [`ACCEPTED`] before serving its bmux streams.
//!
//! ```text
//! device -> host  version (1) | device key (32) | signature (64), then finish
//! host -> device  ACCEPTED, then finish            (or the connection closes)
//! ```
use bmux_error::{Context, Result, ensure};
use bmux_plugin_runtime::rt::{self, quic};
use std::time::Duration;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Wire version of the delegation.
const VERSION: u8 = 1;
/// The signed message starts with this, so a device signature over it means
/// nothing anywhere else.
const DOMAIN: &[u8] = b"bmux/session/2 delegation\0";
/// Bytes of an encoded delegation.
const LENGTH: usize = 1 + 32 + 64;
/// The host's answer to an admitted delegation.
pub const ACCEPTED: u8 = 1;
/// How long the device waits to be admitted.
const ADMISSION_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the host waits for the delegation.
///
/// A device sends it as soon as the handshake completes, so it arrives within a
/// round trip or two; the wait holds one of the host's few handshake slots, so
/// a peer that completes the QUIC handshake and then sends nothing is dropped
/// soon.
pub const RECEIVE_TIMEOUT: Duration = Duration::from_secs(3);

/// The device key vouching for one connection's endpoint key, to one host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegation {
    pub device: quic::PublicKey,
    signature: quic::Signature,
}

/// What the device key signs: the host and the connection's endpoint key.
fn message(host: &quic::PublicKey, endpoint: &quic::PublicKey) -> Vec<u8> {
    let mut message = Vec::with_capacity(DOMAIN.len() + 64);
    message.extend_from_slice(DOMAIN);
    message.extend_from_slice(host.as_bytes());
    message.extend_from_slice(endpoint.as_bytes());
    message
}

impl Delegation {
    /// `device` vouching for `endpoint` to `host`.
    #[must_use]
    pub fn sign(
        device: &quic::SecretKey,
        host: &quic::PublicKey,
        endpoint: &quic::PublicKey,
    ) -> Self {
        Self {
            device: device.public(),
            signature: device.sign(&message(host, endpoint)),
        }
    }

    /// The device, when this delegation is its signature for `endpoint` to
    /// `host`.
    ///
    /// # Errors
    /// Fails when the signature does not check.
    pub fn verify(
        &self,
        host: &quic::PublicKey,
        endpoint: &quic::PublicKey,
    ) -> Result<quic::PublicKey> {
        self.device
            .verify(&message(host, endpoint), &self.signature)
            .map_err(|_| bmux_error::err!("invalid session delegation"))?;
        Ok(self.device)
    }

    #[must_use]
    pub fn encode(&self) -> [u8; LENGTH] {
        let mut bytes = [0; LENGTH];
        bytes[0] = VERSION;
        bytes[1..33].copy_from_slice(self.device.as_bytes());
        bytes[33..].copy_from_slice(&self.signature.to_bytes());
        bytes
    }

    /// # Errors
    /// Fails on another version or an invalid device key.
    pub fn decode(bytes: &[u8; LENGTH]) -> Result<Self> {
        ensure!(
            bytes[0] == VERSION,
            "unsupported session delegation version"
        );
        let mut device = [0; 32];
        device.copy_from_slice(&bytes[1..33]);
        let mut signature = [0; 64];
        signature.copy_from_slice(&bytes[33..]);
        Ok(Self {
            device: quic::PublicKey::from_bytes(&device)
                .map_err(|_| bmux_error::err!("invalid session delegation"))?,
            signature: quic::Signature::from_bytes(&signature),
        })
    }
}

/// The device's half: vouch for `connection` (dialed to `host` from the
/// endpoint `endpoint`) with `device`, and wait for the host to admit it.
///
/// # Errors
/// Fails when the stream fails or the host closes the connection instead of
/// admitting it (the caller reads the refusal from the close).
pub async fn present(
    connection: &quic::Connection,
    device: &quic::SecretKey,
    host: &quic::PublicKey,
    endpoint: &quic::PublicKey,
) -> Result<()> {
    let exchange = async {
        let (send, recv) = connection.open_bi().await?;
        present_on(send, recv, device, host, endpoint).await
    };
    rt::time::timeout(ADMISSION_TIMEOUT, exchange)
        .await
        .context("the host did not admit the session in time")?
}

/// [`present`] on a stream the caller opened first on its connection (a
/// link channel's, say, whose session is not a [`quic::Connection`]).
/// The caller bounds how long it waits.
///
/// # Errors
/// Fails when the stream fails or the host does not answer [`ACCEPTED`].
pub async fn present_on<S, R>(
    mut send: S,
    mut recv: R,
    device: &quic::SecretKey,
    host: &quic::PublicKey,
    endpoint: &quic::PublicKey,
) -> Result<()>
where
    S: switchy_async::io::AsyncWrite + Unpin,
    R: switchy_async::io::AsyncRead + Unpin,
{
    let delegation = Delegation::sign(device, host, endpoint);
    send.write_all(&delegation.encode()).await?;
    // Shutting a stream's writing down finishes it.
    send.shutdown().await?;
    // Read to the end, so the stream is fully closed and stops counting
    // against the connection's stream limit.
    let mut answer = Vec::with_capacity(1);
    (&mut recv).take(2).read_to_end(&mut answer).await?;
    ensure!(answer == [ACCEPTED], "the host did not admit the session");
    Ok(())
}

/// How long the device waits to be admitted on a link channel (see
/// [`present_on`]).
#[must_use]
pub const fn admission_timeout() -> Duration {
    ADMISSION_TIMEOUT
}

/// Why no device could be read from a connection ([`receive`]).
#[derive(Debug)]
pub enum NotReceived {
    /// No delegation arrived whole in time: the peer may well be a paired
    /// device on a slow or lossy path, so it is told to try again
    /// ([`close::LATE`](super::close::LATE)), never that it is not paired.
    Late(bmux_error::Error),
    /// What arrived is malformed or forged.
    Invalid(bmux_error::Error),
}

impl NotReceived {
    /// How to close the connection: the code and reason.
    #[must_use]
    pub const fn close(&self) -> (u32, &'static [u8]) {
        match self {
            Self::Late(_) => (super::close::LATE, b"no session delegation in time"),
            Self::Invalid(_) => (super::close::NOT_PAIRED, b"invalid session delegation"),
        }
    }
}

impl std::fmt::Display for NotReceived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Late(error) => write!(f, "no session delegation in time: {error:#}"),
            Self::Invalid(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for NotReceived {}

/// The host's half: the device `connection` (accepted as `host`) speaks for,
/// plus the stream to answer it on once admitted.
///
/// # Errors
/// Fails on a delegation that does not arrive in time, or is malformed or
/// forged.
pub async fn receive(
    connection: &quic::Connection,
    host: &quic::PublicKey,
) -> std::result::Result<(quic::PublicKey, quic::SendStream), NotReceived> {
    let exchange = async {
        let (send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(|error| NotReceived::Late(error.into()))?;
        let mut bytes = [0; LENGTH];
        recv.read_exact(&mut bytes)
            .await
            .map_err(|error| NotReceived::Late(error.into()))?;
        // Nothing may follow; reading the end closes this half of the stream.
        match recv.read_to_end(0).await {
            Ok(rest) if rest.is_empty() => {}
            Err(error) if connection.close_reason().is_some() => {
                return Err(NotReceived::Late(error.into()));
            }
            _ => {
                return Err(NotReceived::Invalid(bmux_error::err!(
                    "malformed session delegation"
                )));
            }
        }
        let device = Delegation::decode(&bytes)
            .and_then(|delegation| delegation.verify(host, &connection.remote_id()))
            .map_err(NotReceived::Invalid)?;
        Ok((device, send))
    };
    rt::time::timeout(RECEIVE_TIMEOUT, exchange)
        .await
        .unwrap_or_else(|_| {
            Err(NotReceived::Late(bmux_error::err!(
                "session delegation timed out"
            )))
        })
}

/// Tell an admitted device so (the stream from [`receive`]).
pub async fn admit(mut send: quic::SendStream) {
    if send.write_all(&[ACCEPTED]).await.is_ok() {
        let _ = send.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delegation_checks_only_for_its_host_and_endpoint() {
        let device = quic::SecretKey::generate();
        let host = quic::SecretKey::generate().public();
        let endpoint = quic::SecretKey::generate().public();
        let delegation = Delegation::sign(&device, &host, &endpoint);
        let decoded = Delegation::decode(&delegation.encode()).unwrap();
        assert_eq!(decoded, delegation);
        assert_eq!(decoded.verify(&host, &endpoint).unwrap(), device.public());
        let other = quic::SecretKey::generate().public();
        assert!(decoded.verify(&other, &endpoint).is_err(), "another host");
        assert!(decoded.verify(&host, &other).is_err(), "another endpoint");
    }

    #[test]
    fn a_tampered_or_unknown_delegation_is_rejected() {
        let device = quic::SecretKey::generate();
        let host = quic::SecretKey::generate().public();
        let endpoint = quic::SecretKey::generate().public();
        let mut bytes = Delegation::sign(&device, &host, &endpoint).encode();
        bytes[0] = 2;
        assert!(Delegation::decode(&bytes).is_err(), "unknown version");
        bytes[0] = VERSION;
        // Claim another device for the same signature.
        let impostor = quic::SecretKey::generate().public();
        bytes[1..33].copy_from_slice(impostor.as_bytes());
        assert!(
            Delegation::decode(&bytes)
                .and_then(|delegation| delegation.verify(&host, &endpoint))
                .is_err()
        );
    }
}
