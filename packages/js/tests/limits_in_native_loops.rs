//! Resource bounds hold inside loops the runtime runs natively: builtins whose trip count or
//! allocation size comes from script-controlled values (array lengths, repeat counts, argument
//! lists) stop at the step budget, the heap bound or a `RangeError`, instead of running or
//! allocating without bound.

use std::time::Duration;

use bmux_js::{JsError, Runtime, RuntimeOptions};

/// Script-controlled huge sizes: each must end (any way but a hang or an unbounded allocation)
/// within the bounds of [`bounded`].
const CASES: &[&str] = &[
    "var a = []; a.length = 4294967295; [...a].length",
    "var a = []; a.length = 4294967295; a.fill(0).length",
    "Array.prototype.fill.call({ length: 2 ** 53 - 1 }, 0)",
    "var a = []; a.length = 4294967295; a.join().length",
    "Array.prototype.join.call({ length: 2 ** 53 - 1 }).length",
    "var a = []; a.length = 4294967295; String(a).length",
    "var a = []; a.length = 4294967295; a.toLocaleString().length",
    "Array.prototype.indexOf.call({ length: 2 ** 53 - 1 }, 1)",
    "Array.prototype.lastIndexOf.call({ length: 2 ** 53 - 1 }, 1)",
    "Array.prototype.includes.call({ length: 2 ** 53 - 1 }, 1)",
    "var a = []; a.length = 4294967295; a.indexOf(1)",
    "var a = []; a.length = 4294967295; a.includes(1)",
    "Array.prototype.copyWithin.call({ length: 2 ** 53 - 1 }, 0, 1)",
    "Array.prototype.reverse.call({ length: 2 ** 53 - 1 })",
    "Array.prototype.unshift.call({ length: 2 ** 53 - 2 }, 1)",
    "Array.prototype.shift.call({ length: 2 ** 53 - 1 })",
    "Array.prototype.splice.call({ length: 2 ** 53 - 1 }, 0, 1)",
    "Array.prototype.splice.call({ length: 2 ** 53 - 2 }, 0, 0, 1)",
    "Array.prototype.forEach.call({ length: 2 ** 53 - 1 }, function () {})",
    "Array.prototype.every.call({ length: 2 ** 53 - 1 }, function () { return true; })",
    "Array.prototype.some.call({ length: 2 ** 53 - 1 }, function () { return false; })",
    "Array.prototype.reduce.call({ length: 2 ** 53 - 1 }, function (a) { return a; }, 0)",
    "Array.prototype.find.call({ length: 2 ** 53 - 1 }, function () { return false; })",
    "Array.prototype.findLast.call({ length: 2 ** 53 - 1 }, function () { return false; })",
    "Array.prototype.filter.call({ length: 2 ** 53 - 1 }, function () { return false; })",
    "Array.prototype.map.call({ length: 2 ** 32 - 1 }, function () { return 0; })",
    "var a = []; a.length = 4294967295; a.forEach(function () {})",
    "var a = []; a.length = 4294967295; a.map(function () { return 0; }).length",
    "var a = []; a.length = 4294967295; a.filter(function () { return true; }).length",
    "var a = []; a.length = 4294967295; a.some(function () { return true; })",
    "var a = []; a.length = 4294967295; a.every(function () { return false; })",
    "var a = [0]; a.length = 4294967295; a.reduce(function (x) { return x; })",
    "Array.prototype.flat.call({ length: 2 ** 53 - 1 })",
    "Array.prototype.concat.call([], { length: 2 ** 32 - 1, [Symbol.isConcatSpreadable]: true }).length",
    "var a = []; a.length = 4294967295; a.sort().length",
    "Array.prototype.sort.call({ length: 2 ** 53 - 1 })",
    "var a = []; a.length = 4294967295; a.toSorted().length",
    "var a = []; a.length = 4294967295; a.toReversed().length",
    "var a = []; a.length = 4294967295; a.with(0, 1).length",
    "var a = []; a.length = 4294967295; a.toSpliced(0, 0).length",
    "var a = []; a.length = 4294967295; a.slice().length",
    "Array.prototype.slice.call({ length: 2 ** 53 - 1 }).length",
    "Array.from({ length: 2 ** 32 - 1 }).length",
    "Array.from({ length: 2 ** 53 - 1 }).length",
    "Array.of.apply(null, { length: 2 ** 32 - 1 }).length",
    "Math.max.apply(null, { length: 2 ** 32 - 1 })",
    "(function () {}).apply(null, { length: 2 ** 32 - 1 })",
    "Reflect.apply(function () {}, null, { length: 2 ** 32 - 1 })",
    "var s = new DisposableStack(); for (var i = 0; i < 10; i++) s.defer(Array.prototype.fill.bind({ length: 2 ** 53 - 1 }, 0)); s.dispose()",
    "{ using a = { [Symbol.dispose]: Array.prototype.fill, length: 2 ** 53 - 1 }; }",
    "new (function () {})(...{ length: 2 ** 32 - 1, [Symbol.iterator]: Array.prototype[Symbol.iterator] })",
    "'x'.repeat(2 ** 30).length",
    "'x'.padStart(2 ** 30).length",
    "'x'.padEnd(2 ** 30).length",
    "var a = []; a.length = 4294967295; JSON.stringify(a).length",
    "var a = []; a.length = 4294967295; Object.keys(a).length",
    "var a = []; a.length = 4294967295; Object.entries(a).length",
    "var a = []; a.length = 4294967295; Object.values(a).length",
    "var a = []; a.length = 4294967295; Object.getOwnPropertyNames(a).length",
    "var a = []; a.length = 4294967295; for (var k in a); 0",
    "new ArrayBuffer(2 ** 32).byteLength",
    "new Uint8Array(2 ** 32).length",
    "new Float64Array(2 ** 30).length",
    "new Uint8Array({ length: 2 ** 32 - 1 }).length",
    "Uint8Array.from({ length: 2 ** 32 - 1 }).length",
    "new Uint8Array(2 ** 28).fill(1).length",
    "var s = 'x'.repeat(2 ** 20); while (true) s += s; 0",
    "'ab'.repeat(2 ** 24).split('').length",
    "'ab'.repeat(2 ** 24).replace(/a/g, 'aaaa').length",
    "String.fromCharCode.apply(null, { length: 2 ** 32 - 1 }).length",
    "var a = []; a.length = 4294967295; a.flatMap(function (x) { return x; }).length",
    "var a = []; a.length = 4294967295; a.entries().next().done",
    "var a = []; a.length = 2 ** 32 - 1; a.push(1)",
    "var a = []; a.length = 2 ** 32 - 1; a.concat(a).length",
    // Around the dense-element limit (2^29 - 1 values): stores past it are sparse.
    "var a = []; a.length = 2 ** 29 + 8; a.fill(1).length",
    "var a = []; a.length = 2 ** 29 + 8; a[2 ** 29 + 1] = 1; a.length",
    "var a = []; for (var i = 0; ; i++) a.push(i, 0.5)",
    "Array.from({ length: 2 ** 29 + 1 }, function (_, i) { return i; }).length",
    "var a = [1]; a.length = 2 ** 29; a.push(2); a.length",
];

fn bounded() -> Runtime {
    Runtime::new(RuntimeOptions {
        max_steps: Some(200_000),
        max_heap_bytes: Some(64 << 20),
        ..RuntimeOptions::default()
    })
}

/// Runs case `BMUX_LIMITS_CASE` and prints how it ended (in a child process of the test).
fn child(index: usize) {
    let case = CASES[index];
    let mut rt = bounded();
    let outcome = match rt.eval_script(case, "case.js") {
        Ok(v) => format!("ok {}", rt.display_value(&v)),
        Err(JsError::Terminated(t)) => format!("terminated {t:?}"),
        Err(e) => format!("error {}", e.error_name()),
    };
    println!("OUTCOME {outcome}");
}

/// How a case ended, run in its own process: `None` when it outlived the time limit (killed).
fn run(index: usize) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut process = std::process::Command::new(exe)
        .args([
            "--exact",
            "script_controlled_sizes_stop_at_the_bounds",
            "--nocapture",
        ])
        .env("BMUX_LIMITS_CASE", index.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    loop {
        if process.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(10) {
            let _ = process.kill();
            let _ = process.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut out = String::new();
    std::io::Read::read_to_string(process.stdout.as_mut()?, &mut out).ok()?;
    Some(
        out.lines()
            .find_map(|l| l.strip_prefix("OUTCOME "))
            .map_or_else(
                || "crashed (out of memory or a panic)".to_string(),
                str::to_string,
            ),
    )
}

#[test]
fn script_controlled_sizes_stop_at_the_bounds() {
    if let Some(index) = std::env::var("BMUX_LIMITS_CASE")
        .ok()
        .and_then(|i| i.parse().ok())
    {
        child(index);
        return;
    }
    let mut failed = Vec::new();
    for (index, case) in CASES.iter().enumerate() {
        match run(index) {
            Some(outcome) if !outcome.starts_with("crashed") => {
                println!("{outcome:<40} {case}");
            }
            outcome => {
                println!("{} {case}", outcome.as_deref().unwrap_or("HUNG"));
                failed.push(*case);
            }
        }
    }
    assert!(failed.is_empty(), "no bound stopped: {failed:#?}");
}
