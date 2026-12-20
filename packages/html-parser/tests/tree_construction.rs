//! The html5lib tree-construction suite (`tests/data/html5lib-tests/tree-construction`, as
//! maintained in web-platform-tests).
//!
//! Each test runs with scripting off and on unless it names one, parsing the whole input at
//! once and again one character at a time; both trees must match the expected dump. Tests in
//! `scripted_*.dat` need a script engine to execute the scripts and are reported separately.

use std::path::PathBuf;

use bmux_html_parser::{Dom, Namespace, ParseOpts, ParseStatus, Parser, QualName, TreeBuilderOpts};

struct Case {
    file: String,
    data: String,
    fragment: Option<String>,
    scripting: Option<bool>,
    document: String,
}

fn parse_file(file: &str, text: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        if lines[i] != "#data" {
            i += 1;
            continue;
        }
        i += 1;
        let mut data = Vec::new();
        while i < lines.len() && lines[i] != "#errors" {
            data.push(lines[i]);
            i += 1;
        }
        let mut fragment = None;
        let mut scripting = None;
        let mut document = Vec::new();
        while i < lines.len() && lines[i] != "#document" {
            match lines[i] {
                "#document-fragment" => {
                    i += 1;
                    fragment = Some(lines[i].to_string());
                }
                "#script-on" => scripting = Some(true),
                "#script-off" => scripting = Some(false),
                _ => {}
            }
            i += 1;
        }
        i += 1;
        // The dump runs until a blank line followed by `#data` (or the end); text nodes may
        // contain newlines, so continuation lines without the "| " prefix belong to it.
        while i < lines.len() {
            let line = lines[i];
            if line.is_empty()
                && lines.get(i + 1).is_none_or(|next| {
                    next.starts_with("#data") || next.starts_with("#description")
                })
            {
                break;
            }
            document.push(line);
            i += 1;
        }
        cases.push(Case {
            file: file.to_string(),
            data: data.join("\n"),
            fragment,
            scripting,
            document: format!("{}\n", document.join("\n").trim_end_matches('\n')),
        });
    }
    cases
}

fn run(case: &Case, scripting: bool, chunked: bool) -> String {
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: scripting,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    };
    let mut parser = match &case.fragment {
        Some(context) => {
            let name = if let Some(local) = context.strip_prefix("svg ") {
                QualName::new(Namespace::Svg, local)
            } else if let Some(local) = context.strip_prefix("math ") {
                QualName::new(Namespace::MathMl, local)
            } else {
                QualName::html(context.as_str())
            };
            Parser::new_fragment(Dom::new(), &name, &[], None, opts)
        }
        None => Parser::new(Dom::new(), opts),
    };
    let mut status = if chunked {
        let mut status = ParseStatus::NeedInput;
        for ch in case.data.chars() {
            status = parser.feed_str(ch.encode_utf8(&mut [0; 4]));
            while let ParseStatus::Script(_) = status {
                status = parser.resume();
            }
        }
        status
    } else {
        parser.feed_str(&case.data)
    };
    loop {
        status = match status {
            ParseStatus::Script(_) => parser.resume(),
            ParseStatus::NeedInput => parser.finish(),
            ParseStatus::Done => break,
        };
    }
    let root = parser.fragment_root();
    let dom = parser.into_sink();
    root.map_or_else(|| dom.test_dump(dom.root()), |root| dom.test_dump(root))
}

#[test]
fn html5lib_tree_construction() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/html5lib-tests/tree-construction");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "dat"))
        .collect();
    files.sort();
    let (mut passed, mut failed, mut scripted) = (0, 0, 0);
    let mut failures = Vec::new();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(path).unwrap();
        for case in parse_file(&name, &text) {
            if case.file.starts_with("scripted_") {
                scripted += 1;
                continue;
            }
            let modes: &[bool] = match case.scripting {
                Some(true) => &[true],
                Some(false) => &[false],
                None => &[false, true],
            };
            for &scripting in modes {
                let mut ok = true;
                for chunked in [false, true] {
                    let actual = run(&case, scripting, chunked);
                    if actual != case.document {
                        ok = false;
                        if failures.len() < 400 {
                            failures.push(format!(
                                "{} (scripting {scripting}{}{})\n#data\n{}\n#expected\n{}#actual\n{}",
                                case.file,
                                if chunked { ", chunked" } else { "" },
                                case.fragment
                                    .as_ref()
                                    .map_or(String::new(), |f| format!(", fragment {f}")),
                                case.data,
                                case.document,
                                actual
                            ));
                        }
                        break;
                    }
                }
                if ok {
                    passed += 1;
                } else {
                    failed += 1;
                }
            }
        }
    }
    println!(
        "html5lib tree construction: {passed} passed, {failed} failed, {scripted} need a script engine"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
