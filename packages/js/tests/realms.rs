//! Multiple realms: separate intrinsics and globals sharing one heap.

use bmux_js::{Runtime, RuntimeOptions};

/// Evaluates `src` with the test262 host (`$262.createRealm`) and returns its completion value
/// as a string.
fn eval262(src: &str) -> String {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.install_test262_host();
    match rt.eval_script(src, "test.js") {
        Ok(v) => {
            rt.run_jobs().unwrap();
            rt.display_value(&v)
        }
        Err(e) => format!("error: {e}"),
    }
}

#[track_caller]
fn check(src: &str, expected: &str) {
    assert_eq!(eval262(src), expected, "{src}");
}

#[test]
fn realms_have_their_own_intrinsics_and_globals() {
    check(
        "var other = $262.createRealm().global;
         var a = new other.Array(1, 2, 3);
         [other.Array !== Array, Array.isArray(a), a instanceof Array, a instanceof other.Array,
          Object.getPrototypeOf(a) === other.Array.prototype,
          other.eval('[1, 2]') instanceof other.Array].join()",
        "true,true,false,true,true,true",
    );
    check(
        "var other = $262.createRealm().global;
         var f = other.eval('(function () { return this; })');
         other.x = 5;
         [f() === other, other.eval('x'), typeof x, other.Intl !== Intl,
          typeof other.Intl.NumberFormat].join()",
        "true,5,undefined,true,function",
    );
}

#[test]
fn errors_come_from_the_running_realm() {
    check(
        "var other = $262.createRealm().global;
         var e; try { other.eval('null.x'); } catch (err) { e = err; }
         [e instanceof other.TypeError, e instanceof TypeError].join()",
        "true,false",
    );
}

#[test]
fn new_target_prototype_falls_back_to_its_realm() {
    check(
        "var other = $262.createRealm().global;
         var C = new other.Function();
         C.prototype = null;
         var o = Reflect.construct(Object, [], C);
         var a = Reflect.construct(Array, [], C);
         var g = other.eval('(function* () {})');
         [Object.getPrototypeOf(o) === other.Object.prototype,
          Object.getPrototypeOf(a) === other.Array.prototype,
          Object.getPrototypeOf(g.prototype) ===
            other.eval('Object.getPrototypeOf(function* () {}).prototype')].join()",
        "true,true,true",
    );
}

#[test]
fn eval_script_declares_in_its_realm() {
    check(
        "var r = $262.createRealm();
         r.evalScript('let q = 7; var w = 8;');
         [r.global.w, r.evalScript('q'), typeof q, typeof w].join()",
        "8,7,undefined,undefined",
    );
}

#[test]
fn embedder_realms() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let frame = rt.create_realm();
    rt.with_realm(frame, |rt| {
        rt.eval_script("var inner = 1; globalThis", "frame.js")
    })
    .unwrap();
    let main = rt.eval_script("typeof inner", "main.js").unwrap();
    assert_eq!(rt.display_value(&main), "undefined");
    let g = rt.realm_global(frame);
    rt.set_global("frame", bmux_js::Value::Object(g));
    let v = rt
        .eval_script("frame.inner + (frame.Object !== Object)", "main.js")
        .unwrap();
    assert_eq!(rt.display_value(&v), "2");
}

#[test]
fn each_realm_consults_its_own_compile_hook() {
    use std::rc::Rc;
    let mut rt = Runtime::new(RuntimeOptions::default());
    let frame = rt.create_realm();
    let main = rt.current_realm();
    // The main realm refuses string compilation; the frame's realm has no hook.
    rt.set_compile_hook(Some(Rc::new(
        move |rt: &mut Runtime, request: &bmux_js::CompileRequest<'_>| {
            assert_eq!(request.realm, main);
            rt.eval_script("throw new EvalError('refused')", "hook.js")
                .map(|_| None)
                .map_err(|e| match e {
                    bmux_js::JsError::Thrown { value, .. } => bmux_js::Throw::Value(value),
                    _ => bmux_js::Throw::Value(bmux_js::Value::Undefined),
                })
        },
    )));
    let g = rt.realm_global(frame);
    rt.set_global("frame", bmux_js::Value::Object(g));
    let v = rt
        .eval_script(
            "var r = [];
             try { eval('1'); r.push('main eval ran'); } catch (e) { r.push(e.name); }
             try { Function('return 1'); r.push('main Function ran'); } catch (e) { r.push(e.name); }
             r.push(frame.eval('1 + 1'), new frame.Function('return 3')());
             r.join()",
            "main.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "EvalError,EvalError,2,3");
}

#[test]
fn lazy_builtin_methods_materialize_in_their_own_realm() {
    // Touch another realm's not-yet-created builtin methods first, from this realm.
    check(
        "var other = $262.createRealm().global;
         var f = other.Array.prototype.flatMap, g = other.String.prototype.padEnd;
         var d = Object.getOwnPropertyDescriptor(other.Object.prototype, 'propertyIsEnumerable');
         [Object.getPrototypeOf(f) === other.Function.prototype,
          Object.getPrototypeOf(g) === other.Function.prototype,
          Object.getPrototypeOf(d.value) === other.Function.prototype,
          f !== Array.prototype.flatMap,
          f.call([1], (x) => [x, x]) instanceof other.Array,
          Object.getPrototypeOf(Array.prototype.flatMap) === Function.prototype].join()",
        "true,true,true,true,true,true",
    );
}

#[test]
fn classes_made_on_first_use_belong_to_their_realm() {
    // The other realm's class is found for `new.target` though nothing there has used it yet,
    // and though a script deleted its global.
    check(
        "var other = $262.createRealm().global;
         delete other.AsyncDisposableStack;
         var target = other.Function(); target.prototype = 1;
         var a = Reflect.construct(DisposableStack, [], target);
         var b = Reflect.construct(AsyncDisposableStack, [], target);
         var name = (x) => Object.getPrototypeOf(x).constructor.name;
         [Object.getPrototypeOf(a) === other.DisposableStack.prototype, a instanceof DisposableStack,
          name(b), b instanceof AsyncDisposableStack, typeof other.AsyncDisposableStack,
          Object.getPrototypeOf(b.use) === other.Function.prototype].join()",
        "true,false,AsyncDisposableStack,false,undefined,true",
    );
    check(
        "var other = $262.createRealm().global;
         var throws = (text) => ({ [Symbol.dispose]() { throw text; } });
         var e; try { other.Function('t', '{ using a = t(1), b = t(2); }')(throws); } catch (x) { e = x; }
         [e.error, e.suppressed, e instanceof other.SuppressedError, e instanceof SuppressedError].join()",
        "1,2,true,false",
    );
}

#[test]
fn getters_run_in_the_realm_they_are_from() {
    // In places that have seen them before, too: the arrays they make tell the realm.
    check(
        "var other = $262.createRealm().global, wrong = [];
         var made = other.eval('({ get list() { return []; } })');
         var from = { get list() { return []; } }, read = (o) => o.list, by = (o, k) => o[k], self = function () { return this.list; };
         for (var i = 0; i < 5; i++) for (var o of [made, Object.create(made), from, Object.create(from)]) {
             var home = o === from || Object.getPrototypeOf(o) === from ? Array : other.Array;
             for (var get of [read, by, (o) => self.call(o)]) if (Object.getPrototypeOf(get(o, 'list')) !== home.prototype) wrong.push(i);
             if (Object.getPrototypeOf([]) !== Array.prototype) wrong.push('left');
         }
         wrong.join() || 'right'",
        "right",
    );
}

/// What a native function holds when a callback of it makes a realm stays alive.
#[test]
fn a_new_realm_leaves_the_natives_under_way_alone() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.install_test262_host();
    let script = "const step = (i) => { $262.createRealm(); $262.gc(); return { i, junk: [i] }; };
        const list = [0, 1, 2, 3];
        const made = [
            list.map(step), Array.from(list, step), list.flatMap(step),
            JSON.parse('[0, 1, 2, 3]', (key, value) => (key === '' ? value : step(value))),
        ];
        made.map((all) => all.map(({ i, junk }) => i + junk[0]).join('')).join()";
    let value = rt.eval_script(script, "test.js").unwrap();
    assert_eq!(rt.display_value(&value), "0246,0246,0246,0246");
}

/// The fast paths of regular expressions compare the functions of `RegExp.prototype` with those
/// it had at first. One that was removed gives its place to no other.
#[test]
fn removed_functions_are_not_mistaken_for_new_ones() {
    check(
        "const realm = $262.createRealm();
         realm.global.gc = $262.gc;
         realm.evalScript(`
             /a/.test('a');
             delete RegExp.prototype.exec;
             gc(); gc();
             let calls = 0;
             const made = Array.from({ length: 5000 }, () => () => { calls++; return null; });
             for (const f of made) { RegExp.prototype.exec = f; /a/.test('a'); }
             calls`)",
        "5000",
    );
}
