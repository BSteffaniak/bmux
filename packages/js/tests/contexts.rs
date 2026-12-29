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

/// A runtime with `context(sandbox)`, `run(sandbox, script)` and `gc()`.
fn with_contexts(gc_interval: Option<usize>) -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_gc_interval(gc_interval);
    let global = rt.global_object();
    rt.define_function(global, "context", 1, |rt, _, args| {
        rt.create_context(&args[0]).expect("an object");
        Ok(args[0].clone())
    });
    rt.define_function(global, "run", 2, |rt, _, args| {
        let realm = rt.context_of(&args[0]).expect("a context");
        let source = rt.display_value(&args[1]);
        rt.with_realm(realm, |rt| rt.eval_script(&source, "case.js"))
            .map_err(|error| panic!("{error}"))
    });
    rt.define_function(global, "gc", 0, |rt, _, _| {
        rt.collect_garbage();
        Ok(Value::Undefined)
    });
    rt
}

/// Each function returns something of a context whose sandbox is garbage, and what to do with it
/// later.
const NEEDED: &str = r#"
const strange = "globalThis.name = 'mine'; ";
const cases = {
    "a function": () => [run(context({}), strange + "() => [name, typeof Math.max, [] instanceof Array, `t`].join()"), (f) => f()],
    "a built-in one": () => [run(context({}), strange + "Function"), (f) => f("return name")()],
    "one not made yet": () => [run(context({}), strange + "Object.setPrototypeOf(Math, null)"), (math) => math.max.constructor("return name")()],
    "a generator": () => [run(context({}), strange + "const g = (function* () { yield 1; yield name; })(); g.next(); g"), (g) => g.next().value],
    "an object": () => [run(context({}), strange + "({})"), (o) => o.constructor.constructor("return name")()],
    "its global object": () => [run(context({}), strange + "this"), (g) => g.name + g.Array.name],
    "an error": () => [run(context({}), strange + "try { null.x } catch (error) { error }"), (e) => typeof e.stack + e.constructor.constructor("return name")()],
    "a template": () => [run(context({}), "const same = () => ((s) => s)`x`; same(); same"), (same) => String(same() === same())],
    "a class with a lexical name": () => [run(context({}), "let kept = { n: 'kept' }; class A { m() { return kept.n; } } A"), (A) => new A().m()],
    "the sandbox": () => { const c = context({}); run(c, strange + "let lexical = 'lexical'"); return [c, (c) => run(c, "name + lexical")]; },
    "a weak map": () => { const c = context({}), key = {}; const map = new WeakMap([[key, run(c, strange + "() => name")]]); return [[key, map], ([key, map]) => map.get(key)()]; },
    "another context": () => { const a = context({}), b = context({}); b.f = run(a, strange + "() => name"); return [run(b, "() => f()"), (f) => f()]; },
};
"#;

#[test]
fn what_needs_a_context_keeps_it() {
    for interval in [None, Some(2048)] {
        let mut rt = with_contexts(interval);
        let script = format!(
            "{NEEDED}
            const kept = Object.entries(cases).map(([name, make]) => [name, ...make()]);
            const noise = () => {{ for (let i = 0; i < 5; i++) run(context({{}}), \"globalThis.name = 'other'; let kept = 1; (() => name)()\"); }};
            const all = [];
            for (let i = 0; i < 3; i++) {{
                gc(); noise(); gc(); noise();
                all.push(kept.map(([name, value, use]) => name + ': ' + use(value)).join('\\n'));
                kept[3][2] = () => 'mine';
            }}
            all[0] === all[1] && all[1] === all[2] ? all[0] : all.join('\\n\\n')"
        );
        let found = rt.eval_script(&script, "needed.js").unwrap();
        assert_eq!(
            rt.display_value(&found),
            "a function: mine,function,true,t\na built-in one: mine\none not made yet: mine\n\
             a generator: mine\nan object: mine\nits global object: mineArray\n\
             an error: stringmine\na template: true\na class with a lexical name: kept\n\
             the sandbox: minelexical\na weak map: mine\nanother context: mine"
        );
    }
}

#[test]
fn jobs_keep_the_context_they_run_in() {
    let mut rt = with_contexts(None);
    let script = "globalThis.done = [];
        const job = 'const wait = async (v) => { await 0; await 0; done.push(name + v); }; wait(1); Promise.resolve(2).then(wait)';
        for (let i = 0; i < 3; i++) run(context({ done, name: 'n' + i }), job + '; 0');
        gc(); run(context({}), '1'); gc()";
    rt.eval_script(script, "jobs.js").unwrap();
    rt.run_jobs().unwrap();
    let done = rt.eval_script("done.sort().join()", "done.js").unwrap();
    assert_eq!(rt.display_value(&done), "n01,n02,n11,n12,n21,n22");
}

/// Contexts that only a function of the one before holds: each is found once the one before is.
#[test]
fn chains_of_contexts_live_and_go_as_a_whole() {
    let mut rt = with_contexts(None);
    let script = "let first = () => 'end';
        for (let i = 0; i < 200; i++) first = run(context({ next: first, i }), '(() => () => [i, next])()');
        gc(); for (let i = 0; i < 20; i++) run(context({}), 'let next = 1; 0'); gc();
        let n = 0, at = first(), right = true;
        for (; at !== 'end'; at = at[1]()) { right &&= at[0] === 199 - n; n++; }
        first = undefined;
        [n, right].join()";
    let found = rt.eval_script(script, "chain.js").unwrap();
    assert_eq!(rt.display_value(&found), "200,true");
    let before = rt.heap_stats().0;
    rt.collect_garbage();
    let after = rt.heap_stats().0;
    assert!(after < before / 4, "{before} {after}");
}

/// A context that only a job needs which another context's promise queues, or only the callback
/// of a registry, whose job a collection queues.
#[test]
fn contexts_live_for_callbacks_of_others() {
    for interval in [None, Some(2048)] {
        let mut rt = with_contexts(interval);
        let script = "globalThis.done = [];
            const noise = () => { for (let i = 0; i < 5; i++) run(context({}), \"globalThis.name = 'other'; let own = 'other'; 0\"); };
            let resolve;
            const registry = (() => {
                const from = context({ done }), to = context({ done, name: 'job' });
                const promise = run(from, 'let settle; const p = new Promise((r) => { settle = r; }); p');
                resolve = run(from, 'settle');
                promise.then(run(to, \"let own = 'own'; (v) => { done.push([name, own, v, typeof Math.max, [] instanceof Array].join()); }\"));
                const last = context({ done, name: 'registry' });
                return new FinalizationRegistry(run(last, \"let own = 'own'; (v) => { done.push([name, own, v, typeof Math.min, [] instanceof Array].join()); }\"));
            })();
            gc(); noise(); gc(); noise();
            resolve('value'); resolve = undefined;
            gc(); noise(); gc(); noise();
            (() => { registry.register({}, 'held'); })(); 0";
        rt.eval_script(script, "callbacks.js").unwrap();
        for _ in 0..3 {
            rt.eval_script("gc(); noise(); gc(); noise(); 0", "noise.js")
                .unwrap();
            rt.run_jobs().unwrap();
        }
        let done = rt.eval_script("done.sort().join(' ')", "done.js").unwrap();
        assert_eq!(
            rt.display_value(&done),
            "job,own,value,function,true registry,own,held,function,true"
        );
    }
}

/// One script in several contexts and in the main realm, whose lexical names are not in the same
/// order: from its bytes, through a cache of code by text, and compiled once.
#[test]
fn one_script_runs_in_many_contexts() {
    const SCRIPT: &str = "
        (() => {
            const tag = (parts) => parts;
            const read = () => [a, b, typeof a, typeof c].join();
            const write = (v) => { a = v; b += 1; };
            const parts = () => tag`x${1}y`;
            class Named { get() { return this.#own + a; } #own = 'own'; }
            // Warm, so that the caches are in use.
            for (let i = 0; i < 100; i++) { read(); write(a); parts(); new Named().get(); }
            return { read, write, parts, named: () => new Named().get(), late: (0, eval)('() => a') };
        })()";
    struct Texts;
    impl bmux_js::ModuleCodeCache for Texts {
        fn accepts(&self, _: &str) -> bool {
            true
        }
        fn lookup(&self, source: &str) -> Option<std::sync::Arc<[u8]>> {
            KEPT.with_borrow(|kept| Some(kept.get(source)?.as_slice().into()))
        }
        fn store(&self, source: &str, bytes: Vec<u8>) {
            KEPT.with_borrow_mut(|kept| kept.insert(source.to_string(), bytes));
        }
    }
    thread_local! {
        static KEPT: RefCell<std::collections::BTreeMap<String, Vec<u8>>> = RefCell::default();
    }
    for way in ["bytes", "cache", "compiled"] {
        for interval in [None, Some(4096)] {
            let mut rt = with_contexts(interval);
            if way == "cache" {
                rt.set_script_code_cache(Some(Rc::new(Texts)));
            }
            let bytes = rt.compile_script_bytes(SCRIPT, "shared.js").unwrap();
            let text = std::sync::Arc::from(SCRIPT);
            let compiled = rt.compile_kept_script(&text, "shared.js", None).unwrap();
            let global = rt.global_object();
            rt.define_function(global, "shared", 1, move |rt, _, args| {
                let realm = rt
                    .context_of(&args[0])
                    .unwrap_or_else(|| rt.current_realm());
                rt.with_realm(realm, |rt| match way {
                    "cache" => rt.eval_script(SCRIPT, "shared.js"),
                    "compiled" => rt.run_compiled_script(&compiled),
                    _ => rt.eval_script_bytes(&bytes, SCRIPT).expect("its own bytes"),
                })
                .map_err(|error| panic!("{error}"))
            });
            let found = rt
                .eval_script(
                    "let a = 'main', b = 0;
                     const contexts = [
                         ['let a = \"one\", b = 0; 0'],
                         ['let z1 = \"wrong\", b = 0, z2 = \"wrong\", a = \"two\", c = 1; 0'],
                         ['let c = 1; 0', 'let b = 0; 0', 'let a = \"three\"; 0'],
                         ['var a = \"four\", b = 0; 0'],
                     ].map((scripts) => { const c = context({}); scripts.forEach((s) => run(c, s)); return c; });
                     const [one, two, three, four] = contexts;
                     const runs = [one, two, undefined, three, one, four, two].map((c) => shared(c));
                     const all = [];
                     runs.forEach((r, i) => { r.write('w' + i); });
                     gc();
                     for (const r of runs) all.push(r.read() + ' ' + r.named() + ' ' + r.late());
                     const templates = new Set(runs.map((r) => r.parts()));
                     all.push(templates.size, runs.every((r) => r.parts() === r.parts() && r.parts().join('') === 'xy'));
                     all.push(run(two, '[z1, z2, a].join()'), a);
                     all.join('\\n')",
                    "runs.js",
                )
                .unwrap();
            assert_eq!(
                rt.display_value(&found),
                "w4,202,string,undefined ownw4 w4\n\
                 w6,202,string,number ownw6 w6\n\
                 w2,101,string,undefined ownw2 w2\n\
                 w3,101,string,number ownw3 w3\n\
                 w4,202,string,undefined ownw4 w4\n\
                 w5,101,string,undefined ownw5 w5\n\
                 w6,202,string,number ownw6 w6\n\
                 7\ntrue\nwrong,wrong,w6\nw2",
                "{way} {interval:?}"
            );
        }
    }
}

/// What a program does with contexts it is done with (a test runner has one per file).
#[test]
fn contexts_nobody_needs_are_freed() {
    let mut rt = with_contexts(None);
    let script = "for (let i = 0; i < 50; i++) {
        const c = context({ i, data: [] });
        c.self = c;
        run(c, 'let l = 1; class A { m() { return ((s) => s)`t`; } } function* g() { yield l; } const it = g(); it.next(); data.push(new A().m(), it, Array.from(\"ab\"), /a/.exec(\"a\"), Math.max(1, 2), new Map([[self, this]])); Promise.resolve().then(() => l); new WeakRef(self); 0');
    }";
    let mut after = Vec::new();
    for _ in 0..20 {
        rt.eval_script(script, "many.js").unwrap();
        rt.run_jobs().unwrap();
        rt.collect_garbage();
        after.push(rt.heap_stats().0);
    }
    // The first rounds also leave what later ones use again.
    let (early, late) = (after[3], after[19]);
    assert!(late <= early + early / 20, "{after:?}");
    let next = Value::Object(rt.new_object());
    let realm = rt.create_context(&next).unwrap();
    assert!(realm.index() <= 101, "{realm:?}");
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

/// What a compiled script holds is gone with it and with the functions its runs have made.
#[test]
fn compiled_scripts_go_with_their_last_use() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let text: std::sync::Arc<str> = std::sync::Arc::from(
        "(function (n) { class A { m() { return ((x) => () => x + n)(1); } } return new A().m(); })",
    );
    let script = rt.compile_kept_script(&text, "kept.js", None).unwrap();
    let global = rt.global_object();
    let script = Rc::new(RefCell::new(Some(script)));
    let again = Rc::clone(&script);
    rt.define_function(global, "again", 0, move |rt, _, _| {
        let script = again.borrow().clone().expect("not dropped yet");
        rt.run_compiled_script(&script)
            .map_err(|error| panic!("{error}"))
    });
    let sum = rt
        .eval_script(
            "let sum = 0; for (let i = 0; i < 100; i++) sum += again()(i)(); sum",
            "sum.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&sum), "5050");
    // One function outlives the script.
    rt.eval_script("globalThis.last = again()(41); 0", "last.js")
        .unwrap();
    script.take();
    rt.collect_garbage();
    assert!(std::sync::Arc::strong_count(&text) > 1);
    let last = rt.eval_script("last()", "call.js").unwrap();
    assert_eq!(rt.display_value(&last), "42");
    rt.eval_script("last = undefined; 0", "end.js").unwrap();
    // The heap is swept bit by bit after a collection; the next one finishes that.
    rt.collect_garbage();
    rt.collect_garbage();
    assert_eq!(std::sync::Arc::strong_count(&text), 1);
}
