//! `Map`, `Set`, `WeakMap` and `WeakSet`.

use super::{arg, getter, incompatible, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::{IterKind, MapData, MapKey, ObjectKind};
use crate::runtime::Runtime;
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::value::{Gc, JsResult, Val, Value};

#[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let ip = rt.intrinsics.iterator_prototype;

    let mp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.map_prototype = mp;
    let m = make_ctor(rt, "Map", 0, map_ctor, mp);
    rt.intrinsics.map = m;
    rt.define_method(m, "groupBy", 2, map_group_by);
    getter(rt, m, symbols::SPECIES.into(), "[Symbol.species]", species);
    rt.define_method(mp, "clear", 0, map_clear);
    rt.define_method(mp, "delete", 1, map_delete);
    let entries = rt.define_method_eager(mp, "entries", 0, map_entries);
    rt.define_method(mp, "forEach", 1, map_for_each);
    rt.define_method(mp, "get", 1, map_get);
    rt.define_method(mp, "has", 1, map_has);
    rt.define_method(mp, "keys", 0, map_keys);
    rt.define_method(mp, "set", 2, map_set);
    getter(rt, mp, names::SIZE.into(), "size", map_size);
    rt.define_method(mp, "values", 0, map_values);
    rt.define_value(
        mp,
        symbols::ITERATOR.into(),
        Value::Object(entries),
        WRITABLE | CONFIGURABLE,
    );
    let string_value = Value::string_in("Map", &mut rt.heap);
    rt.define_value(
        mp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let mip = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.map_iterator_prototype = mip;
    rt.define_method(mip, "next", 0, map_iterator_next);
    let string_value = Value::string_in("Map Iterator", &mut rt.heap);
    rt.define_value(
        mip,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let sp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.set_prototype = sp;
    let s = make_ctor(rt, "Set", 0, set_ctor, sp);
    rt.intrinsics.set = s;
    getter(rt, s, symbols::SPECIES.into(), "[Symbol.species]", species);
    rt.define_method(sp, "add", 1, set_add);
    rt.define_method(sp, "clear", 0, set_clear);
    rt.define_method(sp, "delete", 1, set_delete);
    rt.define_method(sp, "entries", 0, set_entries);
    rt.define_method(sp, "forEach", 1, set_for_each);
    rt.define_method(sp, "has", 1, set_has);
    getter(rt, sp, names::SIZE.into(), "size", set_size);
    let values = rt.define_method_eager(sp, "values", 0, set_values);
    rt.define_value(
        sp,
        names::KEYS.into(),
        Value::Object(values),
        WRITABLE | CONFIGURABLE,
    );
    rt.define_value(
        sp,
        symbols::ITERATOR.into(),
        Value::Object(values),
        WRITABLE | CONFIGURABLE,
    );
    let string_value = Value::string_in("Set", &mut rt.heap);
    rt.define_value(
        sp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let sip = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.set_iterator_prototype = sip;
    rt.define_method(sip, "next", 0, set_iterator_next);
    let string_value = Value::string_in("Set Iterator", &mut rt.heap);
    rt.define_value(
        sip,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let wmp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.weakmap_prototype = wmp;
    let wm = make_ctor(rt, "WeakMap", 0, weakmap_ctor, wmp);
    rt.intrinsics.weakmap = wm;
    rt.define_method(wmp, "delete", 1, weakmap_delete);
    rt.define_method(wmp, "get", 1, weakmap_get);
    rt.define_method(wmp, "has", 1, weakmap_has);
    rt.define_method(wmp, "set", 2, weakmap_set);
    let string_value = Value::string_in("WeakMap", &mut rt.heap);
    rt.define_value(
        wmp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let wsp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.weakset_prototype = wsp;
    let ws = make_ctor(rt, "WeakSet", 0, weakset_ctor, wsp);
    rt.intrinsics.weakset = ws;
    rt.define_method(wsp, "add", 1, weakset_add);
    rt.define_method(wsp, "delete", 1, weakset_delete);
    rt.define_method(wsp, "has", 1, weakset_has);
    let string_value = Value::string_in("WeakSet", &mut rt.heap);
    rt.define_value(
        wsp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Coll {
    Map,
    Set,
    WeakMap,
    WeakSet,
}

fn data<'a>(rt: &'a mut Runtime, this: &Value, kind: Coll) -> Option<&'a mut MapData> {
    let Value::Object(g) = this else { return None };
    match (&mut rt.heap.obj_mut(*g).kind, kind) {
        (ObjectKind::Map(d), Coll::Map)
        | (ObjectKind::Set(d), Coll::Set)
        | (ObjectKind::WeakMap(d), Coll::WeakMap)
        | (ObjectKind::WeakSet(d), Coll::WeakSet) => Some(d),
        _ => None,
    }
}

fn check(rt: &mut Runtime, this: &Value, kind: Coll, method: &str) -> JsResult<()> {
    if data(rt, this, kind).is_none() {
        return incompatible(rt, method);
    }
    Ok(())
}

fn construct_collection(
    rt: &mut Runtime,
    nt: Option<&Value>,
    kind: Coll,
    iterable: &Value,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor requires 'new'");
    };
    let (default, okind, adder) = match kind {
        Coll::Map => (
            rt.intrinsics.map_prototype,
            ObjectKind::Map(Box::default()),
            names::SET,
        ),
        Coll::Set => (
            rt.intrinsics.set_prototype,
            ObjectKind::Set(Box::default()),
            names::ADD,
        ),
        Coll::WeakMap => (
            rt.intrinsics.weakmap_prototype,
            ObjectKind::WeakMap(Box::default()),
            names::SET,
        ),
        Coll::WeakSet => (
            rt.intrinsics.weakset_prototype,
            ObjectKind::WeakSet(Box::default()),
            names::ADD,
        ),
    };
    let proto = rt.proto_from_ctor(Some(nt), default)?;
    let o = rt.new_object_with(Some(proto), okind);
    if iterable.is_nullish() {
        return Ok(Value::Object(o));
    }
    let add = rt.get(o, adder.into())?;
    if !rt.is_callable(&add) {
        return rt.type_error("collection adder is not a function");
    }
    let (iter, next) = rt.get_iterator(iterable)?;
    while let Some(item) = rt.iterator_step_value(&iter, &next)? {
        let r = if matches!(kind, Coll::Map | Coll::WeakMap) {
            (|| {
                let Value::Object(e) = item else {
                    return rt.type_error("iterator value is not an entry object");
                };
                let k = rt.get(e, crate::value::PropertyKey::Index(0))?;
                let v = rt.get(e, crate::value::PropertyKey::Index(1))?;
                rt.call(&add, &Value::Object(o), &[k, v])
            })()
        } else {
            rt.call(&add, &Value::Object(o), &[item])
        };
        if let Err(e) = r {
            let _ = rt.iterator_close(&iter);
            return Err(e);
        }
    }
    Ok(Value::Object(o))
}

fn map_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    construct_collection(rt, nt, Coll::Map, &arg(args, 0))
}

fn set_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    construct_collection(rt, nt, Coll::Set, &arg(args, 0))
}

fn weakmap_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    construct_collection(rt, nt, Coll::WeakMap, &arg(args, 0))
}

fn weakset_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    construct_collection(rt, nt, Coll::WeakSet, &arg(args, 0))
}

fn map_group_by(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let groups = super::object::group_by_generic(rt, &arg(args, 0), &arg(args, 1), false)?;
    let mp = rt.intrinsics.map_prototype;
    let m = rt.new_object_with(Some(mp), ObjectKind::Map(Box::default()));
    for (k, vs) in groups {
        let arr = rt.new_array(vs);
        let key = MapKey::from_value(&k, &rt.heap);
        if let Some(d) = data(rt, &Value::Object(m), Coll::Map) {
            d.set(key, k, Value::Object(arr));
        }
    }
    Ok(Value::Object(m))
}

fn map_clear(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.clear")?;
    if let Some(d) = data(rt, this, Coll::Map) {
        d.clear();
    }
    Ok(Value::Undefined)
}

fn map_delete(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.delete")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::Map).is_some_and(|d| d.delete(&key))
    }))
}

fn map_get(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.get")?;
    let key = MapKey::from_value(&arg(args, 0), &rt.heap);
    let d = data(rt, this, Coll::Map).expect("checked");
    Ok(d.find(&key)
        .and_then(|i| d.entries[i].as_ref().map(|e| e.1.clone()))
        .unwrap_or_default())
}

fn map_has(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.has")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::Map).is_some_and(|d| d.find(&key).is_some())
    }))
}

fn map_set(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.set")?;
    let key = MapKey::from_value(&arg(args, 0), &rt.heap);
    if let Some(d) = data(rt, this, Coll::Map) {
        d.set(key, arg(args, 0), arg(args, 1));
    }
    Ok(this.clone())
}

fn map_size(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "get Map.prototype.size")?;
    let n = data(rt, this, Coll::Map).map_or(0, |d| d.live);
    Ok(Value::from(u32::try_from(n).unwrap_or(u32::MAX)))
}

fn for_each_generic(rt: &mut Runtime, this: &Value, args: &[Value], kind: Coll) -> JsResult<Value> {
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return rt.type_error("forEach callback is not a function");
    }
    let mut cb = rt.callback(&f, &arg(args, 1));
    let receiver = Val::from(this);
    let mut i = 0;
    loop {
        let entry = {
            let Some(d) = data(rt, this, kind) else { break };
            if i >= d.entries.len() {
                break;
            }
            d.entries[i].clone()
        };
        i += 1;
        if let Some((k, v)) = entry {
            if kind == Coll::Set {
                let k = Val::from(k);
                rt.call_callback(&mut cb, &[k.clone(), k, receiver.clone()])?;
            } else {
                rt.call_callback(&mut cb, &[Val::from(v), Val::from(k), receiver.clone()])?;
            }
        }
    }
    Ok(Value::Undefined)
}

fn map_for_each(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.forEach")?;
    for_each_generic(rt, this, args, Coll::Map)
}

fn make_iter(rt: &mut Runtime, this: &Value, kind: IterKind, set: bool) -> Value {
    let p = if set {
        rt.intrinsics.set_iterator_prototype
    } else {
        rt.intrinsics.map_iterator_prototype
    };
    Value::Object(rt.new_object_with(
        Some(p),
        ObjectKind::MapIterator {
            target: this.as_object(),
            index: 0,
            kind,
        },
    ))
}

fn map_entries(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.entries")?;
    Ok(make_iter(rt, this, IterKind::Entries, false))
}

fn map_keys(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.keys")?;
    Ok(make_iter(rt, this, IterKind::Keys, false))
}

fn map_values(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Map, "Map.prototype.values")?;
    Ok(make_iter(rt, this, IterKind::Values, false))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn iterator_next(rt: &mut Runtime, this: &Value, set: bool) -> JsResult<Value> {
    let Value::Object(it) = this else {
        return incompatible(rt, "next");
    };
    let it = *it;
    let (target, index, kind) = match &rt.heap.obj(it).kind {
        ObjectKind::MapIterator {
            target,
            index,
            kind,
        } => (*target, *index as usize, *kind),
        _ => return incompatible(rt, "next"),
    };
    let proto_ok = match (target, set) {
        (Some(t), true) => matches!(rt.heap.obj(t).kind, ObjectKind::Set(_)),
        (Some(t), false) => matches!(rt.heap.obj(t).kind, ObjectKind::Map(_)),
        (None, _) => true,
    };
    if !proto_ok {
        return incompatible(rt, "next");
    }
    let Some(t) = target else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    let kind_c = if set { Coll::Set } else { Coll::Map };
    let mut i = index;
    let found = {
        let d = data(rt, &Value::Object(t), kind_c).expect("collection");
        loop {
            if i >= d.entries.len() {
                break None;
            }
            let e = d.entries[i].clone();
            i += 1;
            if let Some(e) = e {
                break Some(e);
            }
        }
    };
    match found {
        None => {
            if let ObjectKind::MapIterator { target, .. } = &mut rt.heap.obj_mut(it).kind {
                *target = None;
            }
            Ok(rt.iter_result(Value::Undefined, true))
        }
        Some((k, v)) => {
            if let ObjectKind::MapIterator { index, .. } = &mut rt.heap.obj_mut(it).kind {
                *index = u32::try_from(i).unwrap_or(u32::MAX);
            }
            let r = match kind {
                IterKind::Keys => k,
                IterKind::Values => {
                    if set {
                        k
                    } else {
                        v
                    }
                }
                IterKind::Entries => {
                    let v = if set { k.clone() } else { v };
                    Value::Object(rt.new_array(vec![k, v]))
                }
            };
            Ok(rt.iter_result(r, false))
        }
    }
}

fn map_iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    iterator_next(rt, this, false)
}

fn set_iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    iterator_next(rt, this, true)
}

fn set_add(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.add")?;
    let k = arg(args, 0);
    let key = MapKey::from_value(&k, &rt.heap);
    if let Some(d) = data(rt, this, Coll::Set)
        && d.find(&key).is_none()
    {
        d.set(key, k, Value::Undefined);
    }
    Ok(this.clone())
}

fn set_clear(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.clear")?;
    if let Some(d) = data(rt, this, Coll::Set) {
        d.clear();
    }
    Ok(Value::Undefined)
}

fn set_delete(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.delete")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::Set).is_some_and(|d| d.delete(&key))
    }))
}

fn set_has(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.has")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::Set).is_some_and(|d| d.find(&key).is_some())
    }))
}

fn set_size(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Set, "get Set.prototype.size")?;
    let n = data(rt, this, Coll::Set).map_or(0, |d| d.live);
    Ok(Value::from(u32::try_from(n).unwrap_or(u32::MAX)))
}

fn set_for_each(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.forEach")?;
    for_each_generic(rt, this, args, Coll::Set)
}

fn set_entries(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.entries")?;
    Ok(make_iter(rt, this, IterKind::Entries, true))
}

fn set_values(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    check(rt, this, Coll::Set, "Set.prototype.values")?;
    Ok(make_iter(rt, this, IterKind::Values, true))
}

/// `CanBeHeldWeakly`.
pub(super) fn can_be_held_weakly(rt: &Runtime, v: &Value) -> bool {
    match v {
        Value::Object(_) => true,
        Value::Symbol(s) => !rt.atoms.is_registered(*s),
        _ => false,
    }
}

fn weakmap_delete(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakMap, "WeakMap.prototype.delete")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::WeakMap).is_some_and(|d| d.delete(&key))
    }))
}

fn weakmap_get(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakMap, "WeakMap.prototype.get")?;
    let key = MapKey::from_value(&arg(args, 0), &rt.heap);
    let d = data(rt, this, Coll::WeakMap).expect("checked");
    Ok(d.find(&key)
        .and_then(|i| d.entries[i].as_ref().map(|e| e.1.clone()))
        .unwrap_or_default())
}

fn weakmap_has(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakMap, "WeakMap.prototype.has")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::WeakMap).is_some_and(|d| d.find(&key).is_some())
    }))
}

fn weakmap_set(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakMap, "WeakMap.prototype.set")?;
    let k = arg(args, 0);
    if !can_be_held_weakly(rt, &k) {
        return rt.type_error("Invalid value used as weak map key");
    }
    let key = MapKey::from_value(&k, &rt.heap);
    if let Some(d) = data(rt, this, Coll::WeakMap) {
        d.set(key, k, arg(args, 1));
    }
    Ok(this.clone())
}

fn weakset_add(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakSet, "WeakSet.prototype.add")?;
    let k = arg(args, 0);
    if !can_be_held_weakly(rt, &k) {
        return rt.type_error("Invalid value used in weak set");
    }
    let key = MapKey::from_value(&k, &rt.heap);
    if let Some(d) = data(rt, this, Coll::WeakSet) {
        d.set(key, k, Value::Undefined);
    }
    Ok(this.clone())
}

fn weakset_delete(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakSet, "WeakSet.prototype.delete")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::WeakSet).is_some_and(|d| d.delete(&key))
    }))
}

fn weakset_has(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    check(rt, this, Coll::WeakSet, "WeakSet.prototype.has")?;
    Ok(Value::Bool({
        let key = MapKey::from_value(&arg(args, 0), &rt.heap);
        data(rt, this, Coll::WeakSet).is_some_and(|d| d.find(&key).is_some())
    }))
}

#[allow(dead_code)]
const fn _g(g: Gc) -> Gc {
    g
}
