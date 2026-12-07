//! `toml-reference generate <repo>`: writes `packages/toml/tests/fixtures/expected/*` from the
//! TOML crates BMUX used before.
//! `toml-reference diff [--mutations N] <files or dirs>...`: compares those crates with
//! bmux_toml on any inputs (and N deterministic mutations of each).
//! `toml-reference bench [--trials N] <files>...`: times both on the same documents,
//! alternating trials.

#[macro_use]
#[path = "../../../packages/toml/tests/shared/typed.rs"]
mod typed;
#[path = "../../../packages/toml/tests/shared/edits.rs"]
mod edits;
#[path = "../../../packages/toml/tests/shared/engine_bmux.rs"]
mod engine_bmux;
#[path = "../../../packages/toml/tests/shared/errors.rs"]
mod errors;
#[path = "../../../packages/toml/tests/shared/records.rs"]
mod records;
mod reference;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use records::{fingerprint, mutate, Records, MUTATIONS};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("generate") => generate(Path::new(args.get(1).expect("repo root"))),
        Some("diff") => diff(&args[1..]),
        Some("bench") => bench(&args[1..]),
        _ => eprintln!("usage: toml-reference generate <repo> | diff [--mutations N] <paths>... | bench [--trials N] <files>..."),
    }
}

fn toml_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            toml_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "toml") {
            out.push(path);
        }
    }
}

fn case_name(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

type TextEngine = fn(&str, &mut Records);

fn input_records(bytes: &[u8], engine: TextEngine, records: &mut Records) {
    match std::str::from_utf8(bytes) {
        Ok(text) => engine(text, records),
        Err(_) => records.section("utf8", "invalid"),
    }
}

fn mutation_fingerprint(text: &str, engine: TextEngine) -> String {
    let mut records = Records::default();
    engine(text, &mut records);
    fingerprint(&records.text)
}

fn generate(root: &Path) {
    let fixtures = root.join("packages/toml/tests/fixtures");
    let expected = fixtures.join("expected");
    std::fs::create_dir_all(&expected).unwrap();
    let engine: TextEngine = reference::text_records;

    let suite = fixtures.join("toml-test");
    let mut files = Vec::new();
    toml_files(&suite, &mut files);
    let mut records = Records::default();
    for path in &files {
        records.case(&case_name(&suite, path));
        input_records(&std::fs::read(path).unwrap(), engine, &mut records);
    }
    std::fs::write(expected.join("toml-test.txt"), &records.text).unwrap();

    let corpus = fixtures.join("corpus");
    let mut files = Vec::new();
    toml_files(&corpus, &mut files);
    let mut records = Records::default();
    let mut mutations = Records::default();
    for path in &files {
        let name = case_name(&corpus, path);
        let text = std::fs::read_to_string(path).unwrap();
        records.case(&name);
        let mut full = Records::default();
        engine(&text, &mut full);
        for (section, body) in records::parse_records(&format!("=== {name}\n{}", full.text))
            .remove(0)
            .1
        {
            records.section(&section, &fingerprint(&body));
        }
        for index in 0..MUTATIONS {
            mutations.case(&format!("{name}#{index}"));
            mutations.section(
                "fingerprint",
                &mutation_fingerprint(&mutate(&text, index), engine),
            );
        }
    }
    std::fs::write(expected.join("corpus.txt"), &records.text).unwrap();
    std::fs::write(expected.join("mutations.txt"), &mutations.text).unwrap();

    let mut records = Records::default();
    for path in &files {
        let name = case_name(&corpus, path);
        let text = std::fs::read_to_string(path).unwrap();
        for (edit_name, edit) in edits::EDITS {
            records.case(&format!("{name}/{edit_name}"));
            records.section(
                "fingerprint",
                &fingerprint(&reference::edit_output(&text, edit)),
            );
        }
    }
    std::fs::write(expected.join("corpus-edits.txt"), &records.text).unwrap();

    let mut records = Records::default();
    for (name, text) in errors::ERROR_CASES {
        records.case(name);
        engine(text, &mut records);
    }
    std::fs::write(expected.join("errors.txt"), &records.text).unwrap();

    let mut records = Records::default();
    reference::typed_records(&mut records);
    std::fs::write(expected.join("typed.txt"), &records.text).unwrap();

    let mut records = Records::default();
    for (document_name, document) in edits::EDIT_DOCUMENTS {
        for (edit_name, edit) in edits::EDITS {
            records.case(&format!("{document_name}/{edit_name}"));
            records.section("output", &reference::edit_output(document, edit));
        }
    }
    std::fs::write(expected.join("edits.txt"), &records.text).unwrap();
    println!("wrote {}", expected.display());
}

fn first_difference(left: &str, right: &str) -> String {
    let at = left
        .bytes()
        .zip(right.bytes())
        .position(|(a, b)| a != b)
        .unwrap_or(left.len().min(right.len()));
    let start = at.saturating_sub(200);
    let context = |text: &str| {
        let mut end = (at + 200).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mut begin = start.min(end);
        while !text.is_char_boundary(begin) {
            begin -= 1;
        }
        text[begin..end].to_owned()
    };
    format!(
        "--- reference\n{}\n--- bmux_toml\n{}",
        context(left),
        context(right)
    )
}

fn diff(args: &[String]) {
    let mut mutation_count = 0;
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--mutations" {
            mutation_count = iter.next().expect("count").parse().expect("number");
        } else {
            let path = PathBuf::from(arg);
            if path.is_dir() {
                toml_files(&path, &mut paths);
            } else {
                paths.push(path);
            }
        }
    }
    let mut checked = 0u64;
    let mut mismatched = 0u64;
    let mut checked_edits = 0u64;
    let mut mismatched_edits = 0u64;
    let mut compare_edits = |label: &str, document: &str| {
        for (edit_name, edit) in edits::EDITS {
            checked_edits += 1;
            let expected = reference::edit_output(document, edit);
            let actual = engine_bmux::edit_output(document, edit);
            if expected != actual {
                mismatched_edits += 1;
                if mismatched_edits <= 10 {
                    println!(
                        "EDIT MISMATCH {label}/{edit_name}\ninput: {document:?}\n{}\n",
                        first_difference(&expected, &actual)
                    );
                }
            }
        }
    };
    let mut compare = |label: &str, text: &str| {
        let mut expected = Records::default();
        reference::text_records(text, &mut expected);
        let mut actual = Records::default();
        engine_bmux::text_records(text, &mut actual);
        checked += 1;
        if expected.text != actual.text {
            mismatched += 1;
            if mismatched <= 10 {
                println!(
                    "MISMATCH {label}\ninput: {text:?}\n{}\n",
                    first_difference(&expected.text, &actual.text)
                );
            }
        }
    };
    for path in &paths {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let label = path.display().to_string();
        compare(&label, &text);
        compare_edits(&label, &text);
        for index in 0..mutation_count {
            let mutated = mutate(&text, index);
            compare(&format!("{label}#{index}"), &mutated);
            compare_edits(&format!("{label}#{index}"), &mutated);
        }
    }
    for (name, text) in errors::ERROR_CASES {
        compare(name, text);
    }
    for (document_name, document) in edits::EDIT_DOCUMENTS {
        compare_edits(document_name, document);
        for index in 0..mutation_count {
            compare_edits(
                &format!("{document_name}#{index}"),
                &mutate(document, index),
            );
        }
    }
    let mut expected = Records::default();
    reference::typed_records(&mut expected);
    let mut actual = Records::default();
    engine_bmux::typed_records(&mut actual);
    let expected_cases = records::parse_records(&expected.text);
    let actual_cases = records::parse_records(&actual.text);
    let mut mismatched_typed = 0;
    for (expected, actual) in expected_cases.iter().zip(&actual_cases) {
        if expected != actual {
            mismatched_typed += 1;
            println!(
                "TYPED MISMATCH {}\n{:#?}\n{:#?}\n",
                expected.0, expected.1, actual.1
            );
        }
    }
    println!(
        "inputs: {checked} checked, {mismatched} mismatched; edits: {checked_edits} checked, {mismatched_edits} mismatched; typed: {} checked, {mismatched_typed} mismatched",
        expected_cases.len()
    );
}

fn summary(samples: &mut [Duration]) -> (Duration, Duration) {
    samples.sort();
    (samples[0], samples[samples.len() / 2])
}

fn bench(args: &[String]) {
    let mut trials = 41;
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--trials" {
            trials = iter.next().expect("count").parse().expect("number");
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    let texts: Vec<String> = paths
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    let bytes: usize = texts.iter().map(String::len).sum();
    let repeat = (200_000 / bytes.max(1)).max(1);
    println!(
        "{} files, {bytes} bytes, {repeat} passes per trial, {trials} alternating trials",
        texts.len()
    );

    type Run<'a> = (&'a str, Box<dyn Fn(&str) + 'a>);
    let runs: Vec<(Run<'_>, Run<'_>)> = vec![
        (
            (
                "toml::from_str::<Table>",
                Box::new(|text: &str| {
                    std::hint::black_box(toml::from_str::<toml::Table>(text).unwrap());
                }),
            ),
            (
                "bmux_toml::from_str::<Table>",
                Box::new(|text: &str| {
                    std::hint::black_box(bmux_toml::from_str::<bmux_toml::Table>(text).unwrap());
                }),
            ),
        ),
        (
            (
                "toml::from_str::<typed Config>",
                Box::new(|text: &str| {
                    std::hint::black_box(toml::from_str::<typed::Config>(text).ok());
                }),
            ),
            (
                "bmux_toml::from_str::<typed Config>",
                Box::new(|text: &str| {
                    std::hint::black_box(bmux_toml::from_str::<typed::Config>(text).ok());
                }),
            ),
        ),
        (
            (
                "toml_edit::DocumentMut parse+write",
                Box::new(|text: &str| {
                    std::hint::black_box(
                        text.parse::<toml_edit::DocumentMut>().unwrap().to_string(),
                    );
                }),
            ),
            (
                "bmux_toml::edit::Document parse+write",
                Box::new(|text: &str| {
                    std::hint::black_box(
                        text.parse::<bmux_toml::edit::Document>()
                            .unwrap()
                            .to_string(),
                    );
                }),
            ),
        ),
        (
            (
                "toml::to_string(Table)",
                Box::new(|text: &str| {
                    let table = toml::from_str::<toml::Table>(text).unwrap();
                    std::hint::black_box(toml::to_string(&table).unwrap());
                }),
            ),
            (
                "bmux_toml::to_string(Table)",
                Box::new(|text: &str| {
                    let table = bmux_toml::from_str::<bmux_toml::Table>(text).unwrap();
                    std::hint::black_box(bmux_toml::to_string(&table).unwrap());
                }),
            ),
        ),
    ];
    for ((old_name, old), (new_name, new)) in &runs {
        let mut old_samples = Vec::new();
        let mut new_samples = Vec::new();
        for trial in 0..trials {
            let time = |run: &dyn Fn(&str)| {
                let start = Instant::now();
                for _ in 0..repeat {
                    for text in &texts {
                        run(text);
                    }
                }
                start.elapsed()
            };
            if trial % 2 == 0 {
                old_samples.push(time(old.as_ref()));
                new_samples.push(time(new.as_ref()));
            } else {
                new_samples.push(time(new.as_ref()));
                old_samples.push(time(old.as_ref()));
            }
        }
        let (old_best, old_median) = summary(&mut old_samples);
        let (new_best, new_median) = summary(&mut new_samples);
        println!("{old_name:40} best {old_best:>10.3?} median {old_median:>10.3?}");
        println!("{new_name:40} best {new_best:>10.3?} median {new_median:>10.3?}");
    }
}
