//! `Reflect` and `Proxy`.

use super::arg;
use crate::atoms::{names, symbols};
use crate::object::{NativeImpl, ObjectKind, ProxyData};
use crate::runtime::{Runtime, native_data};
use crate::shape::{CONFIGURABLE, WEC, WRITABLE};
use crate::value::{Gc, JsResult, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let r = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    let g = rt.intrinsics.global;
    let k = rt.atoms.key_str("Reflect");
    rt.define_value(g, k, Value::Object(r), WRITABLE | CONFIGURABLE);
    let string_value = Value::string_in("Reflect", &mut rt.heap);
    rt.define_value(r, symbols::TO_STRING_TAG.into(), string_value, CONFIGURABLE);
    let methods: &[(&str, u32, crate::object::NativeFnPtr)] = &[
        ("apply", 3, apply),
        ("construct", 2, construct),
        ("defineProperty", 3, define_property),
        ("deleteProperty", 2, delete_property),
        ("get", 2, get),
        ("getOwnPropertyDescriptor", 2, get_own_property_descriptor),
        ("getPrototypeOf", 1, get_prototype_of),
        ("has", 2, has),
        ("isExtensible", 1, is_extensible),
        ("ownKeys", 1, own_keys),
        ("preventExtensions", 1, prevent_extensions),
        ("set", 3, set),
        ("setPrototypeOf", 2, set_prototype_of),
    ];
    for (n, l, f) in methods {
        rt.define_method(r, n, *l, *f);
    }
    let p = rt.native_fn("Proxy", 2, proxy_ctor, true);
    rt.intrinsics.proxy = p;
    let k = rt.atoms.key_str("Proxy");
    rt.define_value(g, k, Value::Object(p), WRITABLE | CONFIGURABLE);
    rt.define_method(p, "revocable", 2, revocable);
}

fn target(rt: &mut Runtime, args: &[Value], method: &str) -> JsResult<Gc> {
    match arg(args, 0) {
        Value::Object(g) => Ok(g),
        _ => rt.type_error(&format!("Reflect.{method} called on non-object")),
    }
}

fn apply(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return rt.type_error("Reflect.apply target is not callable");
    }
    let list = rt.list_from_array_like(&arg(args, 2))?;
    rt.call(&f, &arg(args, 1), &list)
}

fn construct(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let f = arg(args, 0);
    if !rt.is_constructor(&f) {
        return rt.type_error("Reflect.construct target is not a constructor");
    }
    let nt = if args.len() > 2 {
        args[2].clone()
    } else {
        f.clone()
    };
    if !rt.is_constructor(&nt) {
        return rt.type_error("Reflect.construct newTarget is not a constructor");
    }
    let list = rt.list_from_array_like(&arg(args, 1))?;
    rt.construct(&f, &list, Some(&nt))
}

fn define_property(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "defineProperty")?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let d = rt.to_property_descriptor(&arg(args, 2))?;
    Ok(Value::Bool(rt.define_own_property(t, k, d)?))
}

fn delete_property(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "deleteProperty")?;
    let k = rt.to_property_key(&arg(args, 1))?;
    Ok(Value::Bool(rt.delete(t, k)?))
}

fn get(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = target(rt, args, "get")?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let receiver = if args.len() > 2 {
        args[2].clone()
    } else {
        Value::Object(t)
    };
    rt.get_with_receiver(t, k, &receiver)
}

fn get_own_property_descriptor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "getOwnPropertyDescriptor")?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let d = rt.get_own_property(t, k)?;
    Ok(d.map_or(Value::Undefined, |d| rt.from_property_descriptor(&d)))
}

fn get_prototype_of(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "getPrototypeOf")?;
    Ok(rt.get_prototype_of(t)?.map_or(Value::Null, Value::Object))
}

fn has(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = target(rt, args, "has")?;
    let k = rt.to_property_key(&arg(args, 1))?;
    Ok(Value::Bool(rt.has_property(t, k)?))
}

fn is_extensible(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "isExtensible")?;
    Ok(Value::Bool(rt.is_extensible(t)?))
}

fn own_keys(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = target(rt, args, "ownKeys")?;
    let keys = rt.own_property_keys(t)?;
    let vals: Vec<Value> = keys.into_iter().map(|k| rt.key_to_value(k)).collect();
    Ok(Value::Object(rt.new_array(vals)))
}

fn prevent_extensions(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "preventExtensions")?;
    Ok(Value::Bool(rt.prevent_extensions(t)?))
}

fn set(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let t = target(rt, args, "set")?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let receiver = if args.len() > 3 {
        args[3].clone()
    } else {
        Value::Object(t)
    };
    Ok(Value::Bool(rt.set(t, k, arg(args, 2), &receiver)?))
}

fn set_prototype_of(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let t = target(rt, args, "setPrototypeOf")?;
    let p = match arg(args, 1) {
        Value::Object(g) => Some(g),
        Value::Null => None,
        _ => return rt.type_error("Object prototype may only be an Object or null"),
    };
    Ok(Value::Bool(rt.set_prototype_of(t, p)?))
}

fn proxy_create(rt: &mut Runtime, t: &Value, h: &Value) -> JsResult<Gc> {
    let (Value::Object(tg), Value::Object(hg)) = (t, h) else {
        return rt.type_error("Cannot create proxy with a non-object as target or handler");
    };
    let callable = rt.is_callable(t);
    let constructor = rt.is_constructor(t);
    Ok(rt.new_object_with(
        None,
        ObjectKind::Proxy(ProxyData {
            target: Some(*tg),
            handler: Some(*hg),
            callable,
            constructor,
        }),
    ))
}

fn proxy_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    if nt.is_none() {
        return rt.type_error("Constructor Proxy requires 'new'");
    }
    Ok(Value::Object(proxy_create(
        rt,
        &arg(args, 0),
        &arg(args, 1),
    )?))
}

fn revocable(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let p = proxy_create(rt, &arg(args, 0), &arg(args, 1))?;
    let revoke = rt.native_fn_with(
        "",
        0,
        NativeImpl::Builtin(revoke),
        false,
        vec![Value::Object(p)],
    );
    let o = rt.new_object();
    rt.define_value(o, names::PROXY.into(), Value::Object(p), WEC);
    rt.define_value(o, names::REVOKE.into(), Value::Object(revoke), WEC);
    Ok(Value::Object(o))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn revoke(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Value::Object(p) = native_data(rt, 0) {
        if let ObjectKind::Proxy(d) = &mut rt.heap.obj_mut(p).kind {
            d.target = None;
            d.handler = None;
        }
        if let Some(callee) = rt.current_callee()
            && let ObjectKind::Native(n) = &mut rt.heap.obj_mut(callee).kind
        {
            n.data.clear();
        }
    }
    Ok(Value::Undefined)
}
