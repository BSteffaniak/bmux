//! The object that a tagged template gives to its function: the same one each time that code
//! runs, and no other code's, however much code came and went.

use bmux_js::{Runtime, RuntimeOptions, Value};

/// A runtime with `gc()`. `interval` turns the stress mode of the collector on.
fn runtime(interval: Option<usize>) -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_gc_interval(interval);
    let global = rt.global_object();
    rt.define_function(global, "gc", 0, |rt, _, _| {
        rt.collect_garbage();
        Ok(Value::Undefined)
    });
    rt
}

/// What `script` gives, without and with the stress mode.
fn check(script: &str, expected: &str) {
    for interval in [None, Some(4096)] {
        let mut rt = runtime(interval);
        let value = rt.eval_script(script, "case.js").unwrap();
        assert_eq!(rt.display_value(&value), expected, "{interval:?}: {script}");
    }
}

#[test]
fn a_template_keeps_its_object() {
    check(
        "const tag = (strings) => strings;
         const f = (x) => tag`a${x}b`;
         // Of an object that nothing else holds, a collection shows if it is still the same.
         const known = new WeakMap([[f(1), 'known']]);
         const same = [f(1) === f(2), known.get(f(3))];
         for (let i = 0; i < 5; i++) { gc(); same.push(known.get(f(i))); }
         // Closures of one place in the code share it, and a loop does.
         const make = () => () => tag`c`;
         const first = make()(); gc();
         same.push(make()() === first);
         const loop = new Set(); for (let i = 0; i < 9; i++) loop.add(tag`d`);
         class A { m() { return tag`e`; } static s = tag`f`; }
         same.push(loop.size, new A().m() === new A().m());
         function* g() { for (;;) yield tag`g`; }
         const it = g(); const one = it.next().value; gc();
         same.push(it.next().value === one, g().next().value === one);
         same.join()",
        "true,known,known,known,known,known,known,true,1,true,true,true",
    );
}

#[test]
fn each_place_has_an_object_of_its_own() {
    check(
        "const tag = (strings) => strings;
         const f = () => tag`a`, g = () => tag`a`;
         const make = () => new Function('tag', 'return tag`a`');
         const [h, i] = [make(), make()];
         const e = () => (0, eval)('((s) => s)`a`');
         const all = [f(), g(), h(tag), i(tag), e(), e(), tag`a`, tag`a`];
         gc();
         [new Set(all).size, h(tag) === all[2], i(tag) === all[3], all.join('')].join()",
        "8,true,true,aaaaaaaa",
    );
}

/// Code that is gone leaves its address to other code.
#[test]
fn other_code_at_the_same_address_has_its_own() {
    check(
        "globalThis.tag = (strings) => strings[0] + strings.raw[0];
         let wrong = 0;
         for (let i = 0; i < 3000; i++) {
             if ((0, eval)('tag`' + i + '`') !== `${i}${i}`) wrong++;
             if (new Function('return tag`f' + i + '`')() !== `f${i}f${i}`) wrong++;
             if (new Function('return () => tag`n' + i + '`')()() !== `n${i}n${i}`) wrong++;
             if (i % 500 === 0) gc();
         }
         wrong",
        "0",
    );
}

#[test]
fn templates_of_code_that_is_gone_are_freed() {
    let mut rt = runtime(None);
    let script = "for (let i = 0; i < 500; i++) {
        (0, eval)('((s) => s)`' + 'x'.repeat(1000) + i + '`');
        new Function('return () => ((s) => s)`' + 'y'.repeat(1000) + i + '`')()();
    }";
    let mut after = Vec::new();
    for _ in 0..12 {
        rt.eval_script(script, "many.js").unwrap();
        // The first collection frees the functions, and with them their code.
        rt.collect_garbage();
        rt.collect_garbage();
        let (cells, bytes, _) = rt.heap_stats();
        after.push((cells, bytes));
    }
    let (early, late) = (after[2], after[11]);
    assert!(
        late.0 <= early.0 + 100 && late.1 <= early.1 + 100_000,
        "{after:?}"
    );
}
