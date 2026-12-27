//! Which servers of `https:` are trusted: those that the system trusts. What is wrong with the
//! others is told by the codes that programs know from Node.

use std::error::Error as StdError;
use std::fmt;
use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, OtherError, SignatureScheme,
};
use rustls_platform_verifier::Verifier;

use super::network::Trouble;

/// Asks the system for the certificates it trusts.
pub type Load = fn(Arc<CryptoProvider>) -> Result<Verifier, Error>;

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl StdError for Trouble {}

/// Checks the certificates of servers. The system is asked with the first of them, so that
/// `http:` needs nothing of it.
struct Trust {
    provider: Arc<CryptoProvider>,
    load: Load,
    verifier: OnceLock<Verifier>,
}

impl fmt::Debug for Trust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Trust").finish_non_exhaustive()
    }
}

/// How connections of `https:` begin, with the certificates that `load` finds.
pub fn config(load: Load) -> Result<Arc<ClientConfig>, Error> {
    let provider = Arc::new(ring::default_provider());
    let trust = Trust {
        provider: Arc::clone(&provider),
        load,
        verifier: OnceLock::new(),
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(trust))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn refused(kind: &'static str, text: impl Into<String>) -> Error {
    let trouble = Trouble::new(kind, text);
    Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(trouble))))
}

/// What [`refused`] made `error` of.
pub fn trouble(error: &Error) -> Option<Trouble> {
    match error {
        Error::InvalidCertificate(CertificateError::Other(OtherError(error))) => {
            error.downcast_ref::<Trouble>().cloned()
        }
        _ => None,
    }
}

impl Trust {
    fn verifier(&self) -> Result<&Verifier, Error> {
        if let Some(verifier) = self.verifier.get() {
            return Ok(verifier);
        }
        let verifier = (self.load)(Arc::clone(&self.provider)).map_err(|error| match error {
            Error::General(why) => refused("roots", why),
            error => refused("roots", error.to_string()),
        })?;
        Ok(self.verifier.get_or_init(|| verifier))
    }
}

impl ServerCertVerifier for Trust {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.verifier()?
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|error| {
                code(&error, end_entity, intermediates)
                    .map_or(error, |code| refused("certificate", code))
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// What Node calls `error`, which `leaf` and the certificates sent with it led to.
fn code(
    error: &Error,
    leaf: &CertificateDer<'_>,
    others: &[CertificateDer<'_>],
) -> Option<&'static str> {
    let Error::InvalidCertificate(error) = error else {
        return None;
    };
    Some(match error {
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "CERT_HAS_EXPIRED",
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "CERT_NOT_YET_VALID"
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "ERR_TLS_CERT_ALTNAME_INVALID"
        }
        CertificateError::Revoked => "CERT_REVOKED",
        CertificateError::BadSignature => "CERT_SIGNATURE_FAILURE",
        // The second is also what a certificate that may sign others gets as that of a server.
        CertificateError::UnknownIssuer | CertificateError::Other(_) if is_own_issuer(leaf) => {
            "DEPTH_ZERO_SELF_SIGNED_CERT"
        }
        CertificateError::UnknownIssuer if others.iter().any(|cert| is_own_issuer(cert)) => {
            "SELF_SIGNED_CERT_IN_CHAIN"
        }
        CertificateError::UnknownIssuer if others.is_empty() => "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
        CertificateError::UnknownIssuer => "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
        _ => return None,
    })
}

/// Whether a certificate names itself as its issuer.
fn is_own_issuer(cert: &[u8]) -> bool {
    issuer_and_subject(cert).is_some_and(|(issuer, subject)| issuer == subject)
}

fn issuer_and_subject(mut cert: &[u8]) -> Option<(&[u8], &[u8])> {
    let (_, mut signed) = element(&mut cert)?;
    let (_, mut fields) = element(&mut signed)?;
    // The version is there or not; then the serial number.
    if element(&mut fields)?.0 == 0xa0 {
        element(&mut fields)?;
    }
    let _algorithm = element(&mut fields)?;
    let (_, issuer) = element(&mut fields)?;
    let _validity = element(&mut fields)?;
    let (_, subject) = element(&mut fields)?;
    Some((issuer, subject))
}

/// Takes the first DER element of `rest`: its tag and content.
fn element<'a>(rest: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let (&[tag, first], mut after) = rest.split_first_chunk()?;
    let mut length = usize::from(first);
    if first >= 0x80 {
        let size = usize::from(first & 0x7f);
        if !(1..=4).contains(&size) {
            return None;
        }
        let (bytes, more) = after.split_at_checked(size)?;
        length = bytes
            .iter()
            .fold(0, |length, byte| (length << 8) | usize::from(*byte));
        after = more;
    }
    let (content, after) = after.split_at_checked(length)?;
    *rest = after;
    Some((tag, content))
}

#[cfg(test)]
#[allow(clippy::disallowed_types)] // The servers of tests.
pub mod tests {
    use super::{element, is_own_issuer};
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, date_time_ymd,
    };
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection, StreamOwned};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A certificate and what signs with it.
    pub struct Signed {
        pub cert: CertificateDer<'static>,
        params: CertificateParams,
        key: KeyPair,
    }

    fn params(name: &str, is_ca: bool) -> CertificateParams {
        let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        if is_ca {
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        }
        params
    }

    fn sign(params: CertificateParams, by: Option<&Signed>) -> Signed {
        let key = KeyPair::generate().unwrap();
        let cert = by.map_or_else(
            || params.self_signed(&key).unwrap(),
            |by| {
                let issuer = Issuer::from_params(&by.params, &by.key);
                params.signed_by(&key, &issuer).unwrap()
            },
        );
        Signed {
            cert: cert.der().clone(),
            params,
            key,
        }
    }

    /// Answers one request with "hello", and gives its address.
    pub fn serve(leaf: &Signed, others: &[&Signed]) -> String {
        let chain = std::iter::once(leaf).chain(others.iter().copied());
        let chain = chain.map(|one| one.cert.clone()).collect();
        let key = PrivatePkcs8KeyDer::from(leaf.key.serialize_der());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key.into())
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let tls = ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = StreamOwned::new(tls, stream);
            if stream.read(&mut [0; 1000]).is_ok_and(|size| size > 0) {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
                let _ = stream.read(&mut [0; 1000]);
            }
        });
        url
    }

    pub fn root(name: &str) -> Signed {
        sign(params(name, true), None)
    }

    /// The servers of the table in Node's words, below `root`: with it trusted, and without.
    pub fn servers(root: &Signed) -> Vec<(&'static str, String, &'static str, &'static str)> {
        let own = sign(params("own", false), None);
        let own_ca = sign(params("own", true), None);
        let middle = sign(params("middle", true), Some(root));
        let leaf = sign(params("leaf", false), Some(&middle));
        let mut other = params("other", false);
        other.subject_alt_names = vec![rcgen::SanType::DnsName("other.test".try_into().unwrap())];
        let mut old = params("old", false);
        (old.not_before, old.not_after) = (date_time_ymd(2019, 1, 1), date_time_ymd(2020, 1, 1));
        let mut early = params("early", false);
        (early.not_before, early.not_after) =
            (date_time_ymd(2200, 1, 1), date_time_ymd(2201, 1, 1));
        let [other, old, early] = [other, old, early].map(|params| sign(params, Some(root)));
        let zero = "DEPTH_ZERO_SELF_SIGNED_CERT";
        let first = "UNABLE_TO_VERIFY_LEAF_SIGNATURE";
        let (expired, not_yet) = ("CERT_HAS_EXPIRED", "CERT_NOT_YET_VALID");
        let in_chain = "SELF_SIGNED_CERT_IN_CHAIN";
        vec![
            ("own", serve(&own, &[]), zero, zero),
            ("own ca", serve(&own_ca, &[]), zero, zero),
            ("leaf alone", serve(&leaf, &[]), first, first),
            (
                "chain",
                serve(&leaf, &[&middle]),
                "",
                "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
            ),
            ("all", serve(&leaf, &[&middle, root]), "", in_chain),
            (
                "other name",
                serve(&other, &[]),
                "ERR_TLS_CERT_ALTNAME_INVALID",
                first,
            ),
            ("old", serve(&old, &[]), expired, expired),
            ("early", serve(&early, &[]), not_yet, not_yet),
        ]
    }

    #[test]
    fn broken_certificates_have_no_names() {
        let own = sign(params("own", false), None);
        let whole: &[u8] = &own.cert;
        assert!(is_own_issuer(whole));
        for end in 0..whole.len() {
            assert!(!is_own_issuer(&whole[..end]));
        }
        for at in 0..whole.len() {
            for byte in [0, 0x7f, 0x80, 0x84, 0xff] {
                let mut broken = whole.to_vec();
                broken[at] = byte;
                is_own_issuer(&broken);
            }
        }
        let mut long: &[u8] = &[0x30, 0x84, 0xff, 0xff, 0xff, 0xff, 1];
        assert_eq!(element(&mut long), None);
    }
}
