//! Asking HTTP servers, for `fetch`.

use std::error::Error as _;
use std::io;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustls_platform_verifier::Verifier;
use switchy_async::net_runtime::task::JoinHandle;
use switchy_async::net_runtime::time::timeout;
use switchy_http::native::{Client, Error, PoolConfig, Response};
use switchy_http_wire::{Error as Wire, Limits};

use super::disk;
use super::sockets::{is_of_name, why_no_address};
use super::tasks::Reply;
use super::trust::{self, Load};
use super::worker::Worker;
use crate::packing::{Broken, Mode, Options, Packer, Progress};

/// The most output of one read, and the most a decoder keeps before the next takes it.
const PIECE: usize = 64 * 1024;
/// Codings on top of each other that a response may have.
const CODINGS: usize = 5;
/// `Z_FINISH`, and what it is for Brotli.
const FINISH: u32 = 4;
const BROTLI_FINISH: u32 = 2;

/// How long each step may take, as in Node.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// Looking up the name, connecting, and agreeing on keys.
    pub connect: Duration,
    /// Until all headers are there.
    pub head: Duration,
    /// From one piece of the body to the next.
    pub body: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            head: Duration::from_secs(300),
            body: Duration::from_secs(300),
        }
    }
}

/// What a request asks for.
#[derive(Debug, Default)]
pub struct Ask {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// The start of a response.
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub status: u16,
    /// Names and values, whose bytes are one character each.
    pub headers: Vec<(String, String)>,
}

/// Why there is no response, or no more of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trouble {
    /// What `causeOf` in `web-fetch.js` knows.
    pub kind: &'static str,
    pub text: String,
    /// Node's number of the error, or that of the decoder.
    pub number: Option<i32>,
}

impl Trouble {
    pub fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            number: None,
        }
    }
}

/// What `web-fetch.js` calls the errors that are known on all systems.
const fn name_of(kind: io::ErrorKind) -> Option<&'static str> {
    Some(match kind {
        io::ErrorKind::ConnectionRefused => "refused",
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => "reset",
        io::ErrorKind::HostUnreachable => "unreachable",
        io::ErrorKind::NetworkUnreachable => "no network",
        io::ErrorKind::TimedOut => "late",
        io::ErrorKind::BrokenPipe => "broken",
        io::ErrorKind::AddrNotAvailable => "no address",
        _ => return None,
    })
}

pub(super) fn of_system(kind: &'static str, error: &io::Error) -> Trouble {
    let text = name_of(error.kind()).map_or_else(|| error.to_string(), str::to_string);
    Trouble {
        number: error.raw_os_error().map(|_| disk::error_number(error)),
        ..Trouble::new(kind, text)
    }
}

/// What `error` is; `step` is what `causeOf` calls the time that was not enough.
pub(super) fn trouble(error: &Error, step: &'static str) -> Trouble {
    match error {
        Error::Timeout => Trouble::new("timeout", step),
        Error::Connect(error) if error.raw_os_error().is_some() && !is_of_name(error) => {
            of_system("connect", error)
        }
        Error::Connect(error) => Trouble::new("lookup", why_no_address(error)),
        Error::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Trouble::new("closed", "")
        }
        Error::Io(error) => of_system("read", error),
        Error::Protocol(Wire::IncompleteBody) => Trouble::new("closed", ""),
        Error::Protocol(Wire::HeadTooLarge | Wire::TooManyHeaders) => Trouble::new("too large", ""),
        Error::Protocol(error) => Trouble::new("protocol", error.to_string()),
        Error::Tls(error) if let Some(trouble) = trust::trouble(error) => trouble,
        error => {
            let mut text = error.to_string();
            if let Some(source) = error.source() {
                text = format!("{text}: {source}");
            }
            Trouble::new("other", text)
        }
    }
}

/// Asks servers.
pub struct Network {
    client: Client,
    times: Times,
    worker: Rc<Worker>,
    /// The bytes that all decoders take.
    held: Arc<AtomicUsize>,
}

impl Network {
    /// `with_proxies`: those that the environment names are used.
    pub fn new(worker: Rc<Worker>, times: Times, with_proxies: bool) -> io::Result<Self> {
        Self::with_trust(worker, times, with_proxies, Verifier::new)
    }

    /// `load` finds the certificates that are trusted.
    fn with_trust(
        worker: Rc<Worker>,
        times: Times,
        with_proxies: bool,
        load: Load,
    ) -> io::Result<Self> {
        let builder = Client::builder()
            .connect_timeout(times.connect)
            .tls_config(trust::config(load).map_err(io::Error::other)?)
            // `web-fetch.js` follows them, and checks each address.
            .redirect_limit(0)
            // The decoders here stop when there is enough.
            .decompress(false)
            .http2(false)
            .limits(Limits {
                max_headers: 1000,
                ..Limits::DEFAULT
            })
            // As many connections as there are requests: one whose body nobody reads must not hold
            // up another.
            .pool(PoolConfig {
                max_connections_per_host: usize::MAX,
                idle_timeout: Some(Duration::from_secs(4)),
                ..PoolConfig::default()
            });
        let builder = if with_proxies {
            builder
        } else {
            builder.no_proxy()
        };
        let client = builder.build().map_err(io::Error::other)?;
        Ok(Self {
            client,
            times,
            worker,
            held: Arc::default(),
        })
    }

    pub(super) const fn client(&self) -> &Client {
        &self.client
    }

    pub(super) const fn times(&self) -> Times {
        self.times
    }

    pub(super) fn worker(&self) -> &Worker {
        &self.worker
    }

    /// How many bytes work for responses, outside of the script's memory.
    pub fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    /// Something that can ask once.
    pub fn exchange(&self) -> Exchange {
        Exchange {
            shared: Arc::new(Held {
                body: Mutex::default(),
                weight: AtomicUsize::new(0),
                total: Arc::clone(&self.held),
            }),
            task: Mutex::default(),
        }
    }

    /// Asks a server, and tells `reply` how the response starts.
    pub fn open(&self, exchange: &Exchange, ask: Ask, reply: Reply<Result<Head, Trouble>>) {
        let mut request = self.client.request(&ask.method, &ask.url);
        for (name, value) in &ask.headers {
            request = request.header(name, value);
        }
        if !ask.body.is_empty() {
            request = request.body(ask.body);
        }
        let (times, shared) = (self.times, Arc::clone(&exchange.shared));
        exchange.work(self.worker.spawn(async move {
            let response = match timeout(times.head, request.send()).await {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => return reply.send(Ok(Err(trouble(&error, "connecting")))),
                Err(_) => return reply.send(Ok(Err(Trouble::new("timeout", "head")))),
            };
            let headers = response.headers().iter().map(|(name, value)| {
                let value = value.iter().map(|byte| char::from(*byte)).collect();
                (name.to_string(), value)
            });
            let head = Head {
                status: response.status(),
                headers: headers.collect(),
            };
            let decoders = decoders(&head);
            shared.set(Some(Body {
                response,
                decoders,
                has_ended: false,
            }));
            // (Whoever hears of it finds nothing held here any more.)
            drop(shared);
            reply.send(Ok(Ok(head)));
        }));
    }

    /// Tells `reply` the next piece of the body, which is empty at its end.
    pub fn read(&self, exchange: &Exchange, reply: Reply<Result<Vec<u8>, Trouble>>) {
        let Some(mut body) = exchange.shared.take() else {
            reply.send(Ok(Ok(Vec::new())));
            return;
        };
        let (times, shared) = (self.times, Arc::clone(&exchange.shared));
        exchange.work(self.worker.spawn(async move {
            let result = body.next(times.body).await;
            // At the end, or if it is broken, the rest goes at once.
            let goes_on = matches!(&result, Ok(piece) if !piece.is_empty());
            shared.set(goes_on.then_some(body));
            drop(shared);
            reply.send(Ok(result));
        }));
    }
}

/// What a request keeps between two reads.
struct Held {
    body: Mutex<Option<Body>>,
    /// How many bytes its decoders take, which are a part of `total`.
    weight: AtomicUsize,
    total: Arc<AtomicUsize>,
}

impl Held {
    fn body(&self) -> MutexGuard<'_, Option<Body>> {
        // Nothing panics while it holds this.
        self.body.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Option<Body> {
        self.body().take()
    }

    fn set(&self, body: Option<Body>) {
        self.weigh(body.as_ref().map_or(0, Body::weight));
        let before = std::mem::replace(&mut *self.body(), body);
        drop(before);
    }

    fn weigh(&self, weight: usize) {
        let before = self.weight.swap(weight, Ordering::Relaxed);
        self.total.fetch_add(weight, Ordering::Relaxed);
        self.total.fetch_sub(before, Ordering::Relaxed);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.weigh(0);
    }
}

/// A request and its response. It ends, wherever it is, when this goes.
pub struct Exchange {
    shared: Arc<Held>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Exchange {
    fn work(&self, task: JoinHandle<()>) {
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        // This closes the connection. What is held goes with the last of the two that have it.
        let task = self.task.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(task) = task.take() {
            task.abort();
        }
    }
}

/// What is left of a response.
struct Body {
    response: Response,
    /// Each takes what the one before gives.
    decoders: Vec<Decoder>,
    /// All of it came.
    has_ended: bool,
}

impl Body {
    fn weight(&self) -> usize {
        self.decoders.iter().map(Decoder::weight).sum()
    }

    /// The next piece, which is empty at the end.
    async fn next(&mut self, time: Duration) -> Result<Vec<u8>, Trouble> {
        loop {
            if let Some(piece) = decode(&mut self.decoders)? {
                return Ok(piece);
            }
            if self.has_ended {
                return Ok(Vec::new());
            }
            let chunk = match timeout(time, self.response.chunk()).await {
                Ok(chunk) => chunk.map_err(|error| trouble(&error, "body"))?,
                Err(_) => return Err(Trouble::new("timeout", "body")),
            };
            self.has_ended = chunk.is_none();
            let Some(first) = self.decoders.first_mut() else {
                match chunk {
                    Some(chunk) if chunk.is_empty() => continue,
                    chunk => return Ok(chunk.unwrap_or_default()),
                }
            };
            match chunk {
                Some(chunk) => first.take(chunk),
                None => first.is_last = true,
            }
        }
    }
}

/// Goes on with what came: the next piece, if that is enough for one.
fn decode(decoders: &mut [Decoder]) -> Result<Option<Vec<u8>>, Trouble> {
    // The last that has something to do goes first, so that each needs room for one piece only.
    while let Some(index) = decoders.iter().rposition(Decoder::can_go_on) {
        let Some(decoder) = decoders.get_mut(index) else {
            break;
        };
        let out = decoder.advance().map_err(|broken| Trouble {
            number: Some(broken.number),
            ..Trouble::new("unpacking", broken.message.unwrap_or("The data is broken"))
        })?;
        let is_over = decoder.is_over;
        if let Some(next) = decoders.get_mut(index + 1) {
            next.is_last = is_over;
            if !out.is_empty() {
                next.take(out);
            }
        } else if !out.is_empty() {
            return Ok(Some(out));
        }
    }
    Ok(None)
}

/// Undoes one `Content-Encoding`.
struct Decoder {
    /// `None` until the first byte says which kind of `deflate` it is.
    mode: Option<Mode>,
    packer: Option<Packer>,
    input: Vec<u8>,
    at: usize,
    /// There may be more output for the input that was used.
    is_full: bool,
    /// Nothing comes after the input.
    is_last: bool,
    is_over: bool,
}

impl Decoder {
    const fn new(mode: Option<Mode>) -> Self {
        Self {
            mode,
            packer: None,
            input: Vec::new(),
            at: 0,
            is_full: false,
            is_last: false,
            is_over: false,
        }
    }

    fn weight(&self) -> usize {
        self.input.capacity() + self.packer.as_ref().map_or(0, Packer::weight)
    }

    fn take(&mut self, input: Vec<u8>) {
        self.input = input;
        self.at = 0;
    }

    const fn can_go_on(&self) -> bool {
        !self.is_over && (self.is_full || self.is_last || self.at < self.input.len())
    }

    /// The next output, at most a [`PIECE`]; it is empty if the input is not enough.
    fn advance(&mut self) -> Result<Vec<u8>, Broken> {
        let mut out = Vec::new();
        if self.packer.is_none() {
            let Some(first) = self.input.get(self.at) else {
                // No data at all is no data.
                self.is_over = self.is_last;
                return Ok(out);
            };
            // Some servers leave out the wrapping of `deflate`.
            let mode = self.mode.unwrap_or(if first & 15 == 8 {
                Mode::Inflate
            } else {
                Mode::InflateRaw
            });
            self.mode = Some(mode);
            self.packer = Some(Packer::new(Options {
                mode,
                window_bits: 15,
                level: -1,
                mem_level: 8,
                strategy: 0,
                dictionary: Vec::new(),
                params: Vec::new(),
            }));
        }
        let Some(packer) = &mut self.packer else {
            return Ok(out);
        };
        let flush = match (self.is_last, self.mode) {
            (false, _) => 0,
            (true, Some(Mode::BrotliDecompress)) => BROTLI_FINISH,
            (true, _) => FINISH,
        };
        let progress = loop {
            match packer.advance(&self.input, &mut self.at, &mut out, PIECE, flush)? {
                Progress::More => {}
                progress => break progress,
            }
        };
        self.is_full = matches!(progress, Progress::Full);
        if !self.is_full {
            // What is left after the end is of no use.
            self.take(Vec::new());
            self.is_over = self.is_last;
        }
        Ok(out)
    }
}

/// What undoes the codings of a response. None if one is unknown: the script gets it as it is.
fn decoders(head: &Head) -> Vec<Decoder> {
    let mut all = Vec::new();
    for (name, value) in &head.headers {
        if !name.eq_ignore_ascii_case("content-encoding") {
            continue;
        }
        for coding in value.split(',') {
            all.push(match coding.trim().to_ascii_lowercase().as_str() {
                "gzip" | "x-gzip" => Some(Mode::Gunzip),
                "deflate" => None,
                "br" => Some(Mode::BrotliDecompress),
                "" | "identity" => continue,
                _ => return Vec::new(),
            });
        }
    }
    if all.len() > CODINGS {
        return Vec::new();
    }
    all.into_iter().rev().map(Decoder::new).collect()
}

#[cfg(test)]
#[allow(clippy::disallowed_types)] // The servers of tests.
mod tests {
    use super::super::tasks::Pool;
    use super::super::trust::tests::{root, servers};
    use super::{Ask, Error, Exchange, Head, Network, Times, Trouble, Worker, trouble};
    use rustls::pki_types::CertificateDer;
    use rustls_platform_verifier::Verifier;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::rc::Rc;
    use std::sync::OnceLock;
    use std::time::Duration;

    fn worker() -> Rc<Worker> {
        Rc::new(Worker::new().unwrap())
    }

    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(100);

    const fn times() -> Times {
        Times {
            connect: LONG,
            head: LONG,
            body: LONG,
        }
    }

    /// A server that answers the first connection with `text` and then says nothing.
    fn silent_after(text: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1000]);
            let _ = stream.write_all(text);
            while stream.read(&mut [0; 1000]).is_ok_and(|size| size > 0) {}
        });
        url
    }

    fn result<T: 'static>(pool: &Pool) -> std::io::Result<Result<T, Trouble>> {
        assert!(pool.wait(LONG), "nothing came");
        *pool.take().unwrap().1.downcast().unwrap()
    }

    fn open(network: &Network, url: &str) -> (Exchange, Pool) {
        let (exchange, pool) = (network.exchange(), Pool::default());
        let ask = Ask {
            method: "GET".to_string(),
            url: url.to_string(),
            ..Ask::default()
        };
        network.open(&exchange, ask, pool.reply(1));
        (exchange, pool)
    }

    #[test]
    fn every_step_has_an_end() {
        let late = |step| Trouble::new("timeout", step);
        let head = Times {
            head: SHORT,
            ..times()
        };
        let network = Network::new(worker(), head, false).unwrap();
        let (_exchange, pool) = open(&network, &silent_after(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(result::<Head>(&pool).unwrap(), Err(late("head")));

        let body = Times {
            body: SHORT,
            ..times()
        };
        let network = Network::new(worker(), body, false).unwrap();
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc";
        let (exchange, pool) = open(&network, &silent_after(answer));
        assert_eq!(result::<Head>(&pool).unwrap().unwrap().status, 200);
        network.read(&exchange, pool.reply(2));
        assert_eq!(result::<Vec<u8>>(&pool).unwrap().unwrap(), b"abc");
        network.read(&exchange, pool.reply(3));
        assert_eq!(result::<Vec<u8>>(&pool).unwrap(), Err(late("body")));
    }

    /// A server whose queue of connections is full: the system drops what comes.
    #[cfg(target_os = "linux")]
    fn full() -> (String, Vec<std::net::TcpStream>, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        rustix::net::listen(&listener, 0).unwrap();
        let address = listener.local_addr().unwrap();
        let mut waiting = Vec::new();
        while let Ok(stream) = std::net::TcpStream::connect_timeout(&address, SHORT) {
            waiting.push(stream);
        }
        (format!("http://{address}/"), waiting, listener)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn connecting_ends_in_time_or_when_it_is_stopped() {
        let (url, _waiting, _listener) = full();
        let connect = Times {
            connect: SHORT,
            ..times()
        };
        let network = Network::new(worker(), connect, false).unwrap();
        let (_exchange, pool) = open(&network, &url);
        let late = Trouble::new("timeout", "connecting");
        assert_eq!(result::<Head>(&pool).unwrap(), Err(late));

        let network = Network::new(worker(), times(), false).unwrap();
        let (exchange, pool) = open(&network, &url);
        assert!(!pool.wait(SHORT));
        drop(exchange);
        assert!(result::<Head>(&pool).is_err());
    }

    #[test]
    fn decoders_are_counted_while_a_body_waits() {
        // The start of gzip data that goes on.
        let answer = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n\x1f\x8b\x08\0\0\0\0\0\0\x03\0\x03\0\xfc\xffabc";
        let network = Network::new(worker(), times(), false).unwrap();
        let (exchange, pool) = open(&network, &silent_after(answer));
        result::<Head>(&pool).unwrap().unwrap();
        assert_eq!(network.held(), 0);
        network.read(&exchange, pool.reply(2));
        assert_eq!(result::<Vec<u8>>(&pool).unwrap().unwrap(), b"abc");
        assert!(network.held() > 0);
        drop(exchange);
        assert_eq!(network.held(), 0);
    }

    #[test]
    fn errors_of_the_system_have_the_numbers_of_node() {
        let told = |number| {
            let error = std::io::Error::from_raw_os_error(number);
            trouble(&Error::Connect(error), "connecting")
        };
        // `EMFILE`; `WSAEMFILE` and `WSAECONNREFUSED`, which Node calls so on all versions.
        #[cfg(unix)]
        assert_eq!(told(24).number, Some(-24));
        #[cfg(windows)]
        for (number, expected) in [(10_024, -4066), (10_061, -4078)] {
            assert_eq!(told(number).number, Some(expected));
        }
        assert_eq!(told(24).kind, "connect");
        // Windows also has numbers for names without an address.
        #[cfg(windows)]
        for (number, is_temporary) in [(11_001, false), (11_002, true), (11_004, false)] {
            let trouble = told(number);
            assert_eq!((trouble.kind, trouble.number), ("lookup", None));
            assert_eq!(trouble.text == "temporary", is_temporary);
        }
    }

    #[test]
    fn servers_that_are_not_trusted_are_told_as_in_node() {
        static ROOT: OnceLock<CertificateDer<'static>> = OnceLock::new();
        let root = root("root");
        ROOT.set(root.cert.clone()).unwrap();
        let trusting = |provider| Verifier::new_with_extra_roots(ROOT.get().cloned(), provider);
        // (Some other one, so that the system need not have any.)
        let other = |provider| {
            Verifier::new_with_extra_roots(
                [super::super::trust::tests::root("other").cert],
                provider,
            )
        };
        let trusting = Network::with_trust(worker(), times(), false, trusting).unwrap();
        let other = Network::with_trust(worker(), times(), false, other).unwrap();
        for (network, is_trusted) in [(&trusting, true), (&other, false)] {
            for (name, url, trusted, unknown) in servers(&root) {
                let (_exchange, pool) = open(network, &url);
                let code = match result::<Head>(&pool).unwrap() {
                    Ok(head) => {
                        assert_eq!(head.status, 200);
                        String::new()
                    }
                    Err(trouble) => {
                        assert_eq!(trouble.kind, "certificate", "{name}: {trouble}");
                        trouble.text
                    }
                };
                assert_eq!(code, if is_trusted { trusted } else { unknown }, "{name}");
            }
        }
    }

    #[test]
    fn only_https_needs_certificates_of_the_system() {
        let none = |_| Err(rustls::Error::General("none".to_string()));
        let network = Network::with_trust(worker(), times(), false, none).unwrap();
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        let (_exchange, pool) = open(&network, &silent_after(answer));
        assert_eq!(result::<Head>(&pool).unwrap().unwrap().status, 200);
        let (_, url, ..) = servers(&root("root")).remove(0);
        let (_exchange, pool) = open(&network, &url);
        let trouble = result::<Head>(&pool).unwrap().unwrap_err();
        assert_eq!(trouble.kind, "roots");
    }

    #[test]
    fn the_end_waits_for_no_request() {
        let network = Network::new(worker(), times(), false).unwrap();
        let (_exchange, pool) = open(&network, &silent_after(b""));
        let start = std::time::Instant::now();
        drop(network);
        assert!(start.elapsed() < LONG);
        // (What waited is gone, or was told so.)
        assert!(!matches!(result::<Head>(&pool), Ok(Ok(_))));
    }
}
