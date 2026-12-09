//! A TCP proxy in front of a local relay, which a test can throttle or close to new
//! connections mid-session.
//!
//! Endpoints reach a relay over one long-lived TCP connection each (HTTP, upgraded to the
//! relay protocol), so a relay URL that names the proxy puts every byte through it. Throttled,
//! each direction of each connection passes at most the given rate, paced from a token
//! bucket as a relay's own rate limit is: bytes through at a fixed rate however much is
//! queued, while the queue (in the sockets' buffers) and so the round trip grow.
//! Closed to new connections, it keeps the ones it has: an endpoint already homed there
//! stays reachable, one that comes later cannot get through. Delayed, every byte arrives that
//! much later (a distant relay), at whatever rate.

use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the proxy's threads share.
#[derive(Debug, Default)]
struct Shared {
    /// Bytes per second each direction of each connection may pass; 0 for no limit.
    rate: AtomicU64,
    /// Microseconds every byte is held before it is passed on.
    delay_micros: AtomicU64,
    /// New connections are closed at once.
    refuse: AtomicBool,
    stopped: AtomicBool,
    /// Bytes passed, both directions together.
    forwarded: AtomicU64,
    /// Connections accepted (refused ones too).
    accepted: AtomicU64,
    /// Every socket of every connection, to close them when the proxy stops.
    sockets: Mutex<Vec<TcpStream>>,
}

/// A running proxy; stops (closing every connection) when dropped.
pub struct TcpProxy {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

impl TcpProxy {
    /// A proxy on 127.0.0.1 to the relay at `relay_url` (`http://ip:port`).
    #[must_use]
    pub fn start(relay_url: &str) -> Self {
        let target: SocketAddr = relay_url
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .parse()
            .expect("a loopback relay address");
        let listener =
            TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind proxy");
        let addr = listener.local_addr().expect("proxy address");
        let shared = Arc::new(Shared::default());
        let accepting = Arc::clone(&shared);
        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if accepting.stopped.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(client) = incoming else { continue };
                accepting.accepted.fetch_add(1, Ordering::SeqCst);
                if accepting.refuse.load(Ordering::SeqCst) {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                }
                let Ok(server) = TcpStream::connect(target) else {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                };
                join(&accepting, client, server);
            }
        });
        Self { addr, shared }
    }

    /// The relay URL that goes through the proxy.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Pass at most `bytes_per_second` each way on every connection, from now on.
    pub fn throttle(&self, bytes_per_second: u64) {
        self.shared
            .rate
            .store(bytes_per_second.max(1), Ordering::SeqCst);
    }

    /// Hold every byte `delay` before passing it on, each way, from now on.
    pub fn delay(&self, delay: Duration) {
        self.shared.delay_micros.store(
            u64::try_from(delay.as_micros()).unwrap_or(u64::MAX),
            Ordering::SeqCst,
        );
    }

    /// Close new connections at once (`true`), keeping the ones already made.
    pub fn refuse_new(&self, refuse: bool) {
        self.shared.refuse.store(refuse, Ordering::SeqCst);
    }

    /// Bytes passed so far, both directions together.
    #[must_use]
    pub fn forwarded(&self) -> u64 {
        self.shared.forwarded.load(Ordering::SeqCst)
    }

    /// Connections accepted so far, refused ones too.
    #[must_use]
    pub fn accepted(&self) -> u64 {
        self.shared.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for TcpProxy {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        for socket in self
            .shared
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
        // Wake the accept loop so it sees the stop.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
    }
}

/// Pump both directions of one connection, each on its own thread.
fn join(shared: &Arc<Shared>, client: TcpStream, server: TcpStream) {
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let clones = (client.try_clone(), server.try_clone());
    let (Ok(client_reader), Ok(server_reader)) = clones else {
        return;
    };
    {
        let mut sockets = shared
            .sockets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for socket in [&client, &server] {
            if let Ok(socket) = socket.try_clone() {
                sockets.push(socket);
            }
        }
    }
    for (from, to) in [(client_reader, server), (server_reader, client)] {
        let shared = Arc::clone(shared);
        std::thread::spawn(move || pump(&shared, from, to));
    }
}

/// Copy `from` to `to` until either ends: read paced by the shared rate, each chunk written
/// once the shared delay after it was read has passed.
fn pump(shared: &Arc<Shared>, mut from: TcpStream, mut to: TcpStream) {
    // Bounded, so a stalled writer stops the reads behind it (backpressure, as a socket).
    let (chunks, delayed) = std::sync::mpsc::sync_channel::<(Instant, Vec<u8>)>(64);
    let writing = Arc::clone(shared);
    let writer = std::thread::spawn(move || {
        for (due, chunk) in delayed {
            let wait = due.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                // The delay is the fixture's latency itself; nothing waits on it for an outcome.
                std::thread::sleep(wait);
            }
            if to.write_all(&chunk).is_err() {
                break;
            }
            writing.forwarded.fetch_add(
                u64::try_from(chunk.len()).unwrap_or(u64::MAX),
                Ordering::SeqCst,
            );
        }
        let _ = to.shutdown(Shutdown::Write);
    });
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut bucket = Bucket::default();
    loop {
        let rate = shared.rate.load(Ordering::SeqCst);
        let limit = if rate == 0 {
            buffer.len()
        } else {
            bucket.burst(rate).min(buffer.len())
        };
        let read = match from.read(&mut buffer[..limit]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if rate != 0 {
            bucket.take(rate, read);
        }
        let due =
            Instant::now() + Duration::from_micros(shared.delay_micros.load(Ordering::SeqCst));
        if chunks.send((due, buffer[..read].to_vec())).is_err() {
            break;
        }
    }
    drop(chunks);
    let _ = writer.join();
    let _ = from.shutdown(Shutdown::Read);
}

/// A token bucket: `rate` bytes a second, at most a twentieth of a second's worth at once.
#[derive(Debug, Default)]
struct Bucket {
    tokens: f64,
    last: Option<Instant>,
}

impl Bucket {
    /// The most bytes one read may take at `rate`: a twentieth of a second's worth, at least
    /// one packet.
    fn burst(&self, rate: u64) -> usize {
        usize::try_from((rate / 20).max(1_500)).unwrap_or(usize::MAX)
    }

    /// Spend `bytes` at `rate`, waiting until the bucket holds them.
    #[allow(clippy::cast_precision_loss)] // Rates and reads are far below 2^52 bytes.
    fn take(&mut self, rate: u64, bytes: usize) {
        let rate = rate as f64;
        let burst = self.burst(rate as u64) as f64;
        let now = Instant::now();
        let elapsed = self
            .last
            .map_or(0.0, |last| now.duration_since(last).as_secs_f64());
        self.tokens = (self.tokens + elapsed * rate).min(burst);
        self.last = Some(now);
        self.tokens -= bytes as f64;
        if self.tokens < 0.0 {
            // Pacing the copy is the throttle itself; nothing waits on this for an outcome.
            std::thread::sleep(Duration::from_secs_f64(-self.tokens / rate));
            self.tokens = 0.0;
            self.last = Some(Instant::now());
        }
    }
}
