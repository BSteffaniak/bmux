//! Iterator helpers (ES2025): the `Iterator` constructor, `Iterator.from`, and the lazy
//! (`map`, `filter`, `take`, `drop`, `flatMap`) and eager (`reduce`, `toArray`, `forEach`,
//! `some`, `every`, `find`) methods of `Iterator.prototype`.
//!
//! A lazy helper is an object whose internal slots ([`IteratorHelperData`]) hold the
//! underlying iterator and the generator state of the spec's closure; `next` runs one step of
//! that closure natively.

use super::arg;
use super::set_methods::close_on_throw;
use crate::atoms::{names, symbols};
use crate::object::{HelperOp, HelperState, IteratorHelperData, ObjectKind};
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::value::{Gc, JsResult, PropertyKey, Value};

pub(super) fn install(rt: &mut Runtime) {
    let ip = rt.intrinsics.iterator_prototype;
    let c = super::make_ctor(rt, "Iterator", 0, iterator_ctor, ip);
    rt.intrinsics.iterator = c;
    rt.define_method(c, "from", 1, iterator_from);
    // `constructor` and `@@toStringTag` are accessors (web compatibility: pages assign them).
    let get = rt.native_fn("get constructor", 0, get_constructor, false);
    let set = rt.native_fn("set constructor", 1, set_constructor, false);
    rt.define_accessor(
        ip,
        names::CONSTRUCTOR.into(),
        Some(get),
        Some(set),
        CONFIGURABLE,
    );
    let get = rt.native_fn("get [Symbol.toStringTag]", 0, get_tag, false);
    let set = rt.native_fn("set [Symbol.toStringTag]", 1, set_tag, false);
    rt.define_accessor(
        ip,
        symbols::TO_STRING_TAG.into(),
        Some(get),
        Some(set),
        CONFIGURABLE,
    );
    rt.define_method(ip, "map", 1, map);
    rt.define_method(ip, "filter", 1, filter);
    rt.define_method(ip, "take", 1, take);
    rt.define_method(ip, "drop", 1, drop);
    rt.define_method(ip, "flatMap", 1, flat_map);
    rt.define_method(ip, "reduce", 1, reduce);
    rt.define_method(ip, "toArray", 0, to_array);
    rt.define_method(ip, "forEach", 1, for_each);
    rt.define_method(ip, "some", 1, some);
    rt.define_method(ip, "every", 1, every);
    rt.define_method(ip, "find", 1, find);

    let hp = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.iterator_helper_prototype = hp;
    rt.define_method(hp, "next", 0, helper_next);
    rt.define_method(hp, "return", 0, helper_return);
    let tag = Value::string_in("Iterator Helper", &mut rt.heap);
    rt.define_value(hp, symbols::TO_STRING_TAG.into(), tag, CONFIGURABLE);
    let wp = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.wrap_for_valid_iterator_prototype = wp;
    rt.define_method(wp, "next", 0, wrap_next);
    rt.define_method(wp, "return", 0, wrap_return);
}

fn iterator_ctor(rt: &mut Runtime, _: &Value, _: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor Iterator requires 'new'");
    };
    if nt.as_object() == Some(rt.intrinsics.iterator) {
        return rt.type_error("Iterator is abstract and cannot be constructed directly");
    }
    let ip = rt.intrinsics.iterator_prototype;
    let proto = rt.proto_from_ctor(Some(nt), ip)?;
    Ok(Value::Object(
        rt.new_object_with(Some(proto), ObjectKind::Ordinary),
    ))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
const fn get_constructor(
    rt: &mut Runtime,
    _: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    Ok(Value::Object(rt.intrinsics.iterator))
}

fn set_constructor(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let home = rt.intrinsics.iterator_prototype;
    setter_ignoring_prototype(rt, this, home, names::CONSTRUCTOR.into(), arg(args, 0))?;
    Ok(Value::Undefined)
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn get_tag(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(rt.string_value("Iterator"))
}

fn set_tag(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let home = rt.intrinsics.iterator_prototype;
    setter_ignoring_prototype(rt, this, home, symbols::TO_STRING_TAG.into(), arg(args, 0))?;
    Ok(Value::Undefined)
}

/// `SetterThatIgnoresPrototypeProperties`.
pub(super) fn setter_ignoring_prototype(
    rt: &mut Runtime,
    this: &Value,
    home: Gc,
    key: PropertyKey,
    v: Value,
) -> JsResult<()> {
    let Value::Object(o) = this else {
        return rt.type_error("setter called on a non-object");
    };
    let o = *o;
    if o == home {
        return rt.type_error("cannot set this property on the prototype itself");
    }
    if rt.get_own_property(o, key)?.is_none() {
        rt.create_data_property_or_throw(o, key, v)?;
    } else if !rt.set(o, key, v, this)? {
        return rt.type_error("cannot assign to a read-only property");
    }
    Ok(())
}

// ----- iterator records -----

/// `GetIteratorDirect`: (iterator, its `next`).
fn iterator_direct(rt: &mut Runtime, o: &Value) -> JsResult<(Value, Value)> {
    let next = rt.get_v(o, names::NEXT.into())?;
    Ok((o.clone(), next))
}

/// `GetIteratorFlattenable`.
fn iterator_flattenable(rt: &mut Runtime, v: &Value, strings: bool) -> JsResult<(Value, Value)> {
    if !(v.is_object() || strings && matches!(v, Value::String(_))) {
        return rt.type_error("the value is not an iterator or iterable");
    }
    let iterator = match rt.get_method(v, symbols::ITERATOR.into())? {
        None => v.clone(),
        Some(m) => rt.call(&m, v, &[])?,
    };
    if !iterator.is_object() {
        return rt.type_error("the iterator is not an object");
    }
    iterator_direct(rt, &iterator)
}

/// `IteratorStep` without reading `value`: whether a result was produced.
fn step(rt: &mut Runtime, it: &(Value, Value)) -> JsResult<bool> {
    let r = rt.call(&it.1, &it.0, &[])?;
    if !r.is_object() {
        return rt.type_error("the iterator result is not an object");
    }
    Ok(!rt.get_v(&r, names::DONE.into())?.truthy(&rt.heap))
}

fn step_value(rt: &mut Runtime, it: &(Value, Value)) -> JsResult<Option<Value>> {
    rt.iterator_step_value(&it.0, &it.1)
}

/// The receiver of an `Iterator.prototype` method; `TypeError` for a non-object.
fn receiver(rt: &mut Runtime, this: &Value) -> JsResult<Value> {
    if this.is_object() {
        Ok(this.clone())
    } else {
        rt.type_error("Iterator.prototype method called on a non-object")
    }
}

/// A callable callback, or the underlying iterator closed and a `TypeError`.
fn callback(rt: &mut Runtime, o: &Value, f: &Value) -> JsResult<()> {
    if rt.is_callable(f) {
        return Ok(());
    }
    let e = rt
        .type_error::<()>("the callback is not a function")
        .unwrap_err();
    Err(close_on_throw(rt, o, e))
}

/// Calls `f`, closing the iterator if it throws.
fn call_closing(rt: &mut Runtime, it: &Value, f: &Value, args: &[Value]) -> JsResult<Value> {
    match rt.call(f, &Value::Undefined, args) {
        Ok(v) => Ok(v),
        Err(e) => Err(close_on_throw(rt, it, e)),
    }
}

// ----- lazy helpers -----

fn new_helper(
    rt: &mut Runtime,
    op: HelperOp,
    iterated: (Value, Value),
    func: Value,
    counter: f64,
) -> Value {
    let proto = if op == HelperOp::Wrap {
        rt.intrinsics.wrap_for_valid_iterator_prototype
    } else {
        rt.intrinsics.iterator_helper_prototype
    };
    let data = IteratorHelperData {
        op,
        state: HelperState::Start,
        iterated,
        func,
        counter,
        inner: None,
    };
    Value::Object(rt.new_object_with(Some(proto), ObjectKind::IteratorHelper(Box::new(data))))
}

fn callback_helper(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    op: HelperOp,
) -> JsResult<Value> {
    let o = receiver(rt, this)?;
    let f = arg(args, 0);
    callback(rt, &o, &f)?;
    let it = iterator_direct(rt, &o)?;
    Ok(new_helper(rt, op, it, f, 0.0))
}

fn map(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    callback_helper(rt, this, args, HelperOp::Map)
}

fn filter(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    callback_helper(rt, this, args, HelperOp::Filter)
}

fn flat_map(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    callback_helper(rt, this, args, HelperOp::FlatMap)
}

fn limit_helper(rt: &mut Runtime, this: &Value, args: &[Value], op: HelperOp) -> JsResult<Value> {
    let o = receiver(rt, this)?;
    let n = match rt.to_number(&arg(args, 0)) {
        Ok(n) => n,
        Err(e) => return Err(close_on_throw(rt, &o, e)),
    };
    if n.is_nan() || (n.is_finite() && n > 9_007_199_254_740_991.0) {
        let e = rt
            .range_error::<()>("the limit must be a non-negative integer")
            .unwrap_err();
        return Err(close_on_throw(rt, &o, e));
    }
    let limit = crate::number::to_integer_or_infinity(n);
    if limit < 0.0 {
        let e = rt
            .range_error::<()>("the limit must be a non-negative integer")
            .unwrap_err();
        return Err(close_on_throw(rt, &o, e));
    }
    let it = iterator_direct(rt, &o)?;
    Ok(new_helper(rt, op, it, Value::Undefined, limit))
}

fn take(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    limit_helper(rt, this, args, HelperOp::Take)
}

fn drop(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    limit_helper(rt, this, args, HelperOp::Drop)
}

fn helper_data(rt: &Runtime, this: &Value) -> Option<(Gc, IteratorHelperData)> {
    let Value::Object(g) = this else { return None };
    match &rt.heap.obj(*g).kind {
        ObjectKind::IteratorHelper(h) => Some((*g, (**h).clone())),
        _ => None,
    }
}

fn store(rt: &mut Runtime, g: Gc, f: impl FnOnce(&mut IteratorHelperData)) {
    if let ObjectKind::IteratorHelper(h) = &mut rt.heap.obj_mut(g).kind {
        f(h);
    }
}

/// One step of a helper's closure: the next value, or `None` when it completes.
fn run_step(rt: &mut Runtime, g: Gc, mut h: IteratorHelperData) -> JsResult<Option<Value>> {
    let it = h.iterated.clone();
    match h.op {
        HelperOp::Map => {
            let Some(v) = step_value(rt, &it)? else {
                return Ok(None);
            };
            let mapped = call_closing(rt, &it.0, &h.func, &[v, Value::Number(h.counter)])?;
            store(rt, g, |d| d.counter += 1.0);
            Ok(Some(mapped))
        }
        HelperOp::Filter => loop {
            let Some(v) = step_value(rt, &it)? else {
                return Ok(None);
            };
            let selected =
                call_closing(rt, &it.0, &h.func, &[v.clone(), Value::Number(h.counter)])?;
            h.counter += 1.0;
            store(rt, g, |d| d.counter = h.counter);
            if selected.truthy(&rt.heap) {
                return Ok(Some(v));
            }
        },
        HelperOp::Take => {
            if h.counter == 0.0 {
                rt.iterator_close(&it.0)?;
                return Ok(None);
            }
            if h.counter != f64::INFINITY {
                store(rt, g, |d| d.counter -= 1.0);
            }
            step_value(rt, &it)
        }
        HelperOp::Drop => {
            #[allow(clippy::while_float)] // The remaining count is an integer or +Infinity.
            while h.counter > 0.0 {
                if h.counter != f64::INFINITY {
                    h.counter -= 1.0;
                    store(rt, g, |d| d.counter = h.counter);
                }
                if !step(rt, &it)? {
                    return Ok(None);
                }
            }
            step_value(rt, &it)
        }
        HelperOp::FlatMap => loop {
            if let Some(inner) = h.inner.clone() {
                let v = match step_value(rt, &inner) {
                    Ok(v) => v,
                    Err(e) => return Err(close_on_throw(rt, &it.0, e)),
                };
                if let Some(v) = v {
                    return Ok(Some(v));
                }
                h.inner = None;
                store(rt, g, |d| d.inner = None);
                continue;
            }
            let Some(v) = step_value(rt, &it)? else {
                return Ok(None);
            };
            let mapped = call_closing(rt, &it.0, &h.func, &[v, Value::Number(h.counter)])?;
            let inner = match iterator_flattenable(rt, &mapped, false) {
                Ok(i) => i,
                Err(e) => return Err(close_on_throw(rt, &it.0, e)),
            };
            h.counter += 1.0;
            h.inner = Some(inner.clone());
            store(rt, g, |d| {
                d.counter = h.counter;
                d.inner = Some(inner);
            });
        },
        HelperOp::Wrap => Ok(None),
    }
}

fn not_helper<T>(rt: &mut Runtime, what: &str) -> JsResult<T> {
    rt.type_error(&format!(
        "Iterator Helper {what} called on an incompatible receiver"
    ))
}

fn helper_next(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Some((g, h)) = helper_data(rt, this).filter(|(_, h)| h.op != HelperOp::Wrap) else {
        return not_helper(rt, "next");
    };
    match h.state {
        HelperState::Running => return rt.type_error("the iterator helper is already running"),
        HelperState::Done => return Ok(rt.iter_result(Value::Undefined, true)),
        HelperState::Start | HelperState::Yield => {}
    }
    store(rt, g, |d| d.state = HelperState::Running);
    let r = run_step(rt, g, h);
    let state = match &r {
        Ok(Some(_)) => HelperState::Yield,
        _ => HelperState::Done,
    };
    store(rt, g, |d| d.state = state);
    Ok(match r? {
        Some(v) => rt.iter_result(v, false),
        None => rt.iter_result(Value::Undefined, true),
    })
}

fn helper_return(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Some((g, h)) = helper_data(rt, this).filter(|(_, h)| h.op != HelperOp::Wrap) else {
        return not_helper(rt, "return");
    };
    match h.state {
        HelperState::Running => return rt.type_error("the iterator helper is already running"),
        HelperState::Done => return Ok(rt.iter_result(Value::Undefined, true)),
        HelperState::Start => {
            store(rt, g, |d| d.state = HelperState::Done);
            rt.iterator_close(&h.iterated.0)?;
            return Ok(rt.iter_result(Value::Undefined, true));
        }
        HelperState::Yield => {}
    }
    store(rt, g, |d| d.state = HelperState::Running);
    let mut r = Ok(());
    if let Some((inner, _)) = &h.inner {
        r = rt.iterator_close(inner);
        if let Err(e) = r {
            r = Err(close_on_throw(rt, &h.iterated.0, e));
        }
    }
    if r.is_ok() {
        r = rt.iterator_close(&h.iterated.0);
    }
    store(rt, g, |d| {
        d.state = HelperState::Done;
        d.inner = None;
    });
    r?;
    Ok(rt.iter_result(Value::Undefined, true))
}

// ----- Iterator.from -----

fn iterator_from(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let it = iterator_flattenable(rt, &arg(args, 0), true)?;
    let c = Value::Object(rt.intrinsics.iterator);
    if rt.ordinary_has_instance(&c, &it.0)? {
        return Ok(it.0);
    }
    Ok(new_helper(rt, HelperOp::Wrap, it, Value::Undefined, 0.0))
}

fn wrap_data(rt: &mut Runtime, this: &Value, what: &str) -> JsResult<(Value, Value)> {
    match helper_data(rt, this) {
        Some((_, h)) if h.op == HelperOp::Wrap => Ok(h.iterated),
        _ => rt.type_error(&format!(
            "%WrapForValidIteratorPrototype%.{what} called on an incompatible receiver"
        )),
    }
}

fn wrap_next(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (it, next) = wrap_data(rt, this, "next")?;
    rt.call(&next, &it, &[])
}

fn wrap_return(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (it, _) = wrap_data(rt, this, "return")?;
    match rt.get_method(&it, names::RETURN.into())? {
        None => Ok(rt.iter_result(Value::Undefined, true)),
        Some(m) => rt.call(&m, &it, &[]),
    }
}

// ----- eager methods -----

fn reduce(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = receiver(rt, this)?;
    let f = arg(args, 0);
    callback(rt, &o, &f)?;
    let it = iterator_direct(rt, &o)?;
    let (mut acc, mut counter) = if args.len() < 2 {
        let Some(first) = step_value(rt, &it)? else {
            return rt.type_error("Reduce of an empty iterator with no initial value");
        };
        (first, 1.0)
    } else {
        (arg(args, 1), 0.0)
    };
    while let Some(v) = step_value(rt, &it)? {
        acc = call_closing(rt, &o, &f, &[acc, v, Value::Number(counter)])?;
        counter += 1.0;
    }
    Ok(acc)
}

fn to_array(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = receiver(rt, this)?;
    let it = iterator_direct(rt, &o)?;
    let mut items = Vec::new();
    while let Some(v) = step_value(rt, &it)? {
        rt.native_tick_building(items.capacity() * size_of::<Value>())?;
        items.push(v);
    }
    Ok(Value::Object(rt.new_array(items)))
}

/// What an eager predicate method does when the predicate holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Eager {
    ForEach,
    Some,
    Every,
    Find,
}

fn eager(rt: &mut Runtime, this: &Value, args: &[Value], kind: Eager) -> JsResult<Value> {
    let o = receiver(rt, this)?;
    let f = arg(args, 0);
    callback(rt, &o, &f)?;
    let it = iterator_direct(rt, &o)?;
    let mut counter = 0.0;
    while let Some(v) = step_value(rt, &it)? {
        let r = call_closing(rt, &o, &f, &[v.clone(), Value::Number(counter)])?;
        counter += 1.0;
        let stop = match kind {
            Eager::Some if r.truthy(&rt.heap) => Some(Value::Bool(true)),
            Eager::Every if !r.truthy(&rt.heap) => Some(Value::Bool(false)),
            Eager::Find if r.truthy(&rt.heap) => Some(v),
            Eager::ForEach | Eager::Some | Eager::Every | Eager::Find => None,
        };
        if let Some(result) = stop {
            rt.iterator_close(&o)?;
            return Ok(result);
        }
    }
    Ok(match kind {
        Eager::Some => Value::Bool(false),
        Eager::Every => Value::Bool(true),
        Eager::ForEach | Eager::Find => Value::Undefined,
    })
}

fn for_each(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    eager(rt, this, args, Eager::ForEach)
}

fn some(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    eager(rt, this, args, Eager::Some)
}

fn every(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    eager(rt, this, args, Eager::Every)
}

fn find(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    eager(rt, this, args, Eager::Find)
}
