//! Wall time and peak memory of the script gates (the TodoMVC apps, the
//! router app, a virtual-list scroller, the charting / diagram libraries, and twenty blank
//! pages in turn for the cost of each document of a long-lived process)
//! on the native backend, for whichever script engine this build uses (the
//! page gates of the engine performance plan). Run it once per engine and
//! compare:
//!
//! ```sh
//! cargo test --release -p bmux_html --features native,quickjs --test bench_engines -- --bench
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- --bench
//! # instructions, allocator calls, peak / private memory and collection pauses of one cold run
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- --metrics
//! # fail on a >3% instruction or allocation regression against tests/bench/baseline-<engine>.txt
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- --check-baseline
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- --update-baseline
//! # page turns (cold, warm, third and fourth), interleaved with the QuickJS build's (`--no-run` prints its
//! # path): medians of wall time, user cycles and instructions (see the crate README)
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- \
//!     --turns --other <bench_engines built with native,quickjs> [--runs 9] [--filter react]
//! # what one document costs in memory at the `nth` turn (not a gate): Rust heap peak over what
//! # was live, what the process kept, code loaded or compiled, the anonymous resident set
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- \
//!     --turn-memory-child react-todomvc [--nth 4]
//! # several documents of one page open at once, each on its own thread (not a gate): wall
//! # time, cycles and instructions to open them, the resident set with all of them open
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- \
//!     --documents-child react-todomvc [--count 4]
//! # a profile of one workload grouped by subsystem (needs perf and symbols)
//! scripts/bench-js-engines.sh cargo test --profile profiling -p bmux_html \
//!     --features native,bmux_js --test bench_engines -- --profile react-todomvc
//! # how much of `ResourceLimits::page_memory_bytes` the pages (or HTML files named) take:
//! cargo test --release -p bmux_html --features native,bmux_js,canvas --test bench_engines \
//!     -- --page-memory [page.html ...]
//! # who owns each page's peak memory: resident set by mapping, the live Rust heap at its peak
//! # by owner (allocation call stacks; slow, not a gate, needs the `profiling` profile's symbols)
//! # (call stacks need the `peak-sites` feature; without it, or with `--no-stacks`, the resident
//! # set alone)
//! cargo test --profile profiling -p bmux_html --features native,bmux_js,peak-sites \
//!     --test bench_engines -- --peak-sites [--filter react] [--no-stacks]
//! # hot-code ordering (not a gate; needs callgrind and the `profiling` profile's symbols): run
//! # the pages under callgrind, write the executed functions hottest first, relink this binary
//! # with them placed together, and compare the two binaries' `exe resident` with --metrics
//! scripts/bench-js-engines.sh cargo test --profile profiling -p bmux_html \
//!     --features native,bmux_js --test bench_engines -- --hot-code target/hot-code.txt
//! nix develop -c cargo rustc --profile profiling -p bmux_html --features native,bmux_js \
//!     --test bench_engines -- -C link-arg=-Wl,--symbol-ordering-file=target/hot-code.txt \
//!     -C link-arg=-Wl,--no-warn-symbol-ordering
//! ```
//!
//! Each workload runs in a fresh child process: `cold` is the first run in
//! that process (scripts parsed and compiled), `warm` the best of the
//! following runs (the engine's bytecode cache, if any, is hot), and `peak`
//! the growth of the process's peak resident set over the whole child. The
//! drivers and their assertions are the gate tests' own (`frameworks.rs`,
//! `libraries.rs`). Without `--bench` the binary does nothing (plain `cargo
//! test` runs the gate tests themselves).

#![allow(dead_code)] // The gate modules' test-only helpers.

#[cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]
#[path = "../../web-api/tests/bench/metrics.rs"]
mod metrics;

#[cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]
#[path = "../../web-api/tests/bench/peak_sites.rs"]
mod peak_sites;

#[cfg(not(feature = "peak-sites"))]
#[global_allocator]
static ALLOCATOR: bmux_bench::allocations::CountingAllocator =
    bmux_bench::allocations::CountingAllocator;

/// `--peak-sites` call stacks need the site-recording allocator (`peak-sites` feature).
#[cfg(feature = "peak-sites")]
#[global_allocator]
static ALLOCATOR: bmux_bench::allocation_sites::SiteAllocator =
    bmux_bench::allocation_sites::SiteAllocator;

#[cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]
#[path = "frameworks.rs"]
#[allow(unused_imports)]
mod frameworks;
#[cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]
#[path = "libraries.rs"]
#[allow(unused_imports)]
mod libraries;

#[cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]
mod gates {
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bmux_html::HtmlEngine;
    use bmux_html::models::{PagePolicy, Viewport};

    use super::{frameworks, libraries, metrics};

    pub const ENGINE: &str = if cfg!(feature = "bmux_js") {
        "bmux_js"
    } else {
        "quickjs"
    };

    pub const WORKLOADS: &[&str] = &[
        "react-todomvc",
        "preact-todomvc",
        "vue-todomvc",
        "router",
        "virtual-list",
        "chart.js",
        "d3",
        "mermaid",
        "blank-pages",
        "fetch-pages",
        "stream-pages",
        "event-pages",
        "socket-pages",
    ];

    fn open(name: &'static str, source: &str) -> frameworks::App<'static> {
        let source = source.replace("FOOTER", frameworks::FOOTER_NOTE);
        let document = HtmlEngine::native()
            .with_resolver(Arc::new(frameworks::libraries))
            .load(&source, Some(frameworks::BASE), PagePolicy::default())
            .expect("load");
        frameworks::App {
            document,
            clock: 0,
            name,
        }
    }

    fn library(source: &str) -> bmux_html::Document {
        HtmlEngine::native()
            .with_resolver(Arc::new(libraries::libraries))
            .load(source, Some("https://pages.local/"), PagePolicy::default())
            .expect("load")
    }

    /// Twenty pages in turn, each running `script` until it has set `window.x` to "hi".
    fn request_pages(script: &str) {
        let page = format!("<!doctype html><html><body><p>hi</p><script>{script}</script>");
        for _ in 0..20 {
            let document = library(&page);
            let _ = document.layout(Viewport::new(40, 10));
            frameworks::settle(&document, &mut 0);
            assert_eq!(libraries::eval(&document, "window.x"), "hi");
            document.close().expect("close");
        }
    }

    /// A page with one tiny script, laid out once.
    fn blank_page() {
        let document = library(
            "<!doctype html><html><body><p>hi</p><script>window.x = 1;</script></body></html>",
        );
        let _ = document.layout(Viewport::new(40, 10));
        // Torn down before the next one opens: its code reaches the code cache first.
        document.close().expect("close");
    }

    /// A virtual-list scroller: 20 000 records, a fixed pool of rows whose text, classes and
    /// attributes are rewritten for every scroll position (the DOM-heavy shape of long feeds
    /// and tables).
    const VIRTUAL_LIST: &str = r#"<!doctype html><html><body>
<div id="viewport"><ul id="rows"></ul></div><p id="status"></p>
<script>
  const ITEMS = [];
  for (let i = 0; i < 20000; i++) {
    ITEMS.push({ id: i, title: 'Item ' + i, owner: 'user' + (i % 97), done: i % 3 === 0 });
  }
  const rows = document.getElementById('rows');
  const status = document.getElementById('status');
  const pool = [];
  for (let i = 0; i < 40; i++) {
    const li = document.createElement('li');
    const title = document.createElement('span');
    const owner = document.createElement('em');
    li.append(title, ' by ', owner);
    rows.appendChild(li);
    pool.push({ li, title, owner });
  }
  let rendered = 0;
  window.renderAt = function (first) {
    for (let i = 0; i < pool.length; i++) {
      const item = ITEMS[(first + i) % ITEMS.length];
      const row = pool[i];
      row.title.textContent = item.title;
      row.owner.textContent = item.owner;
      row.li.className = item.done ? 'row done' : 'row';
      row.li.setAttribute('data-id', String(item.id));
    }
    rendered++;
    status.textContent = 'rows ' + first + '-' + (first + pool.length) + ' of ' + ITEMS.length;
  };
  rows.addEventListener('wheel', (event) => window.renderAt(Math.max(0, event.deltaY | 0)));
  window.renderAt(0);
</script></body></html>"#;

    fn virtual_list() {
        let document = HtmlEngine::native()
            .load(
                VIRTUAL_LIST,
                Some("https://pages.local/"),
                PagePolicy::default(),
            )
            .expect("load");
        let _ = document.layout(Viewport::new(80, 40));
        for step in 0..150_u32 {
            let first = (step * 61) % 19_960;
            let _ = libraries::eval(
                &document,
                &format!(
                    "document.getElementById('rows').dispatchEvent(new WheelEvent('wheel', {{ deltaY: {first} }})), 0"
                ),
            );
            if step % 10 == 0 {
                let _ = document.layout(Viewport::new(80, 40));
            }
        }
        let _ = document.layout(Viewport::new(80, 40));
        assert_eq!(
            libraries::eval(
                &document,
                "document.querySelector('#rows li span').textContent + '|' + document.getElementById('status').textContent"
            ),
            "Item 9089|rows 9089-9129 of 20000"
        );
    }

    /// One full run of a workload, with the gate's assertions.
    pub fn run(name: &str) {
        match name {
            "react-todomvc" => open("react", frameworks::REACT_TODO).run_todomvc(),
            "preact-todomvc" => open("preact", frameworks::PREACT_TODO).run_todomvc(),
            "vue-todomvc" => open("vue", frameworks::VUE_TODO).run_todomvc(),
            "router" => open("router", frameworks::ROUTER).run_router(),
            "virtual-list" => virtual_list(),
            // A page with one tiny script (`--scripts blank` profiles the platform's startup).
            "blank" => blank_page(),
            // Twenty of them in turn: what each document of a long-lived process costs (the
            // first one also warms the process).
            "blank-pages" => {
                for _ in 0..20 {
                    blank_page();
                }
            }
            // Twenty pages with a request, twenty that read its response in pieces, and twenty with
            // an `EventSource` (which gets no stream here): what the parts of the platform cost that a
            // page runs on first use.
            "fetch-pages" => request_pages(
                "fetch('data:text/plain,hi').then((r) => r.text()).then((t) => { window.x = t; });",
            ),
            "stream-pages" => request_pages(
                "fetch('data:text/plain,hi').then((r) => r.body.getReader().read())\
                 .then(({ value }) => { window.x = new TextDecoder().decode(value); });",
            ),
            "event-pages" => request_pages(
                "new EventSource('https://pages.local/').onerror = () => { window.x = 'hi'; };",
            ),
            "socket-pages" => request_pages(
                "new WebSocket('wss://pages.local/').onclose = () => { window.x = 'hi'; };",
            ),
            "chart.js" => {
                let document = library(libraries::CHART);
                let _ = document.layout(Viewport::new(100, 40));
                libraries::run_frames(&document, 90);
                let _ = document.layout(Viewport::new(50, 40));
                libraries::run_frames(&document, 30);
                assert_eq!(libraries::eval(&document, "typeof chart.width"), "number");
            }
            "d3" => {
                let document = library(libraries::D3);
                libraries::run_frames(&document, 20);
                assert_eq!(
                    libraries::eval(&document, "document.querySelectorAll('#chart rect').length"),
                    "6"
                );
            }
            "mermaid" => {
                let document = library(libraries::MERMAID);
                let _ = document.layout(Viewport::new(80, 40));
                libraries::run_frames(&document, 10);
                assert_eq!(
                    libraries::eval(&document, "String(window.rendered || window.failure)"),
                    "true"
                );
            }
            _ => panic!("unknown workload {name}"),
        }
    }

    /// `--cache-growth`: what a long-lived process keeps when it visits `pages` distinct
    /// pages, each with its own small script (an app's inline code): the code cache's bytes
    /// and the process's anonymous resident memory every tenth page (`bmux_js` builds).
    pub fn cache_growth(pages: usize) {
        bmux_bench::allocations::set_counting(false);
        println!("| pages | code cache KiB | RssAnon KiB | VmHWM KiB |");
        println!("| ---: | ---: | ---: | ---: |");
        for i in 1..=pages {
            let script = format!(
                "window.page{i} = function () {{ var items = []; for (var j = 0; j < 20; j++) \
                 {{ items.push({{ id: j, label: 'page {i} item ' + j }}); }} return items; }}; \
                 document.body.textContent = String(window.page{i}().length); /* {} */",
                "-".repeat(1500)
            );
            let document = library(&format!(
                "<!doctype html><html><body><p>{i}</p><script>{script}</script></body></html>"
            ));
            let _ = document.layout(Viewport::new(40, 10));
            drop(document);
            if i % 10 == 0 || i == pages {
                #[cfg(feature = "bmux_js")]
                let cache = bmux_web_api::bmux_js::code_cache_bytes() / 1024;
                #[cfg(not(feature = "bmux_js"))]
                let cache = 0;
                println!(
                    "| {i} | {cache} | {} | {} |",
                    metrics::status_kib("RssAnon"),
                    metrics::status_kib("VmHWM")
                );
            }
        }
    }

    pub fn child(name: &str, runs: usize) {
        // Wall time and profiles: counting allocations would tax the engine that allocates more.
        bmux_bench::allocations::set_counting(false);
        let before = metrics::status_kib("VmRSS");
        let started = Instant::now();
        run(name);
        let cold = started.elapsed();
        let mut warm = Duration::MAX;
        for _ in 1..runs {
            let started = Instant::now();
            run(name);
            warm = warm.min(started.elapsed());
        }
        let peak = metrics::status_kib("VmHWM").saturating_sub(before);
        let warm = if warm == Duration::MAX {
            "-".to_string()
        } else {
            format!("{:.1}", warm.as_secs_f64() * 1000.0)
        };
        println!(
            "BENCH {ENGINE} {name} {:.1} {warm} {peak}",
            cold.as_secs_f64() * 1000.0
        );
    }

    /// Where a workload's scripts spend their instructions (build with the `script-profile`
    /// feature) (`bmux_js` samples one in 64
    /// instructions by script): the web platform's own JavaScript (`bmux:` scripts, the
    /// bridge's JavaScript half) against the page's. Prints a table.
    pub fn scripts(name: &str, runs: usize) {
        let path = std::env::temp_dir().join(format!("bmux-scripts-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // SAFETY: set before any engine starts, on the only thread that reads it.
        unsafe { std::env::set_var("BMUX_JS_SCRIPT_PROFILE", &path) };
        for _ in 0..runs {
            run(name);
        }
        // The engine writes its profile when the document's worker thread drops it, after
        // the document is gone: wait for the file to settle.
        let mut last = None;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(50));
            let len = std::fs::metadata(&path).ok().map(|m| m.len());
            if len.is_some() && len == last {
                break;
            }
            last = len;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        let mut by_script = std::collections::BTreeMap::<String, u64>::new();
        let mut by_function = std::collections::BTreeMap::<String, u64>::new();
        let mut ops = std::collections::BTreeMap::<String, u64>::new();
        let mut pairs = std::collections::BTreeMap::<String, u64>::new();
        for line in text.lines() {
            let mut fields = line.splitn(3, '\t');
            let (Some(count), Some(script)) = (fields.next(), fields.next()) else {
                continue;
            };
            let count = count.parse::<u64>().unwrap_or(0);
            if script == "op" || script == "pair" {
                let key = fields.next().unwrap_or("").to_string();
                let table = if script == "op" { &mut ops } else { &mut pairs };
                *table.entry(key).or_default() += count;
                continue;
            }
            *by_script.entry(script.to_string()).or_default() += count;
            if script.starts_with("bmux:") && script != "bmux:evaluate" {
                let function = fields.next().unwrap_or("");
                *by_function
                    .entry(format!("{script} {function}"))
                    .or_default() += count;
            }
        }
        let total = by_script.values().sum::<u64>().max(1);
        let platform: u64 = by_script
            .iter()
            .filter(|(script, _)| script.starts_with("bmux:") && script.as_str() != "bmux:evaluate")
            .map(|(_, n)| n)
            .sum();
        #[allow(clippy::cast_precision_loss)] // Sample counts.
        let percent = |n: u64| n as f64 * 100.0 / total as f64;
        println!("| script ({ENGINE}, {name}, {runs} runs, {total} samples) | instructions |");
        println!("| --- | ---: |");
        let mut rows: Vec<(String, u64)> = by_script.into_iter().collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.1));
        for (script, n) in rows.iter().take(12) {
            println!("| {script} | {:.1}% |", percent(*n));
        }
        println!(
            "| web platform JavaScript (bmux:*) | {:.1}% |",
            percent(platform)
        );
        let mut functions: Vec<(String, u64)> = by_function.into_iter().collect();
        functions.sort_by_key(|row| std::cmp::Reverse(row.1));
        println!("\n| web platform function | instructions |\n| --- | ---: |");
        for (function, n) in functions.iter().take(25) {
            println!("| {function} | {:.1}% |", percent(*n));
        }
        print_ops(&ops, &pairs, runs);
    }

    /// Prints executed instructions by variant, and the pairs around `Mov`.
    fn print_ops(
        ops: &std::collections::BTreeMap<String, u64>,
        pairs: &std::collections::BTreeMap<String, u64>,
        runs: usize,
    ) {
        if ops.is_empty() {
            return;
        }
        let total = ops.values().sum::<u64>().max(1);
        #[allow(clippy::cast_precision_loss)] // Instruction counts.
        let percent = |n: u64| n as f64 * 100.0 / total as f64;
        let per_run = |n: u64| n / u64::try_from(runs.max(1)).unwrap_or(1);
        println!(
            "\n| instruction ({} executed per run) | count per run | share |\n| --- | ---: | ---: |",
            per_run(total)
        );
        let mut rows: Vec<(&String, &u64)> = ops.iter().collect();
        rows.sort_by_key(|row| std::cmp::Reverse(*row.1));
        for (op, n) in rows.iter().take(40) {
            println!("| {op} | {} | {:.2}% |", per_run(**n), percent(**n));
        }
        println!("\n| pair | count per run | share of all |\n| --- | ---: | ---: |");
        let mut all: Vec<(&String, &u64)> = pairs.iter().collect();
        all.sort_by_key(|row| std::cmp::Reverse(*row.1));
        for (pair, n) in all.iter().take(40) {
            println!("| {pair} | {} | {:.2}% |", per_run(**n), percent(**n));
        }
        for (title, side) in [("before Mov", 1), ("after Mov", 0)] {
            println!("\n| pair ({title}) | count per run | share of all |\n| --- | ---: | ---: |");
            let mut rows: Vec<(&String, &u64)> = pairs
                .iter()
                .filter(|(k, _)| k.split(' ').nth(side) == Some("Mov"))
                .collect();
            rows.sort_by_key(|row| std::cmp::Reverse(*row.1));
            for (pair, n) in rows.iter().take(25) {
                println!("| {pair} | {} | {:.2}% |", per_run(**n), percent(**n));
            }
        }
    }

    /// Child mode: one cold run, measured.
    pub fn metrics_child(name: &str) {
        metrics::observe_pauses();
        let before = metrics::status_kib("VmRSS");
        let private_before = metrics::private_kib();
        let watch = metrics::MemoryWatch::start();
        let ((), sample) = metrics::measure(|| run(name));
        let memory = watch.finish();
        let private = metrics::private_kib().saturating_sub(private_before);
        let peak = metrics::status_kib("VmHWM").saturating_sub(before);
        println!(
            "{}",
            metrics::metrics_line(
                name,
                sample,
                peak,
                (private, private),
                metrics::take_pauses(),
                memory,
            )
        );
        println!("{}", metrics::code_line(name));
    }

    pub fn baseline_path() -> String {
        format!(
            "{}/tests/bench/baseline-{ENGINE}.txt",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    pub fn measure_all(filter: Option<&str>) -> Vec<metrics::Metrics> {
        metrics::print_header(ENGINE);
        let mut codes = Vec::new();
        let mut all = Vec::new();
        for name in WORKLOADS {
            if filter.is_some_and(|f| !name.contains(f)) {
                continue;
            }
            let stdout = metrics::run_child(&["--metrics-child", name]);
            let m = metrics::Metrics::parse(&stdout)
                .unwrap_or_else(|| panic!("{name}: no metrics\n{stdout}"));
            metrics::print_row(&m);
            all.push(m);
            codes.push(stdout);
        }
        for stdout in &codes {
            metrics::print_code_row(stdout);
        }
        all
    }

    /// A `perf` profile of one workload's cold run, grouped by subsystem. Each of `runs` cold
    /// runs is recorded in a fresh process and their samples are added up: kernels commonly
    /// cap the sampling rate at 1 kHz, about a hundred samples for one cold page run.
    pub fn profile(name: &str, runs: usize) {
        let perf = std::env::var("BMUX_BENCH_PERF").unwrap_or_else(|_| "perf".to_string());
        let data = std::env::temp_dir().join(format!("bmux-profile-{}.data", std::process::id()));
        let exe = std::env::current_exe().expect("bench binary");
        let mut samples = std::collections::BTreeMap::<String, u64>::new();
        for _ in 0..runs {
            let recorded = Command::new(&perf)
                .args(["record", "-q", "-F", "max", "-o"])
                .arg(&data)
                .arg("--")
                .arg(&exe)
                .args(["--child", name, "1"])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap_or_else(|e| {
                    panic!("{perf}: {e} (set BMUX_BENCH_PERF or use scripts/bench-js-engines.sh)")
                });
            assert!(recorded.success(), "perf record failed");
            let report = Command::new(&perf)
                .args([
                    "report",
                    "--no-children",
                    "--sort",
                    "symbol",
                    "--stdio",
                    "-q",
                    // Weighted by the cycles each sample stands for: with `-F max` perf
                    // adapts each thread's sampling period, so a thread that mostly waits
                    // (the host's, during a handoff) gets many short-period samples and
                    // counting samples overstates it many times over.
                    "-F",
                    "period,sym",
                    "-i",
                ])
                .arg(&data)
                .output()
                .expect("perf report");
            for (symbol, count) in metrics::parse_report(&String::from_utf8_lossy(&report.stdout)) {
                *samples.entry(symbol).or_default() += count;
            }
        }
        let _ = std::fs::remove_file(&data);
        let mut samples: Vec<(String, u64)> = samples.into_iter().collect();
        samples.sort_by_key(|a| std::cmp::Reverse(a.1));
        let total: u64 = samples.iter().map(|(_, n)| n).sum();
        if !samples.iter().any(|(s, _)| s.contains("bmux_")) {
            println!(
                "(no bmux symbols in the profile: build with `--profile profiling`, which keeps them)"
            );
        }
        println!(
            "| subsystem ({ENGINE}, {name}, {runs} cold runs, {:.0} M user cycles) | self time |",
            total as f64 / 1e6
        );
        println!("| --- | ---: |");
        for (group, percent) in metrics::group_profile(&samples) {
            println!("| {group} | {percent:.1}% |");
        }
        println!("\ntop symbols:");
        for (symbol, count) in samples.iter().take(30) {
            #[allow(clippy::cast_precision_loss)] // Cycle counts far below 2^52.
            let percent = *count as f64 * 100.0 / total.max(1) as f64;
            println!("{percent:6.2}%  {symbol}");
        }
    }

    /// `--hot-code <file>`: runs each page cold once under callgrind and writes the functions
    /// it executed, hottest first, as an `lld --symbol-ordering-file` for relinking this very
    /// binary (see [`bmux_bench::hot_code`]; needs the `profiling` profile's symbols).
    pub fn hot_code(out: &str, filter: Option<&str>) {
        use bmux_bench::hot_code::{Costs, Functions};
        let valgrind =
            std::env::var("BMUX_BENCH_VALGRIND").unwrap_or_else(|_| "valgrind".to_string());
        let exe = std::env::current_exe().expect("bench binary");
        let functions = Functions::of_executable(&std::fs::read(&exe).expect("read the bench"));
        assert!(
            !functions.is_empty(),
            "no symbol table: build with --profile profiling"
        );
        let object = exe
            .file_name()
            .and_then(|n| n.to_str())
            .expect("bench file name")
            .to_string();
        let data = std::env::temp_dir().join(format!("bmux-hot-code-{}.cg", std::process::id()));
        let mut costs = Costs::default();
        for name in WORKLOADS
            .iter()
            .filter(|n| filter.is_none_or(|f| n.contains(f)))
        {
            let status = Command::new(&valgrind)
                .args([
                    "--tool=callgrind",
                    "--dump-instr=yes",
                    "--compress-strings=no",
                    "--compress-pos=no",
                    "-q",
                ])
                .arg(format!("--callgrind-out-file={}", data.display()))
                .arg(&exe)
                .args(["--child", name, "1"])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap_or_else(|e| {
                    panic!(
                        "{valgrind}: {e} (set BMUX_BENCH_VALGRIND or use scripts/bench-js-engines.sh)"
                    )
                });
            // A page's own check can fail under callgrind's slowdown (a page waiting on frames
            // in wall time, as mermaid may); what it executed until then still counts.
            if !status.success() {
                eprintln!("{name} failed under callgrind; keeping what it executed");
            }
            let profile = std::fs::read_to_string(&data).expect("callgrind output");
            costs.add_callgrind(&functions, &profile, &object);
            eprintln!("profiled {name}");
        }
        let _ = std::fs::remove_file(&data);
        let order = costs.order(&functions);
        let mut text = String::new();
        for (name, _, _) in &order {
            text.push_str(name);
            text.push('\n');
        }
        std::fs::write(out, text).expect("write the ordering file");
        let executed: usize = order.iter().map(|(_, _, bytes)| bytes).sum();
        println!(
            "{} of {} functions executed: {} of {} KiB of code; ordering written to {out}",
            order.len(),
            functions.len(),
            executed / 1024,
            functions.linked_bytes() / 1024
        );
        println!(
            "relink with it (same cargo arguments as this build), then run the new binary with \
             --metrics for its resident pages:\n  cargo rustc --profile profiling -p bmux_html \
             --features <these features> --test bench_engines -- \
             -C link-arg=-Wl,--symbol-ordering-file={out} \
             -C link-arg=-Wl,--no-warn-symbol-ordering"
        );
    }

    pub fn bench(filter: Option<&str>, runs: usize) {
        println!("| workload ({ENGINE}) | cold ms | warm ms | peak KiB |");
        println!("| --- | ---: | ---: | ---: |");
        for name in WORKLOADS {
            if filter.is_some_and(|f| !name.contains(f)) {
                continue;
            }
            let output = Command::new(std::env::current_exe().expect("test binary"))
                .args(["--child", name, &runs.to_string()])
                .output()
                .expect("child process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let Some(line) = stdout.lines().find(|l| l.starts_with("BENCH ")) else {
                println!(
                    "| {name} | failed | | |\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                continue;
            };
            let fields: Vec<&str> = line.split(' ').collect();
            println!("| {name} | {} | {} | {} |", fields[3], fields[4], fields[5]);
        }
    }

    /// The pages `--turns` loads, in order.
    pub const TURN_PAGES: &[&str] = &[
        "blank",
        "react-todomvc",
        "preact-todomvc",
        "vue-todomvc",
        "router",
        "virtual-list",
        "chart.js",
        "d3",
        "mermaid",
    ];

    /// A page's document, loaded (its scripts have not run yet).
    fn turn_document(name: &str) -> bmux_html::Document {
        let app = |name: &'static str, source: &str| open(name, source).document;
        match name {
            "blank" => library(
                "<!doctype html><html><body><p>hi</p><script>window.x = 1;</script></body></html>",
            ),
            "react-todomvc" => app("react", frameworks::REACT_TODO),
            "preact-todomvc" => app("preact", frameworks::PREACT_TODO),
            "vue-todomvc" => app("vue", frameworks::VUE_TODO),
            "router" => app("router", frameworks::ROUTER),
            "virtual-list" => HtmlEngine::native()
                .load(
                    VIRTUAL_LIST,
                    Some("https://pages.local/"),
                    PagePolicy::default(),
                )
                .expect("load"),
            "chart.js" => library(libraries::CHART),
            "d3" => library(libraries::D3),
            "mermaid" => library(libraries::MERMAID),
            _ => panic!("unknown page {name}"),
        }
    }

    /// The process's thread count (`/proc/self/status`).
    fn threads() -> u64 {
        metrics::status_kib("Threads")
    }

    /// One page turn: the page loaded, its scripts run and settled (timers and frames until
    /// nothing is due), laid out and painted, then closed. Wall time, and the user-space
    /// cycles and instructions of every thread the turn used (counted once the document's
    /// thread has ended).
    fn turn(name: &str) -> (Duration, u64, u64) {
        let threads_before = threads();
        let cycles = bmux_bench::instructions::CycleCounter::inherited();
        let instructions = bmux_bench::instructions::InstructionCounter::inherited();
        let read = || {
            (
                cycles
                    .as_ref()
                    .map_or(0, bmux_bench::instructions::CycleCounter::read),
                instructions
                    .as_ref()
                    .map_or(0, bmux_bench::instructions::InstructionCounter::read),
            )
        };
        let (c0, i0) = read();
        let start = Instant::now();
        let document = turn_document(name);
        let viewport = Viewport::new(80, 40);
        // Scripts run on the first layout.
        let _ = document.layout(viewport);
        let mut clock = 0;
        frameworks::settle(&document, &mut clock);
        let _ = document.layout(viewport);
        let wall = start.elapsed();
        drop(document);
        // An ended thread's counts join the inherited counters. The next turn starts only once
        // this document's thread has ended, so its teardown (the engine offering the code it
        // compiled to the process's cache) is over however slowly it runs (under valgrind,
        // serializing a large bundle's code takes seconds).
        let waiting = Instant::now();
        while threads() > threads_before {
            assert!(
                waiting.elapsed() < Duration::from_secs(600),
                "the document's thread has not ended"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let (c1, i1) = read();
        (wall, c1.saturating_sub(c0), i1.saturating_sub(i0))
    }

    /// `--page-memory`: the most bytes each page holds outside its script heap, as counted
    /// for `ResourceLimits::page_memory_bytes`: the pages `--turns` loads, or HTML `files`
    /// (without their subresources).
    pub fn page_memory(files: &[String]) {
        println!("| page ({ENGINE}) | source KiB | page memory KiB |");
        println!("| --- | ---: | ---: |");
        let peak = |document: &bmux_html::Document| {
            let _ = document.layout(Viewport::new(80, 40));
            frameworks::settle(document, &mut 0);
            let _ = document.layout(Viewport::new(80, 40));
            document.peak_page_memory().expect("a count") / 1024
        };
        if files.is_empty() {
            for name in TURN_PAGES {
                println!("| {name} | | {} |", peak(&turn_document(name)));
            }
        }
        for file in files {
            let source = std::fs::read(file).expect("an HTML file");
            let source = String::from_utf8_lossy(&source);
            let mut policy = PagePolicy::default();
            policy.limits.page_memory_bytes = u64::MAX;
            let document = HtmlEngine::native()
                .load(&source, None, policy)
                .expect("load");
            let (size, bytes) = (source.len() / 1024, peak(&document));
            println!("| {file} | {size} | {bytes} |");
        }
    }

    /// The turns `--turn-child` measures, in order.
    const TURN_KINDS: [&str; 4] = ["cold", "warm", "third", "fourth"];

    /// `--turn-child`: a cold turn of `name` in this fresh process, then a warm one (a second
    /// document: the engine's code cache, if any, is populated), a third (what the second
    /// document offered the cache is loaded, and one-time work of the second setup, such as
    /// freezing a shared atom base, is done) and a fourth (the process's steady state: on
    /// `bmux_js`, documents set up from the realm image of the prelude's definitions the
    /// third captured).
    pub fn turn_child(name: &str) {
        bmux_bench::allocations::set_counting(false);
        println!("ENGINE {ENGINE}");
        for kind in TURN_KINDS {
            let (wall, cycles, instructions) = turn(name);
            println!("TURN {kind} {} {cycles} {instructions}", wall.as_nanos());
        }
    }

    /// The median of `v` (sorted in place).
    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(f64::total_cmp);
        let n = v.len();
        if n == 0 {
            return f64::NAN;
        }
        if n % 2 == 1 {
            v[n / 2]
        } else {
            f64::midpoint(v[n / 2 - 1], v[n / 2])
        }
    }

    /// Samples of one engine, page and kind: wall ns, cycles, instructions.
    #[derive(Default)]
    struct TurnSamples {
        wall: Vec<f64>,
        cycles: Vec<f64>,
        instructions: Vec<f64>,
    }

    /// `--turns`: page turns of this binary's engine, interleaved run by run with those of
    /// `other` (the same bench built with the other engine) when given. Medians of `runs`
    /// fresh processes per page, engine and kind.
    #[allow(clippy::cast_precision_loss)] // Counts far below 2^52.
    pub fn turns(runs: usize, other: Option<&str>, filter: Option<&str>) {
        let me = std::env::current_exe().expect("bench binary");
        let mut binaries = vec![me.to_string_lossy().into_owned()];
        binaries.extend(other.map(str::to_string));
        let pages: Vec<&str> = TURN_PAGES
            .iter()
            .copied()
            .filter(|p| filter.is_none_or(|f| p.contains(f)))
            .collect();
        let mut engines = vec![String::new(); binaries.len()];
        let mut samples: std::collections::BTreeMap<(usize, usize, usize), TurnSamples> =
            std::collections::BTreeMap::new();
        for _ in 0..runs {
            for (p, page) in pages.iter().enumerate() {
                for (b, binary) in binaries.iter().enumerate() {
                    let output = Command::new(binary)
                        .args(["--turn-child", page])
                        .output()
                        .expect("child process");
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    assert!(
                        output.status.success(),
                        "{binary} --turn-child {page} failed:\n{stdout}\n{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    for line in stdout.lines() {
                        let fields: Vec<&str> = line.split_whitespace().collect();
                        match fields.as_slice() {
                            ["ENGINE", name] => engines[b] = (*name).to_string(),
                            ["TURN", kind, wall, cycles, instructions] => {
                                let Some(k) = TURN_KINDS.iter().position(|t| t == kind) else {
                                    continue;
                                };
                                let s = samples.entry((p, k, b)).or_default();
                                let num = |v: &str| v.parse::<u64>().unwrap_or(0) as f64;
                                s.wall.push(num(wall));
                                s.cycles.push(num(cycles));
                                s.instructions.push(num(instructions));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        let names = engines.join(" / ");
        println!(
            "page turns, median of {runs} interleaved fresh processes ({names}; ratio = first / second)"
        );
        println!();
        print!("| page | turn |");
        for e in &engines {
            print!(" {e} ms | {e} Mcycles | {e} Minstr |");
        }
        if engines.len() == 2 {
            print!(" wall ratio | cycles ratio |");
        }
        println!();
        print!("| --- | --- |");
        for _ in &engines {
            print!(" ---: | ---: | ---: |");
        }
        if engines.len() == 2 {
            print!(" ---: | ---: |");
        }
        println!();
        let mut logs = [[0.0_f64; 2]; TURN_KINDS.len()];
        for (k, log) in logs.iter_mut().enumerate() {
            for (p, page) in pages.iter().enumerate() {
                let kind = TURN_KINDS[k];
                print!("| {page} | {kind} |");
                let mut med = Vec::new();
                for b in 0..binaries.len() {
                    let s = samples.entry((p, k, b)).or_default();
                    let (w, c, i) = (
                        median(&mut s.wall) / 1e6,
                        median(&mut s.cycles) / 1e6,
                        median(&mut s.instructions) / 1e6,
                    );
                    print!(" {w:.2} | {c:.1} | {i:.1} |");
                    med.push((w, c));
                }
                if let [(w0, c0), (w1, c1)] = med.as_slice() {
                    print!(" {:.2} | {:.2} |", w0 / w1, c0 / c1);
                    log[0] += (w0 / w1).ln();
                    log[1] += (c0 / c1).ln();
                }
                println!();
            }
        }
        if engines.len() == 2 {
            println!();
            for (k, kind) in TURN_KINDS.iter().enumerate() {
                let n = pages.len() as f64;
                println!(
                    "geomean {kind}: wall {:.3}, cycles {:.3}",
                    (logs[k][0] / n).exp(),
                    (logs[k][1] / n).exp()
                );
            }
        }
    }

    /// A thread's phase attribution: its own counters, their last reading and the phases
    /// under way (a phase nested in itself counts once: its depth).
    struct PhaseThread {
        instructions: Option<bmux_bench::instructions::InstructionCounter>,
        cycles: Option<bmux_bench::instructions::CycleCounter>,
        last: Option<(u64, u64)>,
        open: Vec<(&'static str, u32)>,
    }

    thread_local! {
        static PHASE_THREAD: std::cell::RefCell<Option<PhaseThread>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Instructions and cycles per phase, of every thread (each phase's own: what its nested
    /// phases did is theirs).
    static PHASES: std::sync::Mutex<std::collections::BTreeMap<&'static str, (u64, u64)>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());

    /// The phase hook (`bmux_web_api::probe`, which passes the engine's on, and
    /// `bmux_layout::probe`): charges what this thread did since its last boundary to the
    /// phase under way (`other` outside any).
    fn phase_boundary(name: &'static str, start: bool) {
        PHASE_THREAD.with(|t| {
            let mut t = t.borrow_mut();
            let t = t.get_or_insert_with(|| PhaseThread {
                instructions: bmux_bench::instructions::InstructionCounter::new(),
                cycles: bmux_bench::instructions::CycleCounter::new(),
                last: None,
                open: Vec::new(),
            });
            if let Some(top) = t.open.last_mut()
                && top.0 == name
                && (start || top.1 > 0)
            {
                if start {
                    top.1 += 1;
                } else {
                    top.1 -= 1;
                }
                return;
            }
            let now = (
                t.instructions
                    .as_ref()
                    .map_or(0, bmux_bench::instructions::InstructionCounter::read),
                t.cycles
                    .as_ref()
                    .map_or(0, bmux_bench::instructions::CycleCounter::read),
            );
            if let Some(last) = t.last {
                let phase = t.open.last().map_or("other", |top| top.0);
                let mut phases = PHASES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let e = phases.entry(phase).or_default();
                e.0 += now.0.saturating_sub(last.0);
                e.1 += now.1.saturating_sub(last.1);
            }
            t.last = Some(now);
            if start {
                t.open.push((name, 0));
            } else {
                t.open.pop();
            }
        });
    }

    fn layout_boundary(stage: bmux_layout::probe::Stage, start: bool) {
        phase_boundary(stage.name(), start);
    }

    /// `--phases-child`: turns of `name` until the `nth` (a cold turn first: the second is a
    /// warm one, see [`TURN_KINDS`]), whose phases it prints (instructions and cycles;
    /// `unattributed` is the rest of the turn's counts).
    pub fn phases_child(name: &str, nth: usize) {
        bmux_bench::allocations::set_counting(false);
        bmux_layout::probe::install(layout_boundary);
        bmux_web_api::probe::install(phase_boundary);
        println!("ENGINE {ENGINE}");
        for _ in 1..nth.max(1) {
            let _ = turn(name);
        }
        let take = || {
            std::mem::take(
                &mut *PHASES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        };
        let _ = take();
        let (_, cycles, instructions) = turn(name);
        let (mut counted_instructions, mut counted_cycles) = (0, 0);
        for (phase, (i, c)) in take() {
            println!("PHASE {phase} {i} {c}");
            counted_instructions += i;
            counted_cycles += c;
        }
        println!(
            "PHASE unattributed {} {}",
            instructions.saturating_sub(counted_instructions),
            cycles.saturating_sub(counted_cycles)
        );
        println!("PHASE total {instructions} {cycles}");
    }

    /// `--turn-memory-child`: turns of `name` until the `nth` (not a gate), then what that
    /// turn's document cost in memory: its Rust heap peak over what was live before it, what it
    /// left live after it closed (the process keeps it: code cache, images, shared code), the
    /// code it loaded or compiled (`bmux_js` builds), and the process's anonymous resident set;
    /// then what the code cache counts against its bound next to the heap it frees when that
    /// becomes 0.
    pub fn turn_memory_child(name: &str, nth: usize) {
        println!("ENGINE {ENGINE}");
        for _ in 1..nth.max(1) {
            let _ = turn(name);
        }
        #[cfg(feature = "bmux_js")]
        let code = bmux_web_api::bmux_js::code_stats::read();
        let before = bmux_bench::allocations::live_bytes();
        let anon = metrics::status_kib("RssAnon");
        bmux_bench::allocations::reset_peak();
        let _ = turn(name);
        let peak = bmux_bench::allocations::peak_bytes().saturating_sub(before);
        let after = bmux_bench::allocations::live_bytes();
        println!(
            "MEMORY heap-peak-KiB {} kept-KiB {} rss-anon-KiB {} (before {anon})",
            peak / 1024,
            (after.cast_signed() - before.cast_signed()) / 1024,
            metrics::status_kib("RssAnon")
        );
        #[cfg(feature = "bmux_js")]
        {
            let now = bmux_web_api::bmux_js::code_stats::read();
            println!(
                "CODE functions {} meta-KiB {} code-KiB {} placeholders {} placeholder-KiB {} feedback-KiB {}",
                now.functions - code.functions,
                (now.meta_bytes - code.meta_bytes) / 1024,
                (now.code_bytes - code.code_bytes) / 1024,
                now.placeholders - code.placeholders,
                (now.placeholder_bytes - code.placeholder_bytes) / 1024,
                (now.feedback_bytes - code.feedback_bytes) / 1024,
            );
            let counted = bmux_web_api::bmux_js::code_cache_bytes();
            let live = bmux_bench::allocations::live_bytes();
            bmux_web_api::bmux_js::set_code_cache_limit(0);
            println!(
                "CACHE counted-KiB {} freed-KiB {}",
                counted / 1024,
                live.saturating_sub(bmux_bench::allocations::live_bytes()) / 1024,
            );
        }
    }

    /// `--documents-child`: after three turns of `name` (the process's steady state), `count`
    /// documents of it opened at once, each loaded and settled on a thread of its own (not a
    /// gate): the wall time to open them all, the process's anonymous resident set with all of
    /// them open (and its growth), and the cycles and instructions of the whole (counted once
    /// they closed).
    pub fn documents_child(name: &str, count: usize) {
        println!("ENGINE {ENGINE}");
        for _ in 0..3 {
            let _ = turn(name);
        }
        let threads_before = threads();
        let cycles = bmux_bench::instructions::CycleCounter::inherited();
        let instructions = bmux_bench::instructions::InstructionCounter::inherited();
        let read = || {
            (
                cycles
                    .as_ref()
                    .map_or(0, bmux_bench::instructions::CycleCounter::read),
                instructions
                    .as_ref()
                    .map_or(0, bmux_bench::instructions::InstructionCounter::read),
            )
        };
        let (c0, i0) = read();
        let anon = metrics::status_kib("RssAnon");
        let start = Instant::now();
        let documents: Vec<bmux_html::Document> = std::thread::scope(|scope| {
            let opening: Vec<_> = (0..count)
                .map(|_| {
                    scope.spawn(|| {
                        let document = turn_document(name);
                        let viewport = Viewport::new(80, 40);
                        let _ = document.layout(viewport);
                        let mut clock = 0;
                        frameworks::settle(&document, &mut clock);
                        let _ = document.layout(viewport);
                        document
                    })
                })
                .collect();
            opening
                .into_iter()
                .map(|t| t.join().expect("a document opened"))
                .collect()
        });
        let wall = start.elapsed();
        let open = metrics::status_kib("RssAnon");
        drop(documents);
        let waiting = Instant::now();
        while threads() > threads_before {
            assert!(
                waiting.elapsed() < Duration::from_secs(600),
                "the documents' threads have not ended"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let (c1, i1) = read();
        println!(
            "DOCUMENTS {count} wall-ms {:.2} Mcycles {:.1} Minstr {:.1} rss-anon-KiB {open} \
             (+{} over {anon})",
            wall.as_secs_f64() * 1e3,
            c1.saturating_sub(c0) as f64 / 1e6,
            i1.saturating_sub(i0) as f64 / 1e6,
            open.saturating_sub(anon)
        );
    }

    /// `--phases`: each page's `nth` turn (`--nth`, the warm second by default) split by
    /// phase, medians of `runs` fresh processes per engine (interleaved with `other`'s, as in
    /// `--turns`).
    #[allow(clippy::cast_precision_loss)] // Counts far below 2^52.
    pub fn phases(runs: usize, nth: usize, other: Option<&str>, filter: Option<&str>) {
        let me = std::env::current_exe().expect("bench binary");
        let mut binaries = vec![me.to_string_lossy().into_owned()];
        binaries.extend(other.map(str::to_string));
        for page in TURN_PAGES
            .iter()
            .filter(|p| filter.is_none_or(|f| p.contains(f)))
        {
            let mut engines = vec![String::new(); binaries.len()];
            let mut samples: std::collections::BTreeMap<(String, usize), (Vec<f64>, Vec<f64>)> =
                std::collections::BTreeMap::new();
            for _ in 0..runs {
                for (b, binary) in binaries.iter().enumerate() {
                    let output = Command::new(binary)
                        .args(["--phases-child", page, "--nth", &nth.to_string()])
                        .output()
                        .expect("child process");
                    assert!(
                        output.status.success(),
                        "{binary} --phases-child {page} failed:\n{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    for line in String::from_utf8_lossy(&output.stdout).lines() {
                        let fields: Vec<&str> = line.split_whitespace().collect();
                        match fields.as_slice() {
                            ["ENGINE", engine] => engines[b] = (*engine).to_string(),
                            ["PHASE", phase, i, c] => {
                                let e = samples.entry(((*phase).to_string(), b)).or_default();
                                e.0.push(i.parse::<u64>().unwrap_or(0) as f64);
                                e.1.push(c.parse::<u64>().unwrap_or(0) as f64);
                            }
                            _ => {}
                        }
                    }
                }
            }
            println!();
            println!("{page}: warm turn by phase, median of {runs} (M instructions / M cycles)");
            println!();
            print!("| phase |");
            for e in &engines {
                print!(" {e} Minstr | {e} Mcycles |");
            }
            println!();
            print!("| --- |");
            for _ in &engines {
                print!(" ---: | ---: |");
            }
            println!();
            let names: std::collections::BTreeSet<String> =
                samples.keys().map(|(p, _)| p.clone()).collect();
            for phase in names {
                print!("| {phase} |");
                for b in 0..binaries.len() {
                    match samples.remove(&(phase.clone(), b)) {
                        Some((mut i, mut c)) => {
                            print!(
                                " {:.2} | {:.2} |",
                                median(&mut i) / 1e6,
                                median(&mut c) / 1e6
                            );
                        }
                        None => print!(" – | – |"),
                    }
                }
                println!();
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(all(feature = "native", any(feature = "bmux_js", feature = "quickjs")))]
    {
        let number = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|at| args.get(at + 1))
                .and_then(|r| r.parse::<usize>().ok())
        };
        if let Some(at) = args.iter().position(|a| a == "--child") {
            gates::child(
                &args[at + 1],
                args.get(at + 2).and_then(|r| r.parse().ok()).unwrap_or(3),
            );
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--peak-sites-child") {
            let name = args[at + 1].clone();
            let stacks = !args.iter().any(|a| a == "--no-stacks") && cfg!(feature = "peak-sites");
            peak_sites::child(&name, gates::ENGINE, stacks, || gates::run(&name));
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--metrics-child") {
            gates::metrics_child(&args[at + 1]);
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--phases-child") {
            gates::phases_child(&args[at + 1], number("--nth").unwrap_or(2));
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--documents-child") {
            gates::documents_child(&args[at + 1], number("--count").unwrap_or(4));
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--turn-memory-child") {
            gates::turn_memory_child(&args[at + 1], number("--nth").unwrap_or(4));
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--turn-child") {
            gates::turn_child(&args[at + 1]);
            return;
        }
        let filter = args
            .iter()
            .position(|a| a == "--filter")
            .and_then(|at| args.get(at + 1))
            .map(String::as_str);
        if args.iter().any(|a| a == "--phases") {
            let other = args
                .iter()
                .position(|a| a == "--other")
                .and_then(|at| args.get(at + 1))
                .map(String::as_str);
            gates::phases(
                number("--runs").unwrap_or(5),
                number("--nth").unwrap_or(2),
                other,
                filter,
            );
            return;
        }
        if args.iter().any(|a| a == "--turns") {
            let other = args
                .iter()
                .position(|a| a == "--other")
                .and_then(|at| args.get(at + 1))
                .map(String::as_str);
            gates::turns(number("--runs").unwrap_or(9), other, filter);
            return;
        }
        if args.iter().any(|a| a == "--peak-sites") {
            let stacks = if args.iter().any(|a| a == "--no-stacks") {
                "--no-stacks"
            } else {
                "--stacks"
            };
            for name in gates::WORKLOADS {
                if filter.is_none_or(|f| name.contains(f)) {
                    print!(
                        "{}",
                        metrics::run_child(&["--peak-sites-child", name, stacks])
                    );
                }
            }
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--profile") {
            gates::profile(&args[at + 1], number("--runs").unwrap_or(20));
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--hot-code") {
            gates::hot_code(&args[at + 1], filter);
            return;
        }
        if args.iter().any(|a| a == "--metrics") {
            gates::measure_all(filter);
            return;
        }
        if args.iter().any(|a| a == "--update-baseline") {
            let measured = gates::measure_all(None);
            metrics::write_baseline(
                &gates::baseline_path(),
                &format!(
                    "{} page gates: one cold run each (bench_engines --update-baseline).\n\
                     --check-baseline fails on a >3% regression of either count.",
                    gates::ENGINE
                ),
                &measured,
            );
            return;
        }
        if args.iter().any(|a| a == "--check-baseline") {
            let measured = gates::measure_all(filter);
            let path = gates::baseline_path();
            let regressions = metrics::check_baseline(&path, &measured);
            assert!(
                regressions.is_empty(),
                "regressions against {path}:\n{}",
                regressions.join("\n")
            );
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--page-memory") {
            gates::page_memory(&args[at + 1..]);
            return;
        }
        if args.iter().any(|a| a == "--cache-growth") {
            gates::cache_growth(number("--pages").unwrap_or(50));
            return;
        }
        if args.iter().any(|a| a == "--bench") {
            gates::bench(filter, number("--runs").unwrap_or(3));
            return;
        }
        if let Some(at) = args.iter().position(|a| a == "--scripts") {
            gates::scripts(&args[at + 1], number("--runs").unwrap_or(3));
            return;
        }
    }
    // A test runner listing tests (`--list`, as nextest does) gets none: this harness has
    // no tests, only the modes above. Any other output breaks the runner's listing.
    if args.iter().any(|a| a == "--list") {
        return;
    }
    println!(
        "bench_engines: pass --bench, --metrics, --check-baseline, --update-baseline or \
         --profile <workload> (needs the native and quickjs or bmux_js features)"
    );
}
