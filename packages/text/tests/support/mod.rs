//! Shared helpers for the conformance tests.
#![allow(dead_code)]

use std::path::Path;

use bmux_text::props::BidiClass;

/// Read and decompress a vendored, gzip-compressed test file from `tests/data`.
pub fn gunzip(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let data =
        switchy_deflate::decompress(switchy_deflate::Format::Gzip, &bytes, 64 << 20).unwrap();
    String::from_utf8(data).unwrap()
}

/// A `Bidi_Class` from its short alias.
pub fn bidi_class_by_name(name: &str) -> BidiClass {
    BidiClass::from_short_name(name).unwrap_or_else(|| panic!("unknown bidi class {name}"))
}

/// One case of a UAX #14 / UAX #29 break test: the text and the expected boundary offsets
/// (byte offsets, including 0 and the text length).
pub struct BreakCase {
    pub text: String,
    pub boundaries: Vec<usize>,
    pub line: String,
}

/// Parse a `÷ 0041 × 0308 ÷` style break test file.
pub fn break_cases(source: &str) -> Vec<BreakCase> {
    let mut cases = Vec::new();
    for line in source.lines() {
        let content = line.split('#').next().unwrap().trim();
        if content.is_empty() {
            continue;
        }
        let mut text = String::new();
        let mut boundaries = Vec::new();
        for token in content.split_whitespace() {
            match token {
                "÷" => boundaries.push(text.len()),
                "×" => {}
                hex => text.push(char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap()),
            }
        }
        cases.push(BreakCase {
            text,
            boundaries,
            line: line.to_owned(),
        });
    }
    cases
}
