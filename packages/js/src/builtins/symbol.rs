//! `Symbol` and `Boolean`.

use super::{arg, getter, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::string::JsStr;
use crate::value::{JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let sp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.symbol_prototype = sp;
    let s = make_ctor(rt, "Symbol", 0, symbol_ctor, sp);
    rt.intrinsics.symbol = s;
    for (sym, description) in symbols::ALL {
        let key = rt.atoms.key_str(&description["Symbol.".len()..]);
        rt.define_value(s, key, Value::Symbol(*sym), 0);
    }
    rt.define_method(s, "for", 1, symbol_for);
    rt.define_method(s, "keyFor", 1, key_for);
    rt.define_method(sp, "toString", 0, symbol_to_string);
    rt.define_method(sp, "valueOf", 0, symbol_value_of);
    let key = rt.atoms.key_str("description");
    getter(rt, sp, key, "description", description);
    let tp = rt.native_fn("[Symbol.toPrimitive]", 1, symbol_value_of, false);
    rt.define_value(
        sp,
        symbols::TO_PRIMITIVE.into(),
        Value::Object(tp),
        CONFIGURABLE,
    );
    let string_value = Value::string_in("Symbol", &mut rt.heap);
    rt.define_value(
        sp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let bp = rt.new_object_with(Some(op), ObjectKind::Boolean(false));
    rt.intrinsics.boolean_prototype = bp;
    let b = make_ctor(rt, "Boolean", 1, boolean_ctor, bp);
    rt.intrinsics.boolean = b;
    rt.define_method(bp, "toString", 0, boolean_to_string);
    rt.define_method(bp, "valueOf", 0, boolean_value_of);
}

fn symbol_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    if nt.is_some() {
        return rt.type_error("Symbol is not a constructor");
    }
    let d = arg(args, 0);
    let desc = if d.is_undefined() {
        None
    } else {
        let s = rt.to_string(&d)?;
        Some(crate::string::ConstStr::from_slice(s.units(&rt.heap)))
    };
    Ok(Value::Symbol(rt.atoms.new_symbol(desc)))
}

fn symbol_for(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let k = rt.to_string(&arg(args, 0))?;
    let k = crate::string::ConstStr::from_slice(k.units(&rt.heap));
    Ok(Value::Symbol(rt.atoms.symbol_for(&k)))
}

fn key_for(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Symbol(s) = arg(args, 0) else {
        return rt.type_error("Symbol.keyFor requires a symbol");
    };
    Ok(match rt.atoms.key_for(s) {
        Some(k) => Value::String(rt.heap.alloc_str(k.units())),
        None => Value::Undefined,
    })
}

fn this_symbol(rt: &mut Runtime, this: &Value) -> JsResult<crate::value::Atom> {
    match this {
        Value::Symbol(s) => Ok(*s),
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::Symbol(s) => Ok(*s),
            _ => rt.type_error("not a Symbol"),
        },
        _ => rt.type_error("not a Symbol"),
    }
}

/// `SymbolDescriptiveString`.
pub fn descriptive_string(rt: &mut Runtime, s: crate::value::Atom) -> JsStr {
    let mut units: Vec<u16> = "Symbol(".encode_utf16().collect();
    if let Some(d) = rt.atoms.description(s) {
        units.extend_from_slice(d.units());
    }
    units.push(u16::from(b')'));
    JsStr::from_units(units, &mut rt.heap)
}

fn symbol_to_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let s = this_symbol(rt, this)?;
    Ok(Value::String(descriptive_string(rt, s)))
}

fn symbol_value_of(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    Ok(Value::Symbol(this_symbol(rt, this)?))
}

fn description(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let s = this_symbol(rt, this)?;
    Ok(match rt.atoms.description(s).cloned() {
        Some(d) => Value::String(rt.heap.alloc_str(d.units())),
        None => Value::Undefined,
    })
}

fn boolean_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let b = arg(args, 0).truthy(&rt.heap);
    match nt {
        None => Ok(Value::Bool(b)),
        Some(nt) => {
            let bp = rt.intrinsics.boolean_prototype;
            let p = rt.proto_from_ctor(Some(nt), bp)?;
            Ok(Value::Object(
                rt.new_object_with(Some(p), ObjectKind::Boolean(b)),
            ))
        }
    }
}

fn this_boolean(rt: &mut Runtime, this: &Value) -> JsResult<bool> {
    match this {
        Value::Bool(b) => Ok(*b),
        Value::Object(g) => match &rt.heap.obj(*g).kind {
            ObjectKind::Boolean(b) => Ok(*b),
            _ => rt.type_error("not a Boolean"),
        },
        _ => rt.type_error("not a Boolean"),
    }
}

fn boolean_to_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let b = this_boolean(rt, this)?;
    Ok(Value::string_in(
        if b { "true" } else { "false" },
        &mut rt.heap,
    ))
}

fn boolean_value_of(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    Ok(Value::Bool(this_boolean(rt, this)?))
}

#[allow(dead_code)]
const _N: crate::value::Atom = names::LENGTH;
