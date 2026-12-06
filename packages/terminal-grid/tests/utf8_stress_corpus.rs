//! Markus Kuhn's `UTF-8-test.txt` decoder stress corpus.
//!
//! Exercises overlong encodings, lone continuation bytes, truncated sequences,
//! UTF-16 surrogates, non-characters, and boundary codepoints through
//! `TerminalGridStream` both whole-chunk and byte-by-byte fragmented.

use bmux_terminal_grid::{
    GridLimits, TerminalGridStream, content_text, full_screen_repaint_bytes, visible_text,
};
use std::fs;
use std::path::PathBuf;

fn corpus_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("corpus")
        .join("utf8-stress")
        .join("UTF-8-test.txt")
}

#[test]
fn markus_kuhn_utf8_stress_corpus_parses_cleanly_and_fragmentation_matches() {
    let raw = fs::read(corpus_path()).expect("read vendored UTF-8-test.txt");
    assert!(raw.len() > 20_000, "unexpectedly small UTF-8-test.txt");

    let limits = GridLimits {
        scrollback_rows: 1_000,
    };
    let mut whole = TerminalGridStream::new(80, 24, limits).expect("valid size");
    whole.process(&raw);

    let mut byte_by_byte = TerminalGridStream::new(80, 24, limits).expect("valid size");
    for byte in &raw {
        byte_by_byte.process(std::slice::from_ref(byte));
    }

    let mut chunk3 = TerminalGridStream::new(80, 24, limits).expect("valid size");
    for chunk in raw.chunks(3) {
        chunk3.process(chunk);
    }

    let whole_content = content_text(whole.grid_mut());
    let byte_content = content_text(byte_by_byte.grid_mut());
    let chunk3_content = content_text(chunk3.grid_mut());

    assert!(
        whole_content.contains('\u{FFFD}'),
        "malformed UTF-8 sequences must produce U+FFFD replacement characters"
    );
    assert!(
        whole_content.contains("UTF-8 decoder capability and stress test"),
        "valid ASCII/UTF-8 content must survive intact"
    );
    assert_eq!(
        whole_content, byte_content,
        "1-byte fragmentation diverged from whole-chunk parse on UTF-8-test.txt"
    );
    assert_eq!(
        whole_content, chunk3_content,
        "3-byte fragmentation diverged from whole-chunk parse on UTF-8-test.txt"
    );
    assert_eq!(
        visible_text(whole.grid_mut(), 0, 24),
        visible_text(byte_by_byte.grid_mut(), 0, 24)
    );

    // Exercise resize/reflow + repaint + snapshot hydration on the stressed grid.
    whole.resize(40, 20).expect("narrow resize");
    whole.resize(100, 30).expect("wide resize");
    let _ = full_screen_repaint_bytes(whole.grid_mut());
    let snap = whole.snapshot(0, 30);
    let _ = TerminalGridStream::from_snapshot(&snap, limits).expect("hydrate stressed snapshot");
}
