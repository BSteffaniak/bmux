//! Who is trusted: servers that the system trusts, or whom certificates of the script vouch for.
//! What is wrong with others is told by the codes that programs know from Node.

use std::error::Error as StdError;
use std::fmt;
use std::sync::{Arc, LazyLock, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::{ParsedCertificate, WebPkiClientVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, OtherError, RootCertStore,
    SignatureScheme,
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
pub struct Trust {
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
    let trust = Trust::new(Arc::clone(&provider), load);
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(trust))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// An error that tells of itself by [`trouble`].
pub fn refused(kind: &'static str, text: impl Into<String>) -> Error {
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

/// Those that the user names besides the system's, as for Node; or why they are no use. They are
/// read once for all connections.
static EXTRA: LazyLock<Result<Option<Voucher>, String>> = LazyLock::new(|| {
    let Some((file, bytes)) = super::os::extra_certificates() else {
        return Ok(None);
    };
    let bytes = bytes.map_err(|error| error.to_string());
    let voucher = bytes.and_then(|bytes| {
        let certs = CertificateDer::pem_slice_iter(&bytes).flatten().collect();
        let voucher = Voucher::new(Arc::new(ring::default_provider()), certs);
        if voucher.roots.is_empty() {
            return Err("there is no certificate in it that can be used".to_string());
        }
        Ok(Some(voucher))
    });
    voucher.map_err(|why| {
        let file = file.display();
        format!("Ignoring extra certs from `{file}`, load failed: {why}")
    })
});

/// What to tell the user if the file that `NODE_EXTRA_CA_CERTS` names is no use.
pub fn extra_problem() -> Option<&'static str> {
    EXTRA.as_ref().err().map(String::as_str)
}

/// What the certificates in that file say of a server; `None` if they do not know who signed its
/// certificate.
fn extra(
    leaf: &CertificateDer<'_>,
    others: &[CertificateDer<'_>],
    name: Option<&ServerName<'_>>,
    now: UnixTime,
) -> Option<Result<(), Error>> {
    let voucher = EXTRA.as_ref().ok()?.as_ref()?;
    let result = voucher.server(leaf, others, name, now);
    (result.is_ok() || is_of_name(&result)).then_some(result)
}

/// The system, for all contexts of scripts: its certificates are read once.
static SYSTEM: LazyLock<Trust> =
    LazyLock::new(|| Trust::new(Arc::new(ring::default_provider()), Verifier::new));

impl Trust {
    const fn new(provider: Arc<CryptoProvider>, load: Load) -> Self {
        Self {
            provider,
            load,
            verifier: OnceLock::new(),
        }
    }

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
        let result = match extra(end_entity, intermediates, Some(server_name), now) {
            Some(result) => result.map(|()| ServerCertVerified::assertion()),
            None => self.verifier()?.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            ),
        };
        result.map_err(|error| {
            code(&error, end_entity, intermediates, now)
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

/// The system checks who signed a certificate before it looks for the name in it.
const NAME_IS_LAST: bool = !cfg!(any(windows, target_vendor = "apple", target_os = "android"));

/// Whom a script trusts.
pub enum Check {
    System(&'static Trust),
    /// These, and those they vouch for.
    Only(Voucher),
}

/// Certificates that vouch for others, and for themselves if they sign themselves.
pub struct Voucher {
    provider: Arc<CryptoProvider>,
    certs: Vec<CertificateDer<'static>>,
    roots: Arc<RootCertStore>,
}

impl Voucher {
    fn new(provider: Arc<CryptoProvider>, certs: Vec<CertificateDer<'static>>) -> Self {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(certs.iter().cloned());
        Self {
            provider,
            certs,
            roots: Arc::new(roots),
        }
    }

    /// Whether `leaf` needs nobody else, as for Node.
    fn has(&self, leaf: &CertificateDer<'_>) -> bool {
        is_own_issuer(leaf) && self.certs.contains(leaf)
    }

    /// Checks the certificate of a server, which has to be for `name` if there is one.
    fn server(
        &self,
        leaf: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        name: Option<&ServerName<'_>>,
        now: UnixTime,
    ) -> Result<(), Error> {
        let parsed = ParsedCertificate::try_from(leaf)?;
        if self.has(leaf) {
            in_time(leaf, now)?;
        } else {
            let algorithms = self.provider.signature_verification_algorithms.all;
            verify_server_cert_signed_by_trust_anchor(
                &parsed,
                &self.roots,
                others,
                now,
                algorithms,
            )?;
        }
        name.map_or(Ok(()), |name| verify_server_name(&parsed, name))
    }

    fn client(
        &self,
        leaf: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<(), Error> {
        if self.has(leaf) {
            return in_time(leaf, now);
        }
        let (roots, provider) = (Arc::clone(&self.roots), Arc::clone(&self.provider));
        WebPkiClientVerifier::builder_with_provider(roots, provider)
            .build()
            .map_err(|_| Error::from(CertificateError::UnknownIssuer))?
            .verify_client_cert(leaf, others, now)
            .map(drop)
    }
}

impl Check {
    pub fn system() -> Self {
        Self::System(&SYSTEM)
    }

    pub fn only(provider: Arc<CryptoProvider>, certs: Vec<CertificateDer<'static>>) -> Self {
        Self::Only(Voucher::new(provider, certs))
    }

    /// What is wrong with the certificate of a server, which has to be for `name` if there is one.
    ///
    /// # Errors
    ///
    /// If the system does not say whom it trusts.
    pub fn server(
        &self,
        leaf: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        host: &ServerName<'_>,
        name: Option<&ServerName<'_>>,
        now: UnixTime,
    ) -> Result<Option<&'static str>, Error> {
        let result = match self {
            Self::System(trust) => {
                if let Some(result) = extra(leaf, others, name, now) {
                    result
                } else {
                    let result = trust
                        .verifier()?
                        .verify_server_cert(leaf, others, host, &[], now)
                        .map(drop);
                    if name.is_none() && NAME_IS_LAST && is_of_name(&result) {
                        Ok(())
                    } else {
                        result
                    }
                }
            }
            Self::Only(voucher) => voucher.server(leaf, others, name, now),
        };
        Ok(told(result, leaf, others, now))
    }

    /// What is wrong with the certificates of a client. The system vouches for none.
    pub fn client(&self, chain: &[CertificateDer<'_>], now: UnixTime) -> Option<&'static str> {
        let (leaf, others) = chain.split_first()?;
        let result = match self {
            Self::System(_) => Err(CertificateError::UnknownIssuer.into()),
            Self::Only(voucher) => voucher.client(leaf, others, now),
        };
        told(result, leaf, others, now)
    }
}

/// Whether a certificate is good, but for others.
const fn is_of_name(result: &Result<(), Error>) -> bool {
    matches!(
        result,
        Err(Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
        ))
    )
}

/// The code for what is wrong. Nothing that is wrong is without one.
fn told(
    result: Result<(), Error>,
    leaf: &CertificateDer<'_>,
    others: &[CertificateDer<'_>],
    now: UnixTime,
) -> Option<&'static str> {
    let error = result.err()?;
    Some(code(&error, leaf, others, now).unwrap_or("CERT_REJECTED"))
}

/// Whether a certificate is good now, as far as time goes.
fn in_time(cert: &[u8], now: UnixTime) -> Result<(), Error> {
    let [from, to] = validity(cert).ok_or(CertificateError::BadEncoding)?;
    if now.as_secs() < from {
        return Err(CertificateError::NotValidYet.into());
    }
    if now.as_secs() > to {
        return Err(CertificateError::Expired.into());
    }
    Ok(())
}

/// Whether the time of one of the certificates is still to come, and that of none is over.
/// (Windows has one error for both.)
fn is_early(leaf: &CertificateDer<'_>, others: &[CertificateDer<'_>], now: UnixTime) -> bool {
    let mut times = std::iter::once(leaf)
        .chain(others)
        .map(|cert| in_time(cert, now));
    let is = |time: &Result<(), Error>, wrong| matches!(time, Err(Error::InvalidCertificate(error)) if *error == wrong);
    let mut found = false;
    let is_over = times.any(|time| {
        found |= is(&time, CertificateError::NotValidYet);
        is(&time, CertificateError::Expired)
    });
    found && !is_over
}

/// What Node calls `error`, which `leaf` and the certificates sent with it led to.
fn code(
    error: &Error,
    leaf: &CertificateDer<'_>,
    others: &[CertificateDer<'_>],
    now: UnixTime,
) -> Option<&'static str> {
    let Error::InvalidCertificate(error) = error else {
        return None;
    };
    let of_apple = match error {
        CertificateError::Other(error) => by_number(&error.to_string()),
        _ => None,
    };
    let error = of_apple.as_ref().unwrap_or(error);
    // Some systems look for who signed it first, or have no word of their own for its time.
    let in_time = match error {
        CertificateError::UnknownIssuer | CertificateError::Other(_) => in_time(leaf, now),
        _ => Ok(()),
    };
    let error = match &in_time {
        Err(Error::InvalidCertificate(
            time @ (CertificateError::Expired | CertificateError::NotValidYet),
        )) => time,
        _ => error,
    };
    Some(match error {
        CertificateError::ApplicationVerificationFailure => "CERT_REJECTED",
        CertificateError::Expired if is_early(leaf, others, now) => "CERT_NOT_YET_VALID",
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

/// What the number at the end of `text` says, by which the verifier for macOS tells of errors that it
/// has no name for (`errSec...`, "… is expired: -67818").
fn by_number(text: &str) -> Option<CertificateError> {
    let (_, number) = text.rsplit_once(": ")?;
    Some(match number.parse().ok()? {
        -67_818 => CertificateError::Expired,
        -67_819 => CertificateError::NotValidYet,
        -67_843 => CertificateError::UnknownIssuer,
        // The person said so.
        -67_654 => CertificateError::ApplicationVerificationFailure,
        _ => return None,
    })
}

/// Whether a certificate names itself as its issuer.
fn is_own_issuer(cert: &[u8]) -> bool {
    issuer_and_subject(cert).is_some_and(|(issuer, subject)| issuer == subject)
}

fn issuer_and_subject(cert: &[u8]) -> Option<(&[u8], &[u8])> {
    let [issuer, _, subject] = middle(cert)?;
    Some((issuer, subject))
}

/// The issuer, validity and subject of a certificate.
fn middle(mut cert: &[u8]) -> Option<[&[u8]; 3]> {
    let (_, mut signed) = element(&mut cert)?;
    let (_, mut fields) = element(&mut signed)?;
    // The version is there or not; then the serial number.
    if element(&mut fields)?.0 == 0xa0 {
        element(&mut fields)?;
    }
    let _algorithm = element(&mut fields)?;
    let (_, issuer) = element(&mut fields)?;
    let (_, validity) = element(&mut fields)?;
    let (_, subject) = element(&mut fields)?;
    Some([issuer, validity, subject])
}

/// The seconds since 1970 from which and to which a certificate is good.
fn validity(cert: &[u8]) -> Option<[u64; 2]> {
    let [_, mut times, _] = middle(cert)?;
    Some([
        seconds(element(&mut times)?)?,
        seconds(element(&mut times)?)?,
    ])
}

/// The seconds since 1970 of a time in a certificate: `YYMMDDhhmmssZ`, or with a whole year.
fn seconds((tag, text): (u8, &[u8])) -> Option<u64> {
    let digits = text.strip_suffix(b"Z")?;
    let is_long = tag == 0x18;
    if digits.len() != (if is_long { 14 } else { 12 }) || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let (century, rest) = digits.split_at(if is_long { 2 } else { 0 });
    let pairs = |bytes: &[u8]| -> Vec<u64> {
        let pair = |pair: &[u8]| {
            pair.iter()
                .fold(0, |number, digit| number * 10 + u64::from(digit - b'0'))
        };
        bytes.chunks(2).map(pair).collect()
    };
    let &[short, month, day, hour, minute, second] = pairs(rest).as_slice() else {
        return None;
    };
    let century = pairs(century)
        .first()
        .copied()
        .unwrap_or(if short < 50 { 20 } else { 19 });
    let year = century * 100 + short;
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Years begin in March here, so that the odd day is their last.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 1;
    Some((days - 719_468) * 86400 + hour * 3600 + minute * 60 + second)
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
    use super::{Trouble, code, element, in_time, is_own_issuer, seconds, validity};
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, date_time_ymd,
    };
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime};
    use rustls::{
        CertificateError, Error, OtherError, ServerConfig, ServerConnection, StreamOwned,
    };
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::time::Duration;

    /// A certificate and what signs with it.
    pub struct Signed {
        pub cert: CertificateDer<'static>,
        pem: String,
        params: CertificateParams,
        key: KeyPair,
    }

    impl Signed {
        /// The certificate and its key.
        pub fn pem(&self) -> (Vec<u8>, Vec<u8>) {
            let cert = self.pem.clone().into_bytes();
            (cert, self.key.serialize_pem().into_bytes())
        }
    }

    /// A certificate for `names`, signed by `root`.
    pub fn leaf(name: &str, names: &[&str], root: &Signed) -> Signed {
        let mut params = params(name, false);
        let names = names.iter();
        params.subject_alt_names = names
            .map(|name| rcgen::SanType::DnsName((*name).try_into().unwrap()))
            .collect();
        sign(params, Some(root))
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
            pem: cert.pem(),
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

    /// One that signs itself, and was good only in 2019.
    pub fn old(name: &str) -> Signed {
        let mut params = params(name, false);
        (params.not_before, params.not_after) =
            (date_time_ymd(2019, 1, 1), date_time_ymd(2020, 1, 1));
        sign(params, None)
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

    /// Windows says that a certificate is expired also if its time is still to come.
    #[test]
    fn early_and_expired_are_told_apart() {
        let time = |from, to| {
            let mut params = params("some", false);
            (params.not_before, params.not_after) =
                (date_time_ymd(from, 1, 1), date_time_ymd(to, 1, 1));
            sign(params, None).cert
        };
        let (old, good, early) = (time(2000, 2001), time(2000, 2100), time(2100, 2101));
        // (In 2020.)
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_hours(438_288));
        let expired = Error::from(CertificateError::Expired);
        for (leaf, other, expected) in [
            (&early, &good, "CERT_NOT_YET_VALID"),
            (&good, &early, "CERT_NOT_YET_VALID"),
            (&old, &good, "CERT_HAS_EXPIRED"),
            (&early, &old, "CERT_HAS_EXPIRED"),
            (&good, &good, "CERT_HAS_EXPIRED"),
        ] {
            let others = std::slice::from_ref(other);
            assert_eq!(code(&expired, leaf, others, now), Some(expected));
        }
    }

    /// macOS names few of them, and looks for who signed one before its time.
    #[test]
    fn errors_of_macos_are_known_by_their_numbers() {
        let root = root("root");
        let made = |from, to| {
            let mut params = params("some", false);
            (params.not_before, params.not_after) =
                (date_time_ymd(from, 1, 1), date_time_ymd(to, 1, 1));
            sign(params, Some(&root)).cert
        };
        let (old, good, early) = (made(2000, 2001), made(2000, 2100), made(2100, 2101));
        // (In 2020.)
        let now = UnixTime::since_unix_epoch(Duration::from_hours(438_288));
        let other = |text: &str| {
            let error = OtherError(Arc::new(Trouble::new("", text)));
            Error::from(CertificateError::Other(error))
        };
        let unknown = Error::from(CertificateError::UnknownIssuer);
        let (expired, not_yet) = (Some("CERT_HAS_EXPIRED"), Some("CERT_NOT_YET_VALID"));
        for (error, leaf, expected) in [
            (other("“old” certificate is expired: -67818"), &old, expired),
            // One that was sent with it is.
            (
                other("“middle” certificate is expired: -67818"),
                &good,
                expired,
            ),
            (other("not valid yet: -67819"), &early, not_yet),
            (
                other("not trusted: -67843"),
                &good,
                Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
            ),
            (other("denied: -67654"), &good, Some("CERT_REJECTED")),
            (other("something else: -1"), &good, None),
            (other("something else: -1"), &old, expired),
            (other("no number"), &good, None),
            (unknown.clone(), &old, expired),
            (unknown.clone(), &early, not_yet),
            (unknown, &good, Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE")),
        ] {
            assert_eq!(code(&error, leaf, &[], now), expected, "{error}");
        }
    }

    #[test]
    fn times_of_certificates_are_read() {
        for (tag, text, expected) in [
            (0x17, "700101000000Z", Some(0)),
            (0x17, "491231235959Z", Some(2_524_607_999)),
            (0x17, "991231235959Z", Some(946_684_799)),
            (0x18, "20240229120000Z", Some(1_709_208_000)),
            (0x18, "21000301000000Z", Some(4_107_542_400)),
            (0x17, "690101000000Z", None),
            (0x17, "240229120000", None),
            (0x17, "241329120000Z", None),
            (0x17, "2402291200-1Z", None),
            (0x18, "240229120000Z", None),
        ] {
            assert_eq!(seconds((tag, text.as_bytes())), expected, "{text}");
        }
        let mut params = params("own", true);
        params.not_before = date_time_ymd(2020, 1, 1);
        params.not_after = date_time_ymd(2060, 1, 1);
        let own = sign(params, None);
        let times = [1_577_836_800, 2_840_140_800];
        assert_eq!(validity(&own.cert), Some(times));
        for (time, is_good) in [
            (times[0] - 1, false),
            (times[0], true),
            (times[1], true),
            (times[1] + 1, false),
        ] {
            let now = UnixTime::since_unix_epoch(Duration::from_secs(time));
            assert_eq!(in_time(&own.cert, now).is_ok(), is_good);
        }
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
                validity(&broken);
            }
        }
        let mut long: &[u8] = &[0x30, 0x84, 0xff, 0xff, 0xff, 0xff, 1];
        assert_eq!(element(&mut long), None);
    }
}
