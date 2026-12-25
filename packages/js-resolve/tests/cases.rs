//! Holds the resolver to Node's answers in `cases.txt`, and to its bounds.

#![cfg(unix)]

mod support;

use std::path::Path;

use bmux_js_resolve::{Code, Error, Format, Kind, Resolved, Resolver, path_to_url};
use support::{RealFiles, Tree};

const fn format_name(format: Format) -> &'static str {
    match format {
        Format::JavaScript(Some(Kind::Module)) => "module",
        Format::JavaScript(Some(Kind::CommonJs)) => "commonjs",
        Format::TypeScript(Some(Kind::Module)) => "module-typescript",
        Format::TypeScript(Some(Kind::CommonJs)) => "commonjs-typescript",
        Format::Json => "json",
        Format::WebAssembly => "wasm",
        // Node says so when it loads the file.
        Format::JavaScript(None) | Format::TypeScript(None) | Format::Addon | Format::Unknown => {
            "unsaid"
        }
    }
}

fn answer(tree: &Tree, how: &str, from: &str, name: &str) -> Result<String, Error> {
    let resolver = Resolver::new(RealFiles);
    let from = tree.path(from);
    let root = path_to_url(tree.root()).unwrap().href().to_string() + "/";
    if how == "require" {
        return resolver.require(name, &from).map(|found| match found {
            Resolved::Builtin(name) => name,
            Resolved::File { path, .. } => {
                let path = path.strip_prefix(tree.root()).unwrap();
                path.to_str().unwrap().to_string()
            }
        });
    }
    match resolver.import(name, &path_to_url(&from).unwrap())? {
        Resolved::Builtin(name) => Ok(format!("node:{name}")),
        Resolved::File { url, path } => {
            let url = url.href().strip_prefix(&root).unwrap();
            Ok(format!("{url} {}", format_name(resolver.format(&path)?)))
        }
    }
}

#[test]
fn answers_as_node_does() {
    let mut tree = Tree::new();
    let mut group = "";
    let mut wrong = Vec::new();
    let mut asked = 0;
    let mut open = false;
    for line in include_str!("cases.txt").lines() {
        if let Some(name) = line.strip_prefix("== ") {
            tree = Tree::new();
            group = name;
            continue;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with("node ") {
            continue;
        }
        let mut words = line.splitn(3, ' ');
        let (what, path) = (words.next().unwrap(), words.next().unwrap());
        let rest = words.next().unwrap_or_default();
        match what {
            "file" => tree.file(path, rest),
            "closed" => open |= !tree.closed(path, rest),
            // Root reads it: nothing to see.
            _ if open && rest.starts_with("closed ") => {}
            "dir" => tree.directory(path),
            "link" => tree.link(path, rest),
            _ => {
                let (name, expected) = rest.split_once(" => ").unwrap();
                let expected = expected
                    .split_once(" but ")
                    .map_or(expected, |(_, ours)| ours);
                let expected = match what {
                    "require" => expected.strip_prefix("node:").unwrap_or(expected),
                    _ => expected,
                };
                let found = answer(&tree, what, path, name);
                let found = found.unwrap_or_else(|error| error.code.as_str().to_string());
                asked += 1;
                if found != expected {
                    wrong.push(format!("{group}: {line}\n    here: {found}"));
                }
            }
        }
    }
    assert!(asked > 300, "{asked}");
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

fn import(tree: &Tree, name: &str) -> Result<Resolved, Error> {
    let from = path_to_url(&tree.path("main.js")).unwrap();
    Resolver::new(RealFiles).import(name, &from)
}

#[test]
fn missing_broken_and_unreadable_packages_have_different_errors() {
    let tree = Tree::new();
    tree.file("node_modules/broken/package.json", "{\n  \"main\": a.js\n}");
    let closed = tree.closed("node_modules/closed/package.json", "{}");
    let directory = tree.root().display().to_string();
    for (name, code, message) in [
        (
            "missing",
            Code::ModuleNotFound,
            "Cannot find package 'missing' imported from ROOT/main.js",
        ),
        (
            "broken",
            Code::InvalidPackage,
            "Invalid package config ROOT/node_modules/broken/package.json: a value is missing at \
             line 2, column 11",
        ),
        (
            "closed",
            Code::UnreadablePackage,
            "Cannot read package config ROOT/node_modules/closed/package.json: Permission denied \
             (os error 13)",
        ),
    ] {
        if name == "closed" && !closed {
            continue;
        }
        let error = import(&tree, name).unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(error.message.replace(&directory, "ROOT"), message);
    }
}

#[test]
fn a_missing_file_is_named() {
    let tree = Tree::new();
    let error = import(&tree, "./lib/../gone.js?x").unwrap_err();
    let mut url = path_to_url(&tree.path("gone.js")).unwrap();
    url.set_search("?x");
    assert_eq!(error.url.as_deref(), Some(&url));
}

#[test]
fn huge_and_deep_packages_are_refused() {
    let tree = Tree::new();
    let long = format!("{{\"x\": \"{}\"}}", "x".repeat(5 << 20));
    tree.file("node_modules/long/package.json", &long);
    let deep = format!("{{\"exports\": {}", "[".repeat(1 << 20));
    tree.file("node_modules/deep/package.json", &deep);
    let deep = format!("{{\"exports\": {}", "{\"node\":".repeat(100_000));
    tree.file("node_modules/deep2/package.json", &deep);
    let error = import(&tree, "long").unwrap_err();
    assert_eq!(error.code, Code::UnreadablePackage);
    assert!(error.message.ends_with("larger than 4 MB"), "{error}");
    for name in ["deep", "deep2"] {
        let error = import(&tree, name).unwrap_err();
        assert_eq!(error.code, Code::InvalidPackage);
        assert!(error.message.contains("nest too deeply"), "{error}");
    }
}

#[test]
fn many_patterns_and_targets_take_no_longer_than_their_file() {
    let tree = Tree::new();
    let start = "a".repeat(30);
    let patterns: Vec<String> = (0..80_000)
        .map(|n| format!("\"./{start}*{n}\": \"./x.js\""))
        .collect();
    let package = format!("{{\"exports\": {{{}}}}}", patterns.join(","));
    tree.file("node_modules/patterns/package.json", &package);
    let targets = "\"x\",".repeat(500_000);
    let package = format!("{{\"exports\": {{\"./*\": [{targets} \"./x.js\"]}}}}");
    tree.file("node_modules/targets/package.json", &package);
    tree.file("node_modules/targets/x.js", "");
    let error = import(&tree, &format!("patterns/{}", "a".repeat(100_000))).unwrap_err();
    assert_eq!(error.code, Code::NotExported);
    assert!(import(&tree, &format!("targets/{}", "a".repeat(100_000))).is_ok());
}

#[test]
fn a_target_cannot_grow_without_bound() {
    let tree = Tree::new();
    let stars = "*".repeat(1 << 20);
    let package = format!(
        "{{\"exports\": {{\"./*\": \"./{stars}\"}}, \"imports\": {{\"#*\": \"p{stars}\"}}}}"
    );
    tree.file("node_modules/stars/package.json", &package);
    let name = "a".repeat(1 << 20);
    let error = import(&tree, &format!("stars/{name}")).unwrap_err();
    assert_eq!(error.code, Code::InvalidTarget);
    let inside = path_to_url(&tree.path("node_modules/stars/a.js")).unwrap();
    let error = Resolver::new(RealFiles)
        .import(&format!("#{name}"), &inside)
        .unwrap_err();
    assert_eq!(error.code, Code::InvalidTarget);
}

#[test]
fn characters_that_urls_drop_hide_no_way_out() {
    let tree = Tree::new();
    tree.file("node_modules/secret.js", "");
    tree.file("node_modules/p/node_modules/q/x.js", "");
    tree.file(
        "node_modules/p/package.json",
        r#"{"exports": {"./*": "./lib/*", "./up": "./.\t./secret.js", "./in": "./node_\nmodules/q/x.js"}}"#,
    );
    for name in [
        "p/.\t./.\n./secret.js",
        "p/a/%2e\t./..\r/..\n/secret.js",
        "p/.\t./node_mod\nules/q/x.js",
        "p/up",
        "p/in",
    ] {
        let error = import(&tree, name).unwrap_err();
        assert!(
            matches!(error.code, Code::InvalidTarget | Code::InvalidSpecifier),
            "{name:?}: {error}"
        );
    }
}

#[test]
fn scopes_do_not_lead_up() {
    let tree = Tree::new();
    tree.file("node_modules/@a/b.js", "");
    tree.file("secret/index.js", "");
    for name in ["@a/..", "@a/../../secret", "@a/."] {
        let error = import(&tree, name).unwrap_err();
        assert_eq!(error.code, Code::InvalidSpecifier, "{name}");
    }
}

#[test]
fn odd_specifiers_only_fail() {
    let tree = Tree::new();
    tree.file("main.js", "");
    tree.directory("node_modules");
    let resolver = Resolver::new(RealFiles);
    let from = tree.path("main.js");
    for name in [
        "",
        "@",
        "@/",
        "@@",
        "/",
        "//",
        "//host/x",
        "///",
        "\0",
        "./\0",
        "a\0b",
        "\u{e9}",
        "#",
        "##",
        "%",
        "\\",
        "node:",
        "file:",
        "file://host/x",
        "file:///%ff",
        "http:",
        ":",
        "?",
        "./?",
        "a/",
        "a//b",
        "@a//b",
        " ",
    ] {
        assert!(import(&tree, name).is_err(), "import {name:?}");
        assert!(resolver.require(name, &from).is_err(), "require {name:?}");
    }
    assert!(resolver.require("x", Path::new("/")).is_err());
}
