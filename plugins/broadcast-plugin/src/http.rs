//! HTTP/1.1 requests and WebSocket opening on plug-rt sockets and timers.
//!
//! The relay and the doctor speak HTTP over TLS. `switchy_http`'s async client
//! opens its sockets on the async runtime of the image it is linked into,
//! which a dynamic plugin library does not have, so the requests run here on
//! [`rt::net::TcpStream`] (host sockets in a dylib, Tokio's when bundled) and
//! [`rt::time`], with the same wire layer (`switchy_http_wire`), TLS
//! (`switchy_rustls`) and WebSocket framing (`switchy_http::ws`) the client
//! used. The policy is the one the broadcast plugin configured: a deadline
//! per request covering connect, request and the whole body; a connect
//! timeout; redirects returned as responses, never followed; proxies from the
//! environment (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`) unless
//! disabled; idle keep-alive connections reused per origin.
use bmux_plugin_sdk::rt;
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use switchy_async::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use switchy_http_wire::{
    BodyDecoder, BodyKind, Headers, Limits, Parsed, Request, Response as Head, Scheme, Url,
};

const READ_CHUNK: usize = 16 * 1024;
const MAX_IDLE: usize = 8;

/// Why a request failed.
#[derive(Debug)]
pub enum Error {
    /// The request or connect deadline passed.
    Timeout,
    /// Connecting (TCP, proxy tunnel or TLS handshake) failed.
    Connect,
    /// Reading or writing the connection failed.
    Io,
    /// The URL, request or response broke HTTP.
    Protocol(switchy_http_wire::Error),
    /// The TLS configuration could not be built.
    Tls,
}
impl Error {
    pub const fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout)
    }
    pub const fn is_connect(&self) -> bool {
        matches!(self, Self::Connect)
    }
}

/// Why a WebSocket could not be opened.
#[derive(Debug)]
pub enum WsConnectError {
    /// Connecting or the HTTP exchange failed.
    Http,
    /// The server answered the upgrade with this status instead of 101.
    Rejected(u16),
    /// The server's 101 answer was invalid.
    Handshake,
}
impl From<Error> for WsConnectError {
    fn from(_: Error) -> Self {
        Self::Http
    }
}

/// An HTTP proxy for plain and for TLS origins, from the environment.
#[derive(Debug, Clone, Default)]
struct Proxies {
    http: Option<Url>,
    https: Option<Url>,
    no_proxy: Vec<String>,
}
impl Proxies {
    fn from_env() -> Self {
        let env = |names: &[&str]| {
            names.iter().find_map(|name| {
                std::env::var(name)
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            })
        };
        let parse = |value: Option<String>| {
            value.and_then(|value| {
                let value = if value.contains("://") {
                    value
                } else {
                    format!("http://{value}")
                };
                Url::parse(&value)
                    .ok()
                    .filter(|url| url.scheme() == Scheme::Http)
            })
        };
        let all = env(&["ALL_PROXY", "all_proxy"]);
        // `HTTP_PROXY` is ignored in CGI environments (httpoxy), as curl does.
        let http = if std::env::var_os("REQUEST_METHOD").is_some() {
            None
        } else {
            env(&["http_proxy", "HTTP_PROXY"])
        };
        Self {
            http: parse(http.or_else(|| all.clone())),
            https: parse(env(&["https_proxy", "HTTPS_PROXY"]).or(all)),
            no_proxy: env(&["no_proxy", "NO_PROXY"])
                .map(|list| {
                    list.split(',')
                        .map(|entry| entry.trim().trim_start_matches('.').to_ascii_lowercase())
                        .filter(|entry| !entry.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    fn for_url(&self, url: &Url) -> Option<&Url> {
        let proxy = if url.scheme().is_secure() {
            self.https.as_ref()
        } else {
            self.http.as_ref()
        }?;
        let host = url.host_str();
        let excluded = self.no_proxy.iter().any(|entry| {
            entry == "*"
                || host == *entry
                || host
                    .strip_suffix(entry.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.'))
        });
        (!excluded).then_some(proxy)
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn proxy_authorization(proxy: &Url) -> Option<String> {
    if proxy.username().is_empty() {
        return None;
    }
    let credentials = format!(
        "{}:{}",
        percent_decode(proxy.username()),
        percent_decode(proxy.password().unwrap_or_default())
    );
    Some(format!(
        "Basic {}",
        switchy_http_wire::base64_encode(credentials.as_bytes())
    ))
}

/// Configures a [`Client`].
pub struct ClientBuilder {
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    proxies: Option<Proxies>,
    tls: Option<Arc<rustls::ClientConfig>>,
}
impl ClientBuilder {
    /// A deadline for each request: from connecting until the body is read.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// A limit on connecting (TCP, proxy tunnel and TLS handshake).
    pub const fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Ignore proxy environment variables.
    pub fn no_proxy(mut self) -> Self {
        self.proxies = Some(Proxies::default());
        self
    }

    /// Verify servers with this TLS configuration instead of the operating
    /// system's trust store.
    pub fn tls_config(mut self, config: Arc<rustls::ClientConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    /// Build the client.
    ///
    /// # Errors
    /// The platform certificate verifier cannot be set up.
    pub fn build(self) -> Result<Client, Error> {
        let mut tls = match self.tls {
            Some(config) => (*config).clone(),
            None => switchy_http::native::platform_tls().map_err(|_| Error::Tls)?,
        };
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Client {
            inner: Arc::new(Inner {
                timeout: self.timeout,
                connect_timeout: self.connect_timeout,
                proxies: self.proxies.unwrap_or_else(Proxies::from_env),
                limits: Limits::DEFAULT,
                tls: Arc::new(tls),
                idle: Mutex::new(Vec::new()),
            }),
        })
    }
}

struct Inner {
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    proxies: Proxies,
    limits: Limits,
    tls: Arc<rustls::ClientConfig>,
    idle: Mutex<Vec<(String, Transport)>>,
}

/// An HTTP/1.1 client on plug-rt sockets. Cloning shares configuration and
/// idle connections.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

/// A request being built.
pub struct RequestBuilder {
    client: Client,
    method: &'static str,
    url: Url,
    headers: Headers,
    body: Vec<u8>,
    error: Option<Error>,
}
impl RequestBuilder {
    /// Add a header.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let Err(error) = self.headers.append(name, value) {
            self.error.get_or_insert(Error::Protocol(error));
        }
        self
    }

    /// `Authorization: Bearer <token>`.
    pub fn bearer_auth(self, token: &str) -> Self {
        self.header("Authorization", &format!("Bearer {token}"))
    }

    /// A JSON body.
    pub fn json<T: serde::Serialize + ?Sized>(mut self, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => {
                self.body = body;
                if !self.headers.contains("content-type") {
                    self = self.header("Content-Type", "application/json");
                }
            }
            Err(error) => {
                let _ = error;
                self.error.get_or_insert(Error::Io);
            }
        }
        self
    }

    /// Send the request and read the response head. Redirects are returned
    /// as responses.
    ///
    /// # Errors
    /// Any [`Error`].
    pub async fn send(self) -> Result<Response, Error> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if !matches!(self.url.scheme(), Scheme::Http | Scheme::Https) {
            return Err(Error::Protocol(switchy_http_wire::Error::UnsupportedScheme));
        }
        let deadline = self
            .client
            .inner
            .timeout
            .map(|timeout| rt::time::Instant::now() + timeout);
        within(
            deadline,
            self.client
                .exchange(self.method, &self.url, &self.headers, &self.body, deadline),
        )
        .await?
    }
}

/// Run `future` before `deadline` (if any).
async fn within<T>(
    deadline: Option<rt::time::Instant>,
    future: impl Future<Output = T>,
) -> Result<T, Error> {
    match deadline {
        Some(deadline) => rt::time::timeout_at(deadline, future)
            .await
            .map_err(|_| Error::Timeout),
        None => Ok(future.await),
    }
}

impl Client {
    pub fn builder() -> ClientBuilder {
        ClientBuilder {
            timeout: None,
            connect_timeout: None,
            proxies: None,
            tls: None,
        }
    }

    /// Start a request.
    pub fn request_to(&self, method: &'static str, url: Url) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            method,
            url,
            headers: Headers::new(),
            body: Vec::new(),
            error: None,
        }
    }

    async fn exchange(
        &self,
        method: &str,
        url: &Url,
        headers: &Headers,
        body: &[u8],
        deadline: Option<rt::time::Instant>,
    ) -> Result<Response, Error> {
        let proxy = self.inner.proxies.for_url(url).cloned();
        let forward = proxy.is_some() && url.scheme() == Scheme::Http;
        let target = if forward {
            let mut absolute = url.clone();
            absolute.clear_fragment();
            absolute.to_string()
        } else {
            url.request_target()
        };
        let mut head = Request::new(method, &target).map_err(Error::Protocol)?;
        let fields = &mut head.headers;
        fields
            .append("Host", url.authority())
            .map_err(Error::Protocol)?;
        if !headers.contains("accept") {
            fields.append("Accept", "*/*").map_err(Error::Protocol)?;
        }
        if forward && let Some(authorization) = proxy.as_ref().and_then(proxy_authorization) {
            fields
                .append("Proxy-Authorization", authorization)
                .map_err(Error::Protocol)?;
        }
        for (name, value) in headers.iter() {
            if !name.eq_ignore_ascii_case("host")
                && !name.eq_ignore_ascii_case("content-length")
                && !name.eq_ignore_ascii_case("transfer-encoding")
            {
                fields.append(name, value).map_err(Error::Protocol)?;
            }
        }
        if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
            fields
                .append("Content-Length", body.len().to_string())
                .map_err(Error::Protocol)?;
        }
        let mut bytes = Vec::new();
        head.encode(&mut bytes);
        bytes.extend_from_slice(body);

        let key = format!(
            "{}://{}|{}",
            url.scheme().as_str(),
            url.authority(),
            proxy.as_ref().map(Url::authority).unwrap_or_default()
        );
        if let Some(transport) = self.take_idle(&key) {
            match self
                .round_trip(transport, &bytes, method, &key, deadline)
                .await
            {
                // A reused connection the server closed meanwhile: retry
                // idempotent requests on a fresh one.
                Err(Error::Io | Error::Protocol(switchy_http_wire::Error::IncompleteBody))
                    if matches!(method, "GET" | "HEAD" | "OPTIONS" | "PUT" | "DELETE") => {}
                result => return result,
            }
        }
        let transport = self.connect(url, proxy.as_ref()).await?;
        self.round_trip(transport, &bytes, method, &key, deadline)
            .await
    }

    fn take_idle(&self, key: &str) -> Option<Transport> {
        let mut idle = self.inner.idle.lock().ok()?;
        let index = idle.iter().position(|(origin, _)| origin == key)?;
        Some(idle.swap_remove(index).1)
    }

    fn put_idle(&self, key: String, transport: Transport) {
        if let Ok(mut idle) = self.inner.idle.lock() {
            if idle.len() >= MAX_IDLE {
                idle.remove(0);
            }
            idle.push((key, transport));
        }
    }

    async fn connect(&self, url: &Url, proxy: Option<&Url>) -> Result<Transport, Error> {
        let deadline = self
            .inner
            .connect_timeout
            .map(|timeout| rt::time::Instant::now() + timeout);
        within(deadline, async {
            let (host, port) = proxy.map_or_else(
                || (url.host_str(), url.port_or_default()),
                |proxy| (proxy.host_str(), proxy.port_or_default()),
            );
            let address = if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            let tcp = rt::net::TcpStream::connect(address.as_str())
                .await
                .map_err(|_| Error::Connect)?;
            let mut transport = Transport::Plain(tcp);
            if let Some(proxy) = proxy
                && url.scheme().is_secure()
            {
                tunnel(&mut transport, url, proxy, self.inner.limits).await?;
            }
            if !url.scheme().is_secure() {
                return Ok(transport);
            }
            let Transport::Plain(tcp) = transport else {
                return Err(Error::Connect);
            };
            let name = rustls::pki_types::ServerName::try_from(url.host_str())
                .map_err(|_| Error::Protocol(switchy_http_wire::Error::InvalidHost))?;
            let tls = switchy_rustls::connect(Arc::clone(&self.inner.tls), name, tcp)
                .await
                .map_err(|_| Error::Connect)?;
            Ok(Transport::Tls(Box::new(tls)))
        })
        .await?
    }

    async fn round_trip(
        &self,
        mut transport: Transport,
        request: &[u8],
        method: &str,
        key: &str,
        deadline: Option<rt::time::Instant>,
    ) -> Result<Response, Error> {
        transport.write_all(request).await.map_err(|_| Error::Io)?;
        transport.flush().await.map_err(|_| Error::Io)?;
        let limits = self.inner.limits;
        let mut buffer = Vec::new();
        loop {
            match switchy_http_wire::parse_response(&buffer, &limits).map_err(Error::Protocol)? {
                Parsed::Complete(head, used) => {
                    buffer.drain(..used);
                    if (100..200).contains(&head.status) && head.status != 101 {
                        continue;
                    }
                    let kind =
                        switchy_http_wire::response_body(method, &head).map_err(Error::Protocol)?;
                    let reusable = switchy_http_wire::keep_alive(head.version, &head.headers)
                        && kind != BodyKind::CloseDelimited
                        && head.status != 101;
                    let decoder = BodyDecoder::new(kind, limits, None).map_err(Error::Protocol)?;
                    let mut response = Response {
                        head,
                        decoder,
                        pending: buffer,
                        transport: Some(transport),
                        reusable,
                        deadline,
                        client: self.clone(),
                        key: key.to_owned(),
                    };
                    response.release_if_done();
                    return Ok(response);
                }
                Parsed::Partial => {
                    let mut chunk = vec![0; READ_CHUNK];
                    let read = transport.read(&mut chunk).await.map_err(|_| Error::Io)?;
                    if read == 0 {
                        return Err(Error::Protocol(switchy_http_wire::Error::IncompleteBody));
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
            }
        }
    }

    /// Open a WebSocket to a `ws`/`wss` URL, offering `protocols`, with extra
    /// request `headers`. Proxies are not used, and the client's deadline
    /// does not apply to the open connection. Frames over `max_frame` and
    /// messages over `max_message` bytes are refused.
    ///
    /// # Errors
    /// [`WsConnectError::Rejected`] for any status but 101,
    /// [`WsConnectError::Handshake`] for a malformed 101 answer, and
    /// [`WsConnectError::Http`] for connection, TLS or protocol failures.
    pub async fn websocket(
        &self,
        url: &Url,
        protocols: &[&str],
        headers: &Headers,
        max_frame: usize,
        max_message: usize,
    ) -> Result<(switchy_http::ws::WebSocket<Transport>, Head), WsConnectError> {
        use switchy_http_wire::ws;
        if !matches!(url.scheme(), Scheme::Ws | Scheme::Wss) {
            return Err(Error::Protocol(switchy_http_wire::Error::UnsupportedScheme).into());
        }
        let mut transport = self.connect(url, None).await?;
        let key = ws::client_key(switchy_http::ws::nonce());
        let request = ws::client_request(url, &key, protocols, headers)
            .map_err(|_| WsConnectError::Handshake)?;
        let mut bytes = Vec::new();
        request.encode(&mut bytes);
        transport.write_all(&bytes).await.map_err(|_| Error::Io)?;
        transport.flush().await.map_err(|_| Error::Io)?;
        let mut buffer = Vec::new();
        let head = loop {
            if let Parsed::Complete(head, used) =
                switchy_http_wire::parse_response(&buffer, &self.inner.limits)
                    .map_err(Error::Protocol)?
            {
                buffer.drain(..used);
                break head;
            }
            let mut chunk = vec![0; READ_CHUNK];
            let read = transport.read(&mut chunk).await.map_err(|_| Error::Io)?;
            if read == 0 {
                return Err(Error::Protocol(switchy_http_wire::Error::IncompleteBody).into());
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        if head.status != 101 {
            return Err(WsConnectError::Rejected(head.status));
        }
        let protocol = ws::check_client_response(&head, &key, protocols)
            .map_err(|_| WsConnectError::Handshake)?;
        let socket = switchy_http::ws::WebSocket::new(
            transport,
            ws::Role::Client,
            buffer,
            protocol,
            max_frame,
            max_message,
        );
        Ok((socket, head))
    }
}

/// Open a `CONNECT` tunnel to `url`'s origin through `proxy`.
async fn tunnel(
    transport: &mut Transport,
    url: &Url,
    proxy: &Url,
    limits: Limits,
) -> Result<(), Error> {
    let authority = format!("{}:{}", url.host(), url.port_or_default());
    let mut head = Request::new("CONNECT", &authority).map_err(Error::Protocol)?;
    head.headers
        .append("Host", &authority)
        .map_err(Error::Protocol)?;
    if let Some(authorization) = proxy_authorization(proxy) {
        head.headers
            .append("Proxy-Authorization", authorization)
            .map_err(Error::Protocol)?;
    }
    let mut bytes = Vec::new();
    head.encode(&mut bytes);
    transport
        .write_all(&bytes)
        .await
        .map_err(|_| Error::Connect)?;
    let mut buffer = Vec::new();
    loop {
        // One byte at a time: nothing past the proxy's answer may be consumed.
        let mut byte = [0; 1];
        if transport
            .read(&mut byte)
            .await
            .map_err(|_| Error::Connect)?
            == 0
        {
            // The proxy closed the tunnel.
            return Err(Error::Connect);
        }
        buffer.push(byte[0]);
        if let Parsed::Complete(response, _) =
            switchy_http_wire::parse_response(&buffer, &limits).map_err(Error::Protocol)?
        {
            if !(200..300).contains(&response.status) {
                // The proxy refused the tunnel.
                return Err(Error::Connect);
            }
            return Ok(());
        }
    }
}

/// A connection, plain or TLS.
pub enum Transport {
    Plain(rt::net::TcpStream),
    Tls(Box<switchy_rustls::ClientTlsStream<rt::net::TcpStream>>),
}
impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(tcp) => Pin::new(tcp).poll_read(cx, buf),
            Self::Tls(tls) => Pin::new(tls.as_mut()).poll_read(cx, buf),
        }
    }
}
impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(tcp) => Pin::new(tcp).poll_write(cx, buf),
            Self::Tls(tls) => Pin::new(tls.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(tcp) => Pin::new(tcp).poll_flush(cx),
            Self::Tls(tls) => Pin::new(tls.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(tcp) => Pin::new(tcp).poll_shutdown(cx),
            Self::Tls(tls) => Pin::new(tls.as_mut()).poll_shutdown(cx),
        }
    }
}

/// A response: the head now, the body on demand, bounded by the request's
/// deadline. Reading the body to its end returns the connection for reuse.
pub struct Response {
    head: Head,
    decoder: BodyDecoder,
    pending: Vec<u8>,
    transport: Option<Transport>,
    reusable: bool,
    deadline: Option<rt::time::Instant>,
    client: Client,
    key: String,
}
impl Response {
    pub const fn status(&self) -> u16 {
        self.head.status
    }

    pub const fn headers(&self) -> &Headers {
        &self.head.headers
    }

    /// The declared body length, if the body is length-delimited.
    pub fn content_length(&self) -> Option<u64> {
        match switchy_http_wire::response_body("GET", &self.head) {
            Ok(BodyKind::Length(length)) => Some(length),
            Ok(BodyKind::Empty) => Some(0),
            _ => None,
        }
    }

    /// The next piece of the body, or `None` at its end.
    ///
    /// # Errors
    /// [`Error::Timeout`] past the request's deadline, or any read or
    /// protocol error.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        within(self.deadline, self.next_chunk()).await?
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        let mut out = Vec::new();
        while out.is_empty() && !self.decoder.is_done() {
            if !self.pending.is_empty() {
                let used = self
                    .decoder
                    .decode(&self.pending, &mut out)
                    .map_err(Error::Protocol)?;
                self.pending.drain(..used);
                if !out.is_empty() || self.decoder.is_done() {
                    break;
                }
            }
            let Some(transport) = self.transport.as_mut() else {
                return Err(Error::Protocol(switchy_http_wire::Error::IncompleteBody));
            };
            let mut chunk = vec![0; READ_CHUNK];
            let read = match transport.read(&mut chunk).await {
                Ok(read) => read,
                Err(_) => {
                    self.transport = None;
                    return Err(Error::Io);
                }
            };
            if read == 0 {
                self.transport = None;
                self.decoder.finish().map_err(Error::Protocol)?;
                break;
            }
            self.pending.extend_from_slice(&chunk[..read]);
        }
        self.release_if_done();
        Ok((!out.is_empty()).then_some(out))
    }

    fn release_if_done(&mut self) {
        if self.decoder.is_done()
            && self.reusable
            && self.pending.is_empty()
            && let Some(transport) = self.transport.take()
        {
            self.client
                .put_idle(std::mem::take(&mut self.key), transport);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies_honour_no_proxy_suffixes_and_wildcards() {
        let proxies = Proxies {
            http: Url::parse("http://proxy.example:3128").ok(),
            https: Url::parse("http://user:p%40ss@proxy.example:3128").ok(),
            no_proxy: vec!["internal.example".into()],
        };
        let relay = Url::parse("https://relay.example/v1/").unwrap();
        assert!(proxies.for_url(&relay).is_some());
        let internal = Url::parse("https://relay.internal.example/").unwrap();
        assert!(proxies.for_url(&internal).is_none());
        let wildcard = Proxies {
            no_proxy: vec!["*".into()],
            ..proxies.clone()
        };
        assert!(wildcard.for_url(&relay).is_none());
        assert_eq!(
            proxy_authorization(proxies.https.as_ref().unwrap()).as_deref(),
            Some(format!("Basic {}", switchy_http_wire::base64_encode(b"user:p@ss")).as_str())
        );
        assert!(proxy_authorization(proxies.http.as_ref().unwrap()).is_none());
    }
}
