//! Untrusted HTML through `bmux_html_parser`: encoding sniffing, decoding, tokenizing, tree
//! building (document and `<div>` fragment) and serialization must never panic, and
//! streaming the bytes in two pieces must build the same tree as parsing them at once.
#![no_main]

use bmux_html_parser::{Dom, ParseOpts, ParseStatus, Parser, fuzz_parse, parse_document};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = fuzz_parse(data);
    let whole = parse_document(Dom::new(), data, ParseOpts::default());
    let split = data.first().map_or(0, |&b| usize::from(b)).min(data.len());
    let mut parser = Parser::new(Dom::new(), ParseOpts::default());
    let _ = parser.feed(&data[..split]);
    let _ = parser.feed(&data[split..]);
    while let ParseStatus::Script(_) = parser.finish() {}
    let pieces = parser.into_sink();
    assert_eq!(whole.test_dump(whole.root()), pieces.test_dump(pieces.root()));
});
