//! The html5lib encoding-detection suite (`tests/data/html5lib-tests/encoding`): the
//! encoding a document ends up with after sniffing and any `<meta>` found while parsing,
//! with windows-1252 as the default.

use std::path::PathBuf;

use bmux_html_parser::encoding::Encoding;
use bmux_html_parser::{Dom, ParseOpts, ParseStatus, Parser};

fn cases(bytes: &[u8]) -> Vec<(Vec<u8>, String)> {
    let mut out = Vec::new();
    let lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    let mut i = 0;
    while i < lines.len() {
        if lines[i] != b"#data" {
            i += 1;
            continue;
        }
        i += 1;
        let mut data: Vec<u8> = Vec::new();
        while i < lines.len() && lines[i] != b"#encoding" {
            if !data.is_empty() {
                data.push(b'\n');
            }
            data.extend_from_slice(lines[i]);
            i += 1;
        }
        i += 1;
        let expected = String::from_utf8_lossy(lines[i]).trim().to_string();
        out.push((data, expected));
        i += 1;
    }
    out
}

fn detect(data: &[u8]) -> Encoding {
    let mut parser = Parser::new(Dom::new(), ParseOpts::default());
    let mut status = parser.feed(data);
    loop {
        status = match status {
            ParseStatus::Script(_) => parser.resume(),
            ParseStatus::NeedInput => parser.finish(),
            ParseStatus::Done => break,
        };
    }
    parser
        .reparse_required()
        .unwrap_or_else(|| parser.encoding())
}

#[test]
fn html5lib_encoding() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/html5lib-tests/encoding");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "dat"))
        .collect();
    files.sort();
    let (mut passed, mut failures) = (0, Vec::new());
    for path in &files {
        for (data, expected) in cases(&std::fs::read(path).unwrap()) {
            let expected_encoding = Encoding::for_label(&expected).expect("known label");
            let actual = detect(&data);
            if actual == expected_encoding {
                passed += 1;
            } else {
                failures.push(format!(
                    "{}: expected {expected}, got {}\n{}",
                    path.file_name().unwrap().to_string_lossy(),
                    actual.name(),
                    String::from_utf8_lossy(&data[..data.len().min(300)])
                ));
            }
        }
    }
    println!(
        "html5lib encoding: {passed} passed, {} failed",
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
