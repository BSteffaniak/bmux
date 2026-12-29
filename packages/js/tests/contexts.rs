//! Contexts: realms whose global object shows another object (see `runtime::context`).

use std::cell::RefCell;
use std::rc::Rc;

use bmux_js::{JsError, Runtime, RuntimeOptions, Throw, Value};

/// Runs `contexts.js` and returns what it prints.
fn printed(options: RuntimeOptions, gc_interval: Option<usize>) -> String {
    let mut rt = Runtime::new(options);
    rt.set_gc_interval(gc_interval);
    let global = rt.global_object();
    let lines = Rc::new(RefCell::new(String::new()));
    let out = Rc::clone(&lines);
    rt.define_function(global, "print", 1, move |rt, _, args| {
        let line = rt.display_value(&args[0]);
        out.borrow_mut().push_str(&line);
        out.borrow_mut().push('\n');
        Ok(Value::Undefined)
    });
    rt.define_function(global, "create", 1, |rt, _, args| {
        let realm = rt.create_context(&args[0]).expect("an object");
        Ok(Value::from(realm.index()))
    });
    rt.define_function(global, "run_in", 2, |rt, _, args| {
        let index = rt.to_uint32(&args[0])?;
        let source = rt.display_value(&args[1]);
        let realm = bmux_js::Realm::from_index(index);
        rt.with_realm(realm, |rt| rt.eval_script(&source, "case.js"))
            .map_err(|error| match error {
                JsError::Thrown { value, .. } => Throw::Value(value),
                error => panic!("{error}"),
            })
    });
    let tools = "const realms = new Map();
        const context = (o = {}) => (realms.set(o, create(o)), o);
        const evaluate = (c, text) => run_in(realms.get(c), text);";
    rt.eval_script(tools, "tools.js").unwrap();
    rt.eval_script(include_str!("contexts.js"), "contexts.js")
        .unwrap();
    drop(rt);
    Rc::try_unwrap(lines).unwrap().into_inner()
}

#[test]
fn scripts_see_what_they_see_in_node() {
    let found = printed(RuntimeOptions::default(), None);
    for (found, expected) in found.lines().zip(include_str!("contexts.out").lines()) {
        assert_eq!(found, expected);
    }
    assert_eq!(found, include_str!("contexts.out"));
}

#[test]
fn contexts_survive_a_collector_that_runs_all_the_time() {
    assert_eq!(
        printed(RuntimeOptions::default(), Some(4096)),
        include_str!("contexts.out")
    );
}

#[test]
fn what_is_no_object_has_no_context() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    assert!(rt.create_context(&Value::Undefined).is_none());
}

/// What each of `cases` gives in a context, each in one of its own that `sandbox` makes.
fn outcomes(rt: &mut Runtime, sandbox: &str, cases: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for case in cases {
        let object = rt.eval_script(sandbox, "sandbox.js").unwrap();
        let realm = rt.create_context(&object).expect("an object");
        let made = rt.realm_global(realm);
        rt.set_global("made", Value::Object(made));
        rt.eval_script("if (globalThis.link) link(made)", "link.js")
            .unwrap();
        let value = rt.with_realm(realm, |rt| rt.eval_script(case, "case.js"));
        found.push(match value {
            Ok(value) => rt.display_value(&value),
            Err(JsError::Thrown { message, .. }) => message,
            Err(error) => format!("{error}"),
        });
    }
    found
}

const TOO_DEEP: &str = "RangeError: Maximum call stack size exceeded";

/// A proxy may be on the prototype chain of its own target.
#[test]
fn chains_without_an_end_are_errors() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let cyclic = "(() => {
        const target = {}, proxy = new Proxy(target, {});
        Object.setPrototypeOf(target, proxy);
        return proxy;
    })()";
    let cases = [
        "x",
        "typeof x",
        "x = 1",
        "'x' in globalThis",
        "var y = 2; y",
        "try { x } catch { 'goes on' }",
    ];
    let found = outcomes(&mut rt, cyclic, &cases);
    assert_eq!(found[..5], [TOO_DEEP; 5]);
    assert_eq!(found[5], "goes on");
}

/// What handlers do while they are asked for their trap: have one at the fourth look, take
/// themselves off the chain (their target is still asked, as by `[[Get]]`), make it longer each
/// time.
#[test]
fn handlers_may_change_the_chain_that_is_walked() {
    for interval in [None, Some(4096)] {
        let mut rt = Runtime::new(RuntimeOptions::default());
        rt.set_gc_interval(interval);
        let late = "(() => {
            let looks = 0;
            const target = {};
            const proxy = new Proxy(target, { get get() { return ++looks > 3 ? () => 'late' : undefined; } });
            return Object.setPrototypeOf(target, proxy) && proxy;
        })()";
        assert_eq!(outcomes(&mut rt, late, &["x"]), ["late"]);
        let revoked = "(() => {
            const { proxy, revoke } = Proxy.revocable({ x: 'was here' }, { get get() { revoke(); return undefined; } });
            return proxy;
        })()";
        assert_eq!(outcomes(&mut rt, revoked, &["x"]), ["was here"]);
    }
    let mut rt = Runtime::new(RuntimeOptions::default());
    let growing = "(() => {
        const more = () => {
            const target = {};
            return new Proxy(target, { get get() { Object.setPrototypeOf(target, more()); } });
        };
        return more();
    })()";
    assert_eq!(outcomes(&mut rt, growing, &["x"]), [TOO_DEEP]);
}

/// The limits of a script hold in the walk itself, where no script runs.
#[test]
fn limits_hold_while_a_sandbox_is_searched() {
    let options = RuntimeOptions {
        max_steps: Some(5_000),
        ..RuntimeOptions::default()
    };
    let mut rt = Runtime::new(options);
    let object = rt
        .eval_script(
            "const target = {}, proxy = new Proxy(target, {}); Object.setPrototypeOf(target, proxy); proxy",
            "sandbox.js",
        )
        .unwrap();
    let realm = rt.create_context(&object).unwrap();
    let error = rt
        .with_realm(realm, |rt| rt.eval_script("x", "case.js"))
        .unwrap_err();
    assert!(!matches!(error, JsError::Thrown { .. }), "{error}");
}

/// Sandboxes whose prototype is a global object: their own (nothing is found twice, as in Node),
/// or that of another whose prototype is theirs. Node gives the same.
#[test]
fn global_objects_may_be_on_the_chain_of_sandboxes() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(
        "let sandbox; globalThis.link = (global) => Object.setPrototypeOf(sandbox, global);",
        "link.js",
    )
    .unwrap();
    let cases = [
        "typeof zz",
        "zz = 1; zz",
        "'q' in globalThis",
        "Array.isArray([])",
        "var y = 2; y",
    ];
    assert_eq!(
        outcomes(&mut rt, "sandbox = {}", &cases),
        ["undefined", "1", "false", "true", "2"]
    );
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.eval_script(
        "const sandboxes = [{}, {}], globals = []; let next = 0;
         globalThis.link = (global) => {
             if (globals.push(global) < 2) return;
             Object.setPrototypeOf(sandboxes[0], globals[1]);
             Object.setPrototypeOf(sandboxes[1], globals[0]);
         };",
        "link.js",
    )
    .unwrap();
    let cases = [
        "1",
        "[typeof x, x = 1, x, 'q' in globalThis, Array.isArray([])].join()",
    ];
    let found = outcomes(&mut rt, "sandboxes[next++]", &cases);
    assert_eq!(found, ["1", "undefined,1,1,false,true"]);
}
