//! What a script-running host needs besides `eval_script`: a module's evaluation promise,
//! `import.meta` properties, what objects are, and terminations that end the job queue.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use bmux_js::host::SettledState;
use bmux_js::inspect::ObjectView;
use bmux_js::module::{ModuleFailure, ModuleHost};
use bmux_js::value::{Termination, Throw};
use bmux_js::{JsError, Realm, Runtime, RuntimeOptions, Value};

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
