//! The streams of the web in pages: the web platform tests, the bodies of requests, responses
//! and blobs, and what cannot be cloned.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

#[path = "../../web-scripts/tests/wpt/mod.rs"]
mod wpt;

use std::sync::Arc;
use std::time::Duration;

use bmux_html::fetch::headers::HeaderList;
use bmux_html::fetch::{BlockingTransport, HttpRequest, HttpResponse, NetworkError};
use bmux_html::models::{NetworkPolicy, PagePolicy, ScriptPolicy};
use bmux_html::{Document, HtmlEngine, NetworkHooks};

/// Sends back what it gets.
struct Echo;

impl BlockingTransport for Echo {
    fn send_blocking(&self, request: HttpRequest) -> Result<HttpResponse, NetworkError> {
        let status = if request.url.path().ends_with("empty") {
            204
        } else {
            200
        };
        let body = request.body.as_deref().unwrap_or(b"hello").to_vec();
        Ok(HttpResponse::new(status, HeaderList::new(), body))
    }
}

fn load(source: &str) -> Document {
    #[cfg(feature = "native")]
    let engine = HtmlEngine::native();
    #[cfg(not(feature = "native"))]
    let engine = HtmlEngine::simulator();
    engine
        .with_network(NetworkHooks {
            transport: Some(Arc::new(Echo)),
            ..NetworkHooks::default()
        })
        .load(
            source,
            Some("https://page.test/"),
            PagePolicy {
                script: ScriptPolicy::On,
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
        )
        .unwrap()
}

/// Runs `script` in a page until it sets `done`, and gives the lines of `out`.
fn run(script: &str) -> String {
    let document = load("<body></body>");
    document
        .evaluate(&format!(
            "globalThis.out = []; globalThis.done = false; {script}; 0"
        ))
        .unwrap();
    for ms in 1..60_000 {
        if document.evaluate("done").unwrap() == "true" {
            break;
        }
        document.tick(Duration::from_millis(ms)).unwrap();
    }
    document.evaluate("out.join('\\n')").unwrap()
}

#[test]
fn web_platform_tests_pass() {
    let reports: Vec<_> = wpt::files(wpt::STREAMS)
        .into_iter()
        .filter(|file| !file.contains("/decompression-brotli"))
        .map(|file| {
            let script = wpt::script(&file, "(line) => out.push(line)", "() => { done = true; }");
            // Pages have no Brotli.
            let report: Vec<_> = run(&script)
                .lines()
                .filter(|line| !line.contains("1st argument 'brotli' is not a valid"))
                .map(ToString::to_string)
                .collect();
            (file, report.join("\n"))
        })
        .collect();
    wpt::check(
        &reports,
        &[
            // Encodings that `TextDecoder` does not have.
            "FAIL encoding/streams/decode-attributes.any.js: encoding attribute should have correct value for 'iso-8859-2'",
            "FAIL encoding/streams/decode-non-utf8.any.js: ",
        ],
        1300,
    );
}

/// Runs an async function's body.
fn lines(body: &str) -> Vec<String> {
    let script = format!(
        "const say = (...all) => out.push(all.join(' '));
        const fails = async (what, act) => {{ try {{ await act(); say(what, 'nothing'); }} catch (e) {{ say(what, e.name); }} }};
        (async () => {{ {body} }})().catch((e) => out.push('broke: ' + e + e.stack)).then(() => {{ done = true; }})"
    );
    run(&script).lines().map(ToString::to_string).collect()
}

#[test]
fn bodies_are_streams() {
    let out = lines(
        r#"
        const text = async (stream) => { let all = ""; for await (const part of stream.pipeThrough(new TextDecoderStream())) all += part; return all; };
        const r = await fetch("/a");
        say(r.body instanceof ReadableStream, r.body === r.body, r.bodyUsed);
        say(await text(r.body), r.bodyUsed, r.body.locked);
        await fails("used", () => r.text());
        await fails("clone", () => r.clone());
        say("null", (await fetch("/empty")).body, new Response().body, new Response(null).body, new Request("/a").body, await new Response().text() === "");
        const twice = new Response("both");
        twice.body;
        const copy = twice.clone();
        say(await copy.text(), await text(twice.body));
        // Read as a whole first: the stream is there, and at its end.
        const whole = new Response("x");
        await whole.text();
        say("after", whole.body.locked, whole.bodyUsed);
        const locked = new Response("x");
        locked.body.getReader();
        say("locked", locked.bodyUsed);
        await fails("locked", () => locked.text());
        // A stream as the body.
        const parts = () => new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode("a")); c.enqueue(new Uint8Array([98])); c.close(); } });
        const made = new Response(parts());
        say(made.headers.get("content-type"), await made.text(), made.bodyUsed);
        await fails("no bytes", () => new Response(new ReadableStream({ start(c) { c.enqueue("text"); c.close(); } })).text());
        await fails("broken", () => new Response(new ReadableStream({ start(c) { c.error(new RangeError("x")); } })).text());
        const taken = parts(); taken.getReader();
        await fails("taken", () => new Response(taken));
        // Sent with a request.
        await fails("half", () => new Request("/a", { method: "POST", body: parts() }));
        const request = new Request("/a", { method: "POST", body: parts(), duplex: "half" });
        const same = request.clone();
        const moved = new Request(request);
        say(request.bodyUsed || request.body.locked, await (await fetch(moved)).text(), await same.text());
        await fails("sent broken", () => fetch("/a", { method: "POST", duplex: "half", body: new ReadableStream({ start(c) { c.error(new RangeError("x")); } }) }));
        const given = new Request("/a", { method: "POST", body: "plain" });
        given.body;
        say(await (await fetch(given)).text(), given.bodyUsed);
        await fails("again", () => new Request(given));
        const empty = await new Response(new ReadableStream({ start(c) { c.close(); } })).arrayBuffer();
        say(empty.byteLength);
        "#,
    );
    assert_eq!(
        out,
        [
            "true true false",
            "hello true false",
            "used TypeError",
            "clone TypeError",
            "null     true",
            "both both",
            "after true true",
            "locked false",
            "locked TypeError",
            " ab true",
            "no bytes TypeError",
            "broken RangeError",
            "taken TypeError",
            "half TypeError",
            "true ab ab",
            "sent broken RangeError",
            "plain true",
            "again TypeError",
            "0",
        ]
    );
}

#[test]
fn blobs_stream_their_bytes() {
    let out = lines(
        r#"
        const blob = new Blob([new Uint8Array(200000).fill(7)]);
        let size = 0, pieces = 0;
        for await (const piece of blob.stream()) { size += piece.length; pieces++; piece.fill(0); }
        say(size, pieces > 1, new Uint8Array(await blob.arrayBuffer())[0]);
        const reader = new Blob(["abc"]).stream().getReader({ mode: "byob" });
        const { value } = await reader.read(new Uint8Array(2));
        say(value, (await reader.read(new Uint8Array(2))).value, (await reader.read(new Uint8Array(2))).done);
        say((await new Blob([]).stream().getReader().read()).done);
        const packed = new Response(blob.stream().pipeThrough(new CompressionStream("gzip")));
        const back = new Response((await packed.blob()).stream().pipeThrough(new DecompressionStream("gzip")));
        say((await back.arrayBuffer()).byteLength);
        await fails("brotli", () => new CompressionStream("brotli"));
        "#,
    );
    assert_eq!(
        out,
        [
            "200000 true 7",
            "97,98 99 true",
            "true",
            "200000",
            "brotli TypeError"
        ]
    );
}

#[test]
fn forgotten_decompressors_do_not_add_up() {
    // More than all may take together, in many turns.
    let out = lines(
        r#"
        const packed = new Uint8Array(await new Response(new Blob(["text"]).stream().pipeThrough(new CompressionStream("gzip"))).arrayBuffer());
        let failed = 0;
        for (let i = 0; i < 3000; i++) {
            new DecompressionStream("gzip").writable.getWriter().write(packed.slice(0, 12)).catch(() => { failed++; });
            if (i % 50 === 0) await new Promise((resolve) => setTimeout(resolve, 0));
        }
        say(failed);
        "#,
    );
    assert_eq!(out, ["0"]);
}

#[test]
fn text_is_decoded_in_pieces() {
    let out = lines(
        r#"
        const all = "\uFEFFaé€😀\uFEFFz";
        for (const label of ["utf-8", "utf-16le", "utf-16be"]) {
            let bytes = new TextEncoder().encode(all);
            if (label !== "utf-8") {
                bytes = new Uint8Array(all.length * 2);
                const view = new DataView(bytes.buffer);
                for (let i = 0; i < all.length; i++) view.setUint16(i * 2, all.charCodeAt(i), label === "utf-16le");
            }
            for (const ignoreBOM of [false, true]) for (let size = 1; size < 6; size++) {
                const decoder = new TextDecoder(label, { ignoreBOM, fatal: true });
                for (let again = 0; again < 2; again++) {
                    let text = "";
                    for (let i = 0; i < bytes.length; i += size) text += decoder.decode(bytes.subarray(i, i + size), { stream: true });
                    text += decoder.decode();
                    if (text !== (ignoreBOM ? all : all.slice(1))) say("wrong", label, ignoreBOM, size, again, escape(text));
                }
            }
        }
        const cut = new TextDecoder();
        say(escape(cut.decode(new Uint8Array([0xf0, 0x9f]), { stream: true }) + cut.decode(new Uint8Array([0x41]), { stream: true }) + cut.decode(new Uint8Array([0xe2, 0x82]))));
        const strict = new TextDecoder("utf-8", { fatal: true });
        say(strict.decode(new Uint8Array([0xe2]), { stream: true }) === "");
        await fails("fatal", () => strict.decode());
        "#,
    );
    assert_eq!(out, ["%uFFFDA%uFFFD", "true", "fatal TypeError"]);
}

#[test]
fn streams_are_not_cloned_and_buffers_move() {
    let out = lines(
        r#"
        const { port1 } = new MessageChannel();
        for (const stream of [new ReadableStream(), new WritableStream(), new TransformStream()]) {
            await fails("clone", () => structuredClone({ stream }));
            await fails("transfer", () => structuredClone(stream, { transfer: [stream] }));
            await fails("port", () => port1.postMessage(stream, [stream]));
            await fails("window", () => postMessage(stream, "*", [stream]));
        }
        const buffer = new Uint8Array([1, 2]).buffer;
        const moved = structuredClone(buffer, { transfer: [buffer] });
        say(buffer.detached, moved.byteLength);
        await fails("again", () => structuredClone(1, { transfer: [buffer] }));
        "#,
    );
    let mut expected: Vec<String> = Vec::new();
    for _ in 0..3 {
        for what in ["clone", "transfer", "port", "window"] {
            expected.push(format!("{what} DataCloneError"));
        }
    }
    expected.extend(["true 2", "again DataCloneError"].map(ToString::to_string));
    assert_eq!(out, expected);
}

#[test]
fn a_page_without_streams_has_none_loaded() {
    let out = lines(
        r#"
        const own = Object.getOwnPropertyDescriptor(globalThis, "ReadableStream");
        say(typeof own.get, own.enumerable, "ReadableStream" in globalThis);
        say(ReadableStream.name, typeof Object.getOwnPropertyDescriptor(globalThis, "ReadableStream").value);
        globalThis.WritableStream = 5;
        say(WritableStream);
        "#,
    );
    assert_eq!(out, ["function false true", "ReadableStream function", "5"]);
}
