//! bmux_toml against committed fixtures.
//!
//! - `fixtures/toml-test`: the toml-test suite's TOML 1.1 cases (valid documents with their
//!   published decoded values, invalid documents).
//! - `fixtures/expected`: what the TOML crates BMUX used before (toml 1.2.2, toml_edit
//!   0.25.20) produced for every input here, recorded once by `tools/toml-reference`: parse
//!   results and error messages, documents written back unedited and after BMUX's edits,
//!   serialized TOML, and typed serde results and errors.

mod shared {
    #[macro_use]
    #[path = "typed.rs"]
    pub mod typed;
    #[path = "edits.rs"]
    pub mod edits;
    #[path = "engine_bmux.rs"]
    pub mod engine_bmux;
    #[path = "errors.rs"]
    pub mod errors;
    #[path = "records.rs"]
    pub mod records;
}

use std::path::{Path, PathBuf};

use bmux_toml::{Datetime, Value};
use shared::engine_bmux::{edit_output, text_records, typed_records};
use shared::records::{MUTATIONS, Records, fingerprint, mutate, parse_records};

type Cases = Vec<(String, Vec<(String, String)>)>;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn expected(name: &str) -> Cases {
    let path = fixtures().join("expected").join(name);
    parse_records(&std::fs::read_to_string(&path).unwrap())
}

/// Compares every case, reporting all mismatches at once.
fn assert_cases(expected: &Cases, actual: impl Fn(&str) -> Vec<(String, String)>) {
    let mut mismatches = Vec::new();
    for (name, sections) in expected {
        let produced = actual(name);
        if &produced != sections {
            mismatches.push(format!(
                "{name}\nexpected: {sections:#?}\nactual: {produced:#?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {} cases differ:\n{}",
        mismatches.len(),
        expected.len(),
        mismatches
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn sections(name: &str, records: &Records) -> Vec<(String, String)> {
    parse_records(&format!("=== {name}\n{}", records.text))
        .remove(0)
        .1
}

fn fingerprinted(sections: Vec<(String, String)>) -> Vec<(String, String)> {
    sections
        .into_iter()
        .map(|(name, body)| (name, fingerprint(&body)))
        .collect()
}

fn input_sections(name: &str, bytes: &[u8]) -> Vec<(String, String)> {
    let mut records = Records::default();
    match std::str::from_utf8(bytes) {
        Ok(text) => text_records(text, &mut records),
        Err(_) => records.section("utf8", "invalid"),
    }
    sections(name, &records)
}

#[test]
fn toml_test_suite_matches_previous_crates() {
    let suite = fixtures().join("toml-test");
    let cases = expected("toml-test.txt");
    assert_eq!(
        cases.len(),
        712,
        "every TOML 1.1 case of toml-test is recorded"
    );
    assert_cases(&cases, |name| {
        input_sections(name, &std::fs::read(suite.join(name)).unwrap())
    });
}

/// Every valid case decodes to the value toml-test publishes, and every invalid case fails.
#[test]
fn toml_test_suite_verdicts() {
    let suite = fixtures().join("toml-test");
    for (name, _) in expected("toml-test.txt") {
        let path = suite.join(&name);
        let bytes = std::fs::read(&path).unwrap();
        if name.starts_with("invalid/") {
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            assert!(
                bmux_toml::from_str::<Value>(text).is_err(),
                "{name} must be rejected"
            );
            assert!(
                text.parse::<bmux_toml::edit::Document>().is_err(),
                "{name} must be rejected by the editor"
            );
        } else {
            let text = std::str::from_utf8(&bytes).unwrap();
            let value: Value = bmux_toml::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path.with_extension("json")).unwrap())
                    .unwrap();
            assert_tagged(&name, &value, &json);
        }
    }
}

/// Compares a value with toml-test's tagged JSON (`{"type": ..., "value": ...}` scalars).
fn assert_tagged(name: &str, value: &Value, json: &serde_json::Value) {
    match (value, json) {
        (Value::Table(table), serde_json::Value::Object(object))
            if !(object.contains_key("type")
                && object.contains_key("value")
                && object.len() == 2) =>
        {
            assert_eq!(table.len(), object.len(), "{name}: table size");
            for (key, item) in table {
                assert_tagged(name, item, &object[key]);
            }
        }
        (Value::Array(items), serde_json::Value::Array(expected)) => {
            assert_eq!(items.len(), expected.len(), "{name}: array size");
            for (item, expected) in items.iter().zip(expected) {
                assert_tagged(name, item, expected);
            }
        }
        (scalar, serde_json::Value::Object(tagged)) => {
            let kind = tagged["type"].as_str().unwrap();
            let text = tagged["value"].as_str().unwrap();
            match (kind, scalar) {
                ("string", Value::String(actual)) => assert_eq!(actual, text, "{name}"),
                ("integer", Value::Integer(actual)) => {
                    assert_eq!(*actual, text.parse::<i64>().unwrap(), "{name}");
                }
                ("float", Value::Float(actual)) => {
                    let expected: f64 = match text {
                        "nan" | "+nan" | "-nan" => f64::NAN,
                        other => other.trim_start_matches('+').parse().unwrap(),
                    };
                    assert!(
                        (actual.is_nan() && expected.is_nan()) || *actual == expected,
                        "{name}: {actual} != {expected}"
                    );
                }
                ("bool", Value::Boolean(actual)) => {
                    assert_eq!(actual.to_string(), text, "{name}");
                }
                (
                    "datetime" | "datetime-local" | "date-local" | "time-local",
                    Value::Datetime(actual),
                ) => {
                    let expected: Datetime = text.parse().unwrap();
                    assert_eq!(
                        seconds_explicit(*actual),
                        seconds_explicit(expected),
                        "{name}"
                    );
                }
                _ => panic!("{name}: {kind} {text:?} decoded as {scalar:?}"),
            }
        }
        _ => panic!("{name}: {value:?} does not match {json}"),
    }
}

/// toml-test spells times without seconds (TOML 1.1) with `:00`.
fn seconds_explicit(mut datetime: Datetime) -> Datetime {
    if let Some(time) = datetime.time.as_mut() {
        time.second.get_or_insert(0);
    }
    datetime
}

fn corpus() -> Vec<(String, String)> {
    let dir = fixtures().join("corpus");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read_to_string(path).unwrap())
        })
        .collect()
}

#[test]
fn corpus_matches_previous_crates() {
    let documents = corpus();
    let text = |name: &str| &documents.iter().find(|(n, _)| n == name).unwrap().1;
    assert_cases(&expected("corpus.txt"), |name| {
        fingerprinted(input_sections(name, text(name).as_bytes()))
    });
}

#[test]
fn corpus_mutations_match_previous_crates() {
    let documents = corpus();
    let cases = expected("mutations.txt");
    assert_eq!(
        cases.len(),
        documents.len() * usize::try_from(MUTATIONS).unwrap()
    );
    assert_cases(&cases, |case| {
        let (name, index) = case.rsplit_once('#').unwrap();
        let text = &documents.iter().find(|(n, _)| n == name).unwrap().1;
        let mut records = Records::default();
        text_records(&mutate(text, index.parse().unwrap()), &mut records);
        vec![("fingerprint".to_owned(), fingerprint(&records.text))]
    });
}

#[test]
fn error_messages_match_previous_crates() {
    let cases = expected("errors.txt");
    assert_eq!(cases.len(), shared::errors::ERROR_CASES.len());
    assert_cases(&cases, |name| {
        let (_, text) = shared::errors::ERROR_CASES
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap();
        input_sections(name, text.as_bytes())
    });
}

#[test]
fn typed_serde_matches_previous_crates() {
    let mut records = Records::default();
    typed_records(&mut records);
    let actual = parse_records(&records.text);
    let expected = expected("typed.txt");
    assert_eq!(actual.len(), expected.len());
    let differing: Vec<_> = expected
        .iter()
        .zip(&actual)
        .filter(|(expected, actual)| expected != actual)
        .collect();
    assert!(differing.is_empty(), "{differing:#?}");
}

#[test]
fn edits_match_previous_crates() {
    use shared::edits::{EDIT_DOCUMENTS, EDITS};
    let cases = expected("edits.txt");
    assert_eq!(cases.len(), EDIT_DOCUMENTS.len() * EDITS.len());
    assert_cases(&cases, |case| {
        let (document_name, edit_name) = case.split_once('/').unwrap();
        let (_, document) = EDIT_DOCUMENTS
            .iter()
            .find(|(n, _)| *n == document_name)
            .unwrap();
        let (_, edit) = EDITS.iter().find(|(n, _)| *n == edit_name).unwrap();
        vec![("output".to_owned(), edit_output(document, edit))]
    });
}

#[test]
fn corpus_edits_match_previous_crates() {
    use shared::edits::EDITS;
    let documents = corpus();
    assert_cases(&expected("corpus-edits.txt"), |case| {
        let (name, edit_name) = case.rsplit_once('/').unwrap();
        let text = &documents.iter().find(|(n, _)| n == name).unwrap().1;
        let (_, edit) = EDITS.iter().find(|(n, _)| *n == edit_name).unwrap();
        vec![(
            "fingerprint".to_owned(),
            fingerprint(&edit_output(text, edit)),
        )]
    });
}

/// Unedited documents write back exactly as read, apart from carriage returns in whitespace
/// and comments.
#[test]
fn documents_round_trip() {
    for (name, text) in corpus() {
        let document: bmux_toml::edit::Document = text.parse().unwrap();
        assert_eq!(document.to_string(), text, "{name}");
    }
}
