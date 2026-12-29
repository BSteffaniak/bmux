//! What copies of values promise beyond Node's output, which `corpus/node-copies.js` compares: no
//! depth ends them, but the bound of the memory does.

mod support;

use bmux_js_host::Limits;
use support::run_with;

fn code(megabytes: usize, text: &str) -> support::Run {
    let limits = Limits {
        heap_bytes: Some(megabytes << 20),
        ..Limits::default()
    };
    run_with(limits, Vec::new(), |host| host.run_code(text))
}

#[test]
fn deep_values_are_copied() {
    let run = code(
        400,
        "const v8 = require('v8'), { MessageChannel, receiveMessageOnPort } = require('worker_threads');
         const { port1, port2 } = new MessageChannel();
         const ways = {
             v8: (value) => v8.deserialize(v8.serialize(value)),
             clone: structuredClone,
             port: (value) => { port1.postMessage(value); return receiveMessageOnPort(port2).message; },
             classes(value) {
                 const all = new v8.DefaultSerializer();
                 all.writeValue(value);
                 return new v8.DefaultDeserializer(all.releaseBuffer()).readValue();
             },
         };
         const inner = (value) => value instanceof Error ? value.cause : value instanceof Map ? value.keys().next().value
             : value instanceof Set ? value.values().next().value : Array.isArray(value) ? value[0] : value.o;
         const outer = [(o) => ({ o }), (o) => [o], (o) => new Map([[o, 1]]), (o) => new Set([o]),
             (cause) => Object.assign(new Error('x', { cause }), { stack: '' }), (o) => [o, , 1]];
         for (const [name, copy] of Object.entries(ways)) {
             let value = null, depth = 0;
             for (let i = 0; i < 60000; i++) value = outer[i % outer.length](value);
             for (let at = copy(value); at !== null; at = inner(at)) depth++;
             console.log(name, depth);
         }",
    );
    let expected = "v8 60000\nclone 60000\nport 60000\nclasses 60000\n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
}

#[test]
fn copies_reach_the_bound_of_memory() {
    for text in [
        // What is written.
        "const text = 'x'.repeat(1 << 20); v8.serialize(Array.from({ length: 1000 }, () => text))",
        "const one = new v8.Serializer(); for (;;) one.writeRawBytes(new Uint8Array(1 << 20))",
        "const one = new v8.Serializer(); for (;;) one.writeValue({})",
        // What is read: many values from few bytes.
        "const all = Buffer.alloc(8 << 20, 'o{\\0'.repeat(1)); all.set([255, 15, 65, 255, 255, 255, 1, 0, 0]); v8.deserialize(all)",
        "const all = [structuredClone(new Uint8Array(1 << 20))]; for (;;) all.push(structuredClone(all))",
        // What a getter makes meanwhile.
        "v8.serialize(Object.defineProperties({}, Object.fromEntries(Array.from({ length: 1e4 }, (_, i) =>
             [`k${i}`, { enumerable: true, get: () => new Array(1e4).fill(i) }]))))",
    ] {
        let run = code(24, &format!("const v8 = require('v8'); {text}; console.log('no')"));
        assert_eq!((run.code, run.out.as_str()), (1, ""), "{text}: {}", run.err);
        assert!(run.err.contains("(24 MB)"), "{text}: {}", run.err);
    }
}

#[test]
fn lengths_that_are_not_there_take_no_memory() {
    let run = code(
        24,
        "const v8 = require('v8');
         for (const tag of ['A', 'a', 'B', '~', '\"', 'c', 'Z', 'R', 's']) for (const size of ['ffffffff0f', 'ffffff7f']) {
             try { v8.deserialize(Buffer.from('ff0f' + Buffer.from(tag).toString('hex') + size, 'hex')); console.log('no', tag); }
             catch (error) { if (error.message !== 'Unable to deserialize cloned data.') console.log(tag, error); }
         }
         console.log('done');",
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("done\n", ""));
}
