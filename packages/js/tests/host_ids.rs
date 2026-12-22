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
