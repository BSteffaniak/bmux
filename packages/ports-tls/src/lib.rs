#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! HTTPS for apps reached by name: a local certificate authority that issues
//! a certificate for each `*.localhost` name as a browser asks for it.
//!
//! [`Authority::load_or_create`] keeps one CA per directory: its certificate
//! (`ca.pem`, safe to share and to trust) and its private key (`ca-key.pem`,
//! readable by this user only). The CA's certificate is constrained to names
//! under `localhost`, so even its key, if it leaked, could not vouch for any
//! other site. Trusting `ca.pem` once (`bmux ports trust`) makes every app's
//! `https://<app>.localhost` URL valid in browsers that use the system's
//! trust store.
//!
//! [`Authority::server_config`] is a rustls server configuration whose
//! certificate resolver issues a leaf certificate for the name a client asks
//! for (SNI), on first use, and keeps it in memory for the authority's
//! lifetime. Leaves are valid for [`LEAF_DAYS`] days from issue, well within
//! the limits browsers enforce, and a name outside `localhost` gets none (the
//! handshake fails).
//!
//! The CA's private key is the one secret here. Only this user can read it;
//! anyone who can read files as this user can already reach the apps the
//! gateway serves.

pub use rustls;

pub mod trust;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// The CA's certificate in a directory.
pub const CERTIFICATE_FILE: &str = "ca.pem";
/// The CA's private key in a directory.
pub const KEY_FILE: &str = "ca-key.pem";

/// The name every issued certificate is under.
pub const SUFFIX: &str = "localhost";

/// Days an issued leaf certificate is valid.
pub const LEAF_DAYS: u64 = 90;

/// Years the CA's certificate is valid.
const CA_YEARS: u64 = 10;

/// The CA's subject, identical every time it is rebuilt from its key, so
/// leaves name it as their issuer exactly.
const CA_NAME: &str = "bmux ports local CA";

const DAY: Duration = Duration::from_hours(24);

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// Where an owner keeps its CA under its state directory: `ports/ca`.
#[must_use]
pub fn authority_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("ports").join("ca")
}

/// A local certificate authority for `*.localhost`.
pub struct Authority {
    directory: PathBuf,
    certificate_pem: String,
    certificate_der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    leaves: Mutex<HashMap<String, Arc<CertifiedKey>>>,
    provider: Arc<CryptoProvider>,
}

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authority")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

/// The CA's parameters; everything a leaf's issuer fields come from.
fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, CA_NAME);
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::DnsName(SUFFIX.to_owned())],
        excluded_subtrees: Vec::new(),
    });
    params
}

/// `at` as the certificate time it is.
fn datetime(at: SystemTime) -> io::Result<time::OffsetDateTime> {
    let seconds = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(other)?
        .as_secs();
    time::OffsetDateTime::from_unix_timestamp(i64::try_from(seconds).map_err(other)?).map_err(other)
}

/// Write `contents` to `path`, readable by this user only when `private`,
/// replacing nothing: a file another process wrote first wins.
fn write_new(path: &Path, contents: &str, private: bool) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(path)?;
    io::Write::write_all(&mut file, contents.as_bytes())?;
    file.sync_all()
}

impl Authority {
    /// The CA in `directory`, created there (with the directory) when there
    /// is none.
    ///
    /// # Errors
    ///
    /// Fails when the files can't be read or written, or don't hold a
    /// certificate and key this crate made.
    pub fn load_or_create(directory: &Path) -> io::Result<Self> {
        let key_path = directory.join(KEY_FILE);
        let certificate_path = directory.join(CERTIFICATE_FILE);
        if !key_path.exists() {
            std::fs::create_dir_all(directory)?;
            let key = KeyPair::generate().map_err(other)?;
            let mut params = ca_params();
            let now = SystemTime::now();
            params.not_before = datetime(now - DAY)?;
            params.not_after = datetime(now + DAY * 365 * u32::try_from(CA_YEARS).map_err(other)?)?;
            let certificate = params.self_signed(&key).map_err(other)?;
            // The key first: a certificate without its key is useless, a key
            // without its certificate is rebuilt below.
            match write_new(&key_path, &key.serialize_pem(), true) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&certificate_path);
                    write_new(&certificate_path, &certificate.pem(), false)?;
                }
                // Another process made one first: use it.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Self::load(directory)
    }

    fn load(directory: &Path) -> io::Result<Self> {
        let key_pem = std::fs::read_to_string(directory.join(KEY_FILE))?;
        let certificate_pem = std::fs::read_to_string(directory.join(CERTIFICATE_FILE))?;
        let key = KeyPair::from_pem(&key_pem).map_err(other)?;
        let certificate_der = rustls_pemfile::certs(&mut io::Cursor::new(&certificate_pem))
            .next()
            .ok_or_else(|| other("no certificate in the CA file"))??;
        Ok(Self {
            directory: directory.to_path_buf(),
            certificate_pem,
            certificate_der,
            issuer: Issuer::new(ca_params(), key),
            leaves: Mutex::default(),
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        })
    }

    /// The CA's certificate, PEM-encoded: what to trust.
    #[must_use]
    pub fn certificate_pem(&self) -> &str {
        &self.certificate_pem
    }

    /// The CA's certificate, DER-encoded: a trust anchor for clients.
    #[must_use]
    pub const fn certificate_der(&self) -> &CertificateDer<'static> {
        &self.certificate_der
    }

    /// Where the CA's certificate is.
    #[must_use]
    pub fn certificate_path(&self) -> PathBuf {
        self.directory.join(CERTIFICATE_FILE)
    }

    /// A certificate for `name` (an app's host name under `localhost`),
    /// issued on first use. `None` for names outside `localhost`.
    ///
    /// # Errors
    ///
    /// Fails when a key can't be generated or a certificate signed.
    pub fn leaf(&self, name: &str) -> io::Result<Option<Arc<CertifiedKey>>> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let under = name == SUFFIX || name.ends_with(&format!(".{SUFFIX}"));
        if !under {
            return Ok(None);
        }
        let mut leaves = self
            .leaves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(leaf) = leaves.get(&name) {
            return Ok(Some(Arc::clone(leaf)));
        }
        let key = KeyPair::generate().map_err(other)?;
        let mut params = CertificateParams::new(vec![name.clone()]).map_err(other)?;
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, name.clone());
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let now = SystemTime::now();
        params.not_before = datetime(now - DAY)?;
        params.not_after = datetime(now + DAY * u32::try_from(LEAF_DAYS).map_err(other)?)?;
        let certificate = params.signed_by(&key, &self.issuer).map_err(other)?;
        let signing = self
            .provider
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                key.serialize_der(),
            )))
            .map_err(other)?;
        let leaf = Arc::new(CertifiedKey::new(
            vec![certificate.der().clone(), self.certificate_der.clone()],
            signing,
        ));
        leaves.insert(name, Arc::clone(&leaf));
        drop(leaves);
        Ok(Some(leaf))
    }

    /// A rustls server configuration that answers each name a client asks
    /// for with a certificate from this authority.
    ///
    /// # Errors
    ///
    /// Fails when the crypto provider supports none of rustls's safe
    /// protocol versions.
    pub fn server_config(self: &Arc<Self>) -> io::Result<Arc<rustls::ServerConfig>> {
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_safe_default_protocol_versions()
            .map_err(other)?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Resolver(Arc::clone(self))));
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

/// Issues the certificate a client hello names.
#[derive(Debug)]
struct Resolver(Arc<Authority>);

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // A client that names no server gets the bare `localhost` one.
        let name = hello.server_name().unwrap_or(SUFFIX);
        self.0.leaf(name).ok().flatten()
    }
}

#[cfg(test)]
mod tests;
