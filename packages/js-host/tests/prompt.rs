//! Inputs of a prompt, run one after the other in one host.

mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use bmux_js_host::{Host, Limits, Stop};
use support::{Run, run_with};

/// Runs `inputs`, letting timers pass between them when an input is `wait`.
fn session(limits: Limits, inputs: &[&str]) -> Run {
    run_with(limits, vec!["bmux".to_string()], |host| {
        for input in inputs {
            if *input == "wait" {
                pass_timers(host)?;
                continue;
            }
            assert!(!host.is_unfinished(input), "{input}");
            host.run_input(input)?;
        }
        host.end_line()
    })
}

fn pass_timers(host: &mut Host) -> Result<(), Stop> {
    let mut rounds = 0;
    while host.next_due().is_some() {
        host.run_due()?;
        rounds += 1;
        if rounds > 1000 {
            break;
        }
    }
    Ok(())
}

/// The output of one input after the others.
#[track_caller]
fn check(inputs: &[(&str, &str)]) {
    let mut expected = String::new();
    let mut sources = Vec::new();
    for (input, output) in inputs {
        sources.push(*input);
        expected.push_str(output);
        expected.push('\n');
    }
    let run = session(Limits::default(), &sources);
    assert_eq!(run.out, expected, "{}", run.err);
    assert_eq!((run.err.as_str(), run.code), ("", 0));
}

#[test]
fn values_are_shown() {
    check(&[
        ("1 + 1", "2"),
        ("_ * 10", "20"),
        ("const a = 'it\\'s'", "undefined"),
        ("a", "\"it's\""),
        ("{ a: 1 }", "{ a: 1 }"),
        (
            "{ a, b: [_] } // comment",
            "{ a: \"it's\", b: [ { a: 1 } ] }",
        ),
        ("{ let x = 1; x + 1 }", "2"),
        ("{ a: 1 };", "1"),
        ("{}", "{}"),
        ("function f() {}", "undefined"),
        ("f", "[Function: f]"),
        ("let a = 2; a", "2"),
        ("var _ = 'mine'; 5", "5"),
        ("_", "'mine'"),
        ("console.log('plain'); 3", "plain\n3"),
        ("process.stdout.write('open'); 4", "open\n4"),
        // Escape sequences print as they are only when the script prints them itself.
        ("'\\x1b[31m\\u009b2J'", "'\\x1B[31m\\x9B2J'"),
        (
            "({ '\\x1b]0;x\\x07': Symbol('\\x1b[2J') })",
            "{ '\\x1B]0;x\\x07': Symbol(\\x1B[2J) }",
        ),
        ("", "undefined"),
        ("// nothing", "undefined"),
    ]);
}

#[test]
fn inputs_wait_for_what_they_await() {
    check(&[
        (
            "await new Promise((done) => setTimeout(done, 50, 'later'))",
            "'later'",
        ),
        (
            "const { sep } = await import('./dep.mjs').catch(() => ({ sep: '/' })); sep",
            "'/'",
        ),
        ("{ x: await 1 }", "{ x: 1 }"),
        (
            "for await (const x of [1, 2]) console.log(x)",
            "1\n2\nundefined",
        ),
        (
            "Promise.resolve().then(() => console.log('job')); 1",
            "job\n1",
        ),
        ("process.nextTick(() => console.log('tick')); 1", "tick\n1"),
        ("var await_ = 1; await_", "1"),
    ]);
}

/// Errors are reported where the terminal shows them, and the session goes on.
#[test]
fn errors_do_not_end_the_session() {
    let run = session(
        Limits::default(),
        &[
            "const x = 1; throw new TypeError('no')",
            "x",
            "Promise.reject(1); Promise.reject(2); 'both'",
            "await Promise.reject(new Error('awaited'))",
            "queueMicrotask(() => { throw 3 }); 1",
            "let = ;",
            "await new Promise(() => {})",
            "null.x",
            "import x from './x.mjs'",
            "2",
        ],
    );
    assert_eq!(run.out, "1\n'both'\n1\n2\n");
    let reports: Vec<&str> = run
        .err
        .lines()
        .filter(|line| !line.starts_with("    at "))
        .collect();
    assert_eq!(
        reports,
        [
            "Uncaught TypeError: no",
            "Uncaught (in promise) 1",
            "Uncaught (in promise) 2",
            "Uncaught Error: awaited",
            "Uncaught 3",
            "[input 6]:1:7",
            "let = ;",
            "      ^",
            "Uncaught SyntaxError: unexpected Semicolon",
            "Nothing is left that could end this await",
            "Uncaught TypeError: cannot read properties of null (reading 'x')",
            "[input 9]:1:1",
            "import x from './x.mjs'",
            "^",
            "Uncaught SyntaxError: `import` declaration only allowed at module top level",
        ],
        "{}",
        run.err
    );
    assert_eq!(run.code, 0);
}

#[test]
fn a_program_can_end_itself() {
    let run = session(Limits::default(), &["1", "process.exit(4)", "2"]);
    assert_eq!((run.out.as_str(), run.code), ("1\n", 4));
    let run = session(Limits::default(), &["process.exitCode = 5"]);
    assert_eq!((run.out.as_str(), run.code), ("5\n", 5));
}

#[test]
fn limits_bound_each_input() {
    let limits = Limits {
        heap_bytes: None,
        run_time: Some(Duration::from_secs(20)),
        turn_time: Some(Duration::from_millis(100)),
    };
    let run = session(
        limits,
        &[
            "for (;;);",
            "1",
            "(function f() { Promise.resolve().then(f) })()",
            "2",
            "(function f() { process.nextTick(f) })()",
            "3",
        ],
    );
    assert_eq!(run.out, "1\n2\n3\n", "{}", run.err);
    assert_eq!(
        run.err,
        "One turn of the script ran longer than its limit (0.1 s)\n\
         One turn of the script ran longer than its limit (0.1 s)\n\
         One turn of the script ran longer than its limit (0.1 s)\n"
    );
    let limits = Limits {
        heap_bytes: Some(16 << 20),
        ..Limits::default()
    };
    let run = session(limits, &["for (const a = [];;) a.push([])", "4"]);
    assert_eq!(run.out, "4\n", "{}", run.err);
    assert_eq!(
        run.err,
        "The script used more memory than its bound (16 MB)\n"
    );
}

#[test]
fn an_interrupt_ends_the_input_only() {
    let run = run_with(Limits::default(), Vec::new(), |host| {
        for endless in [
            "setInterval(() => {}, 100); for (;;);",
            "await new Promise(() => {})",
            "(function f() { process.nextTick(f) })()",
        ] {
            let interrupt = host.interrupt_handle();
            let thread = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                interrupt.store(true, Ordering::Relaxed);
            });
            host.run_input(endless)?;
            thread.join().unwrap();
            host.run_input("1 + 1")?;
        }
        Ok(())
    });
    assert_eq!(run.out, "\n2\n".repeat(3));
    assert_eq!(run.err, "Interrupted\n".repeat(3));
}

#[test]
fn timers_run_between_inputs() {
    let run = session(
        Limits::default(),
        &[
            "setTimeout(() => { console.log('timer'); throw 'thrown' }, 1); setImmediate(() => console.log('immediate')); 1",
            "await new Promise((done) => setTimeout(done, 5))",
            "wait",
            "2",
        ],
    );
    assert!(run.out.starts_with("1\n"), "{}", run.out);
    assert!(run.out.ends_with("undefined\n2\n"), "{}", run.out);
    assert!(run.out.contains("timer\n") && run.out.contains("immediate\n"));
    assert_eq!(run.err, "Uncaught 'thrown'\n");
}

#[test]
fn unfinished_inputs_wait_for_more() {
    run_with(Limits::default(), Vec::new(), |host| {
        for source in [
            "function f() {",
            "{ a: 1,",
            "{ a: 1, b: 2",
            "{",
            "[1,",
            "`a",
            "/* a",
            "await",
            "await f(",
            "{ x: await",
            "x = {\n  get a() {",
        ] {
            assert!(host.is_unfinished(source), "{source}");
        }
        for source in [
            "",
            "1",
            "{ a: 1, b: 2 }",
            ")",
            "'a",
            "{ a b",
            "let let",
            "}{",
            "/a",
        ] {
            assert!(!host.is_unfinished(source), "{source}");
        }
        Ok(())
    });
}
