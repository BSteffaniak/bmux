//! Sockets of pages over `switchy_http` against servers on loopback sockets.
//!
//! ```sh
//! cargo test -p bmux_web_fetch --features switchy-http --test switchy_sockets
//! ```
#![cfg(feature = "switchy-http")]

use std::future::poll_fn;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bmux_web_fetch::body::BoxFuture;
use bmux_web_fetch::headers::HeaderList;
use bmux_web_fetch::page::PageFetcher;
use bmux_web_fetch::socket::{
    MAX_MESSAGE_BYTES, MAX_WAITING_BYTES, SocketAnswer, SocketEnd, SocketEvent, SocketMessage,
    SocketRequest, Sockets,
};
use bmux_web_fetch::switchy_socket::serve;
use bmux_web_fetch::transport::NoNetwork;
use bmux_web_fetch::{
    AddressKind, FetchClient, FetchConfig, HttpRequest, NetworkError, NetworkErrorKind, Socket,
    SocketTransport, StaticHost, Url,
};
use switchy_async::native::runtime::{Handle, Runtime};
use switchy_async::native::time::sleep;
use switchy_http::native::Client;
use switchy_http_wire::ws::{CloseFrame, Decoder, Message, Role, Upgrade, encode};
use switchy_http_wire::{Limits, Parsed, Request, parse_request};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Serves every connection as a task of the runtime.
struct Transport {
    client: Client,
    runtime: Handle,
}

impl SocketTransport for Transport {
    fn connect(
        &self,
        request: SocketRequest,
    ) -> BoxFuture<'static, Result<SocketAnswer, NetworkError>> {
        let slot = Arc::new(Mutex::new(None));
        let client = self.client.clone();
        let filled = Arc::clone(&slot);
        self.runtime.spawn(async move {
            let answer = |answer| {
                *filled.lock().unwrap() = Some(answer);
                true
            };
            serve(&client, request, answer, sleep).await;
        });
        Box::pin(async move {
            loop {
                if let Some(answer) = slot.lock().unwrap().take() {
                    return answer;
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
    }
}

/// The server's side of a connection.
struct Server {
    stream: TcpStream,
    decoder: Decoder,
    buffer: Vec<u8>,
    request: Request,
}

impl Server {
    fn accept(mut stream: TcpStream, protocol: Option<&str>) -> Self {
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut buffer = Vec::new();
        let request = loop {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            buffer.push(byte[0]);
            if let Parsed::Complete(head, _) = parse_request(&buffer, &Limits::DEFAULT).unwrap() {
                break head;
            }
        };
        let mut answer = Vec::new();
        let upgrade = Upgrade::from_request(&request).unwrap();
        upgrade.accept(protocol).encode(&mut answer);
        stream.write_all(&answer).unwrap();
        Self {
            stream,
            decoder: Decoder::new(Role::Server, 1 << 26, 1 << 26),
            buffer: Vec::new(),
            request,
        }
    }

    fn send(&mut self, message: &Message) {
        let mut out = Vec::new();
        encode(message, None, &mut out);
        self.stream.write_all(&out).unwrap();
    }

    /// The next message, or nothing at the end of the connection.
    fn next(&mut self) -> Option<Message> {
        loop {
            let (message, taken) = self.decoder.decode(&self.buffer).unwrap();
            self.buffer.drain(..taken);
            if message.is_some() {
                return message;
            }
            let mut chunk = vec![0; 64 * 1024];
            let read = self.stream.read(&mut chunk).unwrap_or(0);
            if read == 0 {
                return None;
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

fn frame(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.to_owned(),
    }))
}

struct Test<T> {
    runtime: Runtime,
    socket: Socket,
    protocol: String,
    server: JoinHandle<T>,
}

/// Connects a page to a server that does `work`, whose subprotocol is `chat`.
fn connect<T: Send + 'static>(work: impl FnOnce(Server) -> T + Send + 'static) -> Test<T> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/x", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        work(Server::accept(stream, Some("chat")))
    });
    let runtime = Runtime::new();
    let sockets = Arc::new(Sockets::new(Arc::new(Transport {
        client: Client::builder().no_proxy().build().unwrap(),
        runtime: runtime.handle(),
    })));
    let page = PageFetcher::new(
        NoNetwork,
        Arc::new(StaticHost::default()),
        FetchConfig::default(),
        FetchClient::new(Url::parse("http://page.test/").unwrap()),
    );
    let opening = page.open_socket(&sockets, &url, vec!["chat".to_owned()]);
    let (socket, protocol) = runtime.handle().block_on(opening).unwrap();
    Test {
        runtime,
        socket,
        protocol,
        server,
    }
}

impl<T> Test<T> {
    fn event(&self) -> SocketEvent {
        let next = poll_fn(|cx| self.socket.poll_event(cx));
        self.runtime.handle().block_on(async {
            switchy_async::native::time::timeout(TIMEOUT, next)
                .await
                .expect("an event")
        })
    }

    fn end(&self) -> SocketEnd {
        match self.event() {
            SocketEvent::End(end) => end,
            SocketEvent::Message(_) => panic!("a message, not the end"),
        }
    }

    /// Waits while the connection goes on.
    fn wait(&self, time: Duration) {
        self.runtime.handle().block_on(sleep(time));
    }
}

fn text(text: &str) -> SocketMessage {
    SocketMessage::Text(text.to_owned())
}

#[test]
fn a_page_and_a_server_talk() {
    let test = connect(|mut server| {
        server.send(&Message::Ping(b"p".to_vec()));
        assert_eq!(server.next(), Some(Message::Pong(b"p".to_vec())));
        while let Some(message) = server.next() {
            server.send(&message);
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
        server.request
    });
    assert_eq!(test.protocol, "chat");
    let big = SocketMessage::Binary(vec![7; 3_000_000]);
    test.socket.send(text("h\u{e9}"));
    test.socket.send(big.clone());
    test.socket.send(text(""));
    assert_eq!(test.event(), SocketEvent::Message(text("h\u{e9}")));
    assert_eq!(test.event(), SocketEvent::Message(big));
    assert_eq!(test.event(), SocketEvent::Message(text("")));
    assert_eq!(test.socket.unsent(), 0);
    let bye = Some((3000, "bye".to_owned()));
    test.socket.close(bye.clone());
    assert_eq!(test.end(), SocketEnd::clean(bye));
    let request = test.server.join().unwrap();
    assert_eq!(request.target, "/x");
    assert_eq!(request.headers.get("origin"), Some("http://page.test"));
    assert_eq!(request.headers.get("sec-websocket-protocol"), Some("chat"));
}

#[test]
fn a_close_of_the_server_is_answered() {
    let test = connect(|mut server| {
        server.send(&Message::Text("last".to_owned()));
        server.send(&frame(1012, "restart"));
        server.next()
    });
    assert_eq!(test.event(), SocketEvent::Message(text("last")));
    let close = Some((1012, "restart".to_owned()));
    assert_eq!(test.end(), SocketEnd::clean(close));
    assert_eq!(test.server.join().unwrap(), Some(frame(1012, "")));
}

/// What a page gets when the server sends `bytes`, and the code that it answers.
fn violation(bytes: Vec<u8>) -> (SocketEnd, Option<u16>) {
    let test = connect(move |mut server| {
        // (The client may stop before all is read.)
        let _ = server.stream.write_all(&bytes);
        match server.next() {
            Some(Message::Close(Some(frame))) => Some(frame.code),
            _ => None,
        }
    });
    let end = test.end();
    (end, test.server.join().unwrap())
}

#[test]
fn violations_end_the_connection_with_their_code() {
    let mut too_long = vec![0x82, 127];
    too_long.extend((MAX_MESSAGE_BYTES as u64 + 1).to_be_bytes());
    for (bytes, code) in [
        (b"\x81\x01\xff".to_vec(), 1007),
        (b"\x83\x00".to_vec(), 1002),
        (b"\x81\x81\0\0\0\0a".to_vec(), 1002),
        (b"\xc1\x00".to_vec(), 1002),
        (too_long, 1009),
    ] {
        let (end, answered) = violation(bytes);
        assert!(!end.was_clean && end.error.is_some());
        assert_eq!((end.code, answered), (1006, Some(code)));
    }
}

#[test]
fn a_connection_that_breaks_is_not_clean() {
    let test = connect(|mut server| server.send(&Message::Text("a".to_owned())));
    assert_eq!(test.event(), SocketEvent::Message(text("a")));
    let end = test.end();
    assert!(!end.was_clean && end.error.is_some() && end.code == 1006);
}

#[test]
fn a_server_that_ignores_a_close_is_left() {
    let test = connect(|mut server| {
        let close = server.next();
        // It goes on to send, and says no word about the close.
        let mut out = Vec::new();
        encode(&Message::Text("more".to_owned()), None, &mut out);
        while server.stream.write_all(&out).is_ok() {
            std::thread::sleep(Duration::from_millis(20));
        }
        close
    });
    let start = Instant::now();
    test.socket.close(None);
    assert_eq!(test.end(), SocketEnd::unclean(None));
    let time = start.elapsed();
    assert!(time > Duration::from_secs(9) && time < Duration::from_secs(15));
    assert_eq!(test.server.join().unwrap(), Some(Message::Close(None)));
}

#[test]
fn a_page_that_goes_says_goodbye() {
    let Test {
        runtime,
        socket,
        server,
        ..
    } = connect(|mut server| (server.next(), server.next()));
    drop(socket);
    runtime.handle().block_on(sleep(Duration::from_millis(500)));
    assert_eq!(server.join().unwrap(), (Some(frame(1001, "")), None));
}

#[test]
fn a_page_that_does_not_read_holds_the_server_back() {
    const PIECE: usize = 256 * 1024;
    let sent = Arc::new(Mutex::new(0));
    let count = Arc::clone(&sent);
    let test = connect(move |mut server| {
        for _ in 0..200 {
            server.send(&Message::Binary(vec![0; PIECE]));
            *count.lock().unwrap() += PIECE;
        }
        server.send(&frame(1000, ""));
        server.next();
    });
    test.wait(Duration::from_millis(1500));
    assert!(test.socket.bytes() <= MAX_WAITING_BYTES + PIECE + 1024);
    // (The sockets of the system hold some, too.)
    assert!(*sent.lock().unwrap() < 100 * PIECE);
    let mut count = 0;
    while let SocketEvent::Message(message) = test.event() {
        assert_eq!(message.len(), PIECE);
        count += 1;
    }
    assert_eq!(count, 200);
    test.server.join().unwrap();
}

#[test]
fn both_sides_may_send_much_at_once() {
    const MUCH: usize = 12 * 1024 * 1024;
    let test = connect(|mut server| {
        server.send(&Message::Binary(vec![1; MUCH]));
        server
            .next()
            .is_some_and(|message| message == Message::Binary(vec![2; MUCH]))
    });
    test.socket.send(SocketMessage::Binary(vec![2; MUCH]));
    let expected = SocketMessage::Binary(vec![1; MUCH]);
    assert!(test.event() == SocketEvent::Message(expected));
    // (The runtime runs only while the test waits.)
    while !test.server.is_finished() {
        test.wait(Duration::from_millis(5));
    }
    assert!(test.server.join().unwrap());
}

#[test]
fn a_server_that_is_too_near_is_not_asked() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let runtime = Runtime::new();
    let transport = Transport {
        client: Client::builder().no_proxy().build().unwrap(),
        runtime: runtime.handle(),
    };
    let connect = |nearest| {
        let request = HttpRequest {
            method: "GET".to_owned(),
            url: Url::parse(&url).unwrap(),
            headers: HeaderList::new(),
            body: None,
            timeout: Some(Duration::from_millis(300)),
            nearest,
        };
        let connecting = transport.connect(SocketRequest {
            request,
            protocols: Vec::new(),
        });
        runtime.handle().block_on(connecting).unwrap_err().kind
    };
    for nearest in [AddressKind::Public, AddressKind::Private] {
        let refused = NetworkErrorKind::Address(AddressKind::Loopback);
        assert_eq!(connect(nearest), refused);
        assert!(listener.accept().is_err());
    }
    // (Nobody answers here, but it is asked.)
    assert_eq!(connect(AddressKind::Loopback), NetworkErrorKind::Timeout);
    assert!(listener.accept().is_ok());
}
