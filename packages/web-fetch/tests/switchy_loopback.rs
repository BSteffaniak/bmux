//! The `switchy-http` transport against a scripted HTTP/1.1 server on a real loopback
//! socket: fetch's own redirect handling and cookie jar run over `switchy_http`.
//!
//! ```sh
//! cargo test -p bmux_web_fetch --features switchy-http --test switchy_loopback
//! ```
//!
//! It runs on switchy's native runtime, which its sockets need: with
//! `switchy-http-simulator` too (as with `--all-features`) the simulator is the build's
//! default backend, and `switchy_http` keeps the transport's deadlines and tasks on the
//! sockets' runtime.
#![cfg(feature = "switchy-http")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use bmux_web_fetch::switchy_transport::SwitchyTransport;
use bmux_web_fetch::{
    AddressKind, CredentialsMode, FetchClient, FetchConfig, Fetcher, HeaderList, HttpRequest,
    NetworkError, NetworkErrorKind, Request, StaticHost, Transport as _, Url,
};

fn read_head(stream: &mut impl Read) -> Option<String> {
    let mut buffer = Vec::new();
    let mut byte = [0u8; 1];
    while !buffer.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        buffer.push(byte[0]);
    }
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

#[test]
fn fetch_over_switchy_http() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut heads = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let head = read_head(&mut stream).unwrap();
            let reply: &[u8] = if head.starts_with("GET /start ") {
                b"HTTP/1.1 302 Found\r\nLocation: /final\r\nSet-Cookie: sid=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
            };
            stream.write_all(reply).unwrap();
            heads.push(head);
        }
        heads
    });
    let jar = bmux_web_fetch::cookies::shared_jar();
    let fetcher = Fetcher::new(
        SwitchyTransport::new().unwrap(),
        Arc::new(StaticHost::default()),
        FetchConfig {
            cookies: Some(Arc::new(jar.clone())),
            ..FetchConfig::default()
        },
    );
    let url = Url::parse(&format!("{base}/start")).unwrap();
    let client = FetchClient::new(Url::parse(&format!("{base}/page")).unwrap());
    let request = Request::new(url)
        .with_credentials(CredentialsMode::Include)
        .with_client(client);
    let runtime = switchy_async::native::runtime::Runtime::new();
    let (response, body) = runtime
        .handle()
        .block_on(fetcher.fetch_bytes(request))
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(body, b"hello");
    assert_eq!(response.url().unwrap().path(), "/final");
    let heads = server.join().unwrap();
    assert!(heads[1].starts_with("GET /final "));
    assert!(
        heads[1].to_ascii_lowercase().contains("cookie: sid=1"),
        "{}",
        heads[1]
    );
    assert_eq!(jar.lock().unwrap().len(), 1);
}

#[test]
fn a_connection_goes_no_nearer_than_its_request_may() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut heads = Vec::new();
        while let Some(head) = read_head(&mut stream) {
            heads.push(head);
            let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi";
            stream.write_all(reply).unwrap();
        }
        heads
    });
    let runtime = switchy_async::native::runtime::Runtime::new();
    let transport = SwitchyTransport::new().unwrap();
    let send = |path: &str, nearest| {
        let request = HttpRequest {
            method: "GET".to_owned(),
            url: Url::parse(&format!("{base}{path}")).unwrap(),
            headers: HeaderList::new(),
            body: None,
            timeout: None,
            nearest,
        };
        runtime.handle().block_on(async {
            let response = transport.send(request).await?;
            let address = response.address;
            assert_eq!(response.body.read_all(None).await?, b"hi");
            Ok::<_, NetworkError>(address)
        })
    };
    let refused = NetworkErrorKind::Address(AddressKind::Loopback);
    assert_eq!(send("/new", AddressKind::Public).unwrap_err().kind, refused);
    let address = send("/a", AddressKind::Loopback).unwrap();
    assert_eq!(address, Some(AddressKind::Loopback));
    // The connection is kept now, but not for this one.
    assert_eq!(
        send("/kept", AddressKind::Private).unwrap_err().kind,
        refused
    );
    send("/b", AddressKind::Loopback).unwrap();
    drop(transport);
    drop(runtime);
    let heads = server.join().unwrap();
    assert_eq!(heads.len(), 2, "{heads:?}");
}
