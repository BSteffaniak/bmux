//! What a host reads with `bmux_js::wire` stands the collections that the host's part leads to.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]

use std::cell::RefCell;
use std::rc::Rc;

use bmux_js::wire::{Asks, Reader, Receiver, Refused, Sender, Writer};
use bmux_js::{JsResult, Runtime, RuntimeOptions, Throw, Value};

/// Has the objects that name their class for its own.
struct Leaving;

impl Sender for Leaving {
    fn asks(&self) -> Asks {
        Asks::Named
    }

    fn is_own(&mut self, _: &mut Runtime, _: &mut Writer, _: &Value) -> JsResult<bool> {
        Ok(true)
    }

    fn write(&mut self, _: &mut Runtime, _: &mut Writer, _: &Value) -> JsResult<()> {
        Ok(())
    }

    fn refuse(&mut self, rt: &mut Runtime, _: Refused) -> Throw {
        Throw::Value(rt.string_value("refused"))
    }
}

/// Reads them as what the function gives.
struct Entering(Value);

impl Receiver for Entering {
    fn read(&mut self, rt: &mut Runtime, _: &mut Reader) -> JsResult<Value> {
        let value = rt.call(&self.0, &Value::Undefined, &[])?;
        // Names go only at every fourth.
        for _ in 0..4 {
            rt.collect_garbage();
        }
        Ok(value)
    }
}

/// The scripts are three so that nothing of what is written is left in a register.
const WRITE: &str = "
class Own { get [Symbol.toStringTag]() { return 'Own'; } }
const make = (own) => {
    // Names that are nowhere else.
    const name = (() => { let count = 0; return () => `name${count++}`; })();
    const object = (depth) => ({
        [name()]: `text ${depth}`,
        [name()]: own(),
        [name()]: [`one ${depth}`, own(), 2n ** 70n, , depth ? object(depth - 1) : `end`],
        [name()]: new Map([[`key ${depth}`, own()], [own(), { [name()]: own() }]]),
        [name()]: Object.assign(new Error(`why ${depth}`, { cause: { [name()]: own() } }), { stack: `at ${depth}` }),
        7: own(),
        [name()]: new Uint8Array([depth]),
        [name()]: new Set([own(), `${depth}`]),
    });
    return [object(3), object(0)];
};
const show = (value) => JSON.stringify(value, (_, value) =>
    value instanceof Map || value instanceof Set ? [...value]
    : value instanceof Error ? [value.message, value.stack, value.cause]
    : typeof value === 'bigint' ? `${value}` : value);
write(make(() => new Own()));";

const READ: &str = "
let round = 0;
const copy = read(() => {
    round++;
    let last;
    for (let i = 0; i < 2000; i++) last = { [`litter${round}x${i}`]: `${i}` };
    return 'own';
});
";

const COMPARE: &str = "
const found = show(copy);
const expected = show(make(() => 'own'));
found === expected ? 'same' : `${found}\\n${expected}`";

#[test]
fn collections_while_reading_take_nothing_away() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let global = rt.global_object();
    let bytes = Rc::new(RefCell::new(Vec::new()));
    let written = Rc::clone(&bytes);
    rt.define_function(global, "write", 1, move |rt, _, args| {
        let mut writer = Writer::new();
        writer.value(rt, &mut Leaving, &args[0])?;
        written.replace(writer.take());
        Ok(Value::Undefined)
    });
    rt.define_function(global, "read", 1, move |rt, _, args| {
        Reader::of(bytes.take()).value(rt, &mut Entering(args[0].clone()))
    });
    for script in [WRITE, READ] {
        rt.eval_script(script, "case.js").expect("no error");
    }
    let result = rt.eval_script(COMPARE, "case.js").expect("no error");
    assert_eq!(rt.display_value(&result), "same");
}
