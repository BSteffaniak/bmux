//! Standard built-in objects.

mod array;
mod base64;
mod buffer;
mod collections;
pub mod date;
pub mod disposable;
mod error;
mod es2025;
mod from_async;
pub mod function;
mod global;
mod iterator;
pub use iterator::create_array_iterator;
mod iterator_helpers;
pub mod json;
mod math;
mod number;
mod object;
pub mod promise;
mod reflect;
pub mod regexp;
mod set_methods;
pub mod string;
pub mod symbol;
pub mod typed_array;
mod weakref;

use crate::atoms::names;
use crate::object::NativeFnPtr;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::value::{Gc, JsResult, PropertyKey, Value};

/// The argument at `i`, or undefined.
pub fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or_default()
}

/// Creates a constructor with `prototype` linked both ways and installs it as a global.
pub fn make_ctor(rt: &mut Runtime, name: &str, length: u32, f: NativeFnPtr, proto: Gc) -> Gc {
    let c = make_class(rt, name, length, f, proto);
    define_global(rt, name, c);
    c
}

fn define_global(rt: &mut Runtime, name: &str, object: Gc) {
    let g = rt.intrinsics.global;
    let key = rt.atoms.key_str(name);
    let attrs = WRITABLE | CONFIGURABLE;
    rt.define_value(g, key, Value::Object(object), attrs);
}

/// [`make_ctor`] without the global.
fn make_class(rt: &mut Runtime, name: &str, length: u32, f: NativeFnPtr, proto: Gc) -> Gc {
    let c = rt.native_fn(name, length, f, true);
    rt.define_value(c, names::PROTOTYPE.into(), Value::Object(proto), 0);
    rt.define_value(
        proto,
        names::CONSTRUCTOR.into(),
        Value::Object(c),
        WRITABLE | CONFIGURABLE,
    );
    c
}

/// Creates the global `name` of the current realm that is made on first access (`Intl` and the
/// [`disposable::LazyClass`]es), stores it in its slot and returns it.
pub fn materialize_global(rt: &mut Runtime, name: crate::value::Atom) -> Value {
    let class = disposable::LazyClass::ALL
        .into_iter()
        .find(|class| rt.atoms.intern_str(class.name()) == name);
    let Some(class) = class else {
        return crate::intl::materialize(rt);
    };
    class.ensure(rt);
    let g = rt.intrinsics.global;
    rt.heap
        .obj(g)
        .get_named(&rt.shapes, name)
        .map_or(Value::Undefined, |(_, p)| p.slot.value())
}

/// Defines a getter-only accessor.
pub fn getter(rt: &mut Runtime, obj: Gc, key: PropertyKey, name: &str, f: NativeFnPtr) -> Gc {
    let fname = match key {
        PropertyKey::Atom(a) if rt.atoms.is_symbol(a) => {
            format!(
                "get [{}]",
                rt.atoms
                    .description(a)
                    .map_or_default(crate::string::ConstStr::to_rust_string)
            )
        }
        _ => ["get ", name].concat(),
    };
    let g = rt.native_fn(&fname, 0, f, false);
    rt.define_accessor(obj, key, Some(g), None, CONFIGURABLE);
    g
}

/// Installs every builtin.
pub fn install(rt: &mut Runtime) {
    function::install(rt);
    object::install(rt);
    error::install(rt);
    symbol::install(rt);
    iterator::install(rt);
    array::install(rt);
    string::install(rt);
    number::install(rt);
    math::install(rt);
    json::install(rt);
    promise::install(rt);
    collections::install(rt);
    reflect::install(rt);
    global::install(rt);
    date::install(rt);
    regexp::install(rt);
    buffer::install(rt);
    typed_array::install(rt);
    weakref::install(rt);
    disposable::install(rt);
    set_methods::install(rt);
    iterator_helpers::install(rt);
    es2025::install(rt);
    base64::install(rt);
    from_async::install(rt);
    crate::intl::install(rt);
}

/// Throws a `TypeError` naming the method when `this` has the wrong type.
pub fn incompatible<T>(rt: &mut Runtime, method: &str) -> JsResult<T> {
    rt.type_error(&format!("{method} called on incompatible receiver"))
}
