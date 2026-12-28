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
