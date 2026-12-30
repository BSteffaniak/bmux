//! How errors name what could not be called, constructed, iterated or taken apart.

use std::rc::Rc;
use std::sync::Arc;

use bmux_js::code_cache::compile_shared;
use bmux_js::{ModuleCodeCache, Runtime, RuntimeOptions};

/// One case overflows it.
const STACK: usize = 16 * 1024 * 1024;

fn say(source: &'static str) -> String {
    let run = move || {
        bmux_js::stack::set_thread_stack(STACK);
        let mut rt = Runtime::new(RuntimeOptions::default());
        let said = rt.eval_script(source, "callees.js");
        rt.display_value(&said.unwrap())
    };
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(run);
    thread.unwrap().join().unwrap()
}

/// `callees.txt` is what Node 24 has for `callees.js`.
#[test]
fn messages_and_places_are_those_of_node() {
    let said = say(include_str!("callees.js"));
    let expected = include_str!("callees.txt").trim_end();
    for (said, expected) in said.lines().zip(expected.lines()) {
        assert_eq!(said, expected);
    }
    assert_eq!(said.lines().count(), expected.lines().count());
}

/// Where Node names something of its own, or nothing, these name the value.
#[test]
fn patterns_without_a_written_value_name_the_value() {
    let said = say(
        "const told = (act) => { try { act(); } catch (error) { return error.message; } };
        [
          told(() => { for (const { a } of [undefined]) ; }),
          told(() => { try { throw null; } catch ({ message }) { } }),
          told(() => { for (const [a] of [5]) ; }),
          told(() => { const [{}] = [null]; }),
          told(() => { const { a: [b] } = { a: 1 }; }),
        ].join('\\n')",
    );
    let expected = "Cannot destructure property 'a' of 'undefined' as it is undefined.
Cannot destructure property 'message' of 'object null' as it is null.
number 5 is not iterable (cannot read property Symbol(Symbol.iterator))
Cannot destructure 'object null' as it is null.
number 1 is not iterable (cannot read property Symbol(Symbol.iterator))";
    assert_eq!(said, expected);
}

/// The functions are found again however they were compiled.
#[test]
fn functions_of_every_kind_are_found() {
    let said = say("const told = (act) => { try { act(); } catch (error) { return error.message; } };
        const o = {};
        const made = new Function('o', 'return o.made()');
        class A { #x = 1; m() { this.#x(); } static { this.s = () => o.block(); } f = () => o.field(); get g() { return o.getter(); } }
        [
          told(() => made(o)),
          told(() => new A().m()),
          told(() => A.s()),
          told(() => new A().f()),
          told(() => new A().g),
          told(() => eval('(() => { let y = o; y.evaluated(); })()')),
          told(() => { 'use strict'; eval('o.strict()'); }),
          told(function () { o.g; new (function* () { }).constructor('o', 'o.generated()')(o).next(); }),
          told(({ a = () => o.parameter() } = {}) => a()),
        ].join('\\n')");
    let names =
        "o.made this[#x] o.block o.field o.getter y.evaluated o.strict o.generated o.parameter";
    let expected: Vec<_> = names
        .split(' ')
        .map(|name| format!("{name} is not a function"))
        .collect();
    assert_eq!(said, expected.join("\n"));
}

/// A program that fails in a loop does not pay for the names, or for long texts, without end.
#[test]
fn names_and_texts_have_bounds() {
    let said = say("const told = (act) => { try { act(); } catch (error) { return error.message; } };
        const all = [];
        // Each message has the source parsed again.
        const failing = `/*${'x'.repeat(8 * 1024 * 1024)}*/ try { u(); } catch (error) { error.message; }`;
        globalThis.u = undefined;
        for (let i = 0; i < 40; i++) all.push((0, eval)(failing));
        const long = 'x'.repeat(2 ** 20);
        const body = new Function(`return () => { ${'1;'.repeat(100000)} }`)();
        [
          all[0], all[39],
          told(() => { 'use strict'; long[0] = 1; }).length,
          told(() => { [].map(long); }).length,
          told(() => { new Promise(long); }).length,
          told(() => { 'use strict'; Object.defineProperty(body, 'a', { get() { } }).a = 1; }).length,
          told(() => { 'use strict'; Object.freeze({})[long] = 1; }).length,
          told(new Function(`[${'1,'.repeat(5000)}].x()`)),
        ].join('\\n')");
    let mut lines = said.lines();
    assert_eq!(lines.next(), Some("u is not a function"));
    assert_eq!(lines.next(), Some("undefined is not a function"));
    for _ in 0..5 {
        let length: usize = lines.next().unwrap().parse().unwrap();
        assert!((2048..2200).contains(&length), "{length}");
    }
    assert_eq!(lines.next(), Some("undefined is not a function"));
}

/// A code cache of whole scripts: every function was compiled before any ran.
struct Whole;

impl ModuleCodeCache for Whole {
    fn lookup(&self, source: &str) -> Option<Arc<[u8]>> {
        compile_shared(&Arc::from(source), "callees.js", false)
    }

    fn store(&self, _source: &str, _bytes: Vec<u8>) {}
}

fn say_from_cache(source: String) -> String {
    let run = move || {
        bmux_js::stack::set_thread_stack(STACK);
        let mut rt = Runtime::new(RuntimeOptions::default());
        rt.set_script_code_cache(Some(Rc::new(Whole)));
        let said = rt.eval_script(&source, "callees.js");
        rt.display_value(&said.unwrap())
    };
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(run);
    thread.unwrap().join().unwrap()
}

#[test]
fn code_from_a_cache_names_the_same() {
    let said = say_from_cache(include_str!("callees.js").to_string());
    let expected = include_str!("callees.txt").trim_end();
    assert_eq!(said, expected);
}

/// What fails in a large script costs its own function's text, and the same failure only once:
/// the bound for one runtime is not reached.
#[test]
fn a_failure_in_a_large_script_costs_little() {
    let filler = "x".repeat(4 * 1024 * 1024);
    let failing: String = (0..40)
        .map(|at| format!("told(() => o.f{at}()), told(() => new o.g{at}()),"))
        .collect();
    let said = say_from_cache(format!(
        "/*{filler}*/
        const told = (act) => {{ try {{ act(); }} catch (error) {{ return error.message; }} }};
        const o = {{}};
        const all = () => [{failing}];
        for (let i = 0; i < 100; i++) all();
        all().join('\\n')"
    ));
    let expected: Vec<_> = (0..40)
        .map(|at| format!("o.f{at} is not a function\no.g{at} is not a constructor"))
        .collect();
    assert_eq!(said, expected.join("\n"));
}
