//! TLS for `tls` and `https`, with rustls: what programs configure, and connections whose bytes
//! somebody else reads and sends.

use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex, PoisonError};

use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{
    Accepted, AcceptedAlert, Acceptor, ClientHello, NoServerSessionStorage, ResolvesServerCert,
    ServerConnection,
};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::version::{TLS12, TLS13};
use rustls::{
    CipherSuite, ClientConfig, ClientConnection, Connection, DigitallySignedStruct,
    DistinguishedName, Error, InconsistentKeys, ProtocolVersion, ServerConfig, SignatureScheme,
    SupportedProtocolVersion,
};

use super::trust::{self, Check};

/// What a certificate is asked for, or was sent as.
type Chain = Vec<CertificateDer<'static>>;

/// Why PEM is no use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unusable {
    Certificate,
    Key,
    /// The key needs a passphrase.
    Encrypted,
    /// The key is not that of the certificate.
    Mismatch,
}

/// The certificates in `pem`; at least one.
fn certificates(pem: &[u8]) -> Result<Chain, Unusable> {
    let all: Result<Chain, _> = CertificateDer::pem_slice_iter(pem).collect();
    all.ok()
        .filter(|all| !all.is_empty())
        .ok_or(Unusable::Certificate)
}

fn certified(
    provider: &CryptoProvider,
    chain: &[u8],
    key: &[u8],
) -> Result<Arc<CertifiedKey>, Unusable> {
    let chain = certificates(chain)?;
    let has = |text: &[u8]| memchr::memmem::find(key, text).is_some();
    if has(b"ENCRYPTED") {
        return Err(Unusable::Encrypted);
    }
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|_| Unusable::Key)?;
    let key = provider.key_provider.load_private_key(key);
    let certified = CertifiedKey::new(chain, key.map_err(|_| Unusable::Key)?);
    match certified.keys_match() {
        Ok(()) | Err(Error::InconsistentKeys(InconsistentKeys::Unknown)) => Ok(Arc::new(certified)),
        Err(Error::InconsistentKeys(_)) => Err(Unusable::Mismatch),
        Err(_) => Err(Unusable::Certificate),
    }
}

/// What a script made of its certificates and keys: `SecureContext`.
pub struct Context {
    provider: Arc<CryptoProvider>,
    /// Those that prove who this side is.
    own: Vec<Arc<CertifiedKey>>,
    check: Arc<Check>,
    versions: Vec<&'static SupportedProtocolVersion>,
}

impl Context {
    /// `own` are certificates with their keys, `trusted` the certificates to trust in place of
    /// the system's, all of them PEM; `versions` says whether TLS 1.2 and 1.3 may be spoken.
    pub fn new(
        own: &[(Vec<u8>, Vec<u8>)],
        trusted: Option<&[u8]>,
        versions: [bool; 2],
    ) -> Result<Self, Unusable> {
        let provider = Arc::new(ring::default_provider());
        let own = own
            .iter()
            .map(|(chain, key)| certified(&provider, chain, key));
        let own = own.collect::<Result<_, _>>()?;
        let check = match trusted {
            None => Check::system(),
            Some(pem) => Check::only(Arc::clone(&provider), certificates(pem)?),
        };
        let all = [(&TLS12, versions[0]), (&TLS13, versions[1])];
        Ok(Self {
            provider,
            own,
            check: Arc::new(check),
            versions: all
                .into_iter()
                .filter_map(|(version, is)| is.then_some(version))
                .collect(),
        })
    }

    /// The first certificate whose key can sign in a way the client knows.
    fn choose(&self, hello: &ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let suits = |own: &&Arc<CertifiedKey>| {
            let schemes = hello.signature_schemes();
            own.key.choose_scheme(schemes).is_some()
        };
        self.own
            .iter()
            .find(suits)
            .or_else(|| self.own.first())
            .cloned()
    }
}

/// Proves who a server is.
struct Own(Arc<Context>);

impl std::fmt::Debug for Own {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Own").finish_non_exhaustive()
    }
}

impl ResolvesServerCert for Own {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.0.choose(&hello)
    }
}

/// Whether `pattern` stands for `name`.
fn stands_for(pattern: &str, name: &str) -> bool {
    let (mut patterns, mut names) = (pattern.split('.'), name.split('.'));
    loop {
        match (patterns.next(), names.next()) {
            (None, None) => return true,
            (Some("*"), Some(part)) if !part.is_empty() => {}
            (Some(pattern), Some(part)) if pattern == part => {}
            _ => return false,
        }
    }
}

/// What is wrong with the first bytes of a client, which are no TLS: many send HTTP by mistake.
pub fn no_hello(error: Error, bytes: &[u8]) -> Error {
    let methods = [&b"GET "[..], b"POST ", b"HEAD ", b"PUT "];
    if methods.iter().any(|method| bytes.starts_with(method)) {
        return trust::refused("plain", "the client speaks HTTP without TLS");
    }
    error
}

/// Whether, and how, the other side proves who it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// It is not asked.
    None,
    /// The script is told what is wrong with it.
    Told,
    /// Without a good one there is no connection.
    Needed,
}

/// How a server speaks TLS.
pub struct Side {
    config: Arc<ServerConfig>,
    check: Arc<Check>,
    proof: Proof,
    /// How it speaks with those that ask for other names. In a name, a `*` is for one part; all
    /// are in small letters.
    others: Vec<(String, Arc<Self>)>,
}

impl Side {
    /// A side with the certificates of `own`, both to prove who it is and to check clients. Which
    /// versions it speaks, `server` says, as in Node: that is not a matter of the name.
    /// `protocols` are those of ALPN.
    pub fn new(
        own: &Arc<Context>,
        server: &Context,
        protocols: Vec<Vec<u8>>,
        proof: Proof,
    ) -> Result<Self, Error> {
        let builder = ServerConfig::builder_with_provider(Arc::clone(&own.provider))
            .with_protocol_versions(&server.versions)?;
        let builder = if proof == Proof::None {
            builder.with_no_client_auth()
        } else {
            builder.with_client_cert_verifier(Arc::new(Clients {
                check: Arc::clone(&own.check),
                provider: Arc::clone(&own.provider),
                is_needed: proof == Proof::Needed,
            }))
        };
        let mut config = builder.with_cert_resolver(Arc::new(Own(Arc::clone(own))));
        config.alpn_protocols = protocols;
        if proof != Proof::None {
            // Each client proves who it is each time.
            config.session_storage = Arc::new(NoServerSessionStorage {});
            config.send_tls13_tickets = 0;
        }
        Ok(Self {
            config: Arc::new(config),
            check: Arc::clone(&own.check),
            proof,
            others: Vec::new(),
        })
    }

    /// The same, with `others` for the names they come with.
    pub fn with(self, others: Vec<(String, Arc<Self>)>) -> Self {
        Self { others, ..self }
    }

    /// Goes on with a client, as the side for the name that it asks for.
    pub fn accept(
        self: &Arc<Self>,
        client: Accepted,
    ) -> Result<(ServerConnection, Arc<Self>), (Error, AcceptedAlert)> {
        let named = client.client_hello().server_name().and_then(|name| {
            let name = name.to_ascii_lowercase();
            // As Node: what was added last counts.
            let mut others = self.others.iter().rev();
            others.find(|(pattern, _)| stands_for(pattern, &name))
        });
        let side = Arc::clone(named.map_or(self, |(_, side)| side));
        let connection = client.into_connection(Arc::clone(&side.config))?;
        Ok((connection, side))
    }

    /// What is known of a client whose handshake is done.
    pub fn facts(&self, connection: &ServerConnection) -> Facts {
        let chain = connection.peer_certificates().unwrap_or_default();
        let problem = match self.proof {
            Proof::None => None,
            // (As Node calls it.)
            _ if chain.is_empty() => Some("UNABLE_TO_GET_ISSUER_CERT"),
            _ => self.check.client(chain, UnixTime::now()),
        };
        let chain = chain.iter().map(|one| one.to_vec()).collect();
        let name = connection.server_name().map(str::to_string);
        Facts::new(
            connection.protocol_version(),
            connection
                .negotiated_cipher_suite()
                .map(|suite| suite.suite()),
            connection.alpn_protocol(),
            name,
            problem,
            chain,
        )
    }
}

/// Looks at the certificates of clients.
struct Clients {
    check: Arc<Check>,
    provider: Arc<CryptoProvider>,
    is_needed: bool,
}

impl std::fmt::Debug for Clients {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clients").finish_non_exhaustive()
    }
}

impl ClientCertVerifier for Clients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn client_auth_mandatory(&self) -> bool {
        self.is_needed
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if self.is_needed {
            let chain: Vec<_> = std::iter::once(end_entity)
                .chain(intermediates)
                .cloned()
                .collect();
            if let Some(problem) = self.check.client(&chain, now) {
                return Err(trust::refused("certificate", problem));
            }
        }
        Ok(ClientCertVerified::assertion())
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

/// What a server sent, and what is wrong with it.
#[derive(Default)]
struct Seen {
    chain: Vec<Vec<u8>>,
    problem: Option<&'static str>,
}

/// Looks at the certificates of the server of one connection.
struct Servers {
    check: Arc<Check>,
    provider: Arc<CryptoProvider>,
    checks_name: bool,
    is_needed: bool,
    seen: Arc<Mutex<Seen>>,
}

impl std::fmt::Debug for Servers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Servers").finish_non_exhaustive()
    }
}

impl ServerCertVerifier for Servers {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let name = self.checks_name.then_some(server_name);
        let result = self
            .check
            .server(end_entity, intermediates, server_name, name, now);
        let problem = match result {
            Ok(problem) => problem,
            // The system does not say whom it trusts.
            Err(error) if self.is_needed => return Err(error),
            Err(_) => Some("UNABLE_TO_GET_ISSUER_CERT_LOCALLY"),
        };
        let chain = std::iter::once(end_entity).chain(intermediates);
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Seen {
            chain: chain.map(|one| one.to_vec()).collect(),
            problem,
        };
        match problem {
            Some(problem) if self.is_needed => Err(trust::refused("certificate", problem)),
            _ => Ok(ServerCertVerified::assertion()),
        }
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

/// How a client connects.
pub struct Asking {
    /// Whom the certificate has to be for: a name or an address.
    pub host: String,
    /// The server is told the name.
    pub tells_name: bool,
    /// The host has to be in the certificate.
    pub checks_name: bool,
    /// Without a good certificate there is no connection. If not, the script is told.
    pub is_needed: bool,
    pub protocols: Vec<Vec<u8>>,
}

/// What is known of a connection whose handshake is done.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub version: &'static str,
    pub cipher: String,
    pub protocol: Option<Vec<u8>>,
    /// The name that the client asked for.
    pub name: Option<String>,
    /// What is wrong with the certificates of the other side, if it was to send any.
    pub problem: Option<&'static str>,
    /// Those, its own first.
    pub chain: Vec<Vec<u8>>,
}

impl Facts {
    fn new(
        version: Option<ProtocolVersion>,
        suite: Option<CipherSuite>,
        protocol: Option<&[u8]>,
        name: Option<String>,
        problem: Option<&'static str>,
        chain: Vec<Vec<u8>>,
    ) -> Self {
        Self {
            version: match version {
                Some(ProtocolVersion::TLSv1_2) => "TLSv1.2",
                _ => "TLSv1.3",
            },
            cipher: suite.map(cipher).unwrap_or_default(),
            protocol: protocol.map(<[u8]>::to_vec),
            name,
            problem,
            chain,
        }
    }
}

/// The name of a cipher suite in OpenSSL's words.
fn cipher(suite: CipherSuite) -> String {
    let name = suite.as_str().unwrap_or("UNKNOWN");
    if let Some(rest) = name.strip_prefix("TLS13_") {
        return format!("TLS_{rest}");
    }
    let name = name.strip_prefix("TLS_").unwrap_or(name);
    if name.contains("CHACHA20") {
        return name
            .replace("_WITH", "")
            .replace("_SHA256", "")
            .replace('_', "-");
    }
    name.replace("_WITH", "")
        .replace("AES_", "AES")
        .replace('_', "-")
}

enum Stage {
    /// The client has not said yet what it wants.
    Hello(Box<Acceptor>),
    /// The script chooses the certificates for the name the client asks for.
    Named(Box<Accepted>),
    On(Box<Connection>, Option<Arc<Side>>),
    Over,
}

/// What a step led to.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// To send to the other side.
    pub sealed: Vec<u8>,
    /// What the other side said.
    pub opened: Vec<u8>,
    /// It says no more.
    pub has_ended: bool,
    /// The connection is of no more use.
    pub error: Option<Error>,
}

/// One side of a connection, without input or output.
pub struct Session {
    stage: Stage,
    seen: Arc<Mutex<Seen>>,
    has_ended: bool,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    fn of(stage: Stage) -> Self {
        Self {
            stage,
            seen: Arc::default(),
            has_ended: false,
        }
    }

    /// The side of a server, for a client that has to speak first.
    pub fn server() -> Self {
        Self::of(Stage::Hello(Box::default()))
    }

    /// The side of a server, for a connection that is there already.
    pub fn there(connection: ServerConnection, side: Arc<Side>) -> Self {
        Self::of(Stage::On(
            Box::new(Connection::Server(connection)),
            Some(side),
        ))
    }

    pub fn client(context: &Context, asking: Asking) -> Result<Self, Error> {
        let host = ServerName::try_from(asking.host)
            .map_err(|_| Error::General("the name of the server is not valid".to_string()))?;
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let builder = ClientConfig::builder_with_provider(Arc::clone(&context.provider))
            .with_protocol_versions(&context.versions)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Servers {
                check: Arc::clone(&context.check),
                provider: Arc::clone(&context.provider),
                checks_name: asking.checks_name,
                is_needed: asking.is_needed,
                seen: Arc::clone(&seen),
            }));
        let mut config = match context.own.first() {
            None => builder.with_no_client_auth(),
            Some(own) => {
                builder.with_client_cert_resolver(Arc::new(SingleCertAndKey::from(Arc::clone(own))))
            }
        };
        config.alpn_protocols = asking.protocols;
        config.enable_sni = asking.tells_name;
        // Each server proves who it is each time.
        config.resumption = Resumption::disabled();
        let mut connection = ClientConnection::new(Arc::new(config), host)?;
        // (Who writes waits until it is sent.)
        connection.set_buffer_limit(None);
        let mut session = Self::of(Stage::On(Box::new(Connection::Client(connection)), None));
        session.seen = seen;
        Ok(session)
    }

    /// The name that a client asks for that waits for [`Self::go`]; empty if it asks for none.
    pub fn waits(&self) -> Option<String> {
        match &self.stage {
            Stage::Named(accepted) => Some(
                accepted
                    .client_hello()
                    .server_name()
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Goes on as `side` for a client that waits.
    pub fn go(&mut self, side: &Arc<Side>) -> Step {
        match std::mem::replace(&mut self.stage, Stage::Over) {
            Stage::Named(accepted) => match side.accept(*accepted) {
                Ok((mut connection, side)) => {
                    connection.set_buffer_limit(None);
                    let connection = Box::new(Connection::Server(connection));
                    self.stage = Stage::On(connection, Some(side));
                    self.step(&[], &[], false)
                }
                Err((error, mut alert)) => {
                    let mut sealed = Vec::new();
                    // (Nothing fails in memory.)
                    let _ = alert.write_all(&mut sealed);
                    Step {
                        sealed,
                        error: Some(error),
                        ..Step::default()
                    }
                }
            },
            stage => {
                self.stage = stage;
                Step::default()
            }
        }
    }

    /// Whether the handshake is done.
    pub fn is_on(&self) -> bool {
        matches!(&self.stage, Stage::On(connection, _) if !connection.is_handshaking())
    }

    /// Takes bytes that came, and sends `plain`; `closes` says that this side sends no more.
    pub fn step(&mut self, mut came: &[u8], plain: &[u8], closes: bool) -> Step {
        let mut step = Step::default();
        if let Stage::Hello(acceptor) = &mut self.stage {
            let bytes = came;
            while !came.is_empty() {
                match acceptor.read_tls(&mut came) {
                    Ok(1..) => {}
                    Ok(0) | Err(_) => break,
                }
            }
            match acceptor.accept() {
                Ok(None) => {}
                Ok(Some(accepted)) => self.stage = Stage::Named(Box::new(accepted)),
                Err((error, mut alert)) => {
                    let _ = alert.write_all(&mut step.sealed);
                    step.error = Some(no_hello(error, bytes));
                    self.stage = Stage::Over;
                }
            }
            return step;
        }
        let Stage::On(connection, _) = &mut self.stage else {
            return step;
        };
        loop {
            // (Even an error sends something: why the connection ends.)
            let state = match connection.process_new_packets() {
                Ok(state) => state,
                Err(error) => {
                    step.error = Some(error);
                    break;
                }
            };
            let before = step.opened.len();
            step.opened
                .resize(before + state.plaintext_bytes_to_read(), 0);
            let room = step.opened.get_mut(before..).unwrap_or_default();
            let read = if room.is_empty() {
                0
            } else {
                connection.reader().read(room).unwrap_or(0)
            };
            step.opened.truncate(before + read);
            self.has_ended |= state.peer_has_closed();
            if came.is_empty() {
                break;
            }
            if self.has_ended || !matches!(connection.read_tls(&mut came), Ok(1..)) {
                break;
            }
        }
        if step.error.is_none() {
            // (Into memory without a limit.)
            let _ = connection.writer().write_all(plain);
            if closes {
                connection.send_close_notify();
            }
        }
        while connection.wants_write() {
            if !matches!(connection.write_tls(&mut step.sealed), Ok(1..)) {
                break;
            }
        }
        step.has_ended = self.has_ended;
        step
    }

    /// What is known once the handshake is done.
    pub fn facts(&self) -> Option<Facts> {
        let Stage::On(connection, side) = &self.stage else {
            return None;
        };
        if let (Connection::Server(connection), Some(side)) = (&**connection, side) {
            return Some(side.facts(connection));
        }
        let seen = self.seen();
        Some(Facts::new(
            connection.protocol_version(),
            connection
                .negotiated_cipher_suite()
                .map(|suite| suite.suite()),
            connection.alpn_protocol(),
            None,
            seen.problem,
            seen.chain.clone(),
        ))
    }

    /// The certificates of a server that were refused.
    pub fn chain(&self) -> Vec<Vec<u8>> {
        self.seen().chain.clone()
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::Error;

    use super::{Asking, Context, Facts, Proof, Session, Side, Step, Unusable, stands_for};
    use crate::machine::trust::tests::{Signed, leaf, root};

    const BOTH: [bool; 2] = [true; 2];

    fn context(own: Option<&Signed>, trusted: Option<&Signed>, versions: [bool; 2]) -> Context {
        let own: Vec<_> = own.map(Signed::pem).into_iter().collect();
        let trusted = trusted.map(|one| one.pem().0);
        Context::new(&own, trusted.as_deref(), versions).unwrap()
    }

    fn asking(host: &str) -> Asking {
        Asking {
            host: host.to_string(),
            tells_name: true,
            checks_name: true,
            is_needed: true,
            protocols: Vec::new(),
        }
    }

    /// Lets the two speak, in pieces of `most`, until neither has more to say. The errors, and
    /// what each heard. The client writes `first` before the handshake.
    fn talk(
        client: &mut Session,
        first: &[u8],
        server: &mut Session,
        side: &Arc<Side>,
        most: usize,
    ) -> [(Option<Error>, Vec<u8>); 2] {
        let mut heard = [(None, Vec::new()), (None, Vec::new())];
        let mut waiting = [client.step(&[], first, false).sealed, Vec::new()];
        while waiting.iter().any(|bytes| !bytes.is_empty()) {
            for (to, session) in [&mut *server, &mut *client].into_iter().enumerate() {
                for piece in std::mem::take(&mut waiting[to]).chunks(most) {
                    let mut steps = vec![session.step(piece, &[], false)];
                    if session.waits().is_some() {
                        steps.push(session.go(side));
                    }
                    for step in steps {
                        waiting[1 - to].extend(step.sealed);
                        heard[to].1.extend(step.opened);
                        heard[to].0 = heard[to].0.take().or(step.error);
                    }
                }
            }
        }
        heard
    }

    /// The facts of both sides, or the first error of each.
    fn meet(
        [own, trusted]: [Option<&Signed>; 2],
        side: Side,
        asking: Asking,
    ) -> Result<[Facts; 2], Box<[Option<Error>; 2]>> {
        let mut client = Session::client(&context(own, trusted, BOTH), asking).unwrap();
        let mut server = Session::server();
        let [on_server, on_client] = talk(&mut client, &[], &mut server, &Arc::new(side), 1000);
        if on_client.0.is_some() || on_server.0.is_some() {
            return Err(Box::new([on_client.0, on_server.0]));
        }
        assert!(client.is_on() && server.is_on());
        Ok([client.facts().unwrap(), server.facts().unwrap()])
    }

    fn side(own: &Signed, trusted: Option<&Signed>, proof: Proof) -> Side {
        let context = Arc::new(context(Some(own), trusted, BOTH));
        Side::new(&context, &context, Vec::new(), proof).unwrap()
    }

    fn refusal(error: Option<Error>) -> String {
        let trouble = crate::machine::trust::trouble(&error.unwrap()).unwrap();
        trouble.text
    }

    #[test]
    fn sides_understand_each_other_however_bytes_come() {
        let root = root("root");
        let own = leaf("own", &["own.test"], &root);
        for size in [1, 7, 100_000] {
            for (versions, version) in [([true, false], "TLSv1.2"), (BOTH, "TLSv1.3")] {
                let context = Arc::new(context(Some(&own), None, versions));
                let protocols = vec![b"b".to_vec(), b"a".to_vec()];
                let side = Side::new(&context, &context, protocols, Proof::None).unwrap();
                let side = Arc::new(side);
                let mut server = Session::server();
                let asking = Asking {
                    protocols: vec![b"a".to_vec(), b"b".to_vec()],
                    ..asking("own.test")
                };
                let trusting = self::context(None, Some(&root), BOTH);
                let mut client = Session::client(&trusting, asking).unwrap();
                let [on_server, on_client] = talk(&mut client, b"early", &mut server, &side, size);
                assert_eq!((on_client.0, on_server.0), (None, None));
                // What is written before the end of the handshake waits for it.
                assert_eq!(on_server.1, b"early");
                let facts = server.facts().unwrap();
                assert_eq!((facts.version, facts.problem), (version, None));
                assert_eq!(facts.name.as_deref(), Some("own.test"));
                assert_eq!(facts.protocol.as_deref(), Some(&b"b"[..]));
                assert_eq!(client.facts().unwrap().chain, [own.cert.to_vec()]);
                let big = vec![b'x'; 300_000];
                let sealed = server.step(&[], &big, true).sealed;
                let mut got = Vec::new();
                let mut has_ended = false;
                for piece in sealed.chunks(size.max(500)) {
                    assert!(!has_ended);
                    let step = client.step(piece, &[], false);
                    got.extend(step.opened);
                    has_ended = step.has_ended;
                }
                assert!(has_ended && got == big);
            }
        }
    }

    #[test]
    fn servers_have_to_prove_who_they_are() {
        let (root, other) = (root("root"), super::super::trust::tests::root("other"));
        let own = leaf("own", &["own.test"], &root);
        let refused = |trusted, host: &str| {
            let result = meet(
                [None, Some(trusted)],
                side(&own, None, Proof::None),
                asking(host),
            );
            refusal(result.unwrap_err()[0].take())
        };
        assert_eq!(
            refused(&other, "own.test"),
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
        );
        assert_eq!(
            refused(&root, "own.test.evil"),
            "ERR_TLS_CERT_ALTNAME_INVALID"
        );
        assert_eq!(refused(&root, "127.0.0.1"), "ERR_TLS_CERT_ALTNAME_INVALID");
        // The script may look at the name itself; who signed it is still checked.
        let own_check = |host: &str| Asking {
            checks_name: false,
            ..asking(host)
        };
        let good = side(&own, None, Proof::None);
        assert!(meet([None, Some(&root)], good, own_check("x.test")).is_ok());
        let result = meet(
            [None, Some(&other)],
            side(&own, None, Proof::None),
            own_check("x.test"),
        );
        assert!(result.is_err());
        // It may also only be told.
        let told = Asking {
            is_needed: false,
            ..asking("x.test")
        };
        let told = meet([None, Some(&other)], side(&own, None, Proof::None), told);
        let [facts, _] = told.unwrap();
        assert_eq!(facts.problem, Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"));
        assert_eq!(facts.chain, [own.cert.to_vec()]);
        // One that somebody else signed is not good because it was given.
        let result = meet(
            [None, Some(&own)],
            side(&own, None, Proof::None),
            asking("own.test"),
        );
        assert!(result.is_err());
        // A certificate that signs itself is good for those that were given it.
        let own = super::super::trust::tests::root("own");
        for (trusted, host, expected) in [
            (&own, "127.0.0.1", None),
            (&own, "own.test", Some("ERR_TLS_CERT_ALTNAME_INVALID")),
            (&other, "127.0.0.1", Some("DEPTH_ZERO_SELF_SIGNED_CERT")),
        ] {
            let side = side(&own, None, Proof::None);
            let result = meet([None, Some(trusted)], side, asking(host));
            match expected {
                None => assert!(result.is_ok()),
                Some(code) => assert_eq!(refusal(result.unwrap_err()[0].take()), code),
            }
        }
        // But not after its time.
        let old = super::super::trust::tests::old("old");
        let side = side(&old, None, Proof::None);
        let result = meet([None, Some(&old)], side, asking("127.0.0.1"));
        assert_eq!(refusal(result.unwrap_err()[0].take()), "CERT_HAS_EXPIRED");
    }

    #[test]
    fn clients_have_to_prove_who_they_are_if_asked() {
        let (root, other) = (root("root"), super::super::trust::tests::root("other"));
        let own = leaf("own", &["own.test"], &root);
        let good = leaf("client", &["client.test"], &root);
        let bad = leaf("client", &["client.test"], &other);
        let go = |client: Option<&Signed>, trusted, proof| {
            let side = side(&own, trusted, proof);
            meet([client, Some(&root)], side, asking("own.test"))
        };
        for (client, problem) in [
            (Some(&good), None),
            (Some(&bad), Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE")),
            (None, Some("UNABLE_TO_GET_ISSUER_CERT")),
        ] {
            let [_, facts] = go(client, Some(&root), Proof::Told).unwrap();
            assert_eq!(facts.problem, problem);
            assert_eq!(facts.chain.len(), usize::from(client.is_some()));
            let needed = go(client, Some(&root), Proof::Needed);
            assert_eq!(needed.is_ok(), problem.is_none());
            // The system trusts servers. No client gets in because of that.
            assert!(go(client, None, Proof::Needed).is_err());
            let [_, facts] = go(client, Some(&root), Proof::None).unwrap();
            assert_eq!((facts.problem, facts.chain.len()), (None, 0));
        }
        // One that signs itself is good for a server that was given it, but not after its time.
        let own = super::super::trust::tests::root("own");
        let old = super::super::trust::tests::old("old");
        for (client, problem) in [(&own, None), (&old, Some("CERT_HAS_EXPIRED"))] {
            let [_, facts] = go(Some(client), Some(client), Proof::Told).unwrap();
            assert_eq!(facts.problem, problem);
            let needed = go(Some(client), Some(client), Proof::Needed);
            assert_eq!(needed.is_ok(), problem.is_none());
        }
    }

    #[test]
    fn names_choose_certificates() {
        let root = root("root");
        let [usual, one, any] =
            ["usual.test", "one.test", "x.any.test"].map(|name| leaf(name, &[name], &root));
        for (name, expected) in [
            ("usual.test", &usual),
            ("one.test", &one),
            ("x.any.test", &any),
        ] {
            let others = [("one.test", &one), ("*.any.test", &any)];
            let others = others
                .map(|(name, own)| (name.to_string(), Arc::new(side(own, None, Proof::None))));
            let side = side(&usual, None, Proof::None).with(others.into());
            let [facts, _] = meet([None, Some(&root)], side, asking(name)).unwrap();
            assert_eq!(facts.chain, [expected.cert.to_vec()]);
        }
        for (pattern, name, is) in [
            ("*.a.b", "x.a.b", true),
            ("*.a.b", "x.y.a.b", false),
            ("*.a.b", "a.b", false),
            ("*.a.b", ".a.b", false),
            ("a.b", "a.b", true),
            ("a.b", "ab", false),
        ] {
            assert_eq!(stands_for(pattern, name), is, "{pattern} {name}");
        }
    }

    /// Whom a name trusts, nobody else decides.
    #[test]
    fn each_name_has_its_own_clients() {
        let roots = [root("root"), super::super::trust::tests::root("other")];
        let clients = [&roots[0], &roots[1]].map(|by| leaf("client", &["client.test"], by));
        let own = leaf("own", &["own.test", "named.test"], &roots[0]);
        for (at, name) in ["own.test", "named.test"].into_iter().enumerate() {
            for (by, client) in clients.iter().enumerate() {
                let go = |proof| {
                    let named = Arc::new(side(&own, Some(&roots[1]), proof));
                    let side = side(&own, Some(&roots[0]), proof);
                    let side = side.with(vec![("named.test".to_string(), named)]);
                    meet([Some(client), Some(&roots[0])], side, asking(name))
                };
                assert_eq!(go(Proof::Needed).is_ok(), at == by, "{name}");
                let [_, facts] = go(Proof::Told).unwrap();
                assert_eq!(facts.problem.is_none(), at == by, "{name}");
            }
        }
    }

    /// The server says which versions it speaks, not what is chosen by name.
    #[test]
    fn names_have_the_versions_of_the_server() {
        let root = root("root");
        let own = leaf("own", &["own.test"], &root);
        let contexts =
            [[false, true], BOTH].map(|versions| Arc::new(context(Some(&own), None, versions)));
        let [strict, both] = &contexts;
        let named = Side::new(both, strict, Vec::new(), Proof::None).unwrap();
        let side = Side::new(strict, strict, Vec::new(), Proof::None).unwrap();
        let side = Arc::new(side.with(vec![("own.test".to_string(), Arc::new(named))]));
        let trusting = context(None, Some(&root), [true, false]);
        let mut client = Session::client(&trusting, asking("own.test")).unwrap();
        let mut server = Session::server();
        let [on_server, on_client] = talk(&mut client, &[], &mut server, &side, 1000);
        // Both are told why.
        assert!(matches!(on_server.0, Some(Error::PeerIncompatible(_))));
        assert!(matches!(on_client.0, Some(Error::AlertReceived(_))));
    }

    #[test]
    fn what_is_no_tls_is_an_error() {
        let root = root("root");
        let side = Arc::new(side(&root, None, Proof::None));
        for bytes in [
            &b"GET / HTTP/1.1\r\n\r\n"[..],
            &[22, 3, 1, 0, 4, 9, 0, 0, 0],
            &[0; 50],
        ] {
            let mut server = Session::server();
            assert!(server.step(bytes, &[], false).error.is_some());
            // Nothing comes after it.
            assert_eq!(server.step(bytes, b"x", true), Step::default());
            assert_eq!(server.go(&side), Step::default());
        }
        let mut client = Session::client(&context(None, None, BOTH), asking("a")).unwrap();
        client.step(&[], b"secret", false);
        let step = client.step(b"HTTP/1.1 400 Bad Request\r\n\r\n", b"secret", false);
        assert!(step.error.is_some() && step.opened.is_empty());
    }

    #[test]
    fn unusable_keys_are_told() {
        let (one, other) = (root("one").pem(), root("other").pem());
        let try_with = |cert: &[u8], key: &[u8]| {
            let own = [(cert.to_vec(), key.to_vec())];
            Context::new(&own, None, BOTH).err()
        };
        assert_eq!(try_with(&one.0, &one.1), None);
        assert_eq!(try_with(&one.0, &other.1), Some(Unusable::Mismatch));
        assert_eq!(try_with(b"", &one.1), Some(Unusable::Certificate));
        assert_eq!(try_with(&one.0, b"x"), Some(Unusable::Key));
        let encrypted =
            b"-----BEGIN ENCRYPTED PRIVATE KEY-----\nAA==\n-----END ENCRYPTED PRIVATE KEY-----\n";
        assert_eq!(try_with(&one.0, encrypted), Some(Unusable::Encrypted));
        assert!(Context::new(&[], Some(b"none"), BOTH).is_err());
    }
}
