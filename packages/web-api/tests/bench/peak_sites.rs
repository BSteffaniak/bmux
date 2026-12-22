//! `--peak-sites`: who owns a workload's peak memory (not a gate). One cold run in a fresh
//! process records every allocation's call stack (`bmux_bench::allocation_sites`) while a
//! sampler thread reads `/proc/self/smaps` every few milliseconds, and the child prints:
//!
//! - the resident set at its sampled peak, by mapping: the `bmux_js` cell heap (the cage),
//!   `malloc`'s memory, stacks, and the binary;
//! - allocator slack: `malloc`'s resident memory minus the Rust bytes live at that moment;
//! - the live Rust heap at its own peak by owner (the first frame outside the allocator, the
//!   standard library and collection crates), folded by owner class, crate and module, and the
//!   largest owning functions with their callers.
//!
//! Symbols come from the executable's own symbol table, so build with `--profile profiling`
//! (`release` strips them).

#![allow(dead_code)] // Each bench uses a different part.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bmux_bench::allocation_sites::{self, Resolver, fold};

/// The owner classes of the performance plan's J1 step 9, matched against an owner's module path
/// in order (the first match wins).
const CLASSES: &[(&str, &[&str])] = &[
    (
        "compiled code (bytecode, tables, feedback, placeholders)",
        &[
            "bmux_js::compiler",
            "bmux_js::bytecode",
            "bmux_js::code_cache",
            "bmux_web_api::code_cache",
        ],
    ),
    (
        "front end (source, tokens, AST)",
        &[
            "bmux_js::parser",
            "bmux_js::lexer",
            "bmux_js::ast",
            "bmux_js::arena",
            "bmux_js::module",
        ],
    ),
    ("element buffers", &["bmux_js::heap::elements"]),
    (
        "strings outside the cage",
        &["bmux_js::heap::strings", "bmux_js::string"],
    ),
    ("atoms and shapes", &["bmux_js::atoms", "bmux_js::shape"]),
    ("cell heap side tables", &["bmux_js::heap"]),
    ("regexp", &["bmux_js::regexp"]),
    ("JS runtime (other)", &["bmux_js"]),
    ("web API bindings", &["bmux_web_api"]),
    (
        "DOM",
        &["bmux_dom", "bmux_html_parser", "bmux_html::native::dom"],
    ),
    (
        "CSS and style",
        &["bmux_css", "bmux_style", "bmux_selectors"],
    ),
    (
        "layout and text",
        &["bmux_layout", "bmux_text", "bmux_font", "bmux_unicode"],
    ),
    (
        "paint, display lists and snapshot",
        &[
            "bmux_paint",
            "bmux_display",
            "bmux_raster",
            "bmux_svg",
            "bmux_canvas",
            "bmux_html::snapshot",
        ],
    ),
    (
        "fetch and IO",
        &["switchy", "bmux_fetch", "bmux_http", "bmux_url"],
    ),
    ("page host (bmux_html)", &["bmux_html"]),
    (
        "bench harness",
        &[
            "bench_engines",
            "frameworks",
            "libraries",
            "metrics",
            "peak_sites",
        ],
    ),
];

fn class(module: &str) -> &'static str {
    CLASSES
        .iter()
        .find(|(_, needles)| needles.iter().any(|n| module.starts_with(n)))
        .map_or("other", |(name, _)| name)
}

/// One `/proc/self/smaps` reading, KiB by mapping kind.
#[derive(Clone, Debug, Default)]
struct Resident {
    total: u64,
    kinds: BTreeMap<&'static str, u64>,
    rust_live: u64,
}

fn read_smaps(skip: &[(usize, usize)]) -> Resident {
    let Ok(text) = std::fs::read_to_string("/proc/self/smaps") else {
        return Resident::default();
    };
    let mut resident = Resident::default();
    let mut kind: Option<&'static str> = None;
    for line in text.lines() {
        let first = line.split_whitespace().next().unwrap_or("");
        if let Some((start, end)) = first.split_once('-')
            && let (Ok(start), Ok(end)) = (
                usize::from_str_radix(start, 16),
                usize::from_str_radix(end, 16),
            )
        {
            let path = line.split_whitespace().nth(5).unwrap_or("");
            kind = if skip.iter().any(|&(s, e)| start >= s && end <= e) {
                None
            } else if path == "[stack]" {
                Some("stacks")
            } else if path.starts_with('/') {
                Some("binary and libraries")
            } else if path.is_empty() && end - start >= 1 << 32 {
                Some("cell heap (cage)")
            } else if path.is_empty() || path == "[heap]" {
                Some("malloc and other anonymous")
            } else {
                Some("other")
            };
            continue;
        }
        if let (Some(kind), Some(rest)) = (kind, line.strip_prefix("Rss:")) {
            let kib = rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .unwrap_or(0);
            resident.total += kib;
            *resident.kinds.entry(kind).or_default() += kib;
        }
    }
    resident.rust_live = bmux_bench::allocations::live_bytes() as u64 / 1024;
    resident
}

/// Child mode: one cold run of `run`, attributed. Prints the tables. Without `stacks` only the
/// resident set is broken down (stack capture itself touches the unwind tables' pages).
pub fn child(name: &str, engine: &str, stacks: bool, run: impl FnOnce()) {
    assert!(
        bmux_bench::allocations::installed(),
        "--peak-sites needs the counting allocator"
    );
    let before_rss = super::metrics::status_kib("VmRSS");
    if stacks && !allocation_sites::start() {
        println!("--peak-sites needs Linux with glibc");
        return;
    }
    let skip = allocation_sites::tables();
    let before = read_smaps(&skip);
    let peak = std::sync::Arc::new(Mutex::new(before.clone()));
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, done, skip) = (peak.clone(), done.clone(), skip.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let now = read_smaps(&skip);
                let mut best = peak.lock().expect("sampler");
                if now.total > best.total {
                    *best = now;
                }
                drop(best);
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    run();
    done.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    // The report first: it stops recording, and reading the image allocates the whole
    // executable.
    let report = allocation_sites::report();
    let image = allocation_sites::ResidentImage::read();
    let peak = peak.lock().expect("sampler").clone();
    print_report(name, engine, before_rss, &before, &peak, &report, &image);
}

#[allow(clippy::cast_precision_loss)] // Display only.
fn kib(bytes: u64) -> String {
    format!("{:.0}", bytes as f64 / 1024.0)
}

fn print_report(
    name: &str,
    engine: &str,
    before_rss: u64,
    before: &Resident,
    peak: &Resident,
    report: &allocation_sites::Report,
    image: &allocation_sites::ResidentImage,
) {
    println!("## {name} ({engine})\n");
    println!(
        "resident set at its sampled peak: {} KiB (growth over the run {} KiB; VmRSS before {before_rss} KiB)\n",
        peak.total,
        peak.total.saturating_sub(before.total)
    );
    println!("| mapping | peak KiB | growth KiB |\n| --- | ---: | ---: |");
    for (kind, n) in &peak.kinds {
        let was = before.kinds.get(kind).copied().unwrap_or(0);
        println!("| {kind} | {n} | {} |", n.saturating_sub(was));
    }
    let malloc = peak
        .kinds
        .get("malloc and other anonymous")
        .copied()
        .unwrap_or(0);
    println!(
        "| (Rust heap live at that moment) | {} | |\n| (allocator slack: malloc resident minus live) | {} | |\n",
        peak.rust_live,
        malloc.saturating_sub(peak.rust_live)
    );

    for (title, rows) in [
        ("section", &image.sections),
        ("crate", &image.crates),
        ("module", &image.modules),
        ("module, linked (resident or not)", &image.linked),
    ] {
        println!("| executable pages resident at the end, by {title} | KiB |\n| --- | ---: |");
        for (label, bytes) in rows.iter().take(40) {
            println!("| {label} | {} |", kib(*bytes));
        }
        println!();
    }
    if report.sites.is_empty() {
        return;
    }
    let resolver = Resolver::new();
    if resolver.is_empty() {
        println!("(no symbols: build with `--profile profiling`)");
    }
    let mut classes = BTreeMap::<&str, (u64, u64)>::new();
    let mut modules = BTreeMap::<String, (u64, u64)>::new();
    let mut functions = BTreeMap::<String, (u64, u64)>::new();
    let mut sites_total = 0_u64;
    for site in &report.sites {
        let names: Vec<Option<&str>> = site
            .frames
            .iter()
            .take_while(|&&ip| ip != 0)
            .map(|&ip| resolver.resolve(ip))
            .collect();
        sites_total += site.bytes;
        let (module, function) = match fold::owner(&names) {
            Some(at) => {
                let owner = names[at].unwrap_or("?");
                let caller = names
                    .iter()
                    .skip(at + 1)
                    .flatten()
                    .find(|n| !fold::is_plumbing(n))
                    .map_or_else(String::new, |n| fold::path(n));
                (
                    fold::module(owner, 3),
                    format!("{} <- {caller}", fold::path(owner)),
                )
            }
            None => ("(unresolved)".to_string(), "(unresolved)".to_string()),
        };
        let add = |entry: &mut (u64, u64)| {
            entry.0 += site.bytes;
            entry.1 += site.blocks;
        };
        add(classes.entry(class(&module)).or_default());
        add(modules.entry(module).or_default());
        add(functions.entry(function).or_default());
    }
    println!(
        "Rust heap live at its own peak: {} KiB in {} sites ({} untracked allocations)\n",
        kib(report.peak_bytes),
        report.sites.len(),
        report.dropped
    );
    let print = |title: &str, rows: Vec<(String, (u64, u64))>, limit: usize| {
        println!("| {title} | KiB | blocks | share |\n| --- | ---: | ---: | ---: |");
        let mut rows = rows;
        rows.sort_by_key(|r| std::cmp::Reverse(r.1.0));
        for (label, (bytes, blocks)) in rows.into_iter().take(limit) {
            #[allow(clippy::cast_precision_loss)] // Display only.
            let share = bytes as f64 * 100.0 / sites_total.max(1) as f64;
            println!("| {label} | {} | {blocks} | {share:.1}% |", kib(bytes));
        }
        println!();
    };
    print(
        "owner class",
        classes
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        usize::MAX,
    );
    print("module", modules.into_iter().collect(), 30);
    print(
        "owning function <- caller",
        functions.into_iter().collect(),
        40,
    );
    // The largest single sites, with their stacks (plumbing frames dropped), for owners whose
    // folded name hides which allocation it is.
    // `BMUX_PEAK_SITES_MATCH=text` lists every site with a frame containing `text` instead.
    let matching = std::env::var("BMUX_PEAK_SITES_MATCH").ok();
    println!("largest sites (KiB, blocks: stack, innermost first):");
    let chosen: Vec<&allocation_sites::SiteBytes> = match &matching {
        Some(text) => report
            .sites
            .iter()
            .filter(|site| {
                site.frames
                    .iter()
                    .filter_map(|&ip| resolver.resolve(ip))
                    .any(|n| n.contains(text.as_str()))
            })
            .collect(),
        None => report.sites.iter().take(15).collect(),
    };
    for site in chosen {
        let frames: Vec<String> = site
            .frames
            .iter()
            .take_while(|&&ip| ip != 0)
            .filter_map(|&ip| resolver.resolve(ip))
            .filter(|n| !fold::is_plumbing(n))
            .take(6)
            .map(fold::path)
            .collect();
        println!(
            "- {} KiB, {}: {}",
            kib(site.bytes),
            site.blocks,
            frames.join(" <- ")
        );
    }
    println!();
}
