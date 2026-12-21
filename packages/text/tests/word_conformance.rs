//! UAX #29 word boundary conformance: the vendored `WordBreakTest.txt` (Unicode 18).

mod support;

use bmux_text::word::word_boundaries;

#[test]
fn word_break_test_txt() {
    let source = support::gunzip("WordBreakTest.txt.gz");
    let cases = support::break_cases(&source);
    assert!(cases.len() > 1500, "only {} cases", cases.len());
    let failures: Vec<String> = cases
        .iter()
        .filter(|case| word_boundaries(&case.text) != case.boundaries)
        .map(|case| {
            format!(
                "{:?} got {:?}: {}",
                case.boundaries,
                word_boundaries(&case.text),
                case.line
            )
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} WordBreakTest cases failed:\n{}",
        failures.len(),
        cases.len(),
        failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
