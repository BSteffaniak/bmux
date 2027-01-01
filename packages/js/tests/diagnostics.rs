//! Error stacks (V8's `stack` format) and promise rejection tracking.

use bmux_js::{Runtime, RuntimeOptions, Value};

fn eval_in(rt: &mut Runtime, src: &str) -> String {
    let v = rt.eval_script(src, "https://example.com/app.js").unwrap();
    rt.run_jobs().unwrap();
    rt.display_value(&v)
}

fn eval(src: &str) -> String {
    eval_in(&mut Runtime::new(RuntimeOptions::default()), src)
}

#[test]
fn stack_has_v8_format_with_positions() {
    let src = "function inner() {\n  return null.x;\n}\nfunction outer() {\n  return inner();\n}\n\
               var s; try { outer(); } catch (e) { s = e.stack; } s";
    let stack = eval(src);
    let lines: Vec<&str> = stack.lines().collect();
    assert!(lines[0].starts_with("TypeError: "), "{stack}");
    assert_eq!(
        lines[1], "    at inner (https://example.com/app.js:2:15)",
        "{stack}"
    );
    assert_eq!(
        lines[2], "    at outer (https://example.com/app.js:5:10)",
        "{stack}"
    );
    assert_eq!(
        lines[3], "    at https://example.com/app.js:7:14",
        "{stack}"
    );
    assert_eq!(lines.len(), 4, "{stack}");
}

#[test]
fn method_calls_point_at_the_property_and_constructors_say_new() {
    let src = "class Widget {\n  constructor() { this.e = new Error('boom'); }\n}\n\
               const o = { make() { return new Widget(); } };\n\
               o.make().e.stack";
    let stack = eval(src);
    let lines: Vec<&str> = stack.lines().collect();
    assert_eq!(lines[0], "Error: boom");
    assert_eq!(
        lines[1], "    at new Widget (https://example.com/app.js:2:28)",
        "{stack}"
    );
    assert_eq!(
        lines[2], "    at make (https://example.com/app.js:4:29)",
        "{stack}"
    );
    assert_eq!(lines[3], "    at https://example.com/app.js:5:3", "{stack}");
}

#[test]
fn stack_header_is_read_lazily_and_cached() {
    // Formatted on first read: a name set after construction appears, later changes do not.
    let src = "class MyError extends Error { constructor(m) { super(m); this.name = 'MyError'; } }\n\
               const e = new MyError('bad'); const a = e.stack.split('\\n')[0];\n\
               e.message = 'changed'; const b = e.stack.split('\\n')[0];\n\
               a + '|' + b";
    assert_eq!(eval(src), "MyError: bad|MyError: bad");
}

#[test]
fn stack_property_shape() {
    assert_eq!(
        eval(
            "const e = new Error('x'); [Object.prototype.hasOwnProperty.call(e, 'stack'), \
             typeof Object.getOwnPropertyDescriptor(Error.prototype, 'stack').get, \
             Error.prototype.stack, Error.stackTraceLimit].join()"
        ),
        "false,function,,10"
    );
    // The setter makes an own data property.
    assert_eq!(
        eval("const e = new Error('x'); e.stack = 'mine'; [e.stack, Object.keys(e).length].join()"),
        "mine,1"
    );
    // The setter follows the error stack accessor proposal.
    assert_eq!(
        eval(
            "const r = []; for (const f of [() => { Error.prototype.stack = 's' }, \
             () => { new Error('x').stack = 1 }, \
             () => Object.getOwnPropertyDescriptor(Error.prototype, 'stack').get.call(1)]) \
             { try { f(); r.push('ok') } catch (e) { r.push(e.constructor.name) } } r.join()"
        ),
        "TypeError,TypeError,TypeError"
    );
    // Thrown non-errors and plain objects have none.
    assert_eq!(eval("typeof ({}).stack"), "undefined");
}

#[test]
fn stack_trace_limit() {
    let src = "function r(n) { if (n === 0) throw new Error('deep'); return r(n - 1); }\n\
               let s; try { r(50); } catch (e) { s = e.stack; } s.split('\\n').length";
    assert_eq!(eval(src), "11");
    let src = "Error.stackTraceLimit = 2;\n\
               function r(n) { if (n === 0) throw new Error('deep'); return r(n - 1); }\n\
               let s; try { r(50); } catch (e) { s = e.stack; } s.split('\\n').length";
    assert_eq!(eval(src), "3");
    assert_eq!(
        eval("Error.stackTraceLimit = 'x'; new Error('y').stack"),
        "Error: y"
    );
}

#[test]
fn capture_stack_trace() {
    let src = "function MyErr(m) { this.message = m; this.name = 'MyErr'; \
               Error.captureStackTrace(this, MyErr); }\n\
               function f() { return new MyErr('oops'); }\n\
               f().stack";
    let stack = eval(src);
    let lines: Vec<&str> = stack.lines().collect();
    assert_eq!(lines[0], "MyErr: oops");
    assert_eq!(
        lines[1], "    at f (https://example.com/app.js:2:23)",
        "{stack}"
    );
    assert_eq!(
        eval("const o = {}; Error.captureStackTrace(o); typeof o.stack + Object.keys(o).length"),
        "string0"
    );
}

#[test]
fn eval_frames() {
    let stack = eval("let s; try { eval('\\n  null.y'); } catch (e) { s = e.stack; } s");
    let lines: Vec<&str> = stack.lines().collect();
    assert_eq!(lines[1], "    at eval (<anonymous>:2:8)", "{stack}");
}

#[test]
fn stacks_survive_collection() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_gc_interval(Some(1));
    let s = eval_in(
        &mut rt,
        "function f() { return new Error('a'); } const es = []; \
         for (let i = 0; i < 50; i++) es.push(f()); es[49].stack.split('\\n')[1]",
    );
    assert_eq!(s, "    at f (https://example.com/app.js:1:23)");
}

fn rejections(rt: &mut Runtime) -> Vec<(String, bool)> {
    rt.take_rejections()
        .into_iter()
        .map(|r| (rt.display_value(&r.reason), r.handled))
        .collect()
}

#[test]
fn rejection_tracking() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    // Off by default.
    eval_in(&mut rt, "Promise.reject(1)");
    assert!(rejections(&mut rt).is_empty());
    rt.set_rejection_tracking(true);
    eval_in(
        &mut rt,
        "globalThis.p = Promise.reject(2); Promise.reject(3).catch(() => {})",
    );
    assert_eq!(
        rejections(&mut rt),
        vec![("2".into(), false), ("3".into(), false), ("3".into(), true)]
    );
    // A handler added later reports "handle"; handled promises report nothing more.
    eval_in(&mut rt, "p.then(null, () => {}); p.catch(() => {})");
    assert_eq!(rejections(&mut rt), vec![("2".into(), true)]);
    // An async function that throws rejects its promise; awaiting it handles it.
    eval_in(
        &mut rt,
        "async function bad() { throw new TypeError('t'); } \
         globalThis.q = bad(); (async () => { try { await bad(); } catch {} })()",
    );
    let r = rejections(&mut rt);
    assert_eq!(r[0], ("TypeError: t".into(), false));
    assert_eq!(r.iter().filter(|x| !x.1).count(), 2);
    assert_eq!(r.iter().filter(|x| x.1).count(), 1);
    // Values stay alive while tracked.
    eval_in(&mut rt, "Promise.reject({ big: new Array(1000).fill(1) })");
    rt.collect_garbage();
    let r = rt.take_rejections();
    assert!(matches!(r[0].reason, Value::Object(_)));
    assert!(matches!(r[0].promise, Value::Object(_)));
}

#[test]
fn a_script_can_make_stacks_from_call_sites() {
    let made = eval(
        "Error.prepareStackTrace = (error, sites) => \
           sites.map((s) => `${s} ${s.getLineNumber()} ${s.getTypeName()}`).join('; ');\n\
         class Widget { make() { return new Error('x').stack; } }\n\
         new Widget().make()",
    );
    assert_eq!(
        made,
        "Widget.make (https://example.com/app.js:2:32) 2 Widget; \
         https://example.com/app.js:3:14 3 null"
    );
    // Without one there is nothing on `Error`, and a host's default one changes nothing.
    assert_eq!(eval("'prepareStackTrace' in Error"), "false");
    let source = "function f() { return new Error('x').stack; } f()";
    let mut rt = Runtime::new(RuntimeOptions::default());
    let plain = eval_in(&mut rt, source);
    rt.offer_prepare_stack_trace();
    assert_eq!(
        eval_in(&mut rt, "typeof Error.prepareStackTrace"),
        "function"
    );
    assert_eq!(eval_in(&mut rt, "f()"), plain.replace(":1:47", ":1:1"));
}

#[test]
fn call_sites_and_what_was_made_of_them_stay_alive() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    eval_in(
        &mut rt,
        "Error.prepareStackTrace = (error, sites) => ({ sites });\n\
         var read = [], kept = [];\n\
         for (let i = 0; i < 20; i++) {\n\
           const error = (function () { return new Error('x'); }).call({ name: `n${i}` });\n\
           (i % 2 ? read : kept).push(error); if (i % 2) error.stack;\n\
         }",
    );
    rt.collect_garbage();
    eval_in(
        &mut rt,
        "for (let i = 0; i < 5000; i++) ({ name: `other${i}` })",
    );
    rt.collect_garbage();
    let names = eval_in(
        &mut rt,
        "[...read, ...kept].map((e) => e.stack.sites[0].getThis().name).join()",
    );
    let expected: Vec<String> = (0..10)
        .map(|i| format!("n{}", 2 * i + 1))
        .chain((0..10).map(|i| format!("n{}", 2 * i)))
        .collect();
    assert_eq!(names, expected.join(","));
}

#[test]
fn hosts_choose_what_an_assigned_stack_is() {
    let src = "const told = (e, v) => { try { e.stack = v; } catch (x) { return x.name; } \
                   return Object.keys(e) + ':' + e.stack; };\n\
               const caught = new Error('c'); caught.stack; const own = new Error('o'); \
               Object.defineProperty(own, 'stack', { value: 1, enumerable: true, writable: true });\n\
               [told(new Error('a'), 's'), told(new Error('a'), 5), told(caught, 's'), told(own, 's'), \
                told(Object.create(Error.prototype), 's'), told(Object.freeze(new Error('f')), 's'), \
                JSON.stringify({ ...Object.assign(new Error('a'), { stack: 's', code: 1 }) })].join()";
    let mut rt = Runtime::new(RuntimeOptions::default());
    assert_eq!(
        eval_in(&mut rt, src),
        "stack:s,TypeError,stack:s,stack:s,stack:s,TypeError,{\"stack\":\"s\",\"code\":1}"
    );
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_stacks_replaced(true);
    assert_eq!(
        eval_in(&mut rt, src),
        ":s,:5,:s,stack:s,stack:s,:s,{\"code\":1}"
    );
}

/// A host that wants stacks as V8 has them: each error has its own.
#[test]
fn errors_can_have_a_stack_of_their_own() {
    let src = "const names = (o) => Object.getOwnPropertyNames(o).join('+');\n\
        class Own extends Error { get stack() { return 'class'; } }\n\
        class Named extends Error { constructor(m) { super(m); Error.captureStackTrace(this, Named); this.name = 'Named'; } }\n\
        const e = new Error('m', { cause: 1 }), heir = Object.create(e), gone = new Error('g');\n\
        const { get, enumerable, configurable } = Object.getOwnPropertyDescriptor(e, 'stack') ?? {};\n\
        let thrown; try { null.x; } catch (error) { thrown = error; }\n\
        delete gone.stack; const without = typeof gone.stack; Error.captureStackTrace(gone);\n\
        const named = new Named('n'), frozen = Object.freeze(new Error('f')); frozen.stack = 's';\n\
        [names(e), names(thrown), names(new AggregateError([1], 'm')), names(named), names(new Own('a')), \
         typeof get, enumerable, configurable, heir.stack === e.stack, new Own('a').stack.split('\\n')[0], \
         without, typeof gone.stack, names(gone), named.stack.split('\\n')[0], frozen.stack, \
         JSON.stringify(e), Object.keys(e).length].join()";
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_stacks_replaced(true);
    assert_eq!(
        eval_in(&mut rt, src),
        "stack+message+cause,stack+message,stack+message+errors,stack+message+name,stack+message,\
         function,false,true,true,Error: a,undefined,string,message+stack,Named: n,s,{},0"
    );
    let mut rt = Runtime::new(RuntimeOptions::default());
    assert_eq!(
        eval_in(&mut rt, "Object.getOwnPropertyNames(new Error('m')).join()"),
        "message"
    );
}
