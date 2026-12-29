//! What collections keep and what they free.

use bmux_js::{Runtime, RuntimeOptions, Value};

/// Scripts call `reuse` where a collection might free too much.
const REUSE: &str = "// Collects, and puts other things where something was freed.
function reuse() {
    gc();
    for (let j = 0; j < 300; j++) ({ j, junk: [j, 'junk ' + j, BigInt(j) << 70n] });
}";

/// A runtime whose scripts can ask for a full collection with `gc`.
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

/// What `script` gives, without and with the stress mode of the collector.
fn check(script: &str, expected: &str) {
    for interval in [None, Some(4096)] {
        let mut rt = runtime(interval);
        rt.eval_script(REUSE, "reuse.js").unwrap();
        let value = rt.eval_script(script, "case.js").unwrap();
        assert_eq!(rt.display_value(&value), expected, "{interval:?}: {script}");
    }
}

/// Containers that only another weak map holds. (Caches are often made so.)
#[test]
fn weak_containers_live_as_values_of_weak_maps() {
    check(
        "const [a, b, c, d] = [{}, {}, {}, {}];
         const outer = new WeakMap();
         (() => {
             outer.set(a, new WeakMap([[b, { v: ['deep'], next: new WeakMap([[c, new WeakMap([[d, ['deeper']]])]]) }]]));
             outer.set(b, new WeakSet([c]));
             outer.set(c, { target: new WeakRef(d), lost: new WeakRef({}) });
         })();
         const seen = [];
         for (let i = 0; i < 4; i++) {
             reuse();
             const inner = outer.get(a).get(b);
             const lost = i === 0 || outer.get(c).lost.deref() === undefined;
             seen.push([inner.v[0], inner.next.get(c).get(d)[0], outer.get(b).has(c), outer.get(b).has(d), outer.get(c).target.deref() === d, lost].join());
         }
         [new Set(seen).size, seen[0]].join(' ')",
        "1 deep,deeper,true,false,true,true",
    );
}

/// Values that are no objects are in the heap, too; a symbol is a key that never dies.
#[test]
fn every_kind_of_value_and_key_is_kept() {
    check(
        "const key = {}, other = {}, symbol = Symbol('s'), map = new WeakMap();
         (() => {
             map.set(key, ['a', 'string'].join(' '));
             map.set(other, 3n ** 90n);
             map.set(symbol, { held: ['by a symbol'] });
         })();
         for (let i = 0; i < 4; i++) reuse();
         [map.get(key), map.get(other) === 3n ** 90n, map.get(symbol).held[0]].join()",
        "a string,true,by a symbol",
    );
}

/// A key that lives only through the value of another map, which comes before or after it.
#[test]
fn keys_live_through_the_values_of_other_maps() {
    check(
        "const seen = [];
         for (const order of [0, 1]) {
             const root = {};
             const first = new WeakMap(), second = new WeakMap();
             const [holds, held] = order ? [first, second] : [second, first];
             (() => {
                 const key = {};
                 held.set(key, { found: ['through'] });
                 holds.set(root, { key });
             })();
             for (let i = 0; i < 4; i++) reuse();
             seen.push(held.get(holds.get(root).key).found[0]);
         }
         // The same within one map.
         const root = {}, one = new WeakMap();
         (() => {
             const [k1, k2] = [{}, {}];
             one.set(k2, ['end']).set(k1, k2).set(root, k1);
         })();
         for (let i = 0; i < 4; i++) reuse();
         seen.push(one.get(one.get(one.get(root)))[0]);
         seen.join()",
        "through,through,end",
    );
}

#[test]
fn maps_are_their_own_keys_and_values() {
    check(
        "const map = new WeakMap();
         (() => {
             map.set(map, { self: ['here'] });
             const a = new WeakMap(), b = new WeakMap();
             a.set(b, ['b in a']).set(a, a);
             b.set(a, ['a in b']);
             map.set(map.get(map), { a, b });
         })();
         for (let i = 0; i < 4; i++) reuse();
         const { a, b } = map.get(map.get(map));
         [map.get(map).self[0], a.get(b)[0], b.get(a)[0], a.get(a) === a].join()",
        "here,b in a,a in b,true",
    );
}

/// What a registry holds for its callback, and a map that at most a weak reference names.
#[test]
fn registries_and_references_hold_whole_maps() {
    check(
        "const key = {}, holder = new WeakMap(), got = [];
         const reference = (() => {
             const registry = new FinalizationRegistry((held) => {
                 reuse();
                 got.push(held.get(key)[0]);
             });
             holder.set(key, registry);
             registry.register({}, new WeakMap([[key, ['held']]]));
             return new WeakRef(new WeakMap([[key, ['referred']]]));
         })();
         const seen = new Set();
         for (let i = 0; i < 4; i++) {
             reuse();
             const map = reference.deref();
             seen.add(map === undefined || map.get(key)[0] === 'referred');
         }
         [...seen].join()",
        "true",
    );
    let mut rt = runtime(None);
    rt.eval_script(
        "const key = {}, got = [];
         const registry = new FinalizationRegistry((held) => { gc(); got.push(held.get(key)[0]); });
         (() => { registry.register({}, new WeakMap([[key, ['held']]])); })(); 0",
        "make.js",
    )
    .unwrap();
    for _ in 0..3 {
        rt.collect_garbage();
        rt.run_jobs().unwrap();
    }
    let got = rt.eval_script("got.join()", "got.js").unwrap();
    assert_eq!(rt.display_value(&got), "held");
}

/// Collections while native functions fill a map or go through a list.
#[test]
fn collections_within_native_functions() {
    check(
        "const keys = Array.from({ length: 20 }, () => ({}));
         function* entries() {
             for (const [i, key] of keys.entries()) {
                 reuse();
                 yield [key, new WeakMap([[key, ['value ' + i]]])];
             }
         }
         const map = new WeakMap(entries());
         const found = keys.map((key, i) => { reuse(); return map.get(key).get(key)[0] === 'value ' + i; });
         [new Set(found).size, found[0]].join()",
        "1,true",
    );
}

/// Values that hold their own keys keep nothing alive.
#[test]
fn weak_maps_let_go_of_what_only_they_reach() {
    let mut rt = runtime(None);
    rt.eval_script(
        "const map = new WeakMap(), refs = [];
         (() => {
             for (let i = 0; i < 20; i++) {
                 const key = {}, inner = new WeakMap([[key, { key }]]);
                 map.set(key, { key, inner });
                 refs.push(new WeakRef(key));
             }
         })(); 0",
        "make.js",
    )
    .unwrap();
    rt.run_jobs().unwrap();
    rt.collect_garbage();
    let left = rt
        .eval_script("refs.filter((ref) => ref.deref()).length", "left.js")
        .unwrap();
    assert_eq!(rt.display_value(&left), "0");
}

/// Chains of 100,000 maps and of 100,000 keys, found from their far end. A collection that went
/// over all of them for each step would take 10,000,000,000 steps.
#[test]
fn long_chains_take_one_pass() {
    let mut rt = runtime(None);
    let value = rt
        .eval_script(
            "const key = {}, root = {}, n = 100_000;
             let map = new WeakMap([[key, 'the end']]);
             for (let i = 0; i < n; i++) map = new WeakMap([[key, map]]);
             const one = new WeakMap();
             (() => {
                 let next = { end: true };
                 for (let i = 0; i < n; i++) { const k = {}; one.set(k, next); next = k; }
                 one.set(root, next);
             })();
             gc(); gc();
             let maps = 0, keys = 0;
             for (let m = map; m !== 'the end'; m = m.get(key)) maps++;
             for (let k = one.get(root); !k.end; k = one.get(k)) keys++;
             [maps, keys].join()",
            "chains.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&value), "100001,100000");
}

/// One holder of each kind, which holds strings, `BigInt`s and symbols that nothing else holds.
/// Each entry of `holders` makes one and gives what reads it.
const HOLDERS: &str = r#"
const text = (i) => ['text', i].join(' '), big = (i) => BigInt(i) << 80n, sign = (i) => Symbol(text(i));
const good = (...values) => values.every((v, i) => typeof v === 'string' ? v === text(i) : typeof v === 'bigint' ? v === big(i) : v.description === text(i));
const three = () => [text(0), big(1), sign(2)];
const holders = {
    array() { const a = three(); return () => good(...a); },
    sparse() { const a = []; three().forEach((v, i) => a[i * 1e6] = v); return () => good(a[0], a[1e6], a[2e6]); },
    object() { const [a, b, c] = three(), o = { a, b, c }; return () => good(o.a, o.b, o.c); },
    dictionary() { const o = {}; for (let i = 0; i < 3; i++) o['k' + i] = three()[i]; for (let i = 0; i < 2000; i++) o['x' + i] = 1; delete o.x5; return () => good(o.k0, o.k1, o.k2); },
    names() { const o = {}; o[text(0)] = 1; o[sign(1)] = 2; return () => Object.keys(o)[0] === text(0) && Object.getOwnPropertySymbols(o)[0].description === text(1); },
    scope() { let [a, b, c] = three(); return () => good(a, b, c); },
    fields() {
        const key = text(9);
        class C { #a = text(0); #b = big(1); #c = sign(2); [key] = 1; static #s = text(0); static s() { return C.#s; } all() { return [this.#a, this.#b, this.#c]; } }
        const c = new C();
        return () => good(...c.all()) && good(C.s()) && text(9) in new C();
    },
    bound() { const f = function (...rest) { return [this, ...rest]; }; const g = (function () { 'use strict'; return [this, ...arguments]; }).bind(...three()); return () => good(...g()); },
    args() { const a = (function () { return arguments; })(...three()); return () => good(...a); },
    mapped() { const a = (function (x) { x = text(0); return arguments; })(...three()); return () => good(...a); },
    map() { const [a, b, c] = three(), m = new Map([[a, big(1)], [b, c]]); return () => m.get(text(0)) === big(1) && m.get(big(1)).description === text(2) && good([...m.keys()][0]); },
    set() { const s = new Set(three()); return () => good(...s) && s.has(text(0)) && s.has(big(1)); },
    mapIterator() { const i = new Map(three().entries()).values(); return () => good(...i); },
    setIterator() { const i = new Set(three()).values(); return () => good(...i); },
    arrayIterator() { const i = three().values(); return () => good(...i); },
    stringIterator() { const i = text(0)[Symbol.iterator](); i.next(); return () => 't' + [...i].join('') === text(0); },
    matches() { const i = (text(0) + text(0)).matchAll(/text (\d)/g); return () => [...i].map((m) => m[1]).join() === '0,0'; },
    helper() { const [a, b, c] = three(), i = [0].values().flatMap(() => [a, b, c]); return () => good(...i); },
    generator() { function* g() { const all = three(); yield 0; yield* all; } const i = g(); i.next(); return () => good(...i); },
    generatorArguments() { function* g(...all) { yield* all; } const i = g(...three()); return () => good(...i); },
    forIn() { function* g() { for (const k in { [text(0)]: 1, [text(1)]: 1 }) yield k; } const i = g(); i.next(); return () => i.next().value === text(1); },
    error() { const e = new Error(text(0), { cause: big(1) }); return () => good(e.message, e.cause) && e.stack.includes(text(0)); },
    aggregate() { const e = new AggregateError(three(), text(0)); return () => good(...e.errors) && good(e.message); },
    suppressed() { const [a, b] = three(), e = new SuppressedError(b, a); return () => good(e.suppressed, e.error); },
    regExp() { const r = new RegExp(text(0), 'g'); return () => r.source === text(0) && r.test(text(0)); },
    wrappers() { const [a, b, c] = three().map(Object); return () => good(a.valueOf(), b.valueOf(), c.valueOf()); },
    proxy() { const p = new Proxy({ v: text(0) }, { get: (t, k) => k === 'v' ? t.v : big(1) }); return () => good(p.v, p.w); },
    accessor() { const [a, b] = three(), o = { get a() { return a; }, get b() { return b; } }; return () => good(o.a, o.b); },
    template() { const tag = (parts) => parts, f = () => tag`text 0${1}more`; const parts = f(); return () => f() === parts && good(parts[0]) && parts.raw[1] === 'more'; },
    weakMap() { const k = {}, l = {}, s = sign(0), m = new WeakMap([[k, text(0)], [l, big(1)], [s, text(0)]]); return () => good(m.get(k), m.get(l)) && good(m.get(s)); },
    joined() { const s = text(0) + text(1) + text(2); return () => s === 'text 0text 1text 2'; },
    slices() { const s = text(0).repeat(50).slice(7, 60); return () => s.startsWith('ext 0') && s.length === 53; },
    disposable() { const got = [], stack = new DisposableStack(); three().forEach((v) => stack.adopt(v, (v) => got.unshift(v))); return () => { stack.dispose(); return good(...got); }; },
    format() { const f = new Intl.NumberFormat('en').format; const s = new Intl.Segmenter('en').segment(text(0))[Symbol.iterator](); return () => f(1234) === '1,234' && [...s].map((x) => x.segment).join('') === text(0); },
};
const later = {
    async fulfilled() { const p = Promise.resolve(text(0)); await tick(); return good(await p); },
    async rejected() { const p = Promise.reject(big(0)); p.catch(() => {}); await tick(); try { await p; } catch (e) { return good(e); } },
    async variables() { const all = three(); await tick(); await tick(); return good(...all); },
    async reaction() { let done; const p = new Promise((r) => { done = r; }), q = p.then(((a, b) => [a, b]).bind(null, text(0))); await tick(); done(big(1)); return good(...await q); },
    async generator() { async function* g() { const all = three(); for (const v of all) { yield v; await tick(); } } const got = []; for await (const v of g()) got.push(v); return good(...got); },
    async queue() { async function* g() { let v = yield; for (;;) { await tick(); v = yield v; } } const i = g(); i.next(); const got = await Promise.all(three().map((v) => i.next(v))); return good(...got.map((r) => r.value)); },
    async fromSync() { const got = []; for await (const v of three()) { got.push(v); await tick(); } return good(...got); },
    async registry() { const got = [], r = new FinalizationRegistry((held) => got.push(held)); (() => { r.register({}, text(0)); r.register({}, big(1), {}); })(); for (let i = 0; i < 5; i++) await tick(); return got.length === 2 && good(...got.sort((a, b) => typeof a === 'string' ? -1 : 1)); },
};
const tick = () => Promise.resolve().then(reuse);
"#;

/// Everything a script can keep a string, a `BigInt` or a symbol in keeps it.
#[test]
fn every_holder_keeps_strings_big_ints_and_symbols() {
    for interval in [None, Some(4096)] {
        let mut rt = runtime(interval);
        rt.eval_script(REUSE, "reuse.js").unwrap();
        rt.eval_script(HOLDERS, "holders.js").unwrap();
        let bad = rt
            .eval_script(
                "const bad = [], found = Object.entries(holders).map(([name, make]) => [name, make()]);
                 for (let i = 0; i < 4; i++) reuse();
                 for (const [name, read] of found) {
                     try { if (!read()) bad.push(name); } catch (e) { bad.push(name + ': ' + e); }
                 }
                 let done = 0;
                 for (const [name, run] of Object.entries(later)) {
                     run().then((ok) => { done++; if (!ok) bad.push(name); }, (e) => { done++; bad.push(name + ': ' + e); });
                 }
                 bad.join()",
                "check.js",
            )
            .unwrap();
        assert_eq!(rt.display_value(&bad), "", "{interval:?}");
        rt.run_jobs().unwrap();
        let bad = rt
            .eval_script(
                "[...bad, done === Object.keys(later).length].join()",
                "end.js",
            )
            .unwrap();
        assert_eq!(rt.display_value(&bad), "true", "{interval:?}");
    }
}
