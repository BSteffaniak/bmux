//! `using`, `await using` and the disposable stacks (ES2026).
//!
//! `using_cases.txt` holds scripts and what they print, as Node 24 prints it: `### name`, the
//! script, `---` and the lines.

use bmux_js::{JsError, Runtime, RuntimeOptions};

/// What the cases use: `log`, resources that log (`r`, `ar` asynchronous, `bad` throwing),
/// `show` for nested errors, and `ticks`, which counts the turns of the job queue.
const PRELUDE: &str = r#"
const lines = [];
const log = (...a) => { lines.push(a.map(String).join(" ")); };
const r = (name) => ({ name, [Symbol.dispose]() { log("dispose", name); } });
const bad = (name) => ({ name, [Symbol.dispose]() { log("dispose", name); throw new Error(name); } });
const ar = (name, waits = 0) => ({
  name,
  async [Symbol.asyncDispose]() {
    log("start", name);
    for (let i = 0; i < waits; i++) await 0;
    log("end", name);
  },
});
const show = (e) => e instanceof SuppressedError ? `(${show(e.error)} over ${show(e.suppressed)})` : String(e);
const ticks = () => {
  let n = 0, on = true;
  (async () => { while (on && n < 99) { n++; await 0; } })();
  return () => { on = false; return n; };
};
"#;

/// Runs `script` in an async function after the prelude; what it logged.
fn run(rt: &mut Runtime, script: &str) -> String {
    let source = format!(
        "var out; (async () => {{\n{PRELUDE}\ntry {{\nawait (async () => {{\n{script}\n}})();\n}} \
         catch (e) {{ log(\"uncaught\", e); }}\nout = lines.join(\"\\n\");\n}})();"
    );
    let out = rt
        .eval_script(&source, "case.js")
        .and_then(|_| rt.run_jobs())
        .and_then(|()| rt.eval_script("out", "out.js"));
    match out {
        Ok(v) => rt.display_value(&v),
        Err(e) => format!("error: {e}"),
    }
}

#[test]
fn scopes_and_stacks_dispose_as_in_node() {
    let mut failed = Vec::new();
    let cases = include_str!("using_cases.txt").replace("\r\n", "\n");
    let mut count = 0;
    for case in cases.split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').expect("a name");
        let (script, expected) = rest.split_once("\n---\n").expect("a result");
        let got = run(&mut Runtime::new(RuntimeOptions::default()), script);
        count += 1;
        if got.trim_end() != expected.trim_end() {
            failed.push(format!("{name}:\n{got}\n--- not\n{expected}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert!(count > 70, "{count} cases");
}

/// A collection at every opportunity: resources, their methods and the errors so far stay
/// alive while the disposals of others run and are waited for.
#[test]
fn resources_survive_collections() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let script = r#"
const churn = () => { let a = []; for (let i = 0; i < 60000; i++) a.push({ i }); return a.length; };
const s = new AsyncDisposableStack(), sync = new DisposableStack();
{
  await using a = { [Symbol.asyncDispose]: (() => { const n = [1]; return async () => { churn(); await 0; log("a", n[0]); }; })() };
  for (let i = 0; i < 3; i++) {
    const own = { text: "own" + i, [Symbol.dispose]() { delete this[Symbol.dispose]; churn(); log(this.text); throw { text: "error" + i }; } };
    s.use(own); sync.use({ __proto__: own });
  }
  churn();
}
const texts = (e) => e instanceof SuppressedError ? texts(e.error) + " " + texts(e.suppressed) : e.text;
try { sync.dispose(); } catch (e) { churn(); log(texts(e)); }
try { await s.disposeAsync(); } catch (e) { churn(); log(texts(e)); }
"#;
    assert_eq!(
        run(&mut rt, script),
        "a 1\nown2\nown1\nown0\nerror0 error1 error2\nown2\nown1\nown0\nerror0 error1 error2"
    );
}

/// What stops a script is no error: no disposal runs after it, and none hides it.
#[test]
fn a_stopped_script_disposes_of_nothing() {
    let bounded = || {
        Runtime::new(RuntimeOptions {
            max_steps: Some(100_000),
            ..RuntimeOptions::default()
        })
    };
    for script in [
        "var log = []; { using a = { [Symbol.dispose]() { log.push('disposed'); } }; for (;;) ; }",
        "var log = []; { using a = { [Symbol.dispose]() { log.push('disposed'); } }; \
         using b = { [Symbol.dispose]() { for (;;) ; } }; }",
        "var log = []; { const s = new DisposableStack(); s.defer(() => log.push('disposed')); \
         s.defer(() => { for (;;) ; }); s.dispose(); }",
    ] {
        let mut rt = bounded();
        let stopped = rt.eval_script(script, "stopped.js");
        assert!(matches!(stopped, Err(JsError::Terminated(_))), "{script}");
        rt.set_step_budget(None);
        let log = rt.eval_script("log.length", "log.js").unwrap();
        assert_eq!(rt.display_value(&log), "0", "{script}");
    }
}

/// Disposing of many resources counts as work, though each does next to nothing.
#[test]
fn a_long_disposal_can_be_stopped() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(
        "var s = new DisposableStack(); for (let i = 0; i < 1e4; i++) s.defer(Math.abs);",
        "many.js",
    )
    .unwrap();
    rt.set_step_budget(Some(1000));
    let stopped = rt.eval_script("s.dispose()", "dispose.js");
    assert!(matches!(stopped, Err(JsError::Terminated(_))));
}

/// Modules take `using` at their top level; `await using` there makes them wait.
#[test]
fn modules_dispose_when_they_end() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script("var log = [];", "log.js").unwrap();
    rt.eval_module(
        "using a = { x: 1, [Symbol.dispose]() { log.push('a'); } };
         await using b = { async [Symbol.asyncDispose]() { await 0; log.push('b'); } };
         export { a };
         export const read = () => a.x;
         log.push('body', read());",
        "main.mjs",
    )
    .unwrap();
    rt.run_jobs().unwrap();
    let log = rt.eval_script("log.join()", "log.js").unwrap();
    assert_eq!(rt.display_value(&log), "body,1,b,a");
    let failed = rt.eval_module(
        "using a = { [Symbol.dispose]() { throw new Error('late'); } };",
        "fails.mjs",
    );
    assert!(failed.unwrap_err().to_string().contains("late"));
}
