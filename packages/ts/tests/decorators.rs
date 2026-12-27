//! Classes with decorators do what they do when TypeScript compiles them.

use bmux_js::{Runtime, RuntimeOptions};
use bmux_ts::{Decorators, JavaScript, Options, SyntaxError, to_javascript};

const PRELUDE: &str = include_str!("decorators/prelude.js");
const STANDARD: &str = include_str!("decorators/standard.txt");
const LEGACY: &str = include_str!("decorators/legacy.txt");

fn read(source: &str, decorators: Decorators) -> Result<JavaScript, SyntaxError> {
    let options = Options {
        decorators: Some(decorators),
        ..Options::default()
    };
    to_javascript(source, &options)
}

/// What the program logs.
fn run(source: &str, decorators: Decorators) -> String {
    let code = match read(source, decorators) {
        Ok(result) => result.code,
        Err(error) => return format!("{error} at {:?}", error.position(source)),
    };
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(PRELUDE, "prelude").unwrap();
    let failed = rt.eval_script(&code, "test").err();
    let lines = rt.eval_script("lines.join('\\n')", "lines").unwrap();
    let mut lines = rt.display_value(&lines);
    if let Some(error) = failed {
        lines.push_str(&format!("\n{error:?}\n{code}"));
    }
    lines
}

fn check(cases: &str, legacy: bool) {
    let mut wrong = Vec::new();
    for case in format!("\n{cases}").split("\n=== ").skip(1) {
        let (head, rest) = case.split_once('\n').unwrap();
        let (source, expected) = rest.split_once("---\n").unwrap();
        let settings = head.split_once('|').map_or("", |(_, settings)| settings);
        let is_set = |name| settings.split_whitespace().any(|setting| setting == name);
        let found = run(
            source,
            Decorators {
                legacy,
                metadata: is_set("metadata"),
                strict_null_checks: is_set("strict"),
                assign_fields: is_set("assign"),
            },
        );
        let expected = expected.trim_end();
        if found.trim_end() != expected {
            let mut lines = expected.lines();
            let first = found.lines().find(|line| lines.next() != Some(*line));
            wrong.push(format!(
                "=== {head}\nfirst difference: {first:?}\n{found}\n"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn standard_ones_do_what_typescript_makes_of_them() {
    check(STANDARD, false);
}

#[test]
fn legacy_ones_do_what_typescript_makes_of_them() {
    check(LEGACY, true);
}

/// What is wrong with a source, and where.
fn error(source: &str, legacy: bool) -> (String, usize, usize) {
    let decorators = Decorators {
        legacy,
        metadata: true,
        ..Decorators::default()
    };
    let error = read(source, decorators).expect_err(source);
    let (line, column) = error.position(source);
    (error.message.into_owned(), line, column)
}

#[test]
fn errors_say_where() {
    for legacy in [false, true] {
        for (source, message, line, column) in [
            (
                "class A {\n  @a static {} }",
                "decorators cannot be on a static block",
                2,
                3,
            ),
            (
                "class A { @a constructor() {} }",
                "a constructor cannot have decorators",
                1,
                11,
            ),
            (
                "class A { static @a b() {} }",
                "decorators come before all words of a member",
                1,
                18,
            ),
            (
                "class A { @a [b: string]: c; }",
                "decorators need a member after them",
                1,
                11,
            ),
            (
                "class A { @a b(); }",
                "decorators need a member that has code",
                1,
                11,
            ),
            (
                "abstract class A { @a abstract b(); }",
                "decorators need a member that has code",
                1,
                20,
            ),
            (
                "function f(@a b) {}",
                if legacy {
                    "only the parameters of a method can have decorators"
                } else {
                    "parameters can only have the decorators of \"experimentalDecorators\""
                },
                1,
                12,
            ),
            ("@a let b;", "expected a class but found 'let'", 1, 4),
            (
                "@a",
                "expected a class but found the end of the source",
                1,
                3,
            ),
            ("class A { @ }", "unexpected '}'", 1, 13),
            ("class A { accessor get b() {} }", "expected ';'", 1, 24),
        ] {
            let (found, at, column_found) = error(source, legacy);
            assert!(found.starts_with(message), "{source}: {found}");
            assert_eq!((at, column_found), (line, column), "{source}: {found}");
        }
    }
    let found = error(
        "async function f() { @a class A { [await b] = 1; } }",
        false,
    );
    let message = "a class with decorators cannot have an 'await' or 'yield' outside of its \
                   functions";
    assert_eq!(found, (message.to_owned(), 1, 36));
    let message =
        "a class that is no statement cannot have decorators of \"experimentalDecorators\"";
    for source in [
        "a = @b class {}",
        "a = c, class { @b c; }",
        "a = 1, class { c(@b d) {} }",
    ] {
        let (found, line, column) = error(source, true);
        let at = source.find('@').unwrap() + 1;
        assert_eq!((found.as_str(), line, column), (message, 1, at), "{source}");
    }
}

#[test]
fn the_metadata_keeps_imports_it_needs() {
    let source = "import { A } from 'a'; import type { B } from 'b'; import { C } from 'c'; \
                  class D { @d a: A; @d b: B; c: C; }";
    for metadata in [false, true] {
        let decorators = Decorators {
            legacy: true,
            metadata,
            ..Decorators::default()
        };
        let code = read(source, decorators).unwrap().code;
        assert_eq!(code.contains("from 'a'"), metadata, "{code}");
        assert!(!code.contains("from 'b'") && !code.contains("from 'c'"));
    }
}

#[test]
fn places_stay_what_they_were() {
    let options = |legacy| Decorators {
        legacy,
        metadata: legacy,
        ..Decorators::default()
    };
    let source = "/* é */ @a.b(one) export class A<T> {\n  @c(two) @(three) private static async m(@d(four)\n    five: T) { six(); }\n  @e\n  seven: T = eight; accessor nine = ten;\n}\neleven();";
    let standard = source.replace("@d(four)", "");
    for (source, legacy) in [(source, true), (standard.as_str(), false)] {
        let result = read(source, options(legacy)).unwrap();
        assert_eq!(result.code.lines().count(), source.lines().count());
        for name in [
            "one", "two", "three", "four", "five", "six", "eight", "ten", "eleven",
        ] {
            let Some(at) = source.find(name) else {
                continue;
            };
            let mut found = result.code.match_indices(name);
            assert!(
                found.any(|(place, _)| result.source_offset(place) == at),
                "{name}: {}",
                result.code
            );
        }
        // What does not move stays on its line.
        for (line, name) in [(2, "six"), (4, "eight"), (6, "eleven")] {
            assert!(result.code.lines().nth(line).unwrap().contains(name));
        }
    }
}

#[test]
fn files_without_decorators_get_nothing() {
    for assign_fields in [false, true] {
        let decorators = Decorators {
            assign_fields,
            ..Decorators::default()
        };
        let source = "class A { b() { return 1; } } let c = class { static #d = 1; };";
        assert_eq!(read(source, decorators).unwrap().code, source);
    }
}
