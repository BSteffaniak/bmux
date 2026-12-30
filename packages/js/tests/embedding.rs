//! What a script-running host needs besides `eval_script`: a module's evaluation promise,
//! `import.meta` properties, what objects are, and terminations that end the job queue.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use bmux_js::host::SettledState;
use bmux_js::inspect::ObjectView;
use bmux_js::module::{ModuleFailure, ModuleHooks, ModuleHost, RunNow};
use bmux_js::value::{Termination, Throw};
use bmux_js::{JsError, JsResult, Realm, Runtime, RuntimeOptions, Value};

fn runtime() -> Runtime {
    Runtime::new(RuntimeOptions::default())
}

fn state(rt: &Runtime, promise: &Value) -> &'static str {
    match rt.promise_state_of(promise) {
        Some(SettledState::Pending) => "pending",
        Some(SettledState::Fulfilled(_)) => "fulfilled",
        Some(SettledState::Rejected(_)) => "rejected",
        None => "not a promise",
    }
}

#[test]
fn a_started_module_settles_when_its_top_level_await_does() {
    let mut rt = runtime();
    rt.set_rejection_tracking(true);
    let (gate, resolve, _) = rt.new_pending_promise();
    rt.set_global("gate", gate);
    let promise = rt.start_module("await gate;", "main.mjs").unwrap();
    let kept = rt.persist(promise.clone());
    rt.run_jobs().unwrap();
    assert_eq!(state(&rt, &promise), "pending");
    rt.call_function(&resolve, &Value::Undefined, &[]).unwrap();
    rt.run_jobs().unwrap();
    assert_eq!(state(&rt, &rt.persistent_value(kept)), "fulfilled");

    let promise = rt.start_module("throw 1;", "fails.mjs").unwrap();
    assert_eq!(state(&rt, &promise), "rejected");
    // Tracked as rejected before the runtime handled it, then as handled.
    let tracked: Vec<bool> = rt.take_rejections().iter().map(|r| r.handled).collect();
    assert_eq!(tracked, [false, true]);
    assert!(matches!(
        rt.start_module("let", "syntax.mjs"),
        Err(JsError::Syntax(_))
    ));
}

#[test]
fn the_import_meta_hook_adds_properties_and_may_throw() {
    let mut rt = runtime();
    rt.set_import_meta_hook(Some(Rc::new(|rt, meta, name| {
        if name == "bad.mjs" {
            let error = rt.new_error("TypeError", "no meta");
            return Err(Throw::Value(error));
        }
        let key = rt.key("label");
        let value = rt.string_value(&format!("<{name}>"));
        rt.create_data_property(meta, key, value).map(|_| ())
    })));
    rt.eval_module(
        "globalThis.seen = [import.meta.url, import.meta.label, import.meta === import.meta].join()",
        "good.mjs",
    )
    .unwrap();
    let seen = rt.get_global("seen").unwrap();
    assert_eq!(rt.display_value(&seen), "good.mjs,<good.mjs>,true");
    let error = rt.eval_module("import.meta", "bad.mjs").unwrap_err();
    assert_eq!(error.to_string(), "Uncaught TypeError: no meta");
}

#[test]
fn object_views_run_no_script() {
    let mut rt = runtime();
    let mut view = |source: &str| {
        let value = rt.eval_script(source, "view.js").unwrap();
        rt.object_view(&value)
    };
    assert!(view("1").is_none());
    assert!(matches!(
        view("[1,,3]"),
        Some(ObjectView::Array { length: 3 })
    ));
    assert!(matches!(
        view("(class A {})"),
        Some(ObjectView::Function { class: true, .. })
    ));
    assert!(matches!(
        view("(async function* () {})"),
        Some(ObjectView::Function {
            class: false,
            generator: true,
            asynchronous: true,
            native: false
        })
    ));
    assert!(matches!(
        view("new Proxy([], { get() { throw 1 }, getPrototypeOf() { throw 2 } })"),
        Some(ObjectView::Proxy(Some(_)))
    ));
    assert!(matches!(
        view("const r = Proxy.revocable({}, {}); r.revoke(); r.proxy"),
        Some(ObjectView::Proxy(None))
    ));
    let Some(ObjectView::Map(entries)) =
        view("const m = new Map([[1, 2], [3, 4], [5, 6]]); m.delete(3); m")
    else {
        panic!("a map");
    };
    assert_eq!(entries.len(), 2);
    let Some(ObjectView::CollectionIterator {
        set: false,
        pairs: true,
        entries,
    }) = view("const it = m.entries(); it.next(); it")
    else {
        panic!("a map iterator");
    };
    assert!(matches!(
        entries[..],
        [(Value::Number(5.0), Value::Number(6.0))]
    ));
    // Looking did not advance it.
    assert!(matches!(
        view("[...it].length === 1 && new Boolean(true)"),
        Some(ObjectView::Boxed(Value::Bool(true)))
    ));
}

#[test]
fn a_termination_in_a_thenable_ends_the_job_queue() {
    let mut rt = runtime();
    let global = rt.global_object();
    rt.define_function(global, "stop", 0, |_, _, _| {
        Err(Throw::Terminate(Termination::Interrupted))
    });
    rt.eval_script(
        "globalThis.after = false;
         Promise.resolve().then(() => ({ then() { stop() } }));
         Promise.resolve().then(() => 0).then(() => 0).then(() => 0).then(() => { after = true });",
        "stop.js",
    )
    .unwrap();
    assert!(matches!(
        rt.run_jobs(),
        Err(JsError::Terminated(Termination::Interrupted))
    ));
    let after = rt.get_global("after").unwrap();
    assert!(matches!(after, Value::Bool(false)));
}

#[test]
fn a_module_whose_dependency_is_missing_fails_every_time() {
    let mut rt = runtime();
    let there = std::rc::Rc::new(std::cell::Cell::new(false));
    let missing = std::rc::Rc::clone(&there);
    rt.set_module_loader(Box::new(move |specifier, _| match specifier {
        "a" => Ok((
            "a".to_string(),
            "import 'b'; import { x } from 'c'; globalThis.x = x;".to_string(),
        )),
        "b" => Ok(("b".to_string(), "import 'a';".to_string())),
        "c" if missing.get() => Ok(("c".to_string(), "export const x = 1;".to_string())),
        _ => Err(format!("no module {specifier}")),
    }));
    let source = "globalThis.failures = 0;
        for (const name of ['a', 'a', 'b']) await import(name).catch(() => { failures++; });";
    rt.eval_module(source, "main").unwrap();
    let failures = rt.get_global("failures").unwrap();
    assert!(matches!(failures, Value::Number(3.0)), "{failures:?}");
    there.set(true);
    rt.eval_module("await import('a');", "again").unwrap();
    let x = rt.get_global("x").unwrap();
    assert!(matches!(x, Value::Number(1.0)), "{x:?}");
}

struct Files {
    there: Rc<Cell<bool>>,
    fetched: Rc<RefCell<Vec<String>>>,
}

impl ModuleHost for Files {
    fn resolve(&mut self, _: Realm, name: &str, referrer: &str) -> Result<String, ModuleFailure> {
        if name == "nowhere" {
            return Err(ModuleFailure {
                class: "Error",
                message: format!("no {name} for {referrer}"),
                code: Some("ERR_NOWHERE"),
            });
        }
        Ok(name.trim_start_matches("./").to_string())
    }

    fn check(
        &mut self,
        name: &str,
        attributes: &[(Rc<str>, Rc<str>)],
        referrer: &str,
    ) -> Result<(), ModuleFailure> {
        let all = attributes.iter();
        let all: Vec<_> = all.map(|(key, value)| format!("{key}={value}")).collect();
        let all = all.join("&");
        self.fetched
            .borrow_mut()
            .push(format!("{referrer} -> {name}?{all}"));
        Ok(())
    }

    fn fetch(&mut self, _: Realm, name: &str, _: &str) -> Result<String, ModuleFailure> {
        self.fetched.borrow_mut().push(name.to_string());
        match name {
            "a" => Ok("import './b'; import { c } from 'c'; export const a = c;".to_string()),
            "b" => Ok("import './a'; import './c'; import './main';".to_string()),
            "c" if self.there.get() => Ok("export const c = 1;".to_string()),
            _ => Err(ModuleFailure {
                class: "SyntaxError",
                message: format!("no {name}"),
                code: None,
            }),
        }
    }
}

#[test]
fn a_module_host_reads_each_module_once() {
    let mut rt = runtime();
    let there = Rc::new(Cell::new(false));
    let fetched = Rc::new(RefCell::new(Vec::new()));
    rt.set_module_host(Box::new(Files {
        there: Rc::clone(&there),
        fetched: Rc::clone(&fetched),
    }));
    let global = |rt: &mut Runtime, name: &str| {
        let value = rt.get_global(name).unwrap();
        rt.display_value(&value)
    };
    let source = "globalThis.errors = [];
        for (const name of ['nowhere', 'a']) {
            await import(name).catch((e) => errors.push(e.name, e.message, e.code));
        }
        errors = errors.join();";
    rt.eval_module(source, "main").unwrap();
    assert_eq!(
        global(&mut rt, "errors"),
        "Error,no nowhere for main,ERR_NOWHERE,SyntaxError,no c,"
    );
    assert_eq!(fetched.take(), ["a", "b", "c"]);
    // What failed is read again, and what loads is not.
    there.set(true);
    let source = "globalThis.a = (await import('a')).a + (await import('./a')).a;";
    rt.eval_module(source, "again").unwrap();
    assert_eq!(global(&mut rt, "a"), "2");
    assert_eq!(fetched.take(), ["a", "b", "c"]);
}

#[test]
fn a_module_host_is_asked_about_attributes() {
    let mut rt = runtime();
    let fetched = Rc::new(RefCell::new(Vec::new()));
    rt.set_module_host(Box::new(Files {
        there: Rc::new(Cell::new(true)),
        fetched: Rc::clone(&fetched),
    }));
    let source = "import { c } from 'c' with { type: 'x', 'a b': 'y', };
        import * as same from 'c'\nwith { 'type': 'x', 'a b': 'y' };
        import 'c' with {};";
    let source = format!(
        "{source} export * from 'c' with {{ if: 'z' }};
         await import('c', {{ with: {{ get type() {{ return 'd'; }}, 1: '', [Symbol()]: 1 }} }});
         globalThis.errors = [];
         for (const options of [null, 1, {{ with: null }}, {{ with: {{ a: 1 }} }}]) {{
             await import('c', options).catch((e) => errors.push(e.name, e.message));
         }}
         await import('c', {{}});
         errors = errors.join('; ');"
    );
    rt.eval_module(&source, "main").unwrap();
    let expected = [
        "main -> c?type=x&a b=y",
        "c",
        "main -> c?if=z",
        "main -> c?1=&type=d",
    ];
    assert_eq!(fetched.take(), expected);
    let errors = rt.get_global("errors").unwrap();
    assert_eq!(
        rt.display_value(&errors),
        "TypeError; The second argument to import() must be an object; \
         TypeError; The second argument to import() must be an object; \
         TypeError; The 'with' option must be an object; \
         TypeError; Import attribute value must be a string"
    );
    for source in [
        "import 'c' with { a: 'b', 'a': 'c' };",
        "import 'c' with { a: 1 };",
        "import 'c' with { 1: 'a' };",
        "import 'c'\nwith ({}) {}",
    ] {
        let result = rt.eval_module(source, source);
        assert!(matches!(result, Err(JsError::Syntax(_))), "{source}");
    }
}

#[test]
fn a_deadline_ends_jobs_that_queue_each_other() {
    let mut rt = runtime();
    let deadline = std::time::Duration::from_millis(20);
    rt.set_deadline(Some(std::time::Instant::now() + deadline));
    rt.eval_script("(function f() { Promise.resolve().then(f); })()", "a")
        .unwrap();
    assert!(matches!(
        rt.run_jobs(),
        Err(JsError::Terminated(Termination::Interrupted))
    ));
}

#[test]
fn a_function_is_compiled_from_its_body() {
    let mut rt = runtime();
    let source = "#!/usr/bin/env node\nlet kept = a;\nreturn { sum: a + b, at: new Error('x').stack, \
                  arity: arguments.length, inner() { throw new Error(kept); } };";
    let f = rt
        .compile_function(source, &["a", "b"], "/dir/file.js")
        .unwrap();
    let kept = rt.persist(f.clone());
    let args = [Value::Number(1.0), Value::Number(2.0), Value::Null];
    let result = rt.call_function(&f, &Value::Undefined, &args).unwrap();
    rt.set_global("f", rt.persistent_value(kept));
    rt.set_global("r", result);
    let text = "let inner; try { r.inner(); } catch (e) { inner = e.stack; }
        [r.sum, r.arity, f.name, f.length, r.at, inner].join('|')";
    let text = rt.eval_script(text, "check.js").unwrap();
    assert_eq!(
        rt.display_value(&text),
        "3|3||2|Error: x\n    at /dir/file.js:3:26|Error: 1\n    at inner \
         (/dir/file.js:3:89)\n    at check.js:1:20"
    );
    // What a body cannot contain, and where it says so.
    for (source, offset) in [
        ("let a;", 4),
        ("x;\nimport 'a';", 3),
        ("await 1;", 6),
        ("}", 0),
        ("} function g() {", 0),
    ] {
        match rt.compile_function(source, &["a"], "bad.js") {
            Err(JsError::Syntax(error)) => assert_eq!(error.offset, offset, "{source}"),
            other => panic!("{source}: {other:?}"),
        }
    }
    // It is no code from a string to a hook that forbids that.
    rt.set_compile_hook(Some(Rc::new(|rt, _| {
        let error = rt.new_error("EvalError", "forbidden");
        Err(Throw::Value(error))
    })));
    assert!(rt.compile_function("eval; return 1;", &[], "a.js").is_ok());
}

#[test]
fn hidden_scripts_are_not_in_stack_traces() {
    let mut rt = runtime();
    rt.hide_in_stacks("inner.js");
    rt.eval_script("function call(f) { return f(); }", "inner.js")
        .unwrap();
    let stack = rt
        .eval_script(
            "call(function g() { return new Error('x').stack; })",
            "outer.js",
        )
        .unwrap();
    assert_eq!(
        rt.display_value(&stack),
        "Error: x\n    at g (outer.js:1:28)\n    at outer.js:1:1"
    );
}

#[test]
fn stack_traces_can_be_of_the_source_that_code_was_made_from() {
    let source: Arc<str> = "\n\n  <x/>".into();
    let mut rt = runtime();
    rt.set_code_origin(move |name, offset| {
        (name == "made.js" && offset > 0).then(|| (Arc::clone(&source), 4))
    });
    let mut stack = |name| {
        let stack = rt.eval_script("0, new Error('x').stack", name).unwrap();
        rt.display_value(&stack)
    };
    assert_eq!(stack("made.js"), "Error: x\n    at made.js:3:3");
    assert_eq!(stack("other.js"), "Error: x\n    at other.js:1:4");
}

/// Gives each module's own importers what they ask for.
struct Narrow(Rc<RefCell<Vec<String>>>);

impl ModuleHost for Narrow {
    fn resolve(&mut self, _: Realm, name: &str, _: &str) -> Result<String, ModuleFailure> {
        Ok(name.to_string())
    }

    fn narrow(&mut self, name: String, names: &[String]) -> String {
        self.0
            .borrow_mut()
            .push(format!("{name}: {}", names.join(" ")));
        if names.iter().any(|name| name == "b") || name != "all" {
            return name;
        }
        "some".to_string()
    }

    fn fetch(&mut self, _: Realm, name: &str, _: &str) -> Result<String, ModuleFailure> {
        Ok(match name {
            "all" => "export const a = 1, b = 2; export default 3;",
            "some" => "export const a = 'some'; export default 'other';",
            "again" => "export { a as x } from 'all'; export { b } from 'all'; import 'all';",
            "star" => "export * from 'all'; import { a } from 'all'; globalThis.star = a;",
            _ => {
                "import d, { a } from 'all'; import * as all from 'again'; \
                  import { a as whole } from 'star'; import 'all'; \
                  globalThis.found = [d, a, all.x, all.b, whole, star].join();"
            }
        }
        .to_string())
    }
}

#[test]
fn a_module_host_hears_which_names_are_imported() {
    let mut rt = runtime();
    let asked = Rc::new(RefCell::new(Vec::new()));
    rt.set_module_host(Box::new(Narrow(Rc::clone(&asked))));
    rt.eval_module("await import('main'); await import('all');", "first")
        .unwrap();
    let found = rt.get_global("found").unwrap();
    assert_eq!(rt.display_value(&found), "other,some,1,2,1,1");
    // Not for what can ask for all.
    assert_eq!(asked.take(), ["all: default a", "all: a b", "star: a"]);
}

/// Modules by name; `run(name)` in scripts runs one at once.
struct Sources(std::collections::BTreeMap<&'static str, &'static str>);

impl ModuleHost for Sources {
    fn resolve(&mut self, _: Realm, name: &str, _: &str) -> Result<String, ModuleFailure> {
        Ok(name.to_string())
    }

    fn fetch(&mut self, _: Realm, name: &str, _: &str) -> Result<String, ModuleFailure> {
        self.0
            .get(name)
            .map(ToString::to_string)
            .ok_or(ModuleFailure {
                class: "Error",
                message: format!("no {name}"),
                code: None,
            })
    }
}

#[test]
fn a_module_runs_at_once_for_a_native_function() {
    let mut rt = runtime();
    // Collecting often finds what is not rooted.
    rt.set_gc_interval(Some(256));
    rt.set_module_host(Box::new(Sources(
        [
            ("a", "import { log } from 'log'; log('a'); export let x = 1; x++;"),
            ("log", "export const log = (t) => { globalThis.text = (globalThis.text ?? '') + t + ' '; };"),
            ("waits", "import 'a'; import 'deep';"),
            ("deep", "await 1; text += 'never ';"),
            ("cyclic", "import 'main'; text += 'never ';"),
            ("throws", "globalThis.count = (globalThis.count ?? 0) + 1; throw new RangeError('thrown');"),
            ("needs-throws", "import 'throws'; text += 'never ';"),
            ("broken", "let let;"),
            ("nested", "run('a'); text += run('main') + ' ' + run('cyclic') + ' '; run('later');"),
            ("later", "import { log } from 'log'; log('later');"),
            ("gone", "import 'nowhere';"),
        ]
        .into(),
    )));
    let run = rt.create_function("run", 1, |rt, _, args| {
        let name = rt.display_value(&args[0]);
        let text = match rt.run_module_now(&name, "main") {
            Ok(RunNow::Done(namespace)) => return Ok(namespace),
            Ok(RunNow::Waits(module)) => format!("{module} waits"),
            Ok(RunNow::Running { module, importer }) => format!("{module} runs, from {importer:?}"),
            Err(JsError::Thrown { message, .. }) => message,
            Err(JsError::Syntax(_)) => "syntax".to_string(),
            Err(JsError::Terminated(why)) => return Err(Throw::Terminate(why)),
        };
        Ok(rt.string_value(&text))
    });
    rt.set_global("run", run);
    let main = "import { log } from 'log'; import 'nested'; import 'later'; log('main');
        const a = run('a');
        log(a.x + ',' + (a === run('a')) + ',' + (await import('a') === a));
        for (const name of ['waits', 'throws', 'throws', 'needs-throws', 'broken', 'gone']) log(run(name));
        await import('deep');
        log(run('waits')); log(count);";
    rt.eval_module(main, "main").unwrap();
    let text = rt.get_global("text").unwrap();
    assert_eq!(
        rt.display_value(&text),
        "a main runs, from None main runs, from Some(\"cyclic\") later main 2,true,true deep waits \
         RangeError: thrown RangeError: thrown RangeError: thrown syntax \
         Error: no nowhere never deep waits 1 "
    );
    assert!(rt.take_rejections().is_empty());
}

/// The object a host sets goes along with all that the code of the time starts, and with
/// nothing else.
#[test]
fn an_async_context_goes_along_with_what_it_starts() {
    let mut rt = runtime();
    let global = rt.global_object();
    rt.define_function(global, "context", 0, |rt, _, _| Ok(rt.async_context()));
    rt.define_function(global, "enter", 1, |rt, _, args| {
        Ok(rt.set_async_context(&args[0]))
    });
    rt.eval_script(
        r#"
        var log = [];
        const note = (what) => log.push(`${what} ${context()?.name ?? "none"}`);
        const within = (name, run) => {
            const former = enter({ name });
            try { return run(); } finally { enter(former); }
        };
        const gate = Promise.withResolvers(), settled = Promise.resolve();
        within("a", () => {
            gate.promise.then(() => note("then"));
            settled.then(() => note("settled"));
            Promise.resolve({ then(done) { note("thenable"); done(); } });
        });
        gate.promise.then(() => note("outside"));
        within("b", async () => {
            await gate.promise;
            note("await");
            await null;
            note("again");
            enter({ name: "c" });
            await null;
            note("changed");
        });
        within("d", () => gate.resolve());
        note("now");
        const garbage = () => { for (let i = 0; i < 1e4; i++) ({ i }); };
        within("kept", () => settled.then(garbage).then(garbage).then(() => note("after garbage")));
        "#,
        "context.js",
    )
    .unwrap();
    rt.set_gc_interval(Some(1024));
    rt.run_jobs().unwrap();
    assert!(rt.async_context().is_undefined());
    let log = rt.eval_script("log.join()", "log.js").unwrap();
    assert_eq!(
        rt.display_value(&log),
        "now none,settled a,thenable a,then a,outside none,await b,again b,changed c,\
         after garbage kept"
    );
}

/// What cleans up after the dead runs in no context, whatever ran when they were collected.
#[test]
fn finalizers_run_in_no_async_context() {
    let mut rt = runtime();
    let global = rt.global_object();
    rt.define_function(global, "context", 0, |rt, _, _| Ok(rt.async_context()));
    rt.eval_script(
        "var seen = [];
         const registry = new FinalizationRegistry(() => seen.push(context() === undefined));
         (() => { for (let i = 0; i < 3; i++) registry.register({}, i); })();",
        "registry.js",
    )
    .unwrap();
    let context = Value::Object(rt.new_object());
    let kept = rt.persist(context.clone());
    rt.set_async_context(&context);
    rt.collect_garbage();
    rt.run_jobs().unwrap();
    assert_eq!(
        rt.async_context().as_object(),
        rt.persistent_value(kept).as_object()
    );
    rt.set_async_context(&Value::Undefined);
    let seen = rt.eval_script("seen.length > 0 && seen.every(Boolean)", "seen.js");
    assert_eq!(rt.display_value(&seen.unwrap()), "true");
}

/// A rejection says which context it happened in.
#[test]
fn rejections_have_their_async_context() {
    let mut rt = runtime();
    rt.set_rejection_tracking(true);
    let context = Value::Object(rt.new_object());
    let kept = rt.persist(context.clone());
    rt.set_async_context(&context);
    rt.eval_script("Promise.reject(1)", "in.js").unwrap();
    rt.set_async_context(&Value::Undefined);
    rt.eval_script("Promise.reject(2)", "out.js").unwrap();
    let rejections = rt.take_rejections();
    assert_eq!(rejections.len(), 2);
    assert_eq!(
        rejections[0].context.as_object(),
        rt.persistent_value(kept).as_object()
    );
    assert!(rejections[1].context.is_undefined());
}

/// Hooks that run the waiting jobs while the source of `inner` is asked for.
struct Busy;

impl ModuleHooks for Busy {
    fn resolve(
        &self,
        _: &mut Runtime,
        specifier: &str,
        _: &[(Rc<str>, Rc<str>)],
        _: &str,
    ) -> JsResult<(String, String)> {
        Ok((specifier.to_string(), String::new()))
    }

    fn fetch(&self, rt: &mut Runtime, name: &str, _: &str) -> JsResult<String> {
        if name == "outer" {
            return Ok("import { a } from 'inner'; export const b = a;".to_string());
        }
        rt.run_jobs_raw()?;
        Ok("export const a = 1;".to_string())
    }
}

/// An import that a hook lets begin cannot link what waits for that hook.
#[test]
fn a_module_that_is_being_loaded_is_not_linked() {
    let mut rt = runtime();
    rt.set_module_hooks(Some(Rc::new(Busy)));
    let code = "const seen = [];
        import('outer').then((all) => seen.push(all.b));
        import('outer').catch((error) => seen.push(error.message));";
    rt.eval_script(code, "main.js").unwrap();
    rt.run_jobs().unwrap();
    let seen = rt.eval_script("seen.join()", "seen.js").unwrap();
    assert_eq!(
        rt.display_value(&seen),
        "module 'outer' is still being loaded,1"
    );
}
