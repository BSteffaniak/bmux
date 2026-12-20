//! html5lib tree-construction round trips through `bmux_dom`.
//!
//! The parser crate vendors the suite (`../html-parser/tests/data/html5lib-tests`, as
//! maintained in web-platform-tests); these tests build each document with
//! [`bmux_dom::DomSink`] instead of the parser's own arena and compare the html5lib dump, so
//! every DOM algorithm the tree builder drives (insertion, text merging, reparenting, template
//! contents, form association, the `selectedcontent` steps) is checked against the expected
//! trees. Each case also checks that the native serializer agrees with the parser's serializer
//! (through `SerializeView`) and that serializing, reparsing and serializing again is stable
//! where the HTML Standard guarantees it.

use std::path::PathBuf;

use bmux_dom::{Dom, DomSink, NodeId, SerializeView};
use bmux_html_parser::serialize::{SerializeOpts, serialize_children};
use bmux_html_parser::{Namespace, ParseOpts, ParseStatus, Parser, QualName, TreeBuilderOpts};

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

/// Parse a case into a fresh arena; returns the arena and the node whose children are the
/// result (the document, or the fragment root).
fn build(case: &Case, scripting: bool) -> (Dom, NodeId) {
    let mut dom = Dom::new();
    let document = dom.create_document(true);
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: scripting,
            ..TreeBuilderOpts::default()
        },
        ..ParseOpts::default()
    };
    let sink = DomSink::new(&mut dom, document);
    let mut parser = match &case.fragment {
        Some(context) => {
            let name = if let Some(local) = context.strip_prefix("svg ") {
                QualName::new(Namespace::Svg, local)
            } else if let Some(local) = context.strip_prefix("math ") {
                QualName::new(Namespace::MathMl, local)
            } else {
                QualName::html(context.as_str())
            };
            Parser::new_fragment(sink, &name, &[], None, opts)
        }
        None => Parser::new(sink, opts),
    };
    let mut status = parser.feed_str(&case.data);
    loop {
        status = match status {
            ParseStatus::Script(_) => parser.resume(),
            ParseStatus::NeedInput => parser.finish(),
            ParseStatus::Done => break,
        };
    }
    let root = parser.fragment_root().unwrap_or(document);
    drop(parser);
    (dom, root)
}

fn cases() -> Vec<Case> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../html-parser/tests/data/html5lib-tests/tree-construction");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("the parser crate's vendored html5lib-tests")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "dat"))
        .collect();
    files.sort();
    let mut all = Vec::new();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name.starts_with("scripted_") {
            continue;
        }
        let text = std::fs::read_to_string(path).unwrap();
        all.extend(parse_file(&name, &text));
    }
    all
}

fn modes(case: &Case) -> &'static [bool] {
    match case.scripting {
        Some(true) => &[true],
        Some(false) => &[false],
        None => &[false, true],
    }
}

#[test]
fn html5lib_tree_construction_through_bmux_dom() {
    let (mut passed, mut failed) = (0, 0);
    let mut failures = Vec::new();
    for case in cases() {
        for &scripting in modes(&case) {
            let (dom, root) = build(&case, scripting);
            let actual = dom.html5lib_dump(root);
            if actual == case.document {
                passed += 1;
            } else {
                failed += 1;
                if failures.len() < 50 {
                    failures.push(format!(
                        "{} (scripting {scripting}{})\n#data\n{}\n#expected\n{}#actual\n{}",
                        case.file,
                        case.fragment
                            .as_ref()
                            .map_or(String::new(), |f| format!(", fragment {f}")),
                        case.data,
                        case.document,
                        actual
                    ));
                }
            }
        }
    }
    println!("html5lib tree construction through bmux_dom: {passed} passed, {failed} failed");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn native_serializer_matches_parser_serializer() {
    let mut mismatches = Vec::new();
    let mut checked = 0;
    for case in cases() {
        let scripting = modes(&case)[0];
        let (dom, root) = build(&case, scripting);
        let native = dom.serialize_children(
            root,
            bmux_dom::SerializeOptions {
                scripting_enabled: scripting,
                ..bmux_dom::SerializeOptions::default()
            },
        );
        let view = SerializeView::new(&dom, root);
        let parser = serialize_children(
            &view,
            root,
            SerializeOpts {
                scripting_enabled: scripting,
            },
        );
        checked += 1;
        if native != parser && mismatches.len() < 20 {
            mismatches.push(format!(
                "{}\n#data\n{}\n#native\n{native}\n#parser\n{parser}",
                case.file, case.data
            ));
        }
    }
    println!("serializer agreement: {checked} trees");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n\n"));
}

/// Serializing a parsed document and parsing the result again yields the same serialization
/// for documents without parse-error-dependent structure. Count how many are stable; the
/// HTML Standard notes that serialization does not always round-trip, so this guards
/// regressions rather than asserting 100%.
#[test]
fn serialize_reparse_is_mostly_stable() {
    let (mut stable, mut total) = (0, 0);
    for case in cases() {
        if case.fragment.is_some() {
            continue;
        }
        let (dom, root) = build(&case, false);
        let first = dom.inner_html(root);
        let reparsed = Dom::parse_html(first.as_bytes(), ParseOpts::default());
        let second = reparsed.inner_html(reparsed.document());
        total += 1;
        if first == second {
            stable += 1;
        }
    }
    println!("serialize/reparse stable: {stable} / {total}");
    assert!(
        stable * 10 >= total * 9,
        "only {stable} of {total} documents round-trip"
    );
}
