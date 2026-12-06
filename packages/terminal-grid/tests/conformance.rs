//! Terminal conformance corpora, run through one data-driven runner.
//!
//! Each directory under `tests/corpus/` is a corpus: its files, a `SOURCE.toml` naming the
//! adapter that reads them and where they came from, its licence, and an `expectations.toml`
//! listing the assertions bmux is known to fail, with why. An adapter turns its corpus format
//! into [`model::Case`]s; [`runner`] executes them and checks the invariants every corpus
//! shares. Adding a corpus is: drop in the files and `SOURCE.toml`, write an adapter, and
//! register it in [`adapters!`] below.
//!
//! Checks are the adapters' assertions plus the runner's invariants. `BMUX_BLESS=1` records
//! the current results: it rewrites `expectations.toml` files (keeping their reasons; a new
//! expected failure fails the run until it has one) and golden files.

// The modules live under `conformance/`, beside this test's crate root.
#[path = "conformance/adapters/mod.rs"]
mod adapters;
#[path = "conformance/corpus.rs"]
mod corpus;
#[path = "conformance/escapes.rs"]
mod escapes;
#[path = "conformance/expectations.rs"]
mod expectations;
#[path = "conformance/golden.rs"]
mod golden;
#[path = "conformance/model.rs"]
mod model;
#[path = "conformance/runner.rs"]
mod runner;

use corpus::{Adapter, Corpus, Loader};
use expectations::Expectations;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Registers each adapter (a module under `adapters/` with an `ADAPTER`) by its module name,
/// which `SOURCE.toml` files use, and makes a test running every corpus it reads.
macro_rules! adapters {
    ($($name:ident),+ $(,)?) => {
        const ADAPTERS: &[(&str, &Adapter)] = &[$((stringify!($name), &adapters::$name::ADAPTER)),+];
        $(
            #[test]
            fn $name() {
                run_adapter(stringify!($name));
            }
        )+
    };
}

adapters!(libvterm, alacritty, utf8_kuhn, parser_trace);

fn adapter(name: &str) -> Option<&'static Adapter> {
    ADAPTERS
        .iter()
        .find(|(registered, _)| *registered == name)
        .map(|(_, adapter)| *adapter)
}

fn run_adapter(name: &str) {
    let corpora: Vec<Corpus> = Corpus::all()
        .unwrap_or_else(|err| panic!("{err}"))
        .into_iter()
        .filter(|corpus| corpus.source.adapter == name)
        .collect();
    assert!(!corpora.is_empty(), "no corpus uses the {name} adapter");
    let adapter = adapter(name).expect("registered");
    let problems: Vec<String> = corpora
        .iter()
        .filter_map(|corpus| run_corpus(corpus, adapter).err())
        .collect();
    assert!(problems.is_empty(), "{}", problems.join("\n\n"));
}

/// Runs every case, spread over the available cores (cases are independent), keeping the
/// results in case order so reports and blessed files do not depend on scheduling.
fn run_cases(cases: &[model::Case]) -> Vec<Result<runner::CaseRun, String>> {
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let per_worker = cases.len().div_ceil(workers).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = cases
            .chunks(per_worker)
            .map(|chunk| scope.spawn(move || chunk.iter().map(runner::run).collect::<Vec<_>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("a conformance case panicked"))
            .collect()
    })
}

/// What running a corpus found wrong.
#[derive(Default)]
struct Problems {
    /// Wrong whatever expectations say: blessing cannot fix these.
    fatal: Vec<String>,
    /// Results that differ from `expectations.toml` or a golden, which blessing records.
    stale: Vec<String>,
}

/// Runs one corpus, printing a summary; `Err` lists everything wrong.
fn run_corpus(corpus: &Corpus, adapter: &Adapter) -> Result<(), String> {
    let bless = bmux_test_support::bless::blessing();
    let mut loader = Loader::new(adapter.unsupported);
    let cases =
        (adapter.load)(corpus, &mut loader).map_err(|err| format!("{}: {err}", corpus.name))?;
    let mut problems = Problems::default();

    let mut known = corpus.metadata_files();
    known.extend(loader.read.iter().cloned());
    for leftover in corpus::files_under(&corpus.dir)?.difference(&known) {
        problems
            .fatal
            .push(format!("{} is not part of any case", leftover.display()));
    }
    let mut ids = BTreeSet::new();
    for case in &cases {
        if !ids.insert(case.id.as_str()) {
            problems
                .fatal
                .push(format!("case id {:?} is not unique", case.id));
        }
    }

    let expectations_path = corpus.dir.join(corpus::EXPECTATIONS_FILE);
    let mut listed = Expectations::load(&expectations_path)?;
    let mut blessed = Expectations {
        reasons: listed.reasons.clone(),
        failures: BTreeMap::new(),
    };
    let (mut passed, mut expected_failures, mut failed) = (0, 0, 0);
    for (case, run) in cases.iter().zip(run_cases(&cases)) {
        let run = run.map_err(|err| format!("{} {}: {err}", corpus.name, case.id))?;
        for (label, result) in run.results {
            let reason = listed.take(&case.id, &label);
            let id = format!("{} {label}", case.id);
            match (result, reason) {
                (Ok(()), None) => passed += 1,
                (Ok(()), Some(reason)) => {
                    passed += 1;
                    problems
                        .stale
                        .push(format!("{id}: passes, but is listed as failing ({reason})"));
                }
                (Err(failure), reason) => {
                    if reason.is_some() {
                        expected_failures += 1;
                    } else {
                        failed += 1;
                        problems
                            .stale
                            .push(format!("{id}: unexpected failure: {failure}"));
                    }
                    blessed
                        .failures
                        .entry(case.id.clone())
                        .or_default()
                        .insert(label, reason.unwrap_or_default());
                }
            }
        }
        for golden in run.goldens {
            let Some(difference) = golden.difference else {
                passed += 1;
                continue;
            };
            if bless {
                passed += 1;
                std::fs::write(&golden.file, golden.content)
                    .map_err(|err| format!("{}: {err}", golden.file.display()))?;
            } else {
                failed += 1;
                problems.stale.push(format!(
                    "{}: rendering differs: {difference}",
                    golden.file.display()
                ));
            }
        }
    }
    for (case, labels) in &listed.failures {
        for label in labels.keys() {
            problems
                .stale
                .push(format!("{case} {label}: listed, but no such check"));
        }
    }

    let mut summary = format!(
        "{}: {} cases, {} checks ({passed} pass, {expected_failures} expected failures, {failed} unexpected failures)",
        corpus.name,
        cases.len(),
        passed + expected_failures + failed,
    );
    for (directive, count) in &loader.skipped {
        let _ = write!(
            summary,
            "\n  unchecked {directive} x{count}: {}",
            loader.reason(directive)
        );
    }
    println!("{summary}");

    if bless {
        for (case, labels) in &blessed.failures {
            for (label, _) in labels.iter().filter(|(_, reason)| reason.is_empty()) {
                problems.fatal.push(format!(
                    "{case} {label}: now an expected failure; name its reason in {}",
                    expectations_path.display()
                ));
            }
        }
        blessed.store(&expectations_path)?;
    } else if !problems.stale.is_empty() {
        problems.stale.push(format!(
            "{}=1 records the current results (expected failures need a reason)",
            bmux_test_support::bless::BLESS_ENV
        ));
        problems.fatal.append(&mut problems.stale);
    }
    if problems.fatal.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{}:\n  {}",
            corpus.name,
            problems.fatal.join("\n  ")
        ))
    }
}

/// Every corpus directory has a `SOURCE.toml` naming a registered adapter and its licence,
/// and every adapter reads some corpus.
#[test]
fn corpora_declare_source_and_licence() {
    let corpora = Corpus::all().unwrap_or_else(|err| panic!("{err}"));
    let mut problems = Vec::new();
    for corpus in &corpora {
        let source = &corpus.source;
        let mut fields = vec![("licence", &source.licence), ("notes", &source.notes)];
        if let Some(upstream) = &source.upstream {
            fields.extend([
                ("upstream.url", &upstream.url),
                ("upstream.revision", &upstream.revision),
                ("upstream.path", &upstream.path),
            ]);
            if !upstream.url.starts_with("https://") {
                problems.push(format!("{}: upstream.url is not an https URL", corpus.name));
            }
        }
        for (field, value) in fields {
            if value.trim().is_empty() {
                problems.push(format!("{}: {field} is empty", corpus.name));
            }
        }
        if adapter(&source.adapter).is_none() {
            problems.push(format!(
                "{}: no adapter named {:?}",
                corpus.name, source.adapter
            ));
        }
        match (&source.upstream, &source.licence_file) {
            (Some(_), Some(file)) if corpus.dir.join(file).is_file() => {}
            (Some(_), Some(file)) => {
                problems.push(format!("{}: licence file {file} is missing", corpus.name))
            }
            (Some(_), None) => problems.push(format!(
                "{}: a vendored corpus needs its licence-file",
                corpus.name
            )),
            (None, _) if source.licence != env!("CARGO_PKG_LICENSE") => problems.push(format!(
                "{}: a corpus written here is under the crate's licence, {}",
                corpus.name,
                env!("CARGO_PKG_LICENSE")
            )),
            (None, Some(_)) => problems.push(format!(
                "{}: only vendored corpora carry a licence file",
                corpus.name
            )),
            (None, None) => {}
        }
    }
    for (name, _) in ADAPTERS {
        if !corpora.iter().any(|corpus| corpus.source.adapter == *name) {
            problems.push(format!("adapter {name} reads no corpus"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
