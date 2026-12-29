//! The web platform tests in this directory, for the tests of the hosts that run them.
#![allow(clippy::disallowed_methods)] // The files of tests.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../web-scripts/tests/wpt")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Where the tests of streams are.
#[allow(dead_code)] // Each test file runs one part.
pub const STREAMS: &[&str] = &["compression", "encoding", "streams"];
/// Where those of `fetch` and its classes are.
#[allow(dead_code)]
pub const FETCH: &[&str] = &["FileAPI", "fetch", "xhr"];

/// Where the tests of documents are.
#[allow(dead_code)]
pub const DOCUMENTS: &[&str] = &["dom", "domparsing", "domxpath"];

/// The files with tests in these `directories`, as paths from here with `/`.
#[allow(dead_code)]
pub fn files(directories: &[&str]) -> Vec<String> {
    all(directories, &[".any.js"])
}

/// Those that are documents, or run in one.
#[allow(dead_code)]
pub fn documents(directories: &[&str]) -> Vec<String> {
    let mut files = all(directories, &[".html", ".xhtml", ".window.js"]);
    files.retain(|file| !file.contains("/support/"));
    files
}

fn all(directories: &[&str], endings: &[&str]) -> Vec<String> {
    let root = root();
    let mut files = Vec::new();
    let mut directories: Vec<_> = directories.iter().map(|name| root.join(name)).collect();
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if let name = path.to_string_lossy()
                && endings.iter().any(|ending| name.ends_with(ending))
            {
                let name = path.strip_prefix(&root).unwrap().to_string_lossy();
                files.push(name.replace('\\', "/"));
            }
        }
    }
    files.sort();
    files
}

/// Text as a literal of JavaScript.
fn literal(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            ' '..='~' => out.push(c),
            _ => write!(out, "\\u{{{:x}}}", u32::from(c)).unwrap(),
        }
    }
    out.push('"');
    out
}

/// A script that runs the tests of `file`: `report` is an expression, the function that gets a
/// line for each, `done` one that is called at the end.
#[allow(dead_code)]
pub fn script(file: &str, report: &str, done: &str) -> String {
    let path = root().join(file);
    let test = read(&path);
    let mut text = String::new();
    // The scripts and the test have one scope.
    for line in test.lines() {
        // (Those of `/common/` are in the harness.)
        if let Some(script) = line.strip_prefix("// META: script=")
            && !script.starts_with("/common/")
        {
            text += &read(&path.parent().unwrap().join(script));
            text.push('\n');
        }
    }
    text += &test;
    format!(
        "globalThis.self ??= globalThis;\n(0, eval)({});\nrunTests({}, () => (0, eval)({}), {report}).then({done});",
        literal(&read(&root().join("harness.js"))),
        literal(file),
        literal(&text),
    )
}

/// The queries that a document is to be run with, if it names some.
#[allow(dead_code)]
pub fn variants(file: &str) -> Vec<String> {
    let start = "<meta name=\"variant\" content=\"";
    read(&root().join(file))
        .lines()
        .filter_map(|line| line.trim().strip_prefix(start)?.split('"').next())
        .map(String::from)
        .collect()
}

/// A script in a document.
fn element(script: &str) -> String {
    format!(
        "<script>{}</script>",
        script.replace("</script", "<\\/script")
    )
}

/// The document `file` with its scripts in it: `report` and `done` as for [`script`].
#[allow(dead_code)]
pub fn document(file: &str, report: &str, done: &str) -> String {
    let path = root().join(file);
    let source = read(&path);
    let harness = element(&read(&root().join("harness.js")));
    let mut text = String::new();
    let mut rest = source.as_str();
    if file.ends_with(".js") {
        text = format!("<!DOCTYPE html><body>{harness}{}", element(rest));
        rest = "";
    }
    while let Some(at) = rest.find("<script") {
        let (before, tag) = rest.split_at(at);
        let end = tag.find('>').unwrap();
        text += before;
        let Some((_, src)) = tag[..end].split_once("src=") else {
            text += &tag[..=end];
            rest = &tag[end + 1..];
            continue;
        };
        let src = src
            .trim_start_matches(['"', '\''])
            .split(['"', '\'', ' '])
            .next()
            .unwrap();
        text += &match src {
            "/resources/testharness.js" => harness.clone(),
            "/resources/testharnessreport.js" => String::new(),
            _ => element(&read(&src.strip_prefix('/').map_or_else(
                || path.parent().unwrap().join(src),
                |src| root().join(src),
            ))),
        };
        rest = &tag[tag.find("</script>").unwrap() + "</script>".len()..];
    }
    text += rest;
    // (An error outside of the tests is one of the file.)
    text.replacen(
        &harness,
        &format!(
            "<script>var broken; addEventListener('error', (event) => {{ broken ??= event.message; }});\
             addEventListener('load', () => finishTests({}, {report}, broken).then({done}));</script>{harness}",
            literal(file)
        ),
        1,
    )
}

/// Compares the reports of all files with the `known` failures (their lines up to the message).
/// At least so many tests pass.
pub fn check(reports: &[(String, String)], known: &[&str], least: usize) {
    let mut wrong = Vec::new();
    let mut found = Vec::new();
    let mut passed = 0;
    for (file, report) in reports {
        if report.lines().next().is_none() {
            wrong.push(format!("{file}: no report"));
        }
        for line in report.lines() {
            if line.starts_with("PASS ") {
                passed += 1;
            } else if let Some(known) = known.iter().find(|known| line.starts_with(**known)) {
                found.push(*known);
            } else {
                wrong.push(line.to_string());
            }
        }
    }
    for known in known.iter().filter(|known| !found.contains(known)) {
        wrong.push(format!("passes now, or is gone: {known}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(passed >= least, "only {passed} tests");
}
