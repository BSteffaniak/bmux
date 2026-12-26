//! Source that nests without end or makes the parser guess wrong all the time.

use std::time::{Duration, Instant};

use bmux_ts::{ElementRuntime, Elements, Options, to_javascript};

const REPEATS: usize = 20_000;

/// Far more than any of these takes, but less than one that grows with the square.
const TIME: Duration = Duration::from_secs(20);

#[test]
fn deep_nesting_is_an_error() {
    for (first, open, close) in [
        ("", "(", ")"),
        ("", "[", "]"),
        ("", "{", "}"),
        ("", "a = {b:", "}"),
        ("", "(a = ", ")"),
        ("", "((a: T) => ", ")"),
        ("", "a<T>(", ")"),
        ("", "<T>", ""),
        ("", "async<T>(", ")"),
        ("", "a = `${", "}`"),
        ("", "a = class { b = ", "}"),
        ("", "() => {", "}"),
        ("", "if (a) ", ""),
        ("", "namespace A { ", "}"),
        ("let a: ", "(", ")"),
        ("let a: ", "A<", ">"),
        ("let a: ", "(b: ", ") => c"),
        ("let a: ", "{ b: ", "}"),
        ("let a: ", "`${", "}`"),
        ("let a: ", "b extends (", ") ? c : d"),
        ("let ", "[", "]"),
    ] {
        let source = format!("{first}{}a{}", open.repeat(REPEATS), close.repeat(REPEATS));
        let start = Instant::now();
        let result = to_javascript(&source, &Options::default());
        assert!(start.elapsed() < TIME, "{open}");
        if let Err(error) = result {
            assert!(error.too_deep, "{open}: {error}");
        }
    }
}

fn with_elements(javascript: bool) -> Options {
    let elements = Elements {
        javascript,
        runtime: ElementRuntime::Development,
        ..Elements::default()
    };
    Options {
        elements: Some(elements),
        ..Options::default()
    }
}

#[test]
fn deep_elements_are_an_error() {
    for (open, close) in [
        ("<a>", "</a>"),
        ("<>", "</>"),
        ("<a>{", "}</a>"),
        ("<a b={", "}/>"),
        ("<a key={", "}/>"),
        ("<a b=<b>", "</b>/>"),
        ("<a {...", "}/>"),
        ("<a {...{b: ", "}}/>"),
        ("<a {...{b: ", "}.c}/>"),
        ("<a>{(b: T) => ", "}</a>"),
        ("<T,>(a) => ", ""),
    ] {
        for repeats in [15, REPEATS] {
            let source = format!("x = {}a{}", open.repeat(repeats), close.repeat(repeats));
            for javascript in [false, true] {
                let start = Instant::now();
                let result = to_javascript(&source, &with_elements(javascript));
                assert!(start.elapsed() < TIME, "{open}");
                // JavaScript has no types.
                if !(javascript && source.contains([':', ','])) {
                    let error = result.err();
                    let is_deep = error.as_ref().is_some_and(|error| error.too_deep);
                    assert_eq!(is_deep, repeats == REPEATS, "{open}: {error:?}");
                }
            }
        }
    }
}

#[test]
fn many_elements_take_no_longer_each() {
    for part in [
        "<a/>;",
        "<a>;",
        "<a",
        "<a b=",
        "<a b='",
        "<a key={",
        "<a>&",
        "<a>&#",
        "<a>{",
        "<a {...{",
        "<T,",
        "<T extends",
        "(<a/>",
        "a?(<a/>):",
        "/*@jsx",
        "/*@jsx a*/",
        "_jsx <a/>;",
    ] {
        for javascript in [false, true] {
            let source = part.repeat(REPEATS);
            let start = Instant::now();
            let _ = to_javascript(&source, &with_elements(javascript));
            assert!(start.elapsed() < TIME, "{part}");
        }
    }
    // One element with many parts, on one line.
    for part in ["<b/>", "{b}", "b ", "\n", "&amp;", "<b key={c}/>", "{...b}"] {
        let source = format!("x = <a>{}</a>", part.repeat(REPEATS));
        let start = Instant::now();
        assert!(
            to_javascript(&source, &with_elements(false)).is_ok(),
            "{part}"
        );
        assert!(start.elapsed() < TIME, "{part}");
    }
    let source = format!("x = <a {}/>", "b=\"c\" {...{d: 1}} ".repeat(REPEATS));
    let start = Instant::now();
    assert!(to_javascript(&source, &with_elements(false)).is_ok());
    assert!(start.elapsed() < TIME);
}

#[test]
fn wrong_guesses_do_not_add_up() {
    for part in [
        "a<",
        "a<b<",
        "a<b,",
        "a<(",
        "a?(b):c=>",
        "a?(b):",
        "(a:",
        "(a=",
        "({a:",
        "async<a>(",
        "<a>(",
        "a<b<c>>d;",
        "class A<",
        "a?b:",
        "a as ",
        "import {a} from 'b';",
        "export {a};",
        "enum A{a,b=a}",
        "namespace A{export const a=1;a}",
        "x = /",
        "`${",
        "{[",
        "1",
        "a",
        "é",
    ] {
        let source = part.repeat(REPEATS);
        let start = Instant::now();
        let _ = to_javascript(&source, &Options::default());
        assert!(start.elapsed() < TIME, "{part}");
    }
}
