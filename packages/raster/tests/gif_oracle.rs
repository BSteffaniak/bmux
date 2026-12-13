//! The animation encoder's oracle.
//!
//! Each case in `gif_oracle/cases.rs` is encoded and must
//! - produce exactly the bytes recorded in `gif_oracle/oracle.tsv`, which
//!   `gif_oracle/verify.sh` wrote only after two independent decoders,
//!   ImageMagick (`-coalesce`) and giflib (`giftext`, composited by the
//!   script), reproduced every source screen and its duration from those bytes;
//! - decode, through `Compositor`, to exactly the source screens and durations;
//! - come out identical when encoded again.
//!
//! An intended change to the encoder's output re-runs `verify.sh` (it needs the
//! reference tools) to re-check and re-record the bytes.
#![cfg(feature = "gif")]

#[path = "gif_oracle/cases.rs"]
mod cases;
#[path = "gif_oracle/playback.rs"]
mod playback;

const TABLE: &str = include_str!("gif_oracle/oracle.tsv");

#[test]
fn every_case_matches_the_reference_decoders_verdict_and_round_trips() {
    let recorded: std::collections::BTreeMap<&str, &str> = TABLE
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let mut fields = line.split('\t');
            (fields.next().unwrap(), fields.next().unwrap())
        })
        .collect();
    let cases = cases::cases();
    assert_eq!(
        cases.len(),
        recorded.len(),
        "oracle.tsv is out of date: run tests/gif_oracle/verify.sh"
    );
    let mut failures = Vec::new();
    for case in &cases {
        let gif = playback::encode(case);
        if playback::decoded(&gif) != playback::expected(case) {
            failures.push(format!(
                "{}: decoded playback differs from the source",
                case.name
            ));
        }
        if playback::encode(case) != gif {
            failures.push(format!("{}: encoding is not deterministic", case.name));
        }
        let digest = switchy_digest::sha256_hex(&gif);
        if recorded.get(case.name) != Some(&digest.as_str()) {
            failures.push(format!(
                "{}: bytes {digest} were not verified by the reference decoders \
                 (run tests/gif_oracle/verify.sh)",
                case.name
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
