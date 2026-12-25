//! Scripts run the way a prompt runs its inputs, and what it needs to know before it does.

use std::sync::atomic::Ordering;
use std::time::Duration;

use bmux_js::host::SettledState;
use bmux_js::{InputValue, JsError, Runtime, RuntimeOptions, Value};

fn runtime() -> Runtime {
    Runtime::new(RuntimeOptions::default())
}

/// The value of an input as text, once what it waits for is there; errors by their message.
fn input(rt: &mut Runtime, source: &str) -> String {
    let value = match rt.eval_input(source, "input", source.contains("await")) {
        Ok(InputValue::Done(value)) => value,
        Ok(InputValue::Awaiting(promise)) => {
            let promise = rt.root_table().root(promise);
            rt.run_jobs().unwrap();
            match rt.promise_state_of(&promise.value()) {
                Some(SettledState::Fulfilled(value)) => value,
                Some(SettledState::Rejected(error)) => {
                    return format!("rejected {}", rt.display_value(&error));
                }
                _ => return "pending".to_string(),
            }
        }
        Err(JsError::Thrown { message, .. }) => return message,
        Err(error) => return format!("{error:?}"),
    };
    rt.display_value(&value)
}

#[test]
fn inputs_share_their_declarations() {
    let mut rt = runtime();
    for (source, value) in [
        ("let a = 1; const b = 2; class C { x = 3 }", "undefined"),
        ("a + b + new C().x", "6"),
        ("const get = () => a; get()", "1"),
        ("let a = 10; a", "10"),
        // Functions of earlier inputs see the new binding.
        ("get()", "10"),
        ("const a = 11", "undefined"),
        ("get()", "11"),
        ("a = 12", "TypeError: Assignment to constant variable 'a'"),
        ("let a = 13; a = 14; get()", "14"),
        ("class C { x = 4 } new C().x", "4"),
        // A declaration that failed leaves a name that can be declared again.
        ("let d = missing", "ReferenceError: missing is not defined"),
        ("let d = 5; d", "5"),
        ("var v = 1; function f() { return v } f()", "1"),
        ("var v = 2; function f() { return -v } f()", "-2"),
        (
            "let v = 3",
            "SyntaxError: Identifier 'v' has already been declared",
        ),
    ] {
        assert_eq!(input(&mut rt, source), value, "{source}");
    }
    // Scripts keep the rules of scripts.
    assert!(rt.eval_script("let a = 1", "script").is_err());
    assert!(rt.eval_script("eval('1'); let a = 1", "script").is_err());
}

#[test]
fn inputs_await_at_their_top_level() {
    let mut rt = runtime();
    for (source, value) in [
        ("await 5", "5"),
        ("const x = await Promise.resolve(6); x", "6"),
        ("x + 1", "7"),
        (
            "let sum = 0; for await (const n of [1, Promise.resolve(2)]) sum += n; sum",
            "3",
        ),
        ("if (await true) { let y = await 8; y } else 9", "8"),
        (
            "await new Promise((_, no) => no(new Error('no')))",
            "rejected Error: no",
        ),
        ("throw await 'thrown'", "rejected thrown"),
        ("await new Promise(() => {})", "pending"),
        ("(async () => await 3)().constructor.name", "Promise"),
        ("await null; this === globalThis", "true"),
        (
            "function g() { return typeof awaited } var awaited = await 1; g()",
            "number",
        ),
        (
            "await undefinedName",
            "rejected ReferenceError: undefinedName is not defined",
        ),
    ] {
        assert_eq!(input(&mut rt, source), value, "{source}");
    }
    let promise = rt.eval_input("Promise.resolve(1)", "input", true).unwrap();
    assert!(matches!(promise, InputValue::Done(Value::Object(_))));
    // `await` stays a name in functions that are not asynchronous, and in scripts.
    assert_eq!(
        input(&mut rt, "(function () { var await = 4; return await })()"),
        "4"
    );
    assert!(rt.eval_script("await 1", "script").is_err());
    rt.eval_script("var await = 1; await + 1", "script")
        .unwrap();
}

#[test]
fn unfinished_inputs_are_told_from_wrong_ones() {
    let mut rt = runtime();
    let whole = r#"
        async function* f(a, { b = [1, 2], ...c } = {}, [d, , e]) { yield* a?.b?.[c] ?? await d; }
        class A extends (class {}) { static #p = 1; get x() { return this.#p } static { new.target } }
        label: for (const [k, v] of Object.entries({ a: 1, 'b': 2n, [`c${1 + 1}`]: /re[/]/g })) {
            if (k in {}) continue label; else break
        }
        do { switch (1) { case 1: { throw 1 } default: } } while (false)
        try { delete f.x } catch { } finally { void 0 }
        const g = async (x) => { await x }, h = ({ a }) => a ? -a : +a, i = `a ${`b ${1}`} c`;
        /* comment */ i.b.c(1, ...[2])[3] = new Date // end
        ;"#;
    rt.check_input(whole, false).unwrap();
    // Cut anywhere between tokens, it is whole or unfinished, but never wrong.
    let mut unfinished = 0;
    for (at, _) in whole.char_indices().filter(|(_, c)| c.is_whitespace()) {
        let part = &whole[..at];
        if let Err(error) = rt.check_input(part, false) {
            unfinished += 1;
            // (A declaration without its value is complete, and wrong.)
            assert!(
                error.is_unfinished(part) || error.message.starts_with("missing initializer"),
                "{error:?} after {part}"
            );
        }
    }
    assert!(unfinished > 100, "{unfinished}");
    for source in [
        "`a",
        "`a ${b} c",
        "/* x",
        "'a\\",
        "(",
        "{ a: 1,",
        "x =>",
        "if (a)",
        "await",
        "a +\n\n",
    ] {
        let error = rt.check_input(source, true).unwrap_err();
        assert!(error.is_unfinished(source), "{source}: {error:?}");
    }
    for source in [
        "'a",
        "/a",
        ")",
        "let a; let a",
        "a b",
        "f(]",
        "1a",
        "}",
        "@",
        "let let = 1\n",
    ] {
        let error = rt.check_input(source, true).unwrap_err();
        assert!(!error.is_unfinished(source), "{source}: {error:?}");
    }
}

#[test]
fn another_thread_interrupts_what_runs() {
    let mut rt = runtime();
    let interrupt = rt.interrupt_handle();
    for endless in [
        "for (;;);",
        "(function f() { Promise.resolve().then(f) })()",
        "await null; for (;;);",
    ] {
        let flag = interrupt.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            flag.store(true, Ordering::Relaxed);
        });
        let result = rt
            .eval_input(endless, "input", true)
            .and_then(|_| rt.run_jobs());
        thread.join().unwrap();
        assert!(matches!(result, Err(JsError::Terminated(_))), "{endless}");
        rt.clear_jobs();
        rt.run_jobs().unwrap();
        assert_eq!(input(&mut rt, "1 + 1"), "2");
    }
}
