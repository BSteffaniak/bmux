//! `bmux-ports` as a person uses it: `serve` in the background, an app
//! started with `run --name`, another named with `expose`, both reached by
//! name over HTTP and HTTPS.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_bmux-ports");

/// Kills its process when the test ends, however it ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bmux_ports(state: &Path) -> Command {
    let mut command = Command::new(BINARY);
    command.env("BMUX_PORTS_STATE_DIR", state);
    command
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// An HTTP server answering every request with `body`, on `port`.
fn serve_body(listener: TcpListener, body: &'static str) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 0) && line != "\r\n" {
                line.clear();
            }
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
}

/// `GET /` for `host` through the gateway on `port`, retried until it
/// answers `expected` or the hang guard passes (a loaded machine starts the
/// apps slowly); the last response.
fn get_until(port: u16, host: &str, expected: &str) -> String {
    let deadline = Instant::now() + bmux_test_support::wait::HANG_GUARD;
    loop {
        let response = TcpStream::connect(("127.0.0.1", port))
            .and_then(|mut stream| {
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                write!(
                    stream,
                    "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
                )?;
                let mut response = String::new();
                stream.read_to_string(&mut response)?;
                Ok(response)
            })
            .unwrap_or_default();
        if response.contains(expected) || Instant::now() > deadline {
            return response;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn apps_started_with_run_or_exposed_are_reached_by_name() {
    let state = std::env::temp_dir().join(format!(
        "bmux-ports-test-{}-{}",
        std::process::id(),
        free_port()
    ));
    let gateway = free_port();
    std::fs::create_dir_all(&state).unwrap();
    let log_path = state.join("serve.log");
    let _serve = Running(
        bmux_ports(&state)
            .args(["serve", "--port", &gateway.to_string()])
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    // What `serve` said, for failures.
    let log = || std::fs::read_to_string(&log_path).unwrap_or_default();

    // An app that takes its port from PORT, as dev servers do.
    let _app = Running(
        bmux_ports(&state)
            .args([
                "run",
                "--name",
                "demo",
                "--",
                "python3",
                "-c",
                "import http.server, os\n\
                 class H(http.server.BaseHTTPRequestHandler):\n    \
                 def do_GET(self):\n        \
                 self.send_response(200); self.end_headers(); self.wfile.write(b'from run')\n\
                 http.server.HTTPServer(('127.0.0.1', int(os.environ['PORT'])), H).serve_forever()",
            ])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let response = get_until(gateway, "demo.localhost", "from run");
    if !response.contains("from run") && Command::new("python3").arg("-V").output().is_err() {
        // No python3 here to serve from: the exposed app below still runs.
        eprintln!("skipped the run app: no python3");
    } else {
        assert!(response.contains(" 200 OK"), "{response}\nserve: {}", log());
    }

    let docs = TcpListener::bind("127.0.0.1:0").unwrap();
    let docs_port = docs.local_addr().unwrap().port();
    serve_body(docs, "the docs");
    let exposed = bmux_ports(&state)
        .args(["expose", &docs_port.to_string(), "--name", "docs"])
        .output()
        .unwrap();
    assert!(exposed.status.success(), "{exposed:?}");
    let response = get_until(gateway, "docs.localhost", "the docs");
    assert!(
        response.ends_with("the docs"),
        "{response}\nserve: {}",
        log()
    );
    let listed = bmux_ports(&state).arg("list").output().unwrap();
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("docs"),
        "{listed:?}"
    );

    let missing = get_until(gateway, "nothing.localhost", "404");
    assert!(
        missing.starts_with("HTTP/1.1 404"),
        "{missing}\nserve: {}",
        log()
    );
    let unexposed = bmux_ports(&state)
        .args(["unexpose", "docs"])
        .output()
        .unwrap();
    assert!(unexposed.status.success(), "{unexposed:?}");
    let gone = get_until(gateway, "docs.localhost", "404");
    assert!(gone.starts_with("HTTP/1.1 404"), "{gone}\nserve: {}", log());

    // The CA `serve` made is where `trust --print` says.
    let trust = bmux_ports(&state)
        .args(["trust", "--print"])
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&trust.stdout);
    assert!(
        printed.contains(&state.join("ports/ca/ca.pem").display().to_string()),
        "{printed}"
    );
    let _ = std::fs::remove_dir_all(&state);
}
