//! `zlib` with data that unpacks to far more than it is, and with a lot of work at once.
#![allow(clippy::disallowed_methods)] // The clock and files of tests.

mod support;

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use bmux_js_host::Limits;
use support::{Run, run_with};

/// The most memory this process had at once, in MB, where the system tells it.
fn peak() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let size: usize = line.split_ascii_whitespace().nth(1)?.parse().ok()?;
    Some(size / 1024)
}

/// Everything here runs one after the other, for the sake of those that look at the memory.
static MEMORY: Mutex<()> = Mutex::new(());

/// Runs `code` and wants no more than `most` MB more than there was before.
fn within(most: usize, limits: Limits, code: &str) -> Run {
    let one = MEMORY.lock().unwrap_or_else(PoisonError::into_inner);
    // The peak starts anew from here, where the system can do that.
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let before = peak();
    let ends = limits
        .run_time
        .map(|time| Instant::now() + time + Duration::from_secs(8));
    let run = run_with(limits, vec!["bmux".to_string()], |host| host.run_code(code));
    assert!(ends.is_none_or(|ends| Instant::now() < ends), "it went on");
    if let (Some(before), Some(after)) = (before, peak()) {
        let more = after.saturating_sub(before);
        assert!(more < most, "{more} MB more");
    }
    drop(one);
    run
}

fn heap(megabytes: usize) -> Limits {
    Limits {
        heap_bytes: Some(megabytes << 20),
        ..Limits::default()
    }
}

/// 300 MB in a few at most, made from pieces.
const BOMB: &str = r#"
    const zlib = require("zlib"), { Readable } = require("stream");
    const piece = Buffer.alloc(1 << 20);
    function bomb(then, make = "createGzip") {
        const parts = [], pieces = function* () { for (let i = 0; i < 300; i++) yield piece; };
        Readable.from(pieces()).pipe(zlib[make]({ level: 1, params: { 1: 1 } })).on("data", (part) => parts.push(part)).on("end", () => then(Buffer.concat(parts)));
    }
"#;

#[test]
fn a_stream_stays_small_whatever_comes_out() {
    for (make, open) in [
        ("createGzip", "createGunzip"),
        ("createBrotliCompress", "createBrotliDecompress"),
    ] {
        let code = format!(
            r#"{BOMB}
            bomb((packed) => {{
                let size = 0;
                const stream = zlib.{open}();
                stream.on("data", (part) => {{
                    size += part.length;
                    // Whoever reads slowly does not make it hold more.
                    if (size % (1 << 24) === 0) {{ stream.pause(); setImmediate(() => stream.resume()); }}
                }});
                stream.on("end", () => console.log(packed.length < 2 ** 23, size === 300 * 2 ** 20));
                stream.end(packed);
            }}, "{make}");"#
        );
        let run = within(90, heap(64), &code);
        assert_eq!((run.out.as_str(), run.err.as_str()), ("true true\n", ""));
    }
}

#[test]
fn what_is_too_large_is_an_error_before_it_takes_the_memory() {
    let code = format!(
        r#"{BOMB}
        bomb((packed) => {{
            const options = {{ maxOutputLength: 2 ** 20 }};
            try {{ zlib.gunzipSync(packed, options); }} catch (error) {{ console.log(error.code); }}
            for (let i = 0; i < 20; i++) zlib.unzip(packed, options, (error, out) => {{
                if (error.code !== "ERR_BUFFER_TOO_LARGE" || out) console.log(error, out);
            }});
            zlib.gunzip(packed, options, (error) => console.log(error.message));
        }});"#
    );
    let run = within(90, heap(64), &code);
    let wanted = "ERR_BUFFER_TOO_LARGE\nCannot create a Buffer larger than 1048576 bytes\n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (wanted, ""));
}

/// Without `maxOutputLength`, the memory a script may use is the bound.
#[test]
fn output_counts_as_memory_of_the_script() {
    for call in [
        "zlib.gunzipSync(packed)",
        "zlib.gunzip(packed, (error) => console.log(error))",
        "zlib.createGunzip()._processChunk(packed, 4)",
    ] {
        let code = format!("{BOMB} bomb((packed) => {{ {call}; console.log('made'); }});");
        let run = within(150, heap(64), &code);
        assert!(!run.out.contains("made") || call.contains("=>"), "{call}");
        assert!(run.err.contains("memory"), "{call}: {}", run.err);
        assert_ne!(run.code, 0, "{call}");
    }
}

/// Each would hold 4 MB of input and its own state.
#[test]
fn much_work_at_once_holds_bounded_memory() {
    let run = within(
        110,
        Limits::default(),
        r#"
        const { deflate, inflateSync } = require("zlib"), data = Buffer.alloc(4 << 20, "abc");
        let done = 0;
        for (let i = 0; i < 100; i++) deflate(data, { level: 1 }, (error, packed) => {
            if (error || (i % 50 === 0 && !inflateSync(packed).equals(data))) console.log(error);
            if (++done === 100) console.log("all");
        });
        "#,
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("all\n", ""));
}

/// The state of a stream is 300 KB or so, which the engine does not see. These would be 1.2 GB.
#[test]
fn streams_that_nobody_ends_are_dropped() {
    let run = within(
        300,
        Limits::default(),
        r#"
        const { createDeflate } = require("zlib");
        let made = 0;
        (function next() {
            for (let i = 0; i < 40; i++) createDeflate().write("some");
            if (++made < 100) setImmediate(next);
            else console.log("made");
        })();
        "#,
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("made\n", ""));
}

/// All of them wait for a thread at once, however fast the machine is, and none is made after them.
/// (More would be more than the bound of the script.)
#[test]
fn streams_that_are_done_late_are_dropped() {
    let run = within(
        300,
        Limits::default(),
        r#"
        const { createDeflate } = require("zlib");
        let left = 2500;
        for (let i = 0; i < 2500; i++) createDeflate().write("some", () => { if (--left === 0) console.log("done"); });
        "#,
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("done\n", ""));
}

#[test]
fn streams_that_are_kept_count_as_memory_of_the_script() {
    let run = within(
        300,
        heap(128),
        r#"
        const { createDeflate } = require("zlib"), all = [];
        for (let i = 0; i < 4000; i++) { all.push(createDeflate()); all[i].write("some"); }
        console.log("made");
        "#,
    );
    assert_eq!(run.out, "");
    assert!(run.err.contains("memory"), "{}", run.err);
}

/// Minutes of work: what repeats itself would be done too soon in a release build.
#[test]
fn long_work_ends_with_the_program() {
    let data = r#"
        const zlib = require("zlib"), { randomFillSync } = require("crypto");
        const words = randomFillSync(Buffer.alloc(48 << 20));
    "#;
    for (call, code) in [
        ("zlib.brotliCompressSync(words)", None),
        ("zlib.brotliCompress(words, console.log)", None),
        ("zlib.createBrotliCompress().resume().end(words)", None),
        (
            "zlib.brotliCompress(words, console.log); setTimeout(() => process.exit(3), 100)",
            Some(3),
        ),
    ] {
        let limits = Limits {
            run_time: Some(Duration::from_secs(4)),
            ..Limits::default()
        };
        let run = within(600, limits, &format!("{data} {call}"));
        assert_eq!(run.out, "", "{call}");
        let is_late = run.err.contains("ran longer than its limit");
        assert_eq!(is_late, code.is_none(), "{call}: {}", run.err);
        assert!(code.is_none_or(|code| run.code == code), "{call}");
    }
}

/// None of these may end more than the call: no panic, no endless loop, no half result.
#[test]
fn broken_data_is_an_error_everywhere() {
    let run = within(
        90,
        Limits::default(),
        r#"
        const zlib = require("zlib"), text = Buffer.from("some text, and some more text. ".repeat(40) + Math.PI);
        const pairs = [["gzip", "gunzip"], ["gzip", "unzip"], ["deflate", "inflate"], ["deflateRaw", "inflateRaw"], ["brotliCompress", "brotliDecompress"]];
        let wrong = 0, errors = 0;
        const is = (error) => /^(Z_|ERR__ERROR_|ERR_BUFFER_TOO_LARGE)/.test(error.code) && typeof error.message === "string";
        for (const [pack, unpack] of pairs) {
            const packed = zlib[`${pack}Sync`](text);
            for (let cut = 0; cut < packed.length; cut++) {
                try { zlib[`${unpack}Sync`](packed.subarray(0, cut)); wrong++; } catch (error) { if (error.code === "Z_BUF_ERROR") errors++; else wrong++; }
            }
            for (let at = 0; at < packed.length; at++) for (const change of [1, 0x10, 0x80, 0xff]) {
                const broken = Buffer.from(packed);
                broken[at] ^= change;
                try { zlib[`${unpack}Sync`](broken, { maxOutputLength: 1e6 }); } catch (error) { if (is(error)) errors++; else { wrong++; console.log(error); } }
            }
        }
        console.log(wrong, errors > 500);
        "#,
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("0 true\n", ""));
}

/// Programs look for `zstd` before they offer it to a server. One that names it in an `import`
/// still runs.
#[test]
fn what_is_not_there_shows() {
    let run = within(
        90,
        Limits::default(),
        r#"
        import zlib, { createZstdDecompress, zstdCompressSync, gunzipSync } from "node:zlib";
        console.log(typeof createZstdDecompress, typeof zstdCompressSync, "zstdDecompress" in zlib, typeof gunzipSync);
        "#,
    );
    let wanted = "undefined undefined false function\n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (wanted, ""));
}
