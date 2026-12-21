//! The `switchy-http` transport against a scripted HTTP/1.1 server on a real loopback
//! socket: fetch's own redirect handling and cookie jar run over `switchy_http`.
//!
//! ```sh
//! cargo test -p bmux_web_fetch --features switchy-http --test switchy_loopback
//! ```
//!
//! `switchy-http-simulator` selects the switchy simulator as the async backend for the
//! whole build, where a real socket cannot run (its sockets need the native runtime), so
//! with it (as with `--all-features`) this test is compiled out.
#![cfg(all(feature = "switchy-http", not(feature = "switchy-http-simulator")))]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use bmux_web_fetch::switchy_transport::SwitchyTransport;
use bmux_web_fetch::{
    CredentialsMode, FetchClient, FetchConfig, Fetcher, Request, StaticHost, Url,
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
    let runtime = switchy_async::runtime::Runtime::new();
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
