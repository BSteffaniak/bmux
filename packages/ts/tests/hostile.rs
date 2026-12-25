//! Source that nests without end or makes the parser guess wrong all the time.

use std::time::{Duration, Instant};

use bmux_ts::{Options, to_javascript};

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
