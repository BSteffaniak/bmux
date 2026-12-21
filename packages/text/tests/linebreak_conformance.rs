//! UAX #14 conformance: the vendored `LineBreakTest.txt` (Unicode 18), untailored.

mod support;

use bmux_text::linebreak::{LineBreakOptions, line_breaks};

#[test]
fn line_break_test_txt() {
    let source = support::gunzip("LineBreakTest.txt.gz");
    let cases = support::break_cases(&source);
    assert!(cases.len() > 19_000, "only {} cases", cases.len());
    let mut failures = Vec::new();
    for case in &cases {
        let got: Vec<usize> = line_breaks(&case.text, &LineBreakOptions::UAX14)
            .iter()
            .map(|b| b.offset)
            .collect();
        let want: Vec<usize> = case.boundaries.iter().copied().filter(|&b| b > 0).collect();
        if got != want {
            failures.push(format!("got {got:?} want {want:?}: {}", case.line));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} LineBreakTest cases failed:\n{}",
        failures.len(),
        cases.len(),
        failures
            .iter()
            .take(25)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
