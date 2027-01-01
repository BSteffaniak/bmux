//! `Error`, the native error types, `AggregateError` and `SuppressedError`.

use super::disposable::LazyClass;
use super::{arg, define_global, make_class, make_ctor};
use crate::atoms::names;
use crate::object::ObjectKind;
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, ENUMERABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let ep = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.error_prototype = ep;
    let e = make_ctor(rt, "Error", 1, error_ctor, ep);
    rt.intrinsics.error = e;
    let string_value = Value::string_in("Error", &mut rt.heap);
    rt.define_value(
        ep,
        names::NAME.into(),
        string_value,
        WRITABLE | CONFIGURABLE,
    );
    let string_value = Value::string_in("", &mut rt.heap);
    rt.define_value(
        ep,
        names::MESSAGE.into(),
        string_value,
        WRITABLE | CONFIGURABLE,
    );
    rt.define_method(ep, "toString", 0, error_to_string);
    // V8's stack API, which pages and error reporters rely on: a lazily formatted `stack`
    // (an accessor here, so errors carry no extra own property unless the host wants it: see
    // `Runtime::set_stacks_replaced`), `Error.captureStackTrace`
    // and `Error.stackTraceLimit`.
    let get = rt.native_fn("get stack", 0, stack_getter, false);
    let set = rt.native_fn("set stack", 1, stack_setter, false);
    rt.intrinsics.error_stack_get = get;
    rt.intrinsics.error_stack_set = set;
    rt.place_stack();
    rt.define_method(e, "captureStackTrace", 2, capture_stack_trace);
    rt.define_value(
        e,
        names::STACK_TRACE_LIMIT.into(),
        Value::from(crate::runtime::diagnostics::DEFAULT_STACK_TRACE_LIMIT),
        WRITABLE | CONFIGURABLE | ENUMERABLE,
    );
    let kinds: [(&str, crate::object::NativeFnPtr); 6] = [
        ("TypeError", type_error_ctor),
        ("RangeError", range_error_ctor),
        ("ReferenceError", reference_error_ctor),
        ("SyntaxError", syntax_error_ctor),
        ("EvalError", eval_error_ctor),
        ("URIError", uri_error_ctor),
    ];
    for (name, f) in kinds {
        let (c, p) = error_class(rt, name, 1, f);
        define_global(rt, name, c);
        let i = &mut rt.intrinsics;
        match name {
            "TypeError" => (i.type_error, i.type_error_prototype) = (c, p),
            "RangeError" => (i.range_error, i.range_error_prototype) = (c, p),
            "ReferenceError" => (i.reference_error, i.reference_error_prototype) = (c, p),
            "SyntaxError" => (i.syntax_error, i.syntax_error_prototype) = (c, p),
            "EvalError" => (i.eval_error, i.eval_error_prototype) = (c, p),
            _ => (i.uri_error, i.uri_error_prototype) = (c, p),
        }
    }
    let (a, ap) = error_class(rt, "AggregateError", 2, aggregate_error_ctor);
    define_global(rt, "AggregateError", a);
    rt.intrinsics.aggregate_error = a;
    rt.intrinsics.aggregate_error_prototype = ap;
}

/// `SuppressedError`: the constructor and its prototype.
pub(super) fn make_suppressed_error(rt: &mut Runtime) -> (Gc, Gc) {
    error_class(rt, "SuppressedError", 3, suppressed_error_ctor)
}

/// A subclass of `Error`, without its global: the constructor and its prototype.
fn error_class(
    rt: &mut Runtime,
    name: &str,
    length: u32,
    f: crate::object::NativeFnPtr,
) -> (Gc, Gc) {
    let (e, ep) = (rt.intrinsics.error, rt.intrinsics.error_prototype);
    let p = rt.new_object_with(Some(ep), ObjectKind::Ordinary);
    let c = make_class(rt, name, length, f, p);
    rt.heap.set_proto(c, Some(e), &rt.shapes);
    for (key, text) in [(names::NAME, name), (names::MESSAGE, "")] {
        let text = Value::string_in(text, &mut rt.heap);
        rt.define_value(p, key.into(), text, WRITABLE | CONFIGURABLE);
    }
    (c, p)
}

fn make_error_object(
    rt: &mut Runtime,
    nt: Option<&Value>,
    default_proto: Gc,
    message: &Value,
    options: &Value,
) -> JsResult<Gc> {
    let nt = nt
        .cloned()
        .or_else(|| rt.current_callee().map(Value::Object));
    let proto = rt.proto_from_ctor(nt.as_ref(), default_proto)?;
    let stack = Some(Box::new(rt.capture_stack(None)));
    let o = rt.new_object_with(Some(proto), ObjectKind::Error(stack));
    rt.add_own_stack(o);
    if !message.is_undefined() {
        let m = rt.to_string(message)?;
        rt.define_value(
            o,
            names::MESSAGE.into(),
            Value::String(m),
            WRITABLE | CONFIGURABLE,
        );
    }
    if let Value::Object(opts) = options
        && rt.has_property(*opts, names::CAUSE.into())?
    {
        let c = rt.get(*opts, names::CAUSE.into())?;
        rt.define_value(o, names::CAUSE.into(), c, WRITABLE | CONFIGURABLE);
    }
    Ok(o)
}

macro_rules! error_ctor {
    ($name:ident, $proto:ident) => {
        fn $name(
            rt: &mut Runtime,
            _: &Value,
            args: &[Value],
            nt: Option<&Value>,
        ) -> JsResult<Value> {
            let p = rt.intrinsics.$proto;
            Ok(Value::Object(make_error_object(
                rt,
                nt,
                p,
                &arg(args, 0),
                &arg(args, 1),
            )?))
        }
    };
}

error_ctor!(error_ctor, error_prototype);
error_ctor!(type_error_ctor, type_error_prototype);
error_ctor!(range_error_ctor, range_error_prototype);
error_ctor!(reference_error_ctor, reference_error_prototype);
error_ctor!(syntax_error_ctor, syntax_error_prototype);
error_ctor!(eval_error_ctor, eval_error_prototype);
error_ctor!(uri_error_ctor, uri_error_prototype);

fn aggregate_error_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let p = rt.intrinsics.aggregate_error_prototype;
    let o = make_error_object(rt, nt, p, &arg(args, 1), &arg(args, 2))?;
    let errors = arg(args, 0);
    let (iter, next) = rt.get_iterator(&errors)?;
    let mut list = Vec::new();
    while let Some(v) = rt.iterator_step_value(&iter, &next)? {
        list.push(v);
    }
    let arr = rt.new_array(list);
    rt.define_value(
        o,
        names::ERRORS.into(),
        Value::Object(arr),
        WRITABLE | CONFIGURABLE,
    );
    Ok(Value::Object(o))
}

fn suppressed_error_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let p = rt.intrinsics.suppressed_error_prototype;
    let o = make_error_object(rt, nt, p, &arg(args, 2), &Value::Undefined)?;
    define_suppressed(rt, o, arg(args, 0), arg(args, 1));
    Ok(Value::Object(o))
}

fn define_suppressed(rt: &mut Runtime, o: Gc, error: Value, suppressed: Value) {
    for (name, value) in [("error", error), ("suppressed", suppressed)] {
        let key = rt.atoms.key_str(name);
        rt.define_value(o, key, value, WRITABLE | CONFIGURABLE);
    }
}

/// The `SuppressedError` for `error`, thrown by a disposal after `suppressed` was thrown.
pub(super) fn suppressed_error(rt: &mut Runtime, error: Value, suppressed: Value) -> Value {
    let p = LazyClass::SuppressedError.ensure(rt);
    let made = rt.make_error(p, "An error was suppressed during disposal");
    if let Value::Object(o) = made {
        define_suppressed(rt, o, error, suppressed);
    }
    made
}

fn error_to_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(o) = this else {
        return rt.type_error("Error.prototype.toString called on non-object");
    };
    let o = *o;
    let name = rt.get(o, names::NAME.into())?;
    let name = if name.is_undefined() {
        JsStr::from_text("Error", &mut rt.heap)
    } else {
        rt.to_string(&name)?
    };
    let msg = rt.get(o, names::MESSAGE.into())?;
    let msg = if msg.is_undefined() {
        JsStr::empty(&rt.heap)
    } else {
        rt.to_string(&msg)?
    };
    if name.is_empty(&rt.heap) {
        return Ok(Value::String(msg));
    }
    if msg.is_empty(&rt.heap) {
        return Ok(Value::String(name));
    }
    Ok(Value::String(
        name.concat(JsStr::from_text(": ", &mut rt.heap), &mut rt.heap)
            .concat(msg, &mut rt.heap),
    ))
}

fn stack_getter(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Object(o) = this else {
        return rt.type_error("Error.prototype.stack getter called on non-object");
    };
    let holder = rt.stack_holder(*o);
    Ok(rt.error_stack(holder)?.unwrap_or_default())
}

fn stack_setter(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    rt.set_error_stack(this, arg(args, 0))?;
    Ok(Value::Undefined)
}

fn capture_stack_trace(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    rt.capture_stack_trace(&arg(args, 0), &arg(args, 1))?;
    Ok(Value::Undefined)
}
