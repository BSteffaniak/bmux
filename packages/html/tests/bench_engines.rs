//! Wall time and peak memory of the script gates (the TodoMVC apps, the
//! router app and the charting / diagram libraries) on the native backend,
//! for whichever script engine this build uses (part of the Track C switch
//! gate). Run it once per engine and compare:
//!
//! ```sh
//! cargo test --release -p bmux_html --features native,quickjs --test bench_engines -- --bench
//! cargo test --release -p bmux_html --features native,bmux_js --test bench_engines -- --bench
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

#[cfg(all(feature = "native", feature = "quickjs"))]
#[path = "frameworks.rs"]
#[allow(unused_imports)]
mod frameworks;
#[cfg(all(feature = "native", feature = "quickjs"))]
#[path = "libraries.rs"]
#[allow(unused_imports)]
mod libraries;

#[cfg(all(feature = "native", feature = "quickjs"))]
mod gates {
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bmux_html::HtmlEngine;
    use bmux_html::models::{PagePolicy, Viewport};

    use super::{frameworks, libraries};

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
        "chart.js",
        "d3",
        "mermaid",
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

    /// One full run of a workload, with the gate's assertions.
    pub fn run(name: &str) {
        match name {
            "react-todomvc" => open("react", frameworks::REACT_TODO).run_todomvc(),
            "preact-todomvc" => open("preact", frameworks::PREACT_TODO).run_todomvc(),
            "vue-todomvc" => open("vue", frameworks::VUE_TODO).run_todomvc(),
            "router" => open("router", frameworks::ROUTER).run_router(),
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

    fn status_kib(field: &str) -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    let rest = line.strip_prefix(field)?.strip_prefix(':')?;
                    rest.trim().trim_end_matches("kB").trim().parse().ok()
                })
            })
            .unwrap_or(0)
    }

    pub fn child(name: &str, runs: usize) {
        let before = status_kib("VmRSS");
        let started = Instant::now();
        run(name);
        let cold = started.elapsed();
        let mut warm = Duration::MAX;
        for _ in 1..runs {
            let started = Instant::now();
            run(name);
            warm = warm.min(started.elapsed());
        }
        let peak = status_kib("VmHWM").saturating_sub(before);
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
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(all(feature = "native", feature = "quickjs"))]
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
        if args.iter().any(|a| a == "--bench") {
            let filter = args
                .iter()
                .position(|a| a == "--filter")
                .and_then(|at| args.get(at + 1))
                .map(String::as_str);
            gates::bench(filter, number("--runs").unwrap_or(3));
            return;
        }
    }
    let _ = args;
    println!("bench_engines: pass --bench (needs the native and quickjs or bmux_js features)");
}
