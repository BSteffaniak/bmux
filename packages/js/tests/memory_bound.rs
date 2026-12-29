//! The heap bound counts the memory scripts size outside the cell heap: dense element buffers,
//! sparse elements, `ArrayBuffer` stores, `Map` / `Set` tables and dictionary properties;
//! private elements are slots in the cell heap. A script hoarding any of them stops at the
//! bound promptly (not at
//! a turn or step budget), with the process's resident set near the bound.
//!
//! `memory_bound_operations.txt` lists the other ways a script can size an allocation, and
//! how each is held to the bound; however those end, they may not take the process far past
//! it. A new built-in or parser table whose size follows from a script's data belongs there.

use std::time::{Duration, Instant};

use bmux_js::{JsError, Runtime, RuntimeOptions};

/// The heap bound of every case.
const BOUND: usize = 16 << 20;

/// Scripts that keep everything they allocate.
const CASES: &[&str] = &[
    "const hoard = []; for (;;) hoard.push(new Array(1e5).fill(Math.random()));",
    "const hoard = []; for (;;) { const a = []; for (let i = 0; i < 1e4; i++) a.push(i + 0.5); hoard.push(a); }",
    "const a = []; for (let i = 0; ; i++) a[i] = i;",
    "const hoard = []; for (;;) { const a = []; for (let i = 0; i < 1e4; i++) a[i * 2000] = i; hoard.push(a); }",
    "const hoard = []; for (;;) hoard.push(new ArrayBuffer(1 << 20));",
    "const hoard = []; for (;;) hoard.push(new Float64Array(1 << 17));",
    "const m = new Map(); for (let i = 0; ; i++) m.set(i, i);",
    "const s = new Set(); for (let i = 0; ; i++) s.add(i);",
    "const o = {}; for (let i = 0; ; i++) o['k' + i] = i;",
    "const s = new DisposableStack(), r = { [Symbol.dispose]() {} }; for (;;) s.use(r);",
    "const hoard = []; for (;;) hoard.push('x'.repeat(1 << 16) + hoard.length);",
    "class P { #a = 1; #b = 2; #c = 3; } const hoard = []; for (;;) hoard.push(new P());",
    "const hoard = []; for (;;) hoard.push(Array.from({ length: 1e4 }, (_, i) => i));",
    "const hoard = []; for (;;) hoard.push([...new Array(1e4).keys()]);",
    "const hoard = []; for (;;) { const p = new Promise(() => {}); p.then(() => {}); hoard.push(p); }",
    "const p = Promise.resolve(); for (;;) p.then(() => {});",
    "const hoard = []; async function f() { await new Promise(() => {}); } for (;;) hoard.push(f());",
    "const hoard = []; function* f() { yield 1; } for (;;) { const g = f(); g.next(); hoard.push(g); }",
    "const hoard = []; for (;;) hoard.push(hoard.push.bind(null, 1, 2, 3, 4, 5, 6, 7, 8));",
    "const hoard = []; for (;;) hoard.push(new RegExp('a(b|c)*d' + hoard.length));",
    "const hoard = []; for (;;) hoard.push(1n << 100000n);",
    "const hoard = []; for (;;) hoard.push(new Error('x'));",
    // Compiled code and the source it keeps, however little of it stays reachable.
    "const k = []; for (;;) k.push(Function('return [' + 'a+a,'.repeat(2000) + k.length + ']'));",
    "const k = []; for (;;) k.push(Function('/*' + 'x'.repeat(1e5) + k.length + '*/ return () => 1')());",
    "const k = []; for (;;) k.push((0, eval)('/*' + 'x'.repeat(1e5) + k.length + '*/ (() => 1)'));",
    // What compiling, parsing, matching and replacing build before they have a result.
    "Function('a;'.repeat(2e6));",
    "Function('a=a+a;'.repeat(4e5));",
    "Function('return [' + '1,'.repeat(2e6) + ']');",
    "Function('return () => { ' + 'a;'.repeat(2e6) + '}')()();",
    "JSON.parse('[' + '{},'.repeat(1e6) + '1]');",
    "new RegExp('[a-z]b|'.repeat(4e5));",
    "'a'.repeat(1e5).replaceAll('a', '$`');",
    "'a'.repeat(1e5).replace(/a/g, '$`');",
    "'a'.repeat(1e6).replace('a', \"$'\".repeat(1e5));",
    // Argument lists of calls under way.
    "const big = new Array(1e5).fill('s'); const g = () => Reflect.apply(g, null, big); g();",
    "const big = new Array(1e5).fill('s'); (function f(...a) { f(...a); })(...big);",
    "const big = new Array(2e4).fill(1); let f = () => 1; for (let i = 0; i < 9000; i++) f = new Proxy(f.bind(null, ...big), {}); f();",
];

/// Scripts that need far less than the bound at any time, however long they run.
const WITHIN: &[&str] = &[
    // Maps and sets drop deleted entries, whatever iterators they left behind.
    "const m = new Map(); for (let i = 0; i < 2e6; i++) { m.set(i, i); m.delete(i - 100); }",
    "const m = new Map(); for (let i = 0; i < 1e6; i++) { m.set(i, i); if (m.size > 100) m.delete(m.keys().next().value); }",
    "const s = new Set(); for (let i = 0; i < 1e6; i++) { s.add(i); if (i % 100 === 0) s.clear(); }",
    // Each function goes with its source once nothing uses it.
    "for (let i = 0; i < 2000; i++) Function('/*' + 'x'.repeat(1e5) + i + '*/ return () => 1')();",
    "let f = (...a) => a.length; for (let i = 0; i < 2e4; i++) f = f.bind(null, i); if (f() !== 2e4) throw 0;",
    "for (let i = 0; i < 200; i++) JSON.parse('[' + '{},'.repeat(2e4) + '1]');",
    // Native code that makes a lot does not find what the last such call made still rooted.
    "const m = new Map([...Array(2e4).keys()].map((k) => [k, k])); for (let i = 0; i < 100; i++) { let x = [...m]; }",
    "const a = [...Array(3e4).keys()]; for (let i = 0; i < 100; i++) a.map((v) => [v, v]);",
    // A long string made again and again, with no loop's end between: the ones before make
    // room for the next.
    "const s = R('x', 2e6); for (let i = 0; i < 50; i++) [(s + 1).indexOf('z'), (s + 2).indexOf('z'), (s + 3).indexOf('z'), (s + 4).indexOf('z'), (s + 5).indexOf('z')];",
    "const s = R('x', 2e6); for (let i = 0; i < 50; i++) [`${s}${i}1`.indexOf('z'), `${s}${i}2`.indexOf('z'), `${s}${i}3`.indexOf('z'), `${s}${i}4`.indexOf('z')];",
    "const s = R('x', 2e6); for (let i = 0; i < 50; i++) [s.concat(1).indexOf('z'), s.concat(2).indexOf('z'), s.concat(3).indexOf('z'), s.concat(4).indexOf('z')];",
    "const s = R('x', 2e6); for (let i = 0; i < 50; i++) [[s, 1].toLocaleString().indexOf('z'), [s, 2].toLocaleString().indexOf('z'), [s, 3].toLocaleString().indexOf('z'), [s, 4].toLocaleString().indexOf('z')];",
];

/// The ways scripts size allocations: `name<TAB>script` lines (see the file).
const OPERATIONS: &str = include_str!("memory_bound_operations.txt");
/// How long an operation may run before it is interrupted.
const OPERATION_DEADLINE: Duration = Duration::from_secs(1);
/// The stack an operation runs on.
const STACK: usize = 8 << 20;
/// What a regular expression's search may take whatever the bound (its stack, its groups'
/// positions).
const SEARCH: usize = 32 << 20;

fn operations() -> Vec<(&'static str, &'static str)> {
    OPERATIONS
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('\t'))
        .collect()
}

/// The peak resident set of this process (`VmHWM`), in bytes.
fn peak_rss() -> usize {
    status_bytes("self", "VmHWM:")
}

/// A field of a process's `/proc` status, in bytes (0 where there is none).
fn status_bytes(process: &str, field: &str) -> usize {
    std::fs::read_to_string(format!("/proc/{process}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix(field))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<usize>().ok())
        })
        .map_or(0, |kib| kib * 1024)
}

/// The case at `index` of both lists.
fn case(index: usize) -> &'static str {
    CASES
        .get(index)
        .unwrap_or_else(|| &WITHIN[index - CASES.len()])
}

/// The resident set at which a case is killed, so a hole in the bound cannot take the
/// machine's memory.
const RUNAWAY: usize = 1 << 30;

/// The time this process ran on a processor so far, in milliseconds. (What other programs do
/// meanwhile does not count, so a busy machine is no failure.) `None` where nothing tells.
fn processor_ms() -> Option<u128> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The fields after the name: in user and in system mode, in hundredths of a second.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u128 = fields.next()?.parse().ok()?;
    let system: u128 = fields.next()?.parse().ok()?;
    Some((user + system) * 10)
}

/// Runs `script` and prints how it ended, its time and its resident set's growth (in a child
/// process of the test, so the resident set is its own).
fn child(script: &str, deadline: Option<Duration>) {
    let mut rt = Runtime::new(RuntimeOptions {
        max_heap_bytes: Some(BOUND),
        ..RuntimeOptions::default()
    });
    rt.eval_script(
        &format!("var B = {BOUND}, R = (s, n) => s.repeat(n);"),
        "names.js",
    )
    .expect("the names");
    let before = peak_rss();
    let (started, busy) = (Instant::now(), processor_ms());
    rt.set_deadline(deadline.map(|d| started + d));
    let outcome = match rt.eval_script(script, "case.js") {
        Ok(_) => "ok".to_string(),
        Err(JsError::Terminated(t)) => format!("terminated {t:?}"),
        Err(e) => format!("error {}", e.error_name()),
    };
    let ms = match (busy, processor_ms()) {
        (Some(before), Some(after)) => after.saturating_sub(before),
        _ => started.elapsed().as_millis(),
    };
    let grown = peak_rss().saturating_sub(before);
    println!("OUTCOME {ms} {grown} {outcome}");
}

/// How a case ended: `(milliseconds on a processor, resident growth, outcome)`, or `None` when it outlived
/// the time limit or took far too much memory (killed) or crashed.
type Outcome = Option<(u128, usize, String)>;

/// How cases `0..count` of `test` ended, each in its own process, four at a time.
fn run_all(test: &'static str, count: usize) -> Vec<Outcome> {
    let mut results = Vec::with_capacity(count);
    for batch in (0..count).collect::<Vec<_>>().chunks(4) {
        let handles: Vec<_> = batch
            .iter()
            .map(|&index| std::thread::spawn(move || run(test, index)))
            .collect();
        results.extend(handles.into_iter().map(|h| h.join().ok().flatten()));
    }
    results
}

/// The case this process is to run, when a test started it.
fn asked_case() -> Option<usize> {
    std::env::var("BMUX_MEMORY_CASE").ok()?.parse().ok()
}

fn run(test: &str, index: usize) -> Outcome {
    let exe = std::env::current_exe().ok()?;
    let mut process = std::process::Command::new(exe)
        .args(["--exact", test, "--nocapture"])
        .env("BMUX_MEMORY_CASE", index.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        if process.try_wait().ok()?.is_some() {
            break;
        }
        let resident = status_bytes(&process.id().to_string(), "VmRSS:");
        if started.elapsed() > Duration::from_secs(60) || resident > RUNAWAY {
            let _ = process.kill();
            let _ = process.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut out = String::new();
    std::io::Read::read_to_string(process.stdout.as_mut()?, &mut out).ok()?;
    let line = out.lines().find_map(|l| l.strip_prefix("OUTCOME "))?;
    let mut parts = line.splitn(3, ' ');
    let ms = parts.next()?.parse().ok()?;
    let grown = parts.next()?.parse().ok()?;
    Some((ms, grown, parts.next()?.to_string()))
}

#[test]
fn hoarding_scripts_stop_at_the_heap_bound() {
    if let Some(index) = asked_case() {
        child(case(index), None);
        return;
    }
    // The bound must be what stops each case, promptly: within seconds in an optimized
    // build (debug builds run the interpreter many times slower, so only the outcome and the
    // resident set are checked there).
    let limit_ms = if cfg!(debug_assertions) {
        u128::MAX
    } else {
        5_000
    };
    let results = run_all(
        "hoarding_scripts_stop_at_the_heap_bound",
        CASES.len() + WITHIN.len(),
    );
    let mut failed = Vec::new();
    for (index, result) in results.into_iter().enumerate() {
        let (case, wanted) = if index < CASES.len() {
            (case(index), "terminated HeapLimit")
        } else {
            (case(index), "ok")
        };
        match &result {
            Some((ms, grown, outcome)) => {
                println!("{ms:>6} ms {:>6} MiB  {outcome:<24} {case}", grown >> 20);
            }
            None => println!("HUNG or crashed  {case}"),
        }
        let stopped = result.as_ref().is_some_and(|(ms, grown, outcome)| {
            outcome == wanted && *ms <= limit_ms && *grown <= 3 * BOUND
        });
        if !stopped {
            failed.push(case);
        }
    }
    assert!(
        failed.is_empty(),
        "not ended as wanted within {limit_ms} ms and {} MiB of growth: {failed:#?}",
        (3 * BOUND) >> 20
    );
}

#[test]
fn no_operation_takes_the_process_far_past_the_heap_bound() {
    let operations = operations();
    if let Some(index) = asked_case() {
        let script = operations[index].1;
        // Some nest as deep as they can: the engine must know the stack it has.
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                bmux_js::stack::set_thread_stack(STACK);
                child(script, Some(OPERATION_DEADLINE));
            })
            .expect("a thread")
            .join()
            .expect("the case ends");
        return;
    }
    // Every loop must see the deadline: only a parse or one search may outlast it.
    let limit_ms = if cfg!(debug_assertions) {
        u128::MAX
    } else {
        5_000
    };
    let results = run_all(
        "no_operation_takes_the_process_far_past_the_heap_bound",
        operations.len(),
    );
    let mut failed = Vec::new();
    for ((name, script), result) in operations.into_iter().zip(results) {
        let ceiling = 3 * BOUND + if name.starts_with("re ") { SEARCH } else { 0 };
        let held = result
            .as_ref()
            .is_some_and(|(ms, grown, _)| *grown <= ceiling && *ms <= limit_ms);
        if !held {
            println!("{result:?} {name}: {script}");
            failed.push(name);
        }
    }
    assert!(
        failed.is_empty(),
        "past the bound of {} MiB, or not interrupted: {failed:?}",
        BOUND >> 20
    );
}
