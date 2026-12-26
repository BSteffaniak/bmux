//! How programs end: exit codes, reports and limits.

mod support;

use std::path::Path;
use std::time::Duration;

use bmux_js_host::Limits;
use bmux_js_resolve::path_to_url;
use support::{ROOT, Run, run, run_with};

fn code_with(limits: Limits, code: &str) -> Run {
    run_with(limits, Vec::new(), |host| host.run_code(code))
}

fn code(text: &str) -> Run {
    code_with(Limits::default(), text)
}

#[test]
fn a_program_ends_with_its_exit_code() {
    for (text, expected) in [
        ("", 0),
        ("process.exitCode = 7", 7),
        ("process.exitCode = '8'", 8),
        ("process.exitCode = 300", 44),
        ("process.exitCode = 5; process.exit()", 5),
        ("process.exitCode = 5; process.exit(6)", 6),
        ("process.exit(-1)", 255),
        ("setInterval(() => process.exit(4), 5)", 4),
        (
            "(async () => { await null; try { process.exit(9) } finally { process.exit(1) } })()",
            9,
        ),
        ("await null; process.exit(3)", 3),
        ("Promise.resolve({ then() { process.exit(2) } })", 2),
        (
            "console.log(new (class { get [Symbol.toStringTag]() { process.exit(2) } })); process.exit(1)",
            2,
        ),
    ] {
        let run = code(text);
        assert_eq!((run.code, run.err.as_str()), (expected, ""), "{text}");
    }
}

#[test]
fn errors_nothing_handles_are_reported_once_and_end_the_program() {
    for (text, report) in [
        (
            "throw new Error('x')",
            "Uncaught Error: x\n    at [eval]:1:7\n",
        ),
        ("throw 'x'; console.log(1)", "Uncaught 'x'\n"),
        ("throw null", "Uncaught null\n"),
        (
            "setTimeout(() => { throw 1 }); setTimeout(() => console.log('no'), 5)",
            "Uncaught 1\n",
        ),
        (
            "queueMicrotask(() => { throw 1 }); queueMicrotask(() => console.log('no'))",
            "Uncaught 1\n",
        ),
        (
            "Promise.reject(2); setTimeout(() => console.log('no'))",
            "Uncaught (in promise) 2\n",
        ),
        ("await null; throw 3", "Uncaught 3\n"),
        ("await Promise.reject(4)", "Uncaught 4\n"),
        ("export {}; throw 5", "Uncaught 5\n"),
        (
            "process.exitCode = 'x'",
            "Uncaught [TypeError: The exit code must be an integer, not x]\n",
        ),
        ("throw '\\x1b[2J'", "Uncaught '\\x1B[2J'\n"),
        (
            "Promise.reject(new Error('late')).catch(() => { throw 6 })",
            "Uncaught (in promise) 6\n",
        ),
    ] {
        let run = code(text);
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{text}: {}", run.err);
        assert!(run.err.contains(report), "{text}: {}", run.err);
    }
    let handled = code("const p = Promise.reject(1); queueMicrotask(() => p.catch(() => {}))");
    assert_eq!((handled.code, handled.err.as_str()), (0, ""));
}

#[test]
fn syntax_errors_show_where_they_are() {
    let run = code("let a;\n\tlet b = ;");
    assert_eq!(run.code, 1);
    assert!(
        run.err
            .starts_with("[eval]:2:10\n let b = ;\n         ^\nUncaught SyntaxError: "),
        "{}",
        run.err
    );
    // In a module's dependency: that file, not the one that runs.
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/modules");
    let url = path_to_url(&directory.join("broken.mjs")).unwrap();
    let text = format!("import '{}'", url.href());
    let run = code(&text);
    assert!(
        run.err.contains("broken.mjs:1:14\nexport const = 1;\n"),
        "{}",
        run.err
    );
    // Neither a script nor a module: the parse that got further is reported.
    let run = code("export const a = await 1;\nlet 1");
    assert!(run.err.starts_with("[eval]:2:5\n"), "{}", run.err);
}

#[test]
fn missing_files_and_packages_say_what_is_missing() {
    let missing = run(Path::new("/no/such.js"), &[]);
    assert_eq!(missing.code, 1);
    assert!(
        missing.err.starts_with("Cannot run '/no/such.js': "),
        "{}",
        missing.err
    );
    let [none, from] = ["none.mjs", "[eval]"].map(|name| format!("{ROOT}{name}"));
    let not_found = format!("Cannot find module '{none}' imported from {from}");
    for (text, report) in [
        ("import './none.mjs'", not_found.as_str()),
        ("import 'lodash'", "Cannot find package 'lodash'"),
        (
            "import 'node:dgram'",
            "Node's 'dgram' module is not available in bmux js",
        ),
        ("import 'http://x/y.js'", "Only file: URLs can be imported"),
        (
            "import 'D:/x/y.js'",
            "'d:/x/y.js': the path of a file on a drive is written file:///C:/...",
        ),
        ("await import('./none.mjs')", &not_found),
    ] {
        let run = code(text);
        assert_eq!(run.code, 1);
        assert!(run.err.contains(report), "{text}: {}", run.err);
    }
}

#[test]
fn limits_end_a_program() {
    let turn = Limits {
        turn_time: Some(Duration::from_millis(50)),
        ..Limits::default()
    };
    for text in [
        "for (;;);",
        "setTimeout(() => { for (;;); })",
        "const f = () => queueMicrotask(f); f()",
        "try { for (;;); } finally { console.log('no') }",
    ] {
        let run = code_with(turn.clone(), text);
        assert_eq!(
            (run.code, run.out.as_str()),
            (124, ""),
            "{text}: {}",
            run.err
        );
        assert!(run.err.contains("(0.05 s)"), "{}", run.err);
    }
    // Waiting is not running.
    assert_eq!(code_with(turn, "setTimeout(() => {}, 60000)").code, 0);
    let run_time = Limits {
        run_time: Some(Duration::from_millis(50)),
        ..Limits::default()
    };
    let run = code_with(run_time, "setTimeout(() => console.log('no'), 60000)");
    assert_eq!((run.code, run.out.as_str()), (124, ""));
    let heap = Limits {
        heap_bytes: Some(16 << 20),
        ..Limits::default()
    };
    let run = code_with(heap, "const a = []; for (;;) a.push({ a })");
    assert_eq!(run.code, 1);
    assert!(run.err.contains("(16 MB)"), "{}", run.err);
}

#[test]
fn a_main_module_that_waits_for_nothing_is_an_error() {
    let run = code("console.log(1); await new Promise(() => {})");
    assert_eq!((run.code, run.out.as_str()), (13, "1\n"));
    assert!(!run.err.is_empty());
}

#[test]
fn printing_code_shows_its_value_first() {
    let print = |text: &str| run_with(Limits::default(), Vec::new(), |host| host.print_code(text));
    let run = print("setTimeout(() => console.log('timer')); ({ a: [1] })");
    assert_eq!((run.code, run.out.as_str()), (0, "{ a: [ 1 ] }\ntimer\n"));
    assert_eq!(print("'a\\x1b'").out, "a\u{1b}\n");
    assert_eq!(print("1 +").code, 1);
}
