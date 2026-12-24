//! `Function`, `Function.prototype` and `%ThrowTypeError%`.

use super::{arg, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::{BoundFunction, ObjectKind};
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::string::JsStr;
use crate::value::Val;
use crate::value::{JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let fp = rt.intrinsics.function_prototype;
    rt.define_value(fp, names::LENGTH.into(), Value::from(0), CONFIGURABLE);
    let string_value = Value::string_in("", &mut rt.heap);
    rt.define_value(fp, names::NAME.into(), string_value, CONFIGURABLE);
    let f = make_ctor(rt, "Function", 1, function_ctor, fp);
    rt.intrinsics.function = f;
    rt.define_method(fp, "call", 1, call);
    rt.define_method(fp, "apply", 2, apply);
    rt.define_method(fp, "bind", 1, bind);
    rt.define_method(fp, "toString", 0, to_string);
    let hi = rt.native_fn("[Symbol.hasInstance]", 1, has_instance, false);
    rt.define_value(fp, symbols::HAS_INSTANCE.into(), Value::Object(hi), 0);
    // %ThrowTypeError% and the poisoned `caller` / `arguments` accessors.
    let tte = rt.native_fn("", 0, throw_type_error, false);
    rt.heap.obj_mut(tte).set_extensible(false);
    let empty_name = Value::String(rt.heap.empty_str());
    rt.heap.reserve_slots(tte, 2);
    let shapes = &mut rt.shapes;
    let o = rt.heap.obj_mut(tte);
    o.put_named(
        shapes,
        names::LENGTH,
        crate::object::Slot::Data(Val::from(Value::from(0))),
        0,
    );
    o.put_named(
        shapes,
        names::NAME,
        crate::object::Slot::Data(Val::from(empty_name)),
        0,
    );
    rt.intrinsics.throw_type_error = tte;
    rt.define_accessor(fp, names::CALLER.into(), Some(tte), Some(tte), CONFIGURABLE);
    rt.define_accessor(
        fp,
        names::ARGUMENTS.into(),
        Some(tte),
        Some(tte),
        CONFIGURABLE,
    );
}

fn throw_type_error(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    // Non-strict ordinary functions expose `caller` and `arguments` as null (the legacy
    // extension), like other engines; every other receiver gets the TypeError.
    if let Value::Object(g) = this
        && let ObjectKind::Function(c) = &rt.heap.obj(*g).kind
        && !c.code().strict
        && c.code().kind == crate::ast::FunctionKind::Normal
        && !c.code().is_async
        && !c.code().is_generator
    {
        return Ok(Value::Null);
    }
    rt.type_error("'caller', 'callee', and 'arguments' properties may not be accessed")
}

fn function_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    rt.create_dynamic_function(args, nt, crate::runtime::DynamicKind::Normal)
}

/// `Function.prototype.call`, which the interpreter recognizes to call a bytecode target in
/// place.
pub const CALL: crate::object::NativeFnPtr = call;

/// `Function.prototype.apply`, which the interpreter recognizes to call a bytecode target in
/// place.
pub const APPLY: crate::object::NativeFnPtr = apply;

/// `Function.prototype[@@hasInstance]`, which `instanceof` runs inline when it finds it.
pub const HAS_INSTANCE: crate::object::NativeFnPtr = has_instance;

fn call(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if !rt.is_callable(this) {
        return rt.type_error("Function.prototype.call called on non-function");
    }
    let t = arg(args, 0);
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    rt.call(this, &t, rest)
}

fn apply(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if !rt.is_callable(this) {
        return rt.type_error("Function.prototype.apply called on non-function");
    }
    let t = arg(args, 0);
    let a = arg(args, 1);
    let list = if a.is_nullish() {
        Vec::new()
    } else {
        rt.list_from_array_like(&a)?
    };
    rt.call(this, &t, &list)
}

fn bind(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Object(target) = this else {
        return rt.type_error("Bind must be called on a function");
    };
    if !rt.is_callable(this) {
        return rt.type_error("Bind must be called on a function");
    }
    let target = *target;
    let bound_this = arg(args, 0);
    let bound_args: Vec<Value> = args.iter().skip(1).cloned().collect();
    let proto = rt.get_prototype_of(target)?;
    let nargs = bound_args.len();
    let bound = BoundFunction {
        target,
        this: bound_this,
        args: bound_args,
    };
    crate::heap::external::note(bound.heap_bytes());
    let g = rt.new_object_payload(proto, bound, ObjectKind::Bound, 3);
    let mut len = 0.0;
    if rt.has_own_property(target, names::LENGTH.into())? {
        let l = rt.get(target, names::LENGTH.into())?;
        if let Value::Number(n) = l {
            if n == f64::INFINITY {
                len = f64::INFINITY;
            } else if n.is_finite() {
                #[allow(clippy::cast_precision_loss)]
                let a = nargs as f64;
                len = (crate::number::to_integer_or_infinity(n) - a).max(0.0);
            }
        }
    }
    rt.define_value(g, names::LENGTH.into(), Value::Number(len), CONFIGURABLE);
    let n = rt.get(target, names::NAME.into())?;
    let n = match n {
        Value::String(s) => s,
        _ => JsStr::empty(&rt.heap),
    };
    let name = JsStr::from_text("bound ", &mut rt.heap).concat(n, &mut rt.heap);
    rt.define_value(g, names::NAME.into(), Value::String(name), CONFIGURABLE);
    Ok(Value::Object(g))
}

fn to_string(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return rt.type_error("Function.prototype.toString requires that 'this' be a Function");
    };
    let g = *g;
    match &rt.heap.obj(g).kind {
        ObjectKind::Function(c) => {
            if let Some(src) = c.code().source().cloned() {
                let (a, b) = c.code().span;
                if let Some(text) = src.get(a as usize..b as usize) {
                    // (Up to two bytes a character, and the string that holds them.)
                    rt.check_heap_room(2 * text.len())?;
                    return Ok(Value::string_in(text, &mut rt.heap));
                }
            }
            Ok(Value::string_in(
                "function () { [native code] }",
                &mut rt.heap,
            ))
        }
        ObjectKind::Bound(_) => Ok(Value::string_in(
            "function () { [native code] }",
            &mut rt.heap,
        )),
        ObjectKind::Native(_) => {
            let n = rt.get(g, names::NAME.into())?;
            let n = match n {
                Value::String(s) => s.to_rust_string(&rt.heap),
                _ => String::new(),
            };
            Ok(Value::string_in(
                format!("function {n}() {{ [native code] }}"),
                &mut rt.heap,
            ))
        }
        ObjectKind::Proxy(p) if p.callable => Ok(Value::string_in(
            "function () { [native code] }",
            &mut rt.heap,
        )),
        _ => rt.type_error("Function.prototype.toString requires that 'this' be a Function"),
    }
}

fn has_instance(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let v = arg(args, 0);
    Ok(Value::Bool(rt.ordinary_has_instance(this, &v)?))
}
