//! `Object` and `Object.prototype`.

use super::{arg, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::{ObjectKind, Slot};
use crate::runtime::Runtime;
use crate::runtime::ops::PropDesc;
use crate::shape::{ACCESSOR, CONFIGURABLE, ENUMERABLE, ROOT, WEC, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let o = make_ctor(rt, "Object", 1, object_ctor, op);
    rt.intrinsics.object = o;
    for (name, len, f) in [
        ("assign", 2, assign as crate::object::NativeFnPtr),
        ("create", 2, create),
        ("defineProperty", 3, define_property),
        ("defineProperties", 2, define_properties),
        ("entries", 1, entries),
        ("freeze", 1, freeze),
        ("fromEntries", 1, from_entries),
        ("getOwnPropertyDescriptor", 2, get_own_property_descriptor),
        ("getOwnPropertyDescriptors", 1, get_own_property_descriptors),
        ("getOwnPropertyNames", 1, get_own_property_names),
        ("getOwnPropertySymbols", 1, get_own_property_symbols),
        ("getPrototypeOf", 1, get_prototype_of),
        ("groupBy", 2, group_by),
        ("hasOwn", 2, has_own),
        ("is", 2, is),
        ("isExtensible", 1, is_extensible),
        ("isFrozen", 1, is_frozen),
        ("isSealed", 1, is_sealed),
        ("keys", 1, keys),
        ("preventExtensions", 1, prevent_extensions),
        ("seal", 1, seal),
        ("setPrototypeOf", 2, set_prototype_of),
        ("values", 1, values),
    ] {
        rt.define_method(o, name, len, f);
    }
    for (name, len, f) in [
        (
            "hasOwnProperty",
            1,
            has_own_property as crate::object::NativeFnPtr,
        ),
        ("isPrototypeOf", 1, is_prototype_of),
        ("propertyIsEnumerable", 1, property_is_enumerable),
        ("toLocaleString", 0, to_locale_string),
        ("toString", 0, to_string),
        ("valueOf", 0, value_of),
        ("__defineGetter__", 2, define_getter),
        ("__defineSetter__", 2, define_setter),
        ("__lookupGetter__", 1, lookup_getter),
        ("__lookupSetter__", 1, lookup_setter),
    ] {
        rt.define_method(op, name, len, f);
    }
    let get = rt.native_fn("get __proto__", 0, proto_get, false);
    let set = rt.native_fn("set __proto__", 1, proto_set, false);
    let key = rt.atoms.key_str("__proto__");
    rt.define_accessor(op, key, Some(get), Some(set), CONFIGURABLE);
}

fn object_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    if let Some(nt) = nt
        && nt.as_object() != Some(rt.intrinsics.object)
    {
        let op = rt.intrinsics.object_prototype;
        let p = rt.proto_from_ctor(Some(nt), op)?;
        return Ok(Value::Object(
            rt.new_object_with(Some(p), ObjectKind::Ordinary),
        ));
    }
    let v = arg(args, 0);
    if v.is_nullish() {
        return Ok(Value::Object(rt.new_object()));
    }
    Ok(Value::Object(rt.to_object(&v)?))
}

fn assign(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let to = rt.to_object(&arg(args, 0))?;
    let target = Value::Object(to);
    for src in args.iter().skip(1) {
        if src.is_nullish() {
            continue;
        }
        let from = rt.to_object(src)?;
        if assign_clone(rt, to, from) {
            continue;
        }
        if let Some(keys) = plain_own_keys(rt, from) {
            assign_keys(rt, &target, from, &keys)?;
            continue;
        }
        let keys = rt.own_property_keys(from)?;
        for k in keys {
            if let Some(d) = rt.get_own_property(from, k)?
                && d.enumerable == Some(true)
            {
                let v = rt.get(from, k)?;
                rt.put_v(&target, k, v, true)?;
            }
        }
    }
    Ok(target)
}

/// `Object.assign(to, from)` when `to` is an ordinary extensible object without named
/// properties that is no prototype, and `from` an ordinary shaped object without elements
/// whose properties are all enumerable, writable and configurable string-keyed data
/// properties: the spec's steps then define each of `from`'s properties on `to` in `from`'s
/// order, with its value and the default attributes (no prototype of `to` has a setter or a
/// read-only property of one of the names, checked once per source shape, target prototype
/// and prototype epoch), so `to` takes `from`'s shape and a copy of its slots. No script
/// runs. Returns false, changing nothing, for any other pair.
fn assign_clone(rt: &mut Runtime, to: Gc, from: Gc) -> bool {
    let (t, f) = (rt.heap.obj(to), rt.heap.obj(from));
    let (Some(shape), Some(ROOT)) = (f.shape(), t.shape()) else {
        return false;
    };
    if shape == ROOT
        || !matches!(f.kind, ObjectKind::Ordinary)
        || !matches!(t.kind, ObjectKind::Ordinary)
        || from == rt.intrinsics.global
        || to == rt.intrinsics.global
        || f.element_slots() != 0
        || !t.extensible()
        || t.is_proto()
    {
        return false;
    }
    let target_proto = t.proto;
    let entry = [
        shape + 1,
        target_proto.map_or(0, |p| p.index() + 1),
        rt.shapes.epoch(),
    ];
    let at = (shape as usize).wrapping_mul(0x9E37_79B9) >> 7 & (rt.assign_clone_cache.len() - 1);
    if rt.assign_clone_cache[at] != entry {
        let protos_allow = |rt: &Runtime, a: crate::value::Atom| {
            let mut cur = target_proto;
            while let Some(p) = cur {
                let po = rt.heap.obj(p);
                let ordinary = match po.kind {
                    ObjectKind::Ordinary | ObjectKind::Function(_) | ObjectKind::Error(_) => true,
                    ObjectKind::Array { .. } => a != names::LENGTH,
                    _ => false,
                };
                if !ordinary {
                    return false;
                }
                if let Some((_, prop)) = po.get_named(&rt.shapes, a) {
                    return prop.attrs & (ACCESSOR | WRITABLE) == WRITABLE;
                }
                cur = po.proto;
            }
            true
        };
        let fits = rt
            .shapes
            .keys(shape)
            .into_iter()
            .all(|(a, attrs)| attrs == WEC && !rt.atoms.is_symbol(a) && protos_allow(rt, a));
        if !fits {
            return false;
        }
        rt.assign_clone_cache[at] = entry;
    }
    rt.heap.copy_shaped_slots(to, from)
}

/// The own property keys of an object with ordinary storage, in `[[OwnPropertyKeys]]` order
/// (`None` for exotic objects).
fn plain_own_keys(rt: &Runtime, g: Gc) -> Option<Vec<PropertyKey>> {
    let o = rt.heap.obj(g);
    if !matches!(
        o.kind,
        ObjectKind::Ordinary
            | ObjectKind::Guarded(_)
            | ObjectKind::Function(_)
            | ObjectKind::Error(_)
    ) {
        return None;
    }
    Some(rt.ordinary_own_keys(g))
}

/// `Object.assign`'s copy of `from`'s own enumerable properties (`keys`, its own keys at the
/// start) onto `target`, for a `from` with ordinary storage: each property is read straight
/// from its storage instead of through a descriptor, and set with `[[Set]]`. A setter or
/// getter that runs may change `from`; every key is still looked up again when it is
/// reached, as the spec's `[[GetOwnProperty]]` does.
fn assign_keys(rt: &mut Runtime, target: &Value, from: Gc, keys: &[PropertyKey]) -> JsResult<()> {
    for &k in keys {
        rt.force_lazy_prototype(from, k);
        let Some(p) = rt.heap.obj(from).get_own(&rt.shapes, k) else {
            continue;
        };
        if p.attrs & ENUMERABLE == 0 {
            continue;
        }
        let v = match p.slot {
            Slot::Data(v) => {
                let v = v.get();
                if matches!(v, Value::Empty) {
                    return rt.reference_error("Cannot access binding before initialization");
                }
                v
            }
            Slot::Accessor { get: Some(f), .. } => {
                rt.call(&Value::Object(f), &Value::Object(from), &[])?
            }
            Slot::Accessor { get: None, .. } => Value::Undefined,
            Slot::LazyPrototype | Slot::LazyBuiltin(_) => rt.materialize_slot(from, k),
            // A host accessor pair not created yet: create it, then read through its getter.
            Slot::LazyAccessor(index) => match k {
                PropertyKey::Atom(atom) => match rt.materialize_accessor(from, atom, index) {
                    (Some(getter), _) => {
                        rt.call(&Value::Object(getter), &Value::Object(from), &[])?
                    }
                    (None, _) => Value::Undefined,
                },
                // Host accessors are only ever defined under names.
                PropertyKey::Index(_) => Value::Undefined,
            },
        };
        rt.put_v(target, k, v, true)?;
    }
    Ok(())
}

fn create(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let p = match arg(args, 0) {
        Value::Object(g) => Some(g),
        Value::Null => None,
        _ => return rt.type_error("Object prototype may only be an Object or null"),
    };
    let o = rt.new_object_with(p, ObjectKind::Ordinary);
    let props = arg(args, 1);
    if !props.is_undefined() {
        object_define_properties(rt, o, &props)?;
    }
    Ok(Value::Object(o))
}

fn define_property(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = arg(args, 0);
    let Value::Object(g) = o else {
        return rt.type_error("Object.defineProperty called on non-object");
    };
    let key = rt.to_property_key(&arg(args, 1))?;
    let d = rt.to_property_descriptor(&arg(args, 2))?;
    rt.define_property_or_throw(g, key, d)?;
    Ok(o)
}

pub fn object_define_properties(rt: &mut Runtime, o: Gc, props: &Value) -> JsResult<()> {
    let p = rt.to_object(props)?;
    let keys = rt.own_property_keys(p)?;
    let mut descs = Vec::new();
    for k in keys {
        rt.native_tick_building(descs.capacity() * size_of::<PropDesc>())?;
        if let Some(pd) = rt.get_own_property(p, k)?
            && pd.enumerable == Some(true)
        {
            let dv = rt.get(p, k)?;
            descs.push((k, rt.to_property_descriptor(&dv)?));
        }
    }
    for (k, d) in descs {
        rt.define_property_or_throw(o, k, d)?;
    }
    Ok(())
}

fn define_properties(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = arg(args, 0);
    let Value::Object(g) = o else {
        return rt.type_error("Object.defineProperties called on non-object");
    };
    object_define_properties(rt, g, &arg(args, 1))?;
    Ok(o)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Keys,
    Values,
    Entries,
}

/// `EnumerableOwnProperties` of an ordinary shaped object read straight from its elements
/// and slots: its keys always, its values when every enumerable string-keyed property is a
/// data property (then no script runs, so nothing changes while they are read). `None` for
/// any other object.
fn plain_enumerable(rt: &mut Runtime, o: Gc, kind: Kind) -> Option<Vec<Value>> {
    let (_, keys) = super::json::plain_keys(rt, o)?;
    let mut values = Vec::new();
    if !matches!(kind, Kind::Keys) {
        let obj = rt.heap.obj(o);
        values.reserve(keys.len());
        for &(k, slot) in &keys {
            let found = match k {
                PropertyKey::Index(i) if slot == u32::MAX => obj.get_element(i)?.slot,
                _ => obj.slot_at(slot)?,
            };
            let Slot::Data(v) = found else {
                return None;
            };
            values.push(v.get());
        }
    }
    Some(match kind {
        Kind::Values => values,
        Kind::Keys => keys.into_iter().map(|(k, _)| rt.key_to_value(k)).collect(),
        Kind::Entries => keys
            .into_iter()
            .zip(values)
            .map(|((k, _), v)| {
                let kv = rt.key_to_value(k);
                Value::Object(rt.new_array(vec![kv, v]))
            })
            .collect(),
    })
}

fn enumerable_own(rt: &mut Runtime, o: Gc, kind: Kind) -> JsResult<Vec<Value>> {
    if let Some(out) = plain_enumerable(rt, o, kind) {
        return Ok(out);
    }
    let keys = rt.own_property_keys(o)?;
    let mut out = Vec::new();
    for k in keys {
        rt.native_tick_building(out.capacity() * size_of::<Value>())?;
        if rt.key_is_symbol(k) {
            continue;
        }
        if let Some(d) = rt.get_own_property(o, k)?
            && d.enumerable == Some(true)
        {
            let kv = rt.key_to_value(k);
            match kind {
                Kind::Keys => out.push(kv),
                Kind::Values => out.push(rt.get(o, k)?),
                Kind::Entries => {
                    let v = rt.get(o, k)?;
                    out.push(Value::Object(rt.new_array(vec![kv, v])));
                }
            }
        }
    }
    Ok(out)
}

fn keys(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    let v = enumerable_own(rt, o, Kind::Keys)?;
    Ok(Value::Object(rt.new_array(v)))
}

fn values(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    let v = enumerable_own(rt, o, Kind::Values)?;
    Ok(Value::Object(rt.new_array(v)))
}

fn entries(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    let v = enumerable_own(rt, o, Kind::Entries)?;
    Ok(Value::Object(rt.new_array(v)))
}

fn set_integrity(rt: &mut Runtime, o: Gc, frozen: bool) -> JsResult<bool> {
    if !rt.prevent_extensions(o)? {
        return Ok(false);
    }
    let keys = rt.own_property_keys(o)?;
    for k in keys {
        let d = if frozen {
            match rt.get_own_property(o, k)? {
                Some(cur) if cur.is_accessor() => PropDesc {
                    configurable: Some(false),
                    ..PropDesc::default()
                },
                Some(_) => PropDesc {
                    configurable: Some(false),
                    writable: Some(false),
                    ..PropDesc::default()
                },
                None => continue,
            }
        } else {
            PropDesc {
                configurable: Some(false),
                ..PropDesc::default()
            }
        };
        rt.define_property_or_throw(o, k, d)?;
    }
    Ok(true)
}

fn test_integrity(rt: &mut Runtime, o: Gc, frozen: bool) -> JsResult<bool> {
    if rt.is_extensible(o)? {
        return Ok(false);
    }
    for k in rt.own_property_keys(o)? {
        if let Some(d) = rt.get_own_property(o, k)? {
            if d.configurable == Some(true) {
                return Ok(false);
            }
            if frozen && d.is_data() && d.writable == Some(true) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn freeze(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = arg(args, 0);
    if let Value::Object(g) = o
        && !set_integrity(rt, g, true)?
    {
        return rt.type_error("cannot freeze object");
    }
    Ok(o)
}

fn seal(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = arg(args, 0);
    if let Value::Object(g) = o
        && !set_integrity(rt, g, false)?
    {
        return rt.type_error("cannot seal object");
    }
    Ok(o)
}

fn is_frozen(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    match arg(args, 0) {
        Value::Object(g) => Ok(Value::Bool(test_integrity(rt, g, true)?)),
        _ => Ok(Value::Bool(true)),
    }
}

fn is_sealed(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    match arg(args, 0) {
        Value::Object(g) => Ok(Value::Bool(test_integrity(rt, g, false)?)),
        _ => Ok(Value::Bool(true)),
    }
}

fn from_entries(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let it = arg(args, 0);
    if it.is_nullish() {
        return rt.type_error("Object.fromEntries requires an iterable");
    }
    let o = rt.new_object();
    let (iter, next) = rt.get_iterator(&it)?;
    while let Some(entry) = rt.iterator_step_value(&iter, &next)? {
        let r = (|| {
            let Value::Object(e) = entry else {
                return rt.type_error("iterator value is not an entry object");
            };
            let k = rt.get(e, PropertyKey::Index(0))?;
            let v = rt.get(e, PropertyKey::Index(1))?;
            let key = rt.to_property_key(&k)?;
            rt.create_data_property_or_throw(o, key, v)
        })();
        if let Err(e) = r {
            let _ = rt.iterator_close(&iter);
            return Err(e);
        }
    }
    Ok(Value::Object(o))
}

fn get_own_property_descriptor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    let k = rt.to_property_key(&arg(args, 1))?;
    let d = rt.get_own_property(o, k)?;
    Ok(d.map_or(Value::Undefined, |d| rt.from_property_descriptor(&d)))
}

fn get_own_property_descriptors(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    let out = rt.new_object();
    for k in rt.own_property_keys(o)? {
        if let Some(d) = rt.get_own_property(o, k)? {
            let dv = rt.from_property_descriptor(&d);
            rt.create_data_property_or_throw(out, k, dv)?;
        }
    }
    Ok(Value::Object(out))
}

fn own_keys_filtered(rt: &mut Runtime, v: &Value, symbols: bool) -> JsResult<Value> {
    let o = rt.to_object(v)?;
    let keys = rt.own_property_keys(o)?;
    let keys: Vec<PropertyKey> = keys
        .into_iter()
        .filter(|k| rt.key_is_symbol(*k) == symbols)
        .collect();
    let vals: Vec<Value> = keys.into_iter().map(|k| rt.key_to_value(k)).collect();
    Ok(Value::Object(rt.new_array(vals)))
}

fn get_own_property_names(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    own_keys_filtered(rt, &arg(args, 0), false)
}

fn get_own_property_symbols(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    own_keys_filtered(rt, &arg(args, 0), true)
}

fn get_prototype_of(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    Ok(rt.get_prototype_of(o)?.map_or(Value::Null, Value::Object))
}

fn set_prototype_of(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = arg(args, 0);
    if o.is_nullish() {
        return rt.type_error("Object.setPrototypeOf called on null or undefined");
    }
    let p = match arg(args, 1) {
        Value::Object(g) => Some(g),
        Value::Null => None,
        _ => return rt.type_error("Object prototype may only be an Object or null"),
    };
    if let Value::Object(g) = o
        && !rt.set_prototype_of(g, p)?
    {
        return rt.type_error("cannot set prototype");
    }
    Ok(o)
}

fn group_by(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let groups = group_by_generic(rt, &arg(args, 0), &arg(args, 1), true)?;
    let o = rt.new_object_with(None, ObjectKind::Ordinary);
    for (k, vs) in groups {
        let arr = rt.new_array(vs);
        let key = rt.to_property_key(&k)?;
        rt.create_data_property_or_throw(o, key, Value::Object(arr))?;
    }
    Ok(Value::Object(o))
}

/// `GroupBy` shared with `Map.groupBy`.
pub fn group_by_generic(
    rt: &mut Runtime,
    items: &Value,
    cb: &Value,
    property_keys: bool,
) -> JsResult<Vec<(Value, Vec<Value>)>> {
    if items.is_nullish() {
        return rt.type_error("groupBy called on null or undefined");
    }
    if !rt.is_callable(cb) {
        return rt.throw_not_callable(cb);
    }
    let (iter, next) = rt.get_iterator(items)?;
    let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
    let mut k: u64 = 0;
    while let Some(v) = rt.iterator_step_value(&iter, &next)? {
        // Every item is in a group's list, and may have made the group.
        let items = usize::try_from(k).unwrap_or(usize::MAX);
        rt.native_tick_building(items.saturating_mul(2 * size_of::<(Value, Vec<Value>)>()))?;
        #[allow(clippy::cast_precision_loss)]
        let idx = Value::Number(k as f64);
        let key = match rt.call(cb, &Value::Undefined, &[v.clone(), idx]) {
            Ok(key) => key,
            Err(e) => {
                let _ = rt.iterator_close(&iter);
                return Err(e);
            }
        };
        let key = if property_keys {
            match rt.to_property_key(&key) {
                Ok(pk) => rt.key_to_value(pk),
                Err(e) => {
                    let _ = rt.iterator_close(&iter);
                    return Err(e);
                }
            }
        } else if let Value::Number(n) = key
            && n == 0.0
        {
            Value::Number(0.0)
        } else {
            key
        };
        match groups
            .iter_mut()
            .find(|(g, _)| g.same_value_zero(&key, &rt.heap))
        {
            Some((_, vs)) => vs.push(v),
            None => groups.push((key, vec![v])),
        }
        k += 1;
    }
    Ok(groups)
}

fn has_own(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(&arg(args, 0))?;
    let k = rt.to_property_key(&arg(args, 1))?;
    Ok(Value::Bool(rt.has_own_property(o, k)?))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn is(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(
        arg(args, 0).same_value(&arg(args, 1), &rt.heap),
    ))
}

fn is_extensible(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    match arg(args, 0) {
        Value::Object(g) => Ok(Value::Bool(rt.is_extensible(g)?)),
        _ => Ok(Value::Bool(false)),
    }
}

fn prevent_extensions(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = arg(args, 0);
    if let Value::Object(g) = o
        && !rt.prevent_extensions(g)?
    {
        return rt.type_error("'preventExtensions' on proxy: trap returned falsish");
    }
    Ok(o)
}

fn has_own_property(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let k = rt.to_property_key(&arg(args, 0))?;
    let o = rt.to_object(this)?;
    Ok(Value::Bool(rt.has_own_property(o, k)?))
}

fn is_prototype_of(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(mut v) = arg(args, 0) else {
        return Ok(Value::Bool(false));
    };
    let o = rt.to_object(this)?;
    loop {
        match rt.get_prototype_of(v)? {
            None => return Ok(Value::Bool(false)),
            Some(p) if p == o => return Ok(Value::Bool(true)),
            Some(p) => v = p,
        }
    }
}

fn property_is_enumerable(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let k = rt.to_property_key(&arg(args, 0))?;
    let o = rt.to_object(this)?;
    Ok(Value::Bool(
        rt.get_own_property(o, k)?
            .is_some_and(|d| d.enumerable == Some(true)),
    ))
}

fn to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    rt.invoke(this, names::TO_STRING.into(), &[])
}

/// `Object.prototype.toString`.
pub fn to_string(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let builtin = match this {
        Value::Undefined => "[object Undefined]",
        Value::Null => "[object Null]",
        _ => {
            let o = rt.to_object(this)?;
            let tag_base = match &rt.heap.obj(o).kind {
                ObjectKind::Array { .. } => "[object Array]",
                ObjectKind::Arguments { .. } => "[object Arguments]",
                ObjectKind::Function(_) | ObjectKind::Native(_) | ObjectKind::Bound(_) => {
                    "[object Function]"
                }
                ObjectKind::Error(_) => "[object Error]",
                ObjectKind::Boolean(_) => "[object Boolean]",
                ObjectKind::Number(_) => "[object Number]",
                ObjectKind::String(_) => "[object String]",
                ObjectKind::Date(_) => "[object Date]",
                ObjectKind::RegExp(_) => "[object RegExp]",
                ObjectKind::Proxy(p) => {
                    let p = *p;
                    if let Some(t) = p.target
                        && is_array_value(rt, &Value::Object(t))?
                    {
                        "[object Array]"
                    } else if p.callable {
                        "[object Function]"
                    } else {
                        "[object Object]"
                    }
                }
                _ => "[object Object]",
            };
            let tag = rt.get(o, symbols::TO_STRING_TAG.into())?;
            if let Value::String(s) = tag {
                let mut units: Vec<u16> = "[object ".encode_utf16().collect();
                s.append_to(&mut units, &rt.heap);
                units.push(u16::from(b']'));
                return Ok(Value::String(JsStr::from_units(units, &mut rt.heap)));
            }
            tag_base
        }
    };
    // The few results are atoms' shared strings rather than a new string per call.
    let a = rt.atoms.intern_str(builtin);
    Ok(Value::String(rt.atom_string(a)))
}

/// `IsArray` (sees through proxies).
pub fn is_array_value(rt: &mut Runtime, v: &Value) -> JsResult<bool> {
    let Value::Object(mut g) = *v else {
        return Ok(false);
    };
    loop {
        match &rt.heap.obj(g).kind {
            ObjectKind::Array { .. } => return Ok(true),
            ObjectKind::Proxy(p) => match p.target {
                Some(t) => g = t,
                None => return rt.type_error("proxy has been revoked"),
            },
            _ => return Ok(false),
        }
    }
}

fn value_of(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Object(rt.to_object(this)?))
}

fn define_getter(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    let f = arg(args, 1);
    if !rt.is_callable(&f) {
        return rt.type_error("getter must be a function");
    }
    let k = rt.to_property_key(&arg(args, 0))?;
    let d = PropDesc {
        get: Some(f),
        enumerable: Some(true),
        configurable: Some(true),
        ..PropDesc::default()
    };
    rt.define_property_or_throw(o, k, d)?;
    Ok(Value::Undefined)
}

fn define_setter(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    let f = arg(args, 1);
    if !rt.is_callable(&f) {
        return rt.type_error("setter must be a function");
    }
    let k = rt.to_property_key(&arg(args, 0))?;
    let d = PropDesc {
        set: Some(f),
        enumerable: Some(true),
        configurable: Some(true),
        ..PropDesc::default()
    };
    rt.define_property_or_throw(o, k, d)?;
    Ok(Value::Undefined)
}

fn lookup(rt: &mut Runtime, this: &Value, args: &[Value], getter: bool) -> JsResult<Value> {
    let mut o = rt.to_object(this)?;
    let k = rt.to_property_key(&arg(args, 0))?;
    loop {
        if let Some(d) = rt.get_own_property(o, k)? {
            if d.is_accessor() {
                return Ok(if getter { d.get } else { d.set }.unwrap_or_default());
            }
            return Ok(Value::Undefined);
        }
        match rt.get_prototype_of(o)? {
            Some(p) => o = p,
            None => return Ok(Value::Undefined),
        }
    }
}

fn lookup_getter(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    lookup(rt, this, args, true)
}

fn lookup_setter(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    lookup(rt, this, args, false)
}

fn proto_get(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    Ok(rt.get_prototype_of(o)?.map_or(Value::Null, Value::Object))
}

fn proto_set(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if this.is_nullish() {
        return rt.type_error("Object.prototype.__proto__ called on null or undefined");
    }
    let p = match arg(args, 0) {
        Value::Object(g) => Some(g),
        Value::Null => None,
        _ => return Ok(Value::Undefined),
    };
    if let Value::Object(g) = this
        && !rt.set_prototype_of(*g, p)?
    {
        return rt.type_error("cannot set prototype");
    }
    Ok(Value::Undefined)
}

#[allow(dead_code)]
const fn _attrs() -> u8 {
    WEC | ENUMERABLE | WRITABLE
}
