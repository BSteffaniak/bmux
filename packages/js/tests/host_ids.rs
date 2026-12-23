//! Host functions by identity: a function pointer, a key and a datum instead of a closure,
//! reading their realm's host data; methods made on first access as data properties.

use std::rc::Rc;

use bmux_js::object::HostId;
use bmux_js::{JsResult, Runtime, RuntimeOptions, Value};

/// The realm's host data is a label; the datum picks a suffix and the key a separator.
fn greet(
    rt: &mut Runtime,
    key: usize,
    datum: u32,
    this: &Value,
    args: &[Value],
) -> JsResult<Value> {
    let label = rt
        .realm_host_data()
        .and_then(|d| d.downcast_ref::<String>())
        .cloned()
        .unwrap_or_default();
    let sep = char::from(u8::try_from(key).unwrap_or(b'?'));
    let arg = args
        .first()
        .map(|a| rt.display_value(a))
        .unwrap_or_default();
    let this = rt.display_value(this);
    Ok(rt.string_value(&format!("{label}{sep}{datum}{sep}{arg}{sep}{}", this.len())))
}

fn id(datum: u32) -> HostId {
    HostId {
        call: greet,
        key: usize::from(b':'),
        datum,
    }
}

#[test]
fn host_methods_are_made_on_first_access_and_read_their_realm() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_realm_host_data(Rc::new(String::from("main")));
    let o = rt.new_object();
    rt.define_host_method(o, "greet", 1, id(7));
    rt.define_host_method(o, "other", 0, id(8));
    rt.set_global("o", Value::Object(o));
    let f = rt.create_host_function("free", 2, id(9));
    rt.set_global("free", f);
    let v = rt
        .eval_script(
            "const d = Object.getOwnPropertyDescriptor(o, 'greet');
             [o.greet('x'), 'other' in o, typeof o.other, o.greet === o.greet, d.writable,
              d.enumerable, d.configurable, typeof d.value, o.greet.name, o.greet.length,
              Object.keys(o).length, free(1), free.name, free.length].join()",
            "use.js",
        )
        .unwrap();
    assert_eq!(
        rt.display_value(&v),
        "main:7:x:15,true,function,true,true,false,true,function,greet,1,0,main:9:1:9,free,2"
    );
    let v = rt
        .eval_script(
            "const kept = o.other; delete o.other;
             const gone = 'other' in o;
             o.other = kept;
             delete o.greet;
             o.greet = () => 'mine';
             [gone, o.other(), o.greet()].join()",
            "redefine.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "false,main:8::15,mine");
    rt.collect_garbage();
    let v = rt.eval_script("o.other()", "after-gc.js").unwrap();
    assert_eq!(rt.display_value(&v), "main:8::15");
}

#[test]
fn each_realm_reads_its_own_host_data() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_realm_host_data(Rc::new(String::from("main")));
    let main = rt.new_object();
    rt.define_host_method(main, "greet", 1, id(1));
    rt.set_global("m", Value::Object(main));
    let child = rt.create_realm();
    let frame = rt.with_realm(child, |rt| {
        rt.set_realm_host_data(Rc::new(String::from("frame")));
        let o = rt.new_object();
        rt.define_host_method(o, "greet", 1, id(2));
        Value::Object(o)
    });
    rt.set_global("f", frame);
    let v = rt
        .eval_script("[m.greet(), f.greet()].join()", "realms.js")
        .unwrap();
    assert_eq!(rt.display_value(&v), "main:1::15,frame:2::15");
}

#[test]
fn host_accessors_are_made_on_first_access_and_behave_as_accessors() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_realm_host_data(Rc::new(String::from("main")));
    let proto = rt.new_object();
    rt.define_host_accessor(proto, "label", id(3), Some(id(4)), false);
    rt.define_host_accessor(proto, "other", id(5), None, true);
    rt.set_global("P", Value::Object(proto));
    // Feature detection and the prototype chain before anything is made; a getter read
    // through an object made from the prototype in a loop (inline caches before and after
    // the pair exists); then the descriptor's shape and a setter call.
    let v = rt
        .eval_script(
            "const o = Object.create(P);
             const seen = ['label' in o, 'label' in P, Object.keys(P).join('/'),
               o.hasOwnProperty('label'), P.hasOwnProperty('label')];
             let reads = [];
             for (let i = 0; i < 3; i++) reads.push(o.label);
             const d = Object.getOwnPropertyDescriptor(P, 'label');
             const e = Object.getOwnPropertyDescriptor(P, 'other');
             o.label = 'v';
             o.other = 'ignored';
             [seen.join(), reads.join('|'), typeof d.get, typeof d.set, d.get.name, d.get.length,
              d.set.length, 'value' in d, d.enumerable, d.configurable, e.set, e.enumerable,
              d.get === Object.getOwnPropertyDescriptor(P, 'label').get,
              o.hasOwnProperty('other')].join()",
            "accessors.js",
        )
        .unwrap();
    assert_eq!(
        rt.display_value(&v),
        "true,true,other,false,true,main:3::15|main:3::15|main:3::15,function,function,\
         label,0,1,false,false,true,,true,true,false"
    );
    rt.collect_garbage();
    let v = rt
        .eval_script(
            "const f = Object.create(P);
             delete P.other;
             Object.defineProperty(P, 'label', { get() { return 'mine'; }, configurable: true });
             [f.label, 'other' in f, f.other].join()",
            "redefine.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "mine,false,");
}

/// `Object.assign` from an object whose enumerable host accessor is not made yet reads it
/// through its getter (and skips a non-enumerable one), as for any accessor.
#[test]
fn object_assign_reads_a_lazy_host_accessor_through_its_getter() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_realm_host_data(Rc::new(String::from("main")));
    let proto = rt.new_object();
    rt.define_host_accessor(proto, "hidden", id(8), None, false);
    rt.define_host_accessor(proto, "shown", id(9), None, true);
    rt.set_global("P", Value::Object(proto));
    let v = rt
        .eval_script(
            "const r = Object.assign({}, P);
             [Object.keys(r).join('/'), r.shown, 'hidden' in r,
              typeof Object.getOwnPropertyDescriptor(P, 'shown').get].join()",
            "assign.js",
        )
        .unwrap();
    assert_eq!(rt.display_value(&v), "shown,main:9::15,false,function");
}

#[test]
fn a_lazy_accessor_first_described_is_the_one_later_read() {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_realm_host_data(Rc::new(String::from("main")));
    let proto = rt.new_object();
    rt.define_host_accessor(proto, "label", id(6), Some(id(7)), false);
    rt.set_global("P", Value::Object(proto));
    let v = rt
        .eval_script(
            "const g = Object.getOwnPropertyDescriptor(P, 'label').get;
             const o = Object.create(P);
             [o.label, g.call(o), Object.getOwnPropertyDescriptor(P, 'label').get === g,
              Object.isFrozen(Object.freeze(P)), o.label].join()",
            "describe-first.js",
        )
        .unwrap();
    assert_eq!(
        rt.display_value(&v),
        "main:6::15,main:6::15,true,true,main:6::15"
    );
}
