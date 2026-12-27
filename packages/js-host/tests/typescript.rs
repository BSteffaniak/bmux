//! TypeScript files, and TypeScript where no file says so. (`corpus/typescript.ts` compares a
//! program with Node.)
#![allow(clippy::disallowed_methods)] // The files of tests.

mod support;

use std::fs;
use std::path::{Path, PathBuf};

use bmux_js_host::{Host, Limits, Stop};
use support::{Run, run, run_with};

fn file(name: &str) -> PathBuf {
    // One by one: a `/` between them would stay on Windows, where no printed path has it.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("typescript")
        .join(name)
}

/// What a file prints, with the paths of its directory made relative.
fn relative(name: &str) -> Run {
    let mut run = run(&file(name), &[]);
    let start = file("").to_string_lossy().into_owned();
    run.err = support::relative(&run.err, &start).replace("file://", "");
    run
}

fn on_command_line(program: impl FnOnce(&mut Host) -> Result<(), Stop> + Send) -> Run {
    run_with(Limits::default(), Vec::new(), program)
}

#[test]
fn imports_find_the_files_that_compilers_mean() {
    let run = relative("names.ts");
    assert_eq!(run.err, "");
    assert_eq!(
        run.out,
        "a.ts b.ts c.mts library/index.ts both.js old.js b.ts\n"
    );
}

#[test]
fn javascript_has_to_name_files_as_they_are() {
    let run = relative("strict.mjs");
    assert_eq!(run.code, 1);
    assert!(
        run.err
            .contains("Cannot find module 'a.js' imported from strict.mjs"),
        "{}",
        run.err
    );
}

#[test]
fn a_cts_file_is_a_script() {
    let run = relative("script.cts");
    assert_eq!((run.out.as_str(), run.err.as_str()), ("1 object\n", ""));
}

#[test]
fn errors_name_the_place_in_the_source() {
    for (name, report) in [
        (
            "broken.ts",
            "broken.ts:2:10\nconst x: = 1;\n         ^\nUncaught SyntaxError: expected a type but found '='\n",
        ),
        // The engine finds this one, in the line with generated code.
        (
            "invalid.ts",
            "invalid.ts:1:49\nenum Color { Red }  function f(a: number) { let let = a; }\n                                                ^\nUncaught SyntaxError: ",
        ),
        (
            "imports-broken.ts",
            "broken.ts:2:10\nconst x: = 1;\n         ^\nUncaught SyntaxError: expected a type but found '='\n",
        ),
        (
            "throws.ts",
            "Uncaught TypeError: where\n    at fail (throws.ts:3:41)\n    at throws.ts:5:1\n",
        ),
    ] {
        let run = relative(name);
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{name}");
        assert!(run.err.starts_with(report), "{name}:\n{}", run.err);
    }
}

/// Sources with the line ends of Windows, on every system.
#[test]
fn line_ends_of_windows_move_no_place() {
    let directory = bmux_test_tmp::root().join(format!("bmux-js-crlf-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let run = |name: &str, source: &str| {
        let file = directory.join(name);
        fs::write(&file, source.replace('\n', "\r\n")).unwrap();
        let start = directory.canonicalize().unwrap().join("");
        let start = start.to_string_lossy().replace(r"\\?\", "");
        let mut run = support::run(&file, &[]);
        run.err = support::relative(&run.err, &start).replace("file://", "");
        run
    };
    let broken = run("broken.ts", include_str!("typescript/broken.ts"));
    let report = "broken.ts:2:10\nconst x: = 1;\n         ^\nUncaught SyntaxError: expected a type";
    assert!(broken.err.starts_with(report), "{}", broken.err);
    let throws = run("throws.ts", include_str!("typescript/throws.ts"));
    let report = "Uncaught TypeError: where\n    at fail (throws.ts:3:41)\n    at throws.ts:5:1\n";
    assert!(throws.err.starts_with(report), "{}", throws.err);
    let syntax = run("syntax.js", "const a = 1;\n\nlet b = ;\n");
    let report = "syntax.js:3:9\nlet b = ;\n        ^\nUncaught SyntaxError: ";
    assert!(syntax.err.starts_with(report), "{}", syntax.err);
    // `getPosition` counts what is in the file, as in Node: two for each end of a line.
    let position = run(
        "position.js",
        "Error.prepareStackTrace = (_, [site]) => site;\n// \u{e9}\nconst { stack } = new Error();\n\
         console.log(stack.getLineNumber(), stack.getColumnNumber(), stack.getPosition());\n",
    );
    assert_eq!(
        (position.out.as_str(), position.err.as_str()),
        ("3 19 72\n", "")
    );
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn the_tsconfig_says_what_decorators_are() {
    let run = relative("decorators/standard.ts");
    assert_eq!(run.err, "");
    assert_eq!(
        run.out,
        "field a\nclass Standard\n[ 'a' ] count Number, text Object, shape Object, count = 1, \
         text = null [ 'field' ]\n"
    );
    let run = relative("decorators/legacy/throws.tsx");
    let report = "Uncaught Error: made\n    at decorators/legacy/throws.tsx:3:9\n";
    assert_eq!((run.code, run.out.as_str()), (1, ""));
    assert!(run.err.starts_with(report), "{}", run.err);
    assert!(
        // Its decorators run at the end of the class.
        run.err.contains("at decorators/legacy/throws.tsx:7:2\n"),
        "{}",
        run.err
    );
}

#[test]
fn settings_count_only_for_files_with_decorators() {
    let run = relative("decorators/broken/plain.ts");
    assert_eq!((run.out.as_str(), run.err.as_str()), ("plain A\n", ""));
    let run = relative("decorators/broken/main.ts");
    let why = "Invalid settings decorators/broken/tsconfig.json: \"target\": \"new\" is no version";
    assert!(run.err.starts_with("Cannot run "), "{}", run.err);
    assert!(run.err.contains(why), "{}", run.err);
    let run = relative("decorators/broken/import.ts");
    let out = "ERR_INVALID_TSCONFIG true\n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (out, ""));
}

#[test]
fn javascript_has_no_decorators() {
    for name in ["decorators/plain.js", "decorators/plain.jsx"] {
        let run = relative(name);
        assert_eq!(run.code, 1, "{name}");
        assert!(run.err.contains(&format!("{name}:3:")), "{}", run.err);
        assert!(run.err.contains("Uncaught SyntaxError: "), "{}", run.err);
    }
}

#[test]
fn code_on_the_command_line_may_be_typescript() {
    for (code, expected) in [
        ("const a: number = 1; console.log(a)", "1\n"),
        ("enum A { b = 2 } console.log(A.b as number)", "2\n"),
        (
            "import type { A } from './gone'; console.log(typeof this)",
            "undefined\n",
        ),
        ("const a: number = await 3; console.log(a)", "3\n"),
        (
            "@((_, c) => { console.log(c.kind); }) class A { accessor a = 1 }; console.log(new A().a)",
            "class\n1\n",
        ),
        // What is JavaScript is run as that.
        ("const a = 1, b = 2, c = 3; console.log(a<b>(c))", "false\n"),
    ] {
        let run = on_command_line(|host| host.run_code(code));
        assert_eq!(
            (run.out.as_str(), run.err.as_str()),
            (expected, ""),
            "{code}"
        );
    }
    for (code, expected) in [
        ("let a: string = 'x'; a!.length as number", "1\n"),
        ("({ a: 1 } satisfies object)", "{ a: 1 }\n"),
    ] {
        let run = on_command_line(|host| host.print_code(code));
        assert_eq!(
            (run.out.as_str(), run.err.as_str()),
            (expected, ""),
            "{code}"
        );
    }
}

#[test]
fn of_two_errors_the_later_one_is_reported() {
    for (code, report) in [
        ("let a = ;", "[eval]:1:9\n"),
        ("let a: number = ;", "[eval]:1:17\n"),
        ("let a: number = 1; let a = 2", "[eval]:1:24\n"),
        ("let a: = 1", "[eval]:1:8\n"),
        ("@a static class B {}", "[eval]:1:4\n"),
    ] {
        for print in [false, true] {
            let run = on_command_line(|host| {
                if print {
                    host.print_code(code)
                } else {
                    host.run_code(code)
                }
            });
            assert_eq!(run.code, 1, "{code}");
            assert!(run.err.starts_with(report), "{code}\n{}", run.err);
        }
    }
}

#[test]
fn prompts_read_typescript() {
    let run = on_command_line(|host| {
        for input in [
            "interface A { b: number }",
            "const a: A = { b: 1 }",
            "a.b as number",
            "enum C { D, E }",
            "enum C { F = 5 }",
            "C.E + C.F",
            "a!",
            "{ b: a.b as number }",
            "await Promise.resolve<number>(7) as number",
            "let e: number, let",
            "function f(x?: number): number { return x ?? 9 }",
            "f()",
            "@((_, c) => { globalThis.kind = c.kind }) class G { @((_, c) => {}) h = 3 }",
            "new G().h + kind",
        ] {
            assert!(!host.is_unfinished(input), "{input}");
            host.run_input(input)?;
        }
        Ok(())
    });
    assert_eq!(
        run.out,
        "undefined\nundefined\n1\nundefined\nundefined\n6\n{ b: 1 }\n{ b: 1 }\n7\nundefined\n9\nundefined\n'3class'\n"
    );
    assert!(run.err.starts_with("[input 10]:1:"), "{}", run.err);
}

#[test]
fn typescript_that_goes_on_is_unfinished() {
    on_command_line(|host| {
        for source in [
            "interface A {",
            "type A =",
            "function f(a: number) {",
            "enum A {\n  b,",
            "class A { private b: string",
            "{ a: 1 as number,",
            "const a = <T>(b: T) => {",
        ] {
            assert!(host.is_unfinished(source), "{source}");
        }
        for source in [
            "interface A {}",
            "a as",
            "let a: = 1",
            "a: b c",
            "x!",
            "@a",
            "@a b",
        ] {
            let is_unfinished = matches!(source, "a as" | "@a");
            assert_eq!(host.is_unfinished(source), is_unfinished, "{source}");
        }
        Ok(())
    });
}
