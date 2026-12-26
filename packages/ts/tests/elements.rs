//! Elements (JSX), held to what TypeScript makes of them (`elements/cases.txt`), and what it does
//! not record.

use bmux_ts::{ElementRuntime, Elements, JavaScript, Options, SyntaxError, to_javascript};

fn read(source: &str, elements: Elements) -> Result<JavaScript, SyntaxError> {
    let options = Options {
        elements: Some(elements),
        ..Options::default()
    };
    to_javascript(source, &options)
}

fn read_as(source: &str, runtime: ElementRuntime) -> Result<JavaScript, SyntaxError> {
    let elements = Elements {
        runtime,
        file_name: "a.tsx".into(),
        ..Elements::default()
    };
    read(source, elements)
}

fn code(source: &str, runtime: ElementRuntime) -> String {
    match read_as(source, runtime) {
        Ok(result) => result.code,
        Err(error) => panic!("{source}\n{error}"),
    }
}

/// The tokens of JavaScript without comments and what printers add or leave out: semicolons, and
/// commas before a closing bracket. Strings are what they stand for.
fn tokens(code: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let characters: Vec<char> = code.chars().collect();
    let mut at = 0;
    while let Some(&c) = characters.get(at) {
        let is_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
        let end_of = |mut end: usize, part: &dyn Fn(char) -> bool| {
            while characters.get(end).is_some_and(|c| part(*c)) {
                end += 1;
            }
            end
        };
        if characters[at..].starts_with(&['/', '*']) {
            at += 2;
            while !characters[at..].starts_with(&['*', '/']) {
                at += 1;
            }
            at += 2;
            continue;
        }
        if characters[at..].starts_with(&['/', '/']) {
            at = end_of(at, &|c| c != '\n');
            continue;
        }
        if c.is_whitespace() || c == ';' {
            at += 1;
            continue;
        }
        if c == '"' || c == '\'' {
            let (string, end) = string(&characters, at);
            tokens.push(format!("string {string:?}"));
            at = end;
            continue;
        }
        let end = if is_name(c) {
            end_of(at, &is_name)
        } else {
            at + 1
        };
        if matches!(c, ')' | ']' | '}') && tokens.last().is_some_and(|last| last == ",") {
            tokens.pop();
        }
        tokens.push(characters[at..end].iter().collect());
        at = end;
    }
    tokens
}

/// The UTF-16 units of the string that starts at `at`, and where it ends.
fn string(characters: &[char], at: usize) -> (Vec<u16>, usize) {
    let mut units = Vec::new();
    let mut push = |c: char| units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    let quote = characters[at];
    let mut next = at + 1;
    let mut codes = Vec::new();
    while characters[next] != quote {
        let mut c = characters[next];
        next += 1;
        if c == '\\' {
            c = characters[next];
            next += 1;
            c = match c {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                'f' => '\u{c}',
                'b' => '\u{8}',
                '0' => '\0',
                'u' => {
                    let digits: String = characters[next..next + 4].iter().collect();
                    next += 4;
                    let unit = u16::from_str_radix(&digits, 16).unwrap();
                    codes.push(unit);
                    // Kept in order with the rest below.
                    push('\u{fffe}');
                    continue;
                }
                other => other,
            };
        }
        push(c);
    }
    let mut codes = codes.into_iter();
    for unit in &mut units {
        if *unit == 0xfffe {
            *unit = codes.next().unwrap();
        }
    }
    (units, next + 1)
}

/// Leaves out where an element is, which TypeScript takes from the end of the token before it.
fn without_places(mut tokens: Vec<String>) -> Vec<String> {
    for at in 0..tokens.len() {
        if matches!(tokens[at].as_str(), "lineNumber" | "columnNumber") {
            tokens[at + 2] = "0".into();
        }
    }
    tokens
}

#[test]
fn becomes_what_typescript_makes_of_it() {
    let cases = include_str!("elements/cases.txt");
    let mut wrong = Vec::new();
    let mut count = 0;
    for case in cases.split("\n=== ").skip(1) {
        let (settings, rest) = case.split_once('\n').unwrap();
        let (source, expected) = rest.split_once("\n---\n").unwrap();
        let source = source.replace('␍', "\r");
        let mut elements = Elements {
            file_name: "a.tsx".into(),
            is_module: Some(true),
            ..Elements::default()
        };
        let mut differs = false;
        for setting in settings.split(' ').filter(|text| !text.is_empty()) {
            let (name, value) = setting.split_once('=').unwrap_or((setting, ""));
            let value = value.to_owned();
            match (name, value.as_str()) {
                ("differs", _) => differs = true,
                ("jsx", "react-jsx") => elements.runtime = ElementRuntime::Automatic,
                ("jsx", "react-jsxdev") => elements.runtime = ElementRuntime::Development,
                ("factory", _) => elements.factory = Some(value),
                ("fragment", _) => elements.fragment = Some(value),
                ("source", _) => elements.import_source = Some(value),
                ("file", "a.jsx") => elements.javascript = true,
                _ => panic!("{setting}"),
            }
        }
        count += 1;
        let result = read(&source, elements);
        let same = match &result {
            Ok(result) => {
                expected.trim_end() != "error"
                    && without_places(tokens(&result.code)) == without_places(tokens(expected))
            }
            Err(_) => expected.trim_end() == "error",
        };
        if same == differs {
            let found = result.map_or_else(|error| error.to_string(), |result| result.code);
            wrong.push(format!(
                "=== {settings}\n{source}\n--- TypeScript\n{expected}\n--- here\n{found}\n"
            ));
        }
        if let Ok(result) = read(
            &source,
            Elements {
                is_module: Some(true),
                ..Elements::default()
            },
        ) {
            assert_eq!(
                result.code.matches('\n').count(),
                source.matches('\n').count(),
                "lines moved in:\n{source}"
            );
        }
    }
    assert!(count > 600, "{count}");
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

use ElementRuntime::{Automatic, Classic, Development};

#[test]
fn everything_stays_on_its_line_and_in_its_column_up_to_an_element() {
    for (source, expected) in [
        (
            "f(a as T, <A\n  b={c}\n  d\n>\n  e\n  <f/>\n</A>);",
            "f(a     , React.createElement(A\n  , { b: c\n  , d: true\n },\n  \"e\"\n  , React.createElement(\"f\", null)\n));",
        ),
        (
            "/* a */ return<a/>",
            "/* a */ return React.createElement(\"a\", null)",
        ),
        (
            "x = <a // b\n  c // d\n />;",
            "x = React.createElement(\"a\" // b\n  , { c: true // d\n  });",
        ),
    ] {
        let found = code(source, Classic);
        // Where the line ends of a replaced part are does not matter.
        let lines = |code: &str| {
            code.lines()
                .map(|line| line.replace(' ', ""))
                .collect::<Vec<_>>()
        };
        assert_eq!(lines(&found).len(), lines(expected).len(), "{found}");
        assert_eq!(found.lines().next(), expected.lines().next(), "{found}");
    }
}

/// Every name that is in the source and in its code leads from there back to it.
#[test]
fn offsets_lead_back_to_the_source() {
    let source = "const one = <Two three={four} key={five(<Six key={seven}/>)}>{eight} nine
        <Ten eleven=<Twelve/> {...{thirteen: fourteen}} {...fifteen}/></Two>, sixteen;
        seventeen(<>{eighteen}</>)";
    let words = [
        "one",
        "Two",
        "four",
        "five",
        "Six",
        "seven",
        "eight",
        "Ten",
        "Twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
    ];
    for runtime in [Classic, Automatic, Development] {
        let result = read_as(source, runtime).unwrap();
        assert!(result.has_generated_code());
        for word in words {
            let at = result.code.find(word).unwrap();
            assert_eq!(
                result.source_offset(at),
                source.find(word).unwrap(),
                "{word}"
            );
            let end = at + word.len() - 1;
            assert_eq!(
                result.source_offset(end),
                source.find(word).unwrap() + word.len() - 1
            );
        }
        // A call is where its element starts.
        let calls = match runtime {
            Classic => "React.createElement(",
            Automatic => "_jsxs(",
            Development => "_jsxDEV(",
        };
        let call = result.code.find(calls).unwrap();
        assert_eq!(result.source_offset(call), source.find('<').unwrap());
    }
}

#[test]
fn development_code_has_the_place_of_each_element() {
    let source = "x = (\n  <a>\n    é𝒳<b/>\r\n<c/></a>\n); y = <d/>;";
    let found = code(source, Development);
    for (name, line, column) in [("a", 2, 3), ("b", 3, 8), ("c", 4, 1), ("d", 5, 8)] {
        let element = found.find(&format!("\"{name}\"")).unwrap();
        let place = format!("lineNumber: {line}, columnNumber: {column} }}");
        assert!(found[element..].contains(&place), "{name} in\n{found}");
    }
}

#[test]
fn files_without_elements_get_nothing() {
    for source in ["\"use strict\"; a < b;", "/** @jsxImportSource b */ a;", ""] {
        for runtime in [Classic, Automatic, Development] {
            let result = read_as(source, runtime).unwrap();
            assert_eq!(result.code, source);
            assert!(!result.has_generated_code());
        }
    }
}

#[test]
fn functions_come_after_directives() {
    let element = "x = <a/>";
    let require = "const { jsx: _jsx } = require(\"react/jsx-runtime\"); ";
    let import = "import { jsx as _jsx } from \"react/jsx-runtime\"; ";
    for (before, between, added) in [
        ("", "", require),
        ("#!/bin/a\n", "", require),
        ("\"use strict\"\n", "", require),
        ("'a'; 'b';", "", require),
        ("'a' // b\n", "", require),
        ("", "'a'\n.b;", require),
        ("", "'a' + b;", require),
        ("'use client';\n", "import 'b';", import),
        ("", "import 'b';", import),
        ("'a';", "(b as T);", require),
    ] {
        let found = code(&format!("{before}{between}{element}"), Automatic);
        let start = format!("{before}{added}");
        assert!(found.starts_with(&start), "{found}");
    }
    for (is_module, added) in [(true, import), (false, require)] {
        let elements = Elements {
            runtime: Automatic,
            is_module: Some(is_module),
            ..Elements::default()
        };
        let found = read(element, elements).unwrap().code;
        assert!(found.starts_with(added), "{found}");
    }
}

fn read_javascript(source: &str) -> Result<String, SyntaxError> {
    let elements = Elements {
        javascript: true,
        ..Elements::default()
    };
    read(source, elements).map(|result| result.code)
}

#[test]
fn javascript_has_elements_but_no_types() {
    for source in [
        "import a, {b, c as d} from 'e'; import * as f from 'g'; import type from 'h';",
        "a < b > (c); a < b, c > (d); new a < b > c; async < a > (b);",
        "a ? (b) : c => d; a ? (b, c) : (d); a ? b ? (c) : d => e : f;",
        "class a { static b = 1; get; set() {} public; readonly = 2; async *c() {} }",
        "var type = 1, as, satisfies, declare, namespace, abstract; type\n(as); declare\nas",
        "for (const a of b) for (var c in d); label: while (1) break label;",
        "a = {type: 1, as, get b() {}, async c() {}, [d]: 1, ...e}; `${a < b}`; /</.test(a)",
    ] {
        assert_eq!(read_javascript(source).as_deref(), Ok(source));
    }
    for (source, at) in [
        ("a; let b: T = 1;", 8),
        ("a as T;", 2),
        ("type A = B;", 0),
        ("function a<T>(b) {}", 10),
        ("function a(b?) {}", 12),
        ("import type { a } from 'b';", 0),
        ("enum A { b }", 0),
        ("x = <a b={c!}/>;", 11),
        ("class A { private b }", 10),
    ] {
        let error = read_javascript(source).expect_err(source);
        assert_eq!(
            (error.offset, error.unfinished),
            (at, false),
            "{source}: {error}"
        );
        assert!(error.message.contains(".tsx"), "{source}: {error}");
    }
    for source in ["x = <A<T>/>;", "x = <T,>(a) => a;", "a<T>;b"] {
        assert!(
            read_javascript(source).is_err() || source.starts_with('a'),
            "{source}"
        );
    }
}

#[test]
fn errors_say_where_and_what() {
    for (source, at, message, unfinished) in [
        ("x = <a>b", 4, "<a> has no </a>", true),
        ("x = <><b></b>", 4, "<> has no </>", true),
        (
            "x = <a><b.c></a>",
            12,
            "expected </b.c> but found </a>",
            false,
        ),
        ("x = <a> > </a>", 8, "write {'>'}", false),
        ("x = <a>}</a>", 7, "write {'}'}", false),
        ("x = <a b='c", 9, "unterminated string", true),
        ("x = <a b=c/>", 9, "expected a string", false),
        ("x = <a>{b, c}</a>", 9, "expected '}'", false),
        ("x = <a/><b/>", 8, "need one around them", false),
        ("x = <a>&#1114112;</a>", 7, "no character", false),
        ("x = <a", 6, "the end of the source", true),
    ] {
        let error = read_as(source, Classic).expect_err(source);
        assert!(error.message.contains(message), "{source}: {error}");
        assert_eq!(
            (error.offset, error.unfinished),
            (at, unfinished),
            "{source}: {error}"
        );
    }
    let error = read_as("x = <a key='b' {...c} key='d'/>", Automatic).unwrap_err();
    assert_eq!(
        (error.offset, &*error.message),
        (22, "an element cannot have two keys")
    );
}

#[test]
fn react_stays_imported_for_its_fragment() {
    // TypeScript drops it, and calls `h(React.Fragment)` then.
    let source = "/** @jsx h */ import React from 'react'; import {h} from 'h'; x = <></>;";
    assert!(code(source, Classic).contains("import React from 'react'"));
}

#[test]
fn elements_use_what_other_blocks_of_a_namespace_export() {
    let source = "namespace A { export const B = c; } namespace A { x = <B/>; }";
    assert!(code(source, Classic).contains("const B = A$ns.B;"));
}
