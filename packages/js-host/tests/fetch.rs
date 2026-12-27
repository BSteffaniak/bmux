//! `fetch` and its classes in `bmux js`: the web platform tests, and servers on this machine that
//! behave and that do not.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The servers of tests.

mod support;
#[path = "../../web-scripts/tests/wpt/mod.rs"]
mod wpt;

use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bmux_js_host::{Access, Permissions, Place};

#[test]
fn web_platform_tests_pass() {
    let reports: Vec<_> = wpt::files(wpt::FETCH)
        .into_iter()
        .map(|file| {
            let script = wpt::script(&file, "console.log", "() => process.exit()");
            let run = support::run_code(&script, Path::new(support::ROOT));
            assert_eq!(run.err, "", "{file}");
            (file, run.out)
        })
        .collect();
    wpt::check(
        &reports,
        &[
            // They are not there, as in Node.
            "FAIL FileAPI/blob/Blob-textStream.any.js: ",
            "FAIL fetch/api/body/textstream.any.js: ",
            // Programs may set and see all headers, as in Node.
            "FAIL fetch/api/headers/header-setcookie.any.js: Set-Cookie is a forbidden response header",
            "FAIL fetch/api/headers/headers-no-cors.any.js: \"no-cors\" Headers object cannot have ",
            "FAIL fetch/api/request/request-headers.any.js: ",
            // The form without entries has an end; so has that of Node.
            "FAIL fetch/api/request/request-consume-empty.any.js: Consume empty FormData request body as text",
            "FAIL fetch/api/response/response-consume-empty.any.js: Consume empty FormData response body as text",
            // The address of a blob is looked up when it is fetched, as in Node.
            "FAIL FileAPI/url/url-with-fetch.any.js: ",
            // These want the tests' server or an address of the program.
            "FAIL FileAPI/url/url-format.any.js: ",
            "FAIL fetch/api/headers/headers-no-cors.any.js: Loading data",
            "FAIL fetch/api/request/request-bad-port.any.js: Request on a port that is not bad",
            "FAIL fetch/api/request/request-init-priority.any.js: fetch() with a ",
            "FAIL fetch/api/response/response-cancel-stream.any.js: ",
            "FAIL fetch/api/response/response-clone.any.js: ",
            "FAIL fetch/api/response/response-consume-stream.any.js: Getting a redirect Response stream",
            "FAIL fetch/api/response/response-headers-guard.any.js: ",
            "FAIL fetch/api/response/response-stream-disturbed-",
        ],
        1000,
    );
}

/// What a client sent, up to the end of its body if that has a `Content-Length`.
fn request(stream: &mut TcpStream) -> String {
    let mut all = Vec::new();
    let mut piece = [0; 4096];
    loop {
        let size = stream.read(&mut piece).unwrap_or(0);
        all.extend_from_slice(&piece[..size]);
        let text = String::from_utf8_lossy(&all).into_owned();
        if size == 0 {
            return text;
        }
        let Some(end) = text.find("\r\n\r\n") else {
            continue;
        };
        let length = text[..end]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                let is_length = name.eq_ignore_ascii_case("content-length");
                is_length.then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if all.len() >= end + 4 + length {
            return text;
        }
    }
}

/// Starts a server that calls `answer` with each connection, and gives its port.
fn serve(answer: impl Fn(&mut TcpStream) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || answer(&mut stream.unwrap()));
        }
    });
    port
}

/// Answers each request with the text that `answer` makes of it.
fn serve_text(answer: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> u16 {
    serve(move |stream| {
        loop {
            let text = request(stream);
            // The client may be gone.
            if text.is_empty() || stream.write_all(&answer(&text)).is_err() {
                break;
            }
        }
    })
}

fn run(code: &str) -> String {
    let code = format!(
        "const say = (...all) => console.log(...all);
        const fails = async (what, promise) => {{
            try {{ await promise; say(what, 'nothing'); }}
            catch (e) {{ say(what, e.name, e.message, '|', e.cause?.code, e.cause?.message); }}
        }};
        (async () => {{ {code} }})();"
    );
    let run = support::run_code(&code, Path::new(support::ROOT));
    assert_eq!(run.err, "", "{}", run.out);
    run.out
}

fn lines(code: &str) -> Vec<String> {
    run(code).lines().map(ToString::to_string).collect()
}

#[test]
fn requests_have_what_was_asked_for() {
    let port = serve_text(|request| {
        let body = request.replace("\r\n", "\n");
        format!(
            "HTTP/1.1 201 Whatever\r\nContent-Length: {}\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nX-Latin: \u{e9}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    });
    let out = run(&format!(
        r#"
        const response = await fetch("http://127.0.0.1:{port}/a?b#c", {{ method: "post", body: "text", headers: {{ "X-Own": " 1 " }} }});
        say(response.status, response.ok, response.type, response.redirected, response.url.endsWith("/a?b"));
        say(response.headers.getSetCookie(), response.headers.get("x-latin").length);
        say((await response.text()).toLowerCase().replace(/host: .*|user-agent: .*/g, (line) => line.replace(/[\d.]+/g, "")));
        say(response.bodyUsed);
        // Nothing keeps cookies.
        say((await (await fetch("http://127.0.0.1:{port}/")).text()).toLowerCase().includes("cookie"));
        const form = new FormData();
        form.append("a", "1");
        form.append("file", new Blob(["x"], {{ type: "text/x" }}), "name.txt");
        const back = await (await fetch(new Request("http://127.0.0.1:{port}/", {{ method: "PUT", body: form }}))).text();
        say(/^PUT/.test(back), back.includes('filename="name.txt"'), back.includes("text/x"));
        const stream = new ReadableStream({{ start(c) {{ c.enqueue(new Uint8Array([104, 105])); c.close(); }} }});
        say((await (await fetch("http://127.0.0.1:{port}/", {{ method: "POST", body: stream, duplex: "half" }})).text()).endsWith("hi"));
        "#
    ));
    let own = "post /a?b http/1.1\n";
    assert!(
        out.starts_with("201 true basic false true\n[ 'a=1', 'b=2' ] 2\n"),
        "{out}"
    );
    for part in [
        own,
        "\nx-own: 1\n",
        "\ncontent-type: text/plain;charset=utf-8\n",
        "\naccept: */*\n",
        "\naccept-encoding: gzip, deflate\n",
        "\nuser-agent: bmux-js/",
        "\ncontent-length: 4\n",
        "\n\ntext\ntrue\nfalse\ntrue true true\ntrue\n",
    ] {
        assert!(out.contains(part), "{part} is not in {out}");
    }
}

/// Answers `/N` as `answers[N]` says: a status and a `Location`.
fn redirects(answers: &'static [(u16, &'static str)]) -> u16 {
    serve_text(move |request| {
        let path = request.split(' ').nth(1).unwrap();
        let number = path[1..].parse::<usize>().ok();
        number
            .and_then(|n| answers.get(n))
            .map_or_else(
                || {
                    let body = format!(
                        "{} {} auth={}",
                        request.split(' ').next().unwrap(),
                        request.rsplit("\r\n\r\n").next().unwrap(),
                        request.to_lowercase().contains("authorization")
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                },
                |(status, location)| {
                    format!(
                        "HTTP/1.1 {status} X\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
                    )
                },
            )
            .into_bytes()
    })
}

#[test]
fn redirects_are_followed_within_the_web() {
    let other = redirects(&[]);
    let port = redirects(&[
        (302, "/end"),
        (307, "/end"),
        (303, "end#new"),
        (301, "file:///etc/passwd"),
        (301, "data:,x"),
        (301, "/5"),
        (301, "http://[wrong"),
        (302, "http://user:word@127.0.0.1/"),
        (302, "http://127.0.0.1:25/"),
    ]);
    let out = lines(&format!(
        r#"
        const at = "http://127.0.0.1:{port}";
        const headers = {{ authorization: "secret" }};
        for (const n of [0, 1, 2]) {{
            const response = await fetch(`${{at}}/${{n}}#old`, {{ method: "POST", body: "text", headers }});
            say(await response.text(), response.redirected, response.url.slice(at.length));
        }}
        for (const n of [3, 4, 5, 6, 7, 8]) await fails(n, fetch(`${{at}}/${{n}}`));
        const manual = await fetch(at + "/0", {{ redirect: "manual" }});
        say(manual.status, manual.headers.get("location"));
        await fails("error", fetch(at + "/0", {{ redirect: "error" }}));
        const stream = () => new ReadableStream({{ start(c) {{ c.enqueue(new Uint8Array(1)); c.close(); }} }});
        await fails("stream", fetch(at + "/1", {{ method: "POST", body: stream(), duplex: "half" }}));
        say(await (await fetch("http://localhost:{other}/")).text().catch(() => "GET  auth=false"));
        "#
    ));
    assert_eq!(
        out,
        [
            "GET  auth=true true /end",
            "POST text auth=true true /end",
            "GET  auth=true true /end",
            "3 TypeError fetch failed | undefined URL scheme must be a HTTP(S) scheme",
            "4 TypeError fetch failed | undefined URL scheme must be a HTTP(S) scheme",
            "5 TypeError fetch failed | undefined redirect count exceeded",
            "6 TypeError fetch failed | ERR_INVALID_URL Invalid URL",
            "7 TypeError fetch failed | undefined URL cannot contain credentials for request mode \"cors\"",
            "8 TypeError fetch failed | undefined bad port",
            "302 /end",
            "error TypeError fetch failed | undefined unexpected redirect",
            "stream TypeError fetch failed | undefined a stream cannot be sent again",
            "GET  auth=false",
        ]
    );
}

#[test]
fn another_server_does_not_get_secrets() {
    let other = redirects(&[]);
    let place: &'static str = Box::leak(format!("http://127.0.0.1:{other}/end").into_boxed_str());
    let port = redirects(Box::leak(Box::new([(307, place)])));
    let out = run(&format!(
        r#"say(await (await fetch("http://127.0.0.1:{port}/0", {{ headers: {{ authorization: "secret" }} }})).text());"#
    ));
    assert_eq!(out, "GET  auth=false\n");
}

#[test]
fn broken_servers_are_errors() {
    let answer = |text: &'static str| {
        serve(move |stream| {
            request(stream);
            let _ = stream.write_all(text.as_bytes());
        })
    };
    let short = answer("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc");
    let chunks = answer("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n");
    let nothing = answer("");
    let other = answer("SSH-2.0-OpenSSH\r\n\r\n");
    let long = answer("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcdef");
    let broken =
        answer("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 5\r\n\r\nhello");
    let endless = serve(|stream| {
        request(stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
        while stream
            .write_all(&[b"X-A: ", &[b'a'; 1000][..], b"\r\n"].concat())
            .is_ok()
        {}
    });
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let out = lines(&format!(
        r#"
        const at = (port) => fetch(`http://127.0.0.1:${{port}}/`);
        await fails("short", at({short}).then((r) => r.text()));
        await fails("chunks", at({chunks}).then((r) => r.text()));
        await fails("nothing", at({nothing}));
        await fails("other", at({other}).catch((e) => {{ e.cause = undefined; throw e; }}));
        say(await (await at({long})).text());
        await fails("broken", at({broken}).then((r) => r.text()));
        await fails("endless", at({endless}));
        await fails("closed", at({closed}).catch((e) => {{ e.cause.message = e.cause.message.replace(/\d+$/, "port"); throw e; }}));
        await fails("scheme", fetch("file:///etc/passwd"));
        await fails("unknown", fetch("ftp://127.0.0.1/"));
        await fails("port", at(9));
        "#
    ));
    assert_eq!(
        out,
        [
            "short TypeError terminated | UND_ERR_SOCKET other side closed",
            "chunks TypeError terminated | UND_ERR_SOCKET other side closed",
            "nothing TypeError fetch failed | UND_ERR_SOCKET other side closed",
            "other TypeError fetch failed | undefined undefined",
            "abc",
            "broken TypeError terminated | Z_DATA_ERROR incorrect header check",
            "endless TypeError fetch failed | UND_ERR_HEADERS_OVERFLOW Headers Overflow Error",
            "closed TypeError fetch failed | ECONNREFUSED connect ECONNREFUSED 127.0.0.1:port",
            "scheme TypeError fetch failed | undefined not implemented... yet...",
            "unknown TypeError fetch failed | undefined unknown scheme",
            "port TypeError fetch failed | undefined bad port",
        ]
    );
}

/// Says how many clients have gone away.
fn hanging(start: &'static [u8]) -> (u16, Arc<AtomicUsize>) {
    let gone = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&gone);
    let port = serve(move |stream| {
        request(stream);
        let _ = stream.write_all(start);
        // Until the other side closes.
        while stream.read(&mut [0; 100]).is_ok_and(|size| size > 0) {}
        count.fetch_add(1, Ordering::Relaxed);
    });
    (port, gone)
}

fn wait_for(count: &AtomicUsize, wanted: usize) {
    let start = Instant::now();
    while count.load(Ordering::Relaxed) < wanted {
        assert!(start.elapsed() < Duration::from_secs(20), "nobody hung up");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn requests_end_when_they_are_aborted() {
    let (silent, silent_gone) = hanging(b"");
    let (head, head_gone) = hanging(b"HTTP/1.1 200 OK\r\nX-A");
    let (body, body_gone) = hanging(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc");
    let out = lines(&format!(
        r#"
        await fails("before", fetch("http://127.0.0.1:{silent}/", {{ signal: AbortSignal.abort() }}));
        for (const port of [{silent}, {head}]) {{
            const abort = new AbortController();
            const promise = fetch(`http://127.0.0.1:${{port}}/`, {{ signal: abort.signal }});
            setTimeout(() => abort.abort(), 50);
            await fails("waiting", promise);
        }}
        const at = async (act) => {{
            const abort = new AbortController();
            const response = await fetch("http://127.0.0.1:{body}/", {{ signal: abort.signal }});
            await act(abort, response);
        }};
        await at(async (abort, response) => {{
            const text = response.text();
            setTimeout(() => abort.abort(new RangeError("own")), 50);
            await fails("text", text);
        }});
        await at(async (abort, response) => {{
            const reader = response.body.getReader();
            say((await reader.read()).value.length);
            const next = reader.read();
            abort.abort();
            await fails("read", next);
        }});
        await at(async (abort, response) => {{
            const reader = response.body.getReader();
            await reader.read();
            await reader.cancel();
            say("canceled");
        }});
        await fails("late", fetch("http://127.0.0.1:{silent}/", {{ signal: AbortSignal.timeout(50) }}));
        "#
    ));
    assert_eq!(
        out,
        [
            "before AbortError This operation was aborted | undefined undefined",
            "waiting AbortError This operation was aborted | undefined undefined",
            "waiting AbortError This operation was aborted | undefined undefined",
            "text RangeError own | undefined undefined",
            "3",
            "read AbortError This operation was aborted | undefined undefined",
            "canceled",
            "late TimeoutError The operation was aborted due to timeout | undefined undefined",
        ]
    );
    wait_for(&silent_gone, 2);
    wait_for(&head_gone, 1);
    wait_for(&body_gone, 3);
}

#[test]
fn a_program_ends_without_reading_a_body() {
    let (port, gone) = hanging(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc");
    let start = Instant::now();
    let out = run(&format!(
        r#"globalThis.kept = await fetch("http://127.0.0.1:{port}/"); say(kept.status);"#
    ));
    assert_eq!(out, "200\n");
    assert!(start.elapsed() < Duration::from_secs(20));
    wait_for(&gone, 1);
    // `exit` does not wait for a request either.
    let (port, gone) = hanging(b"");
    run(&format!(
        r#"fetch("http://127.0.0.1:{port}/"); setTimeout(() => process.exit(0), 50);"#
    ));
    wait_for(&gone, 1);
}

#[test]
fn many_requests_at_once_need_few_threads() {
    let port = serve(|stream| {
        request(stream);
        // All are open at the same time.
        std::thread::sleep(Duration::from_millis(100));
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let _ = stream.shutdown(Shutdown::Write);
    });
    let out = run(&format!(
        r#"
        const threads = () => {{ try {{ return require("fs").readdirSync("/proc/self/task").filter((id) => require("fs").readFileSync(`/proc/self/task/${{id}}/comm`, "utf8").startsWith("bmux-js-networ")).length; }} catch {{ return 0; }} }};
        const all = Array.from({{ length: 200 }}, () => fetch("http://127.0.0.1:{port}/"));
        const responses = await Promise.all(all);
        say(responses.length, threads() < 40);
        say(new Set(await Promise.all(responses.map((r) => r.text()))));
        "#
    ));
    // (Other tests of this process have such threads, too.)
    assert_eq!(out, "200 true\nSet(1) { 'ok' }\n");
}

/// The bytes of the buffer that `expression` makes with `zlib`.
fn packed(expression: &str) -> Vec<u8> {
    let out = run(&format!(
        r#"const zlib = require("zlib"); say(({expression}).toString("hex"));"#
    ));
    let hex = out.trim();
    (0..hex.len() / 2)
        .map(|at| u8::from_str_radix(&hex[at * 2..at * 2 + 2], 16).unwrap())
        .collect()
}

#[test]
fn bodies_are_unpacked_as_they_are_read() {
    let mut ports = Vec::new();
    for (coding, function) in [
        ("gzip", "gzipSync"),
        ("deflate", "deflateSync"),
        ("deflate", "deflateRawSync"),
        ("br", "brotliCompressSync"),
    ] {
        let body = packed(&format!("zlib.{function}(Buffer.alloc(100 << 20))"));
        assert!(body.len() < 200_000);
        ports.push(serve(move |stream| {
            request(stream);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: {coding}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&[head.as_bytes(), &body].concat());
        }));
    }
    let twice = packed("zlib.gzipSync(zlib.gzipSync('twice'))");
    let port = serve(move |stream| {
        request(stream);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip, gzip\r\nContent-Length: {}\r\n\r\n",
            twice.len()
        );
        let _ = stream.write_all(&[head.as_bytes(), &twice].concat());
    });
    let out = lines(&format!(
        r#"
        for (const port of {ports:?}) {{
            let size = 0, most = 0;
            for await (const piece of (await fetch(`http://127.0.0.1:${{port}}/`)).body) {{
                size += piece.length;
                most = Math.max(most, piece.length);
            }}
            say(size, most <= 65536);
        }}
        say(await (await fetch("http://127.0.0.1:{port}/")).text());
        "#
    ));
    let mut expected = vec!["104857600 true"; 4];
    expected.push("twice");
    assert_eq!(out, expected);
}

#[test]
fn the_network_can_be_closed() {
    let port = serve_text(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());
    let directory = bmux_test_tmp::root().join(format!("bmux-js-fetch-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("program.js");
    let code = format!(
        r#"
        const tell = (what) => (e) => console.log(what, e.code, e.permission);
        fetch("http://127.0.0.1:{port}/").then(() => console.log("open"), tell("closed"));
        fetch("data:,x").then(async (r) => console.log(await r.text()));
        "#
    );
    std::fs::write(&file, code).unwrap();
    for (network, expected) in [(false, "closed ERR_ACCESS_DENIED Net"), (true, "open")] {
        let access = Access::Restricted(Permissions {
            read: vec![Place::Everywhere],
            network,
            ..Permissions::default()
        });
        let run = support::run_restricted(&file, access);
        let mut lines: Vec<_> = run.out.lines().collect();
        lines.sort_unstable();
        let mut expected = vec![expected, "x"];
        expected.sort_unstable();
        assert_eq!(lines, expected, "{}", run.err);
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn integrity_is_checked() {
    let port = serve_text(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
    let out = lines(&format!(
        r#"
        const hash = (name, text) => `${{name}}-${{require("crypto").createHash(name).update(text).digest("base64")}}`;
        const get = (integrity) => fetch("http://127.0.0.1:{port}/", {{ integrity }}).then((r) => r.text());
        say(await get(hash("sha256", "ok")), await get(`${{hash("sha512", "no")}} ${{hash("sha512", "ok")}}`), await get("unknown-x"));
        await fails("weak", get(`${{hash("sha256", "ok")}} ${{hash("sha384", "no")}}`));
        "#
    ));
    assert_eq!(
        out,
        [
            "ok ok ok",
            "weak TypeError fetch failed | undefined integrity mismatch",
        ]
    );
}

#[test]
fn hostile_programs_do_not_reach_inside() {
    let port = serve_text(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
    let out = lines(&format!(
        r#"
        await fails("getter", (async () => fetch("http://127.0.0.1:{port}/", {{ get method() {{ throw new RangeError("own"); }} }}))());
        await fails("header", (async () => fetch("http://127.0.0.1:{port}/", {{ headers: {{ a: "1\r\nb: 2" }} }}))().catch((e) => {{ throw new e.constructor("refused"); }}));
        await fails("address", (async () => fetch("http://127.0.0.1:{port}/\r\nx: 1 HTTP/1.1"))().then((r) => {{ throw new Error(String(r.url.includes("\r"))); }}));
        let deep = {{}};
        for (let i = 0; i < 100000; i++) deep = {{ deep }};
        await fails("deep", (async () => Response.json(deep))().catch((e) => {{ throw new e.constructor("too deep"); }}));
        Object.defineProperty(Object.prototype, "then", {{ get() {{ return undefined; }}, configurable: true }});
        Promise.prototype.then = () => {{ throw new Error("then"); }};
        Array.prototype.push = () => {{ throw new Error("push"); }};
        Map.prototype.get = () => {{ throw new Error("get"); }};
        say(new Response("x") instanceof Response);
        "#
    ));
    assert_eq!(
        out,
        [
            "getter RangeError own | undefined undefined",
            "header TypeError refused | undefined undefined",
            "address Error false | undefined undefined",
            "deep RangeError too deep | undefined undefined",
            "true",
        ]
    );
}

#[test]
fn channels_deliver_in_order_and_let_the_program_end() {
    let out = lines(
        r#"
        const { port1, port2 } = new MessageChannel();
        port2.onmessage = ({ data, ports }) => {
            say(data, ports.length);
            if (ports.length > 0) ports[0].postMessage("through");
            if (data === "last") port2.close();
        };
        port1.addEventListener("close", () => say("closed"));
        const other = new MessageChannel();
        other.port1.onmessage = ({ data }) => { say(data); other.port1.close(); };
        port1.postMessage({ a: [1] });
        port1.postMessage("port", [other.port2]);
        port1.postMessage("last");
        await fails("clone", (async () => port1.postMessage(() => {}))().catch((e) => { throw new Error(e.name); }));
        await fails("own", (async () => port1.postMessage(1, [port1]))().catch((e) => { throw new Error(e.name); }));
        // One that nobody closes and nobody listens to.
        new MessageChannel().port1.postMessage(1);
        const forgotten = new MessageChannel();
        forgotten.port1.onmessage = say;
        forgotten.port1.unref();
        "#,
    );
    assert_eq!(
        out,
        [
            "clone Error DataCloneError | undefined undefined",
            "own Error DataCloneError | undefined undefined",
            "{ a: [ 1 ] } 0",
            "port 1",
            "last 0",
            "through",
            "closed",
        ]
    );
}
