//! Host objects (an internal slot the embedder reads) and the embedder's weak table.

use bmux_js::{Runtime, RuntimeOptions, Value};

#[test]
fn host_objects_carry_their_slot_and_behave_as_objects() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let proto = rt
        .eval_script("({ greet() { return 'hi ' + this.n; } })", "proto.js")
        .unwrap();
    let wrapper = rt.new_host_object(Some(&proto), 7, 0xdead_beef);
    assert_eq!(rt.host_object(&wrapper), Some((7, 0xdead_beef)));
    assert_eq!(rt.host_object(&Value::Undefined), None);
    rt.set_global("w", wrapper);
    let v = rt
        .eval_script(
            "w.n = 3; [typeof w, w.greet(), Object.keys(w).join()].join()",
            "use.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "object,hi 3,n");
}

#[test]
fn the_weak_table_forgets_collected_objects_and_reports_their_keys() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    for key in 0..4_u64 {
        let wrapper = rt.new_host_object(None, 1, key);
        rt.set_host_wrapper(key, &wrapper);
    }
    // Key 2's object stays reachable from script.
    let kept = rt.host_wrapper(2).expect("still there before a collection");
    rt.set_global("kept", kept);
    // Values handed to the host stay rooted until its next entry point.
    let _ = rt.eval_script("0", "entry.js").unwrap();
    rt.collect_garbage();
    let mut freed = rt.take_freed_host_keys();
    freed.sort_unstable();
    assert_eq!(freed, vec![0, 1, 3]);
    assert!(rt.host_wrapper(0).is_none());
    let kept = rt.host_wrapper(2).expect("a reachable object stays");
    assert_eq!(rt.host_object(&kept), Some((1, 2)));
    assert!(rt.take_freed_host_keys().is_empty());
    rt.remove_host_wrapper(2);
    assert!(rt.host_wrapper(2).is_none());
}

#[test]
fn the_weak_table_survives_gc_stress() {
    let mut rt = Runtime::new(RuntimeOptions {
        protect_uncommitted_heap: true,
        ..RuntimeOptions::default()
    });
    rt.set_gc_interval(Some(4096));
    let mut live = Vec::new();
    for key in 0..2000_u64 {
        let wrapper = rt.new_host_object(None, 1, key);
        rt.set_host_wrapper(key, &wrapper);
        if key % 100 == 0 {
            live.push(rt.persist(wrapper));
        }
        // Allocate so collections run while entries come and go.
        let _ = rt
            .eval_script("[1, 2, 3].map(String).join()", "churn.js")
            .unwrap();
    }
    rt.collect_garbage();
    for key in (0..2000_u64).step_by(100) {
        let w = rt.host_wrapper(key).expect("persisted wrappers stay");
        assert_eq!(rt.host_object(&w), Some((1, key)));
    }
    let freed = rt.take_freed_host_keys();
    assert!(freed.len() > 1000, "{}", freed.len());
    assert!(freed.iter().all(|k| k % 100 != 0));
    drop(live);
}

/// Runs `code` with `o`, whose guard makes text of values, refuses `bad`, and notes how it is
/// asked.
fn with_guarded(code: &str) -> String {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let guard = rt
        .eval_script(
            "globalThis.asked = []; (name, value, how) => {
                asked.push(how ? name + '!' : name);
                if (name === 'bad') throw new Error('refused');
                return String(value);
            }",
            "guard.js",
        )
        .unwrap();
    let one = rt.string_value("1");
    let o = rt.new_guarded_object(&guard, [("a", one.clone()), ("b", one)]);
    rt.set_global("o", o);
    let v = rt.eval_script(code, "use.js").unwrap();
    rt.display_value(&v)
}

#[test]
fn a_guard_decides_what_is_stored() {
    let code = "o.a = 5; o['b'] = 6; o.c = null; o[3] = 7; o[3] = 8; o.a += 1;
        const refused = (act) => { try { act(); } catch (e) { return e.message; } };
        const no = [refused(() => { o.bad = 1; }), 'bad' in o, refused(() => Object.defineProperty(o, 'bad', {}))];
        Object.defineProperty(o, 'd', { value: 9 });
        JSON.stringify([{ ...o }, no, asked.join(), Object.getOwnPropertyDescriptor(o, 'd'), delete o.a, 'a' in o, Reflect.preventExtensions(o), { ...o }]);";
    let expected = r#"[{"3":"8","a":"51","b":"6","c":"null","d":"9"},["refused",false,"refused"],"a,b,c,3,3,a,bad,bad!,d!",{"value":"9","writable":true,"enumerable":true,"configurable":true},true,false,false,{"3":"8","b":"6","c":"null","d":"9"}]"#;
    assert_eq!(with_guarded(code), expected);
}

/// The caches of a place that writes to several objects with the same names.
#[test]
fn a_guard_is_asked_where_plain_objects_were_written_to() {
    let code = "const wrong = [];
        const set = (to, v) => { to.a = v; }, add = (to, v) => { to.x = v; }, keyed = (to, k, v) => { to[k] = v; };
        const proto = (to, v) => { to.__proto__ = v; }, count = (to) => { to.a++; };
        class Same { constructor(o) { return o; } }
        class Field extends Same { f = 1; }
        for (let i = 0; i < 50; i++) {
            const plain = { a: 1, b: 1 };
            for (const to of i % 3 ? [plain, o] : [o, plain]) {
                const own = (v) => (to === o ? String(v) : v);
                set(to, i); if (to.a !== own(i)) wrong.push('set');
                add(to, i); if (to.x !== own(i)) wrong.push('add');
                for (const k of ['a', 'y', 7]) { keyed(to, k, i); if (to[k] !== own(i)) wrong.push(k); }
                set(to, 1); count(to); if (to.a !== own(2)) wrong.push('count');
                new Field(to); if (to.f !== own(1)) wrong.push('field');
                proto(to, null); if (Object.hasOwn(to, '__proto__') !== (to === o)) wrong.push('proto');
                Reflect.set(to, 'r', i); if (to.r !== own(i)) wrong.push('reflect');
                Object.assign(to, { s: i, a: i }); if (to.s !== own(i) || to.a !== own(i)) wrong.push('assign');
            }
            for (const k of ['f', 's', 'r', 'y', 'x', 7, '__proto__']) delete o[k];
        }
        const copy = Object.assign({}, o), spread = { ...o }, child = Object.create(o);
        copy.a = spread.a = child.a = 1;
        for (let i = 0; i < 90; i++) o['many' + i] = i;
        const many = Object.values(o).every((v) => typeof v === 'string');
        [wrong.join(), copy.a === 1, spread.a === 1, child.a === 1, o.a, many, Object.keys(o).length].join(' ')";
    assert_eq!(with_guarded(code), " true true true 49 true 92");
}

#[test]
fn guarded_objects_survive_gc_stress() {
    let mut rt = Runtime::new(RuntimeOptions {
        protect_uncommitted_heap: true,
        ..RuntimeOptions::default()
    });
    rt.set_gc_interval(Some(64));
    let guard = rt.eval_script("(_, value) => 'v' + value", "guard.js");
    let one = Value::from(1_u32);
    let o = rt.new_guarded_object(&guard.unwrap(), [("a", one)]);
    rt.set_global("o", o);
    let v = rt.eval_script(
        "for (let i = 0; i < 2000; i++) { o['k' + i % 7] = { toString: () => i }; o.a = i; delete o.k3; }
         [o.a, o.k4, Object.keys(o).length].join()",
        "use.js",
    );
    let v = v.unwrap();
    assert_eq!(rt.display_value(&v), "v1999,v1999,7");
}
