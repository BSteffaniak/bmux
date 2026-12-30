//! Modules that the host gives the engine and connects itself.

use bmux_js::{GivenModule, GivenState, Realm, Runtime, RuntimeOptions, Value};

fn runtime(gc_interval: Option<usize>) -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_gc_interval(gc_interval);
    rt
}

fn context(rt: &mut Runtime) -> (Value, Realm) {
    let sandbox = Value::Object(rt.new_object());
    let realm = rt.create_context(&sandbox).unwrap();
    (sandbox, realm)
}

fn give(rt: &mut Runtime, realm: Realm, source: &str) -> GivenModule {
    rt.with_realm(realm, |rt| rt.give_module(source, "given", None))
        .unwrap()
}

/// A module of one export, `v`.
fn synthetic(rt: &mut Runtime, realm: Realm, value: f64) -> GivenModule {
    let steps = rt.create_function("", 0, |_, _, _| Ok(Value::Undefined));
    let module = rt
        .with_realm(realm, |rt| rt.give_synthetic_module(&["v"], "made", &steps))
        .unwrap();
    assert!(rt.set_module_export(module, "v", &Value::Number(value)));
    assert!(!rt.set_module_export(module, "w", &Value::Undefined));
    module
}

fn ran(rt: &mut Runtime, module: GivenModule) {
    assert!(rt.unconnected_module(module).is_none());
    rt.instantiate_module(module).unwrap();
    rt.evaluate_module(module).unwrap();
}

/// What `(module) => code` gives for the namespace.
fn ask(rt: &mut Runtime, namespace: &Value, code: &str) -> String {
    rt.set_global("module", namespace.clone());
    let found = rt.eval_script(code, "ask.js").unwrap();
    rt.set_global("module", Value::Undefined);
    rt.display_value(&found)
}

#[test]
fn modules_of_a_context_live_as_long_as_it() {
    for interval in [None, Some(2048)] {
        let mut rt = runtime(interval);
        let mut namespaces = Vec::new();
        for i in 0..5 {
            let (_, realm) = context(&mut rt);
            let source = "import { v } from 'v'; import * as all from 'v';
                let own = v; globalThis.name = 'n' + v;
                export const see = () => [own, v, all.v, name, typeof Math.max].join();
                await 0; await 0; own++; export { own }";
            let module = give(&mut rt, realm, source);
            assert_eq!(rt.unconnected_module(module), Some(module));
            let made = synthetic(&mut rt, realm, f64::from(i));
            rt.connect_module(module, &[made]);
            ran(&mut rt, module);
            assert!(matches!(rt.module_state(module), GivenState::Evaluated));
            assert!(rt.module_awaits(module) && !rt.module_awaits(made));
            let namespace = rt.module_namespace(module);
            namespaces.push(rt.root_table().root(namespace));
            rt.collect_garbage();
        }
        rt.run_jobs().unwrap();
        for _ in 0..3 {
            for _ in 0..5 {
                let (_, realm) = context(&mut rt);
                let other = give(&mut rt, realm, "export let see = 'other'");
                ran(&mut rt, other);
            }
            rt.collect_garbage();
        }
        for (i, namespace) in namespaces.iter().enumerate() {
            let found = ask(
                &mut rt,
                &namespace.value(),
                "module.see() + ' ' + module.own",
            );
            assert_eq!(found, format!("{},{i},{i},n{i},function {}", i + 1, i + 1));
        }
    }
}

#[test]
fn modules_that_nobody_needs_are_freed() {
    let mut rt = runtime(None);
    let mut after = Vec::new();
    let mut last = 0;
    for _ in 0..20 {
        for i in 0..50 {
            let (_, realm) = context(&mut rt);
            let source = "import { v } from 'v'; export const data = Array(100).fill(v);
                export const see = () => data; export default import.meta; await 0";
            let module = give(&mut rt, realm, source);
            let made = synthetic(&mut rt, realm, f64::from(i));
            rt.connect_module(module, &[made]);
            ran(&mut rt, module);
            last = module.index().max(made.index());
        }
        rt.run_jobs().unwrap();
        // As a host that went back to its loop.
        rt.eval_script("0", "turn.js").unwrap();
        rt.collect_garbage();
        after.push(rt.heap_stats().0);
    }
    let (early, late) = (after[3], after[19]);
    assert!(late <= early + early / 20, "{after:?}");
    assert!(last <= 220, "{last}");
}

#[test]
fn what_a_module_throws_stays() {
    let mut rt = runtime(None);
    let (_sandbox, realm) = context(&mut rt);
    let bad = give(&mut rt, realm, "export const a = 1; throw 'why'");
    let user = give(&mut rt, realm, "import { a } from 'bad'");
    rt.connect_module(user, &[bad]);
    ran(&mut rt, user);
    for module in [bad, user] {
        let GivenState::Failed(error) = rt.module_state(module) else {
            panic!("{:?}", rt.module_state(module));
        };
        assert_eq!(rt.display_value(&error), "why");
    }
    let wrong = give(&mut rt, realm, "import { b } from 'bad'");
    rt.connect_module(wrong, &[bad]);
    assert!(rt.instantiate_module(wrong).is_err());
    assert!(matches!(rt.module_state(wrong), GivenState::Unlinked));
}
