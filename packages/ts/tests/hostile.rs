//! Source that nests without end or makes the parser guess wrong all the time.

use std::time::{Duration, Instant};

use bmux_ts::{Decorators, ElementRuntime, Elements, Options, to_javascript};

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

fn with_decorators(legacy: bool) -> Options {
    Options {
        decorators: Some(Decorators {
            legacy,
            metadata: legacy,
            strict_null_checks: false,
            assign_fields: legacy,
        }),
        ..Options::default()
    }
}

#[test]
fn deep_decorators_are_an_error() {
    for (first, open, close) in [
        ("", "@(", ")"),
        ("@", "(", ")"),
        ("@", "(new ", ")"),
        ("@a", "(", ")"),
        ("@(a", "[", "])"),
        ("", "class A { @a b = ", "}"),
        ("", "class A { @a() b() {", "}}"),
        ("", "class A { @(", ") b }"),
        ("", "class A { @a [", "] }"),
        ("", "class A { accessor b = ", "}"),
        ("", "class A { b(@(", ") c) {} }"),
        ("", "@a class A { static #b = ", ".#b }"),
        ("class A { @a b: ", "(", ") }"),
        ("class A { @a b: ", "[", "] }"),
        ("class A { @a b: ", "c | (", ") }"),
        ("class A { @a b: ", "C<", "> }"),
    ] {
        for legacy in [false, true] {
            let source = format!("{first}{}a{}", open.repeat(REPEATS), close.repeat(REPEATS));
            let start = Instant::now();
            let result = to_javascript(&source, &with_decorators(legacy));
            assert!(start.elapsed() < TIME, "{open}");
            let error = result.err();
            let is_deep = error.as_ref().is_some_and(|error| error.too_deep);
            assert!(is_deep, "{legacy} {open}: {error:?}");
        }
    }
}

#[test]
fn many_decorators_take_no_longer_each() {
    for (first, part, last) in [
        ("class A {", "@a b = 1; ", "}"),
        ("class A {", "@a static b() {} ", "}"),
        ("class A {", "@a accessor b: string = 1; ", "}"),
        ("class A {", "@a ['b']: B | C; ", "}"),
        ("class A {", "accessor b; ", "}"),
        ("", "class A { @a b: A } ", ""),
        ("", "@a class A { static #b = A.#b } ", ""),
        ("", "@a class A { m() { return A } } ", ""),
        ("", "type A = B; ", "class A { @a b: A }"),
        ("", "enum E { a } ", "class A { @a b: E }"),
        ("", "@a ", "class A {}"),
        ("class A { @a", ".c", " b }"),
        ("class A { @a b: B", " | B", "}"),
        ("class A { @a b: B", "[]", "}"),
        ("class A { @a b: B", ".c", "}"),
        ("class A { @a m(", "@a b, ", ") {} }"),
        ("@a class A { static #b; m() {", "A.#b; ", "} }"),
    ] {
        for legacy in [false, true] {
            let source = format!("{first}{}{last}", part.repeat(REPEATS));
            let start = Instant::now();
            let result = to_javascript(&source, &with_decorators(legacy));
            assert!(start.elapsed() < TIME, "{part}: {:?}", start.elapsed());
            if legacy || !part.contains("m(") && !first.contains("m(") {
                assert!(result.is_ok(), "{legacy} {part}: {:?}", result.err());
            }
        }
    }
}

#[test]
fn aliases_do_not_multiply() {
    let mut source = "class A { @a b: T0 } ".to_owned();
    // (More of them would nest too deeply.)
    for index in 0..30 {
        source.push_str(&format!("type T{index} = T{0} | T{0}; ", index + 1));
    }
    let start = Instant::now();
    assert!(to_javascript(&source, &with_decorators(true)).is_ok());
    assert!(start.elapsed() < TIME);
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
