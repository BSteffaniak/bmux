//! The streams of the web in `bmux js`: the web platform tests, and what hostile programs do.

mod support;
#[path = "../../web-scripts/tests/wpt/mod.rs"]
mod wpt;

use std::path::Path;

#[test]
fn web_platform_tests_pass() {
    let reports: Vec<_> = wpt::files()
        .into_iter()
        .map(|file| {
            let script = wpt::script(&file, "console.log", "() => {}");
            let run = support::run_code(&script, Path::new(support::ROOT));
            assert_eq!(run.err, "", "{file}");
            (file, run.out)
        })
        .collect();
    wpt::check(
        &reports,
        &[
            // Node's own window size for Brotli; and there is no `Blob` yet.
            "FAIL compression/decompression-brotli-large-window.tentative.any.js: DecompressionStream should support brotli large window",
            // Encodings that `TextDecoder` does not have.
            "FAIL encoding/streams/decode-attributes.any.js: encoding attribute should have correct value for 'iso-8859-2'",
            "FAIL encoding/streams/decode-non-utf8.any.js: ",
            // There is no `MessageChannel` yet.
            "FAIL encoding/streams/decode-utf8.any.js: decoding a transferred Uint8Array chunk",
            "FAIL encoding/streams/decode-utf8.any.js: decoding a transferred ArrayBuffer chunk",
            // Node takes strings, too.
            "FAIL streams/readable-streams/from.any.js: ReadableStream.from throws on invalid iterables; specifically a string",
        ],
    );
}

fn run(code: &str) -> String {
    let run = support::run_code(code, Path::new(support::ROOT));
    assert_eq!(run.err, "");
    run.out
}

#[test]
fn what_a_program_changes_does_not_reach_inside() {
    let out = run(r#"
        const { read } = ReadableStreamDefaultReader.prototype;
        Promise.prototype.then = () => { throw new Error("then"); };
        Object.defineProperty(Object.prototype, "then", { get() { console.log("asked"); }, configurable: true });
        Object.prototype.highWaterMark = 7;
        Object.prototype.start = 1;
        Array.prototype.push = Array.prototype.shift = () => { throw new Error("array"); };
        delete Object.prototype.start;
        const stream = new ReadableStream({ start(c) { c.enqueue(1); c.enqueue(2); c.close(); } }, {});
        const reader = stream.getReader();
        (async () => { for (let r; !(r = await read.call(reader)).done;) console.log(r.value); })();
    "#);
    assert_eq!(out.replace("asked\n", ""), "1\n2\n");
}

#[test]
fn streams_that_never_end_stay_within_bounds() {
    // A pull that enqueues at once, a cancel within a pull, and endless recursion.
    let out = run(r#"
        (async () => {
            let n = 0;
            const endless = new ReadableStream({ pull(c) { c.enqueue(n++); } });
            for await (const value of endless) if (value === 50000) break;
            console.log(n > 50000);
            let controller;
            const self = new ReadableStream({ pull(c) { controller = c; return self.cancel("why"); }, cancel(why) { console.log(why); } }, { highWaterMark: 0 });
            console.log((await self.getReader().read().catch((e) => e)).done ?? "locked");
            const deep = () => new ReadableStream({ start() { deep(); } });
            try { deep(); } catch (error) { console.log(error instanceof RangeError); }
            let nested = new ReadableStream({ start(c) { c.enqueue(1); c.close(); } });
            for (let i = 0; i < 2000; i++) nested = nested.pipeThrough(new TransformStream());
            for await (const value of nested) console.log("through", value);
            let teed = new ReadableStream({ start(c) { c.enqueue(1); c.close(); } });
            for (let i = 0; i < 2000; i++) teed = teed.tee()[0];
            for await (const value of teed) console.log("teed", value);
        })();
    "#);
    assert_eq!(out.lines().next(), Some("true"));
    assert!(out.ends_with("true\nthrough 1\nteed 1\n"), "{out}");
}

#[test]
fn a_bomb_is_unpacked_only_as_it_is_read() {
    let out = run(r#"
        (async () => {
            const zeros = new Uint8Array(1 << 20);
            const packed = [];
            let sent = 0;
            const source = new ReadableStream({ pull(c) { if (sent++ === 400) c.close(); else c.enqueue(zeros); } });
            for await (const piece of source.pipeThrough(new CompressionStream("gzip"))) packed.push(piece);
            console.log(packed.reduce((n, piece) => n + piece.length, 0) < 1e6);
            const before = process.memoryUsage().rss;
            let size = 0;
            const reader = ReadableStream.from(packed).pipeThrough(new DecompressionStream("gzip")).getReader();
            for (let i = 0; i < 20; i++) size += (await reader.read()).value.length;
            console.log(size < 1e7, process.memoryUsage().rss - before < 1e8);
            await reader.cancel();
        })();
    "#);
    assert_eq!(out, "true\ntrue true\n");
}

#[test]
fn buffers_can_vanish_at_any_time() {
    let out = run(r#"
        (async () => {
            const say = (what) => (error) => console.log(what, error?.name ?? error);
            // Taken away while a read waits for it, and in the source.
            let request;
            const stream = new ReadableStream({ type: "bytes", pull(c) {
                request = c.byobRequest;
                const { buffer } = request.view;
                try { buffer.transfer(); } catch (error) { say("transfer")(error); }
                try { request.respond(1); } catch (error) { say("respond")(error); }
                c.error("over");
            } });
            await stream.getReader({ mode: "byob" }).read(new Uint8Array(8)).catch(say("read"));
            const gone = new Uint8Array(8);
            gone.buffer.transfer();
            const other = new ReadableStream({ type: "bytes" }).getReader({ mode: "byob" });
            await other.read(gone).catch(say("gone"));
            const writer = new CompressionStream("gzip").writable.getWriter();
            const given = new Uint8Array(1 << 18);
            const wrote = writer.write(given);
            given.buffer.transfer();
            wrote.catch(say("write"));
            writer.close().catch(say("close"));
            // A size function that takes the stream apart.
            const cut = new ReadableStream({ start(c) { globalThis.c = c; } }, { size() { c.error("cut"); return 1; } });
            try { c.enqueue(1); } catch (error) { say("enqueue")(error); }
            await cut.getReader().read().catch(say("cut"));
        })();
    "#);
    assert_eq!(
        out,
        "respond TypeError\nread over\ngone TypeError\ncut cut\n"
    );
}
