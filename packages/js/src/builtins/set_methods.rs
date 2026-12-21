//! The ES2025 `Set.prototype` methods: `union`, `intersection`, `difference`,
//! `symmetricDifference`, `isSubsetOf`, `isSupersetOf` and `isDisjointFrom`.

use super::arg;
use crate::atoms::names;
use crate::object::{MapData, MapKey, ObjectKind};
use crate::runtime::Runtime;
use crate::value::{Gc, JsResult, Throw, Value};

pub(super) fn install(rt: &mut Runtime) {
    let sp = rt.intrinsics.set_prototype;
    rt.define_method(sp, "union", 1, union);
    rt.define_method(sp, "intersection", 1, intersection);
    rt.define_method(sp, "difference", 1, difference);
    rt.define_method(sp, "symmetricDifference", 1, symmetric_difference);
    rt.define_method(sp, "isSubsetOf", 1, is_subset_of);
    rt.define_method(sp, "isSupersetOf", 1, is_superset_of);
    rt.define_method(sp, "isDisjointFrom", 1, is_disjoint_from);
}

/// A Set Record.
struct SetRecord {
    set: Value,
    size: f64,
    has: Value,
    keys: Value,
}

fn this_set(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<Gc> {
    if let Value::Object(g) = this
        && matches!(rt.heap.obj(*g).kind, ObjectKind::Set(_))
    {
        return Ok(*g);
    }
    rt.type_error(&format!(
        "Set.prototype.{method} called on incompatible receiver"
    ))
}

fn set_data(rt: &Runtime, g: Gc) -> &MapData {
    match &rt.heap.obj(g).kind {
        ObjectKind::Set(d) => d,
        _ => unreachable!("checked Set receiver"),
    }
}

/// A slot of the set's live list.
enum Slot {
    /// Past the end.
    End,
    /// A deleted entry.
    Deleted,
    /// An element.
    Element(Value),
}

/// The slot at `index` of the set's live list.
fn element_at(rt: &Runtime, g: Gc, index: usize) -> Slot {
    match set_data(rt, g).entries.get(index) {
        None => Slot::End,
        Some(None) => Slot::Deleted,
        Some(Some((k, _))) => Slot::Element(k.clone()),
    }
}

/// Visits the set's live list by index, re-reading its length after each call (elements
/// added meanwhile are visited); `f` returns `Some` to stop early.
fn each_element<T>(
    rt: &mut Runtime,
    g: Gc,
    mut f: impl FnMut(&mut Runtime, Value) -> JsResult<Option<T>>,
) -> JsResult<Option<T>> {
    let mut index = 0;
    loop {
        match element_at(rt, g, index) {
            Slot::End => return Ok(None),
            Slot::Deleted => {}
            Slot::Element(e) => {
                if let Some(r) = f(rt, e)? {
                    return Ok(Some(r));
                }
            }
        }
        index += 1;
    }
}

fn size_of(rt: &Runtime, g: Gc) -> f64 {
    #[allow(clippy::cast_precision_loss)] // Set sizes are far below 2^53.
    let n = set_data(rt, g).live as f64;
    n
}

fn contains(rt: &Runtime, g: Gc, v: &Value) -> bool {
    set_data(rt, g)
        .find(&MapKey::from_value(v, &rt.heap))
        .is_some()
}

/// `GetSetRecord`.
fn get_set_record(rt: &mut Runtime, obj: &Value) -> JsResult<SetRecord> {
    if !obj.is_object() {
        return rt.type_error("the argument is not a set-like object");
    }
    let raw = rt.get_v(obj, names::SIZE.into())?;
    let num = rt.to_number(&raw)?;
    if num.is_nan() {
        return rt.type_error("the set-like object's size is not a number");
    }
    let size = crate::number::to_integer_or_infinity(num);
    if size < 0.0 {
        return rt.range_error("the set-like object's size is negative");
    }
    let has = rt.get_v(obj, names::HAS.into())?;
    if !rt.is_callable(&has) {
        return rt.type_error("the set-like object's has is not a function");
    }
    let keys = rt.get_v(obj, names::KEYS.into())?;
    if !rt.is_callable(&keys) {
        return rt.type_error("the set-like object's keys is not a function");
    }
    Ok(SetRecord {
        set: obj.clone(),
        size,
        has,
        keys,
    })
}

/// `GetIteratorFromMethod` on the record's `keys`: (iterator, next method).
fn keys_iterator(rt: &mut Runtime, rec: &SetRecord) -> JsResult<(Value, Value)> {
    let it = rt.call(&rec.keys, &rec.set, &[])?;
    if !it.is_object() {
        return rt.type_error("keys() did not return an object");
    }
    let next = rt.get_v(&it, names::NEXT.into())?;
    if !rt.is_callable(&next) {
        return rt.type_error("the keys iterator's next is not a function");
    }
    Ok((it, next))
}

fn other_has(rt: &mut Runtime, rec: &SetRecord, v: Value) -> JsResult<bool> {
    Ok(rt.call(&rec.has, &rec.set, &[v])?.truthy(&rt.heap))
}

/// -0 becomes +0, as set elements are canonicalized.
fn canonical(v: Value) -> Value {
    match v {
        // -0 + 0 is +0; every other number is unchanged.
        Value::Number(n) => Value::Number(n + 0.0),
        v => v,
    }
}

fn new_set(rt: &mut Runtime, data: MapData) -> Value {
    let p = rt.intrinsics.set_prototype;
    Value::Object(rt.new_object_with(Some(p), ObjectKind::Set(Box::new(data))))
}

/// A copy of the set's live elements.
fn copy_data(rt: &Runtime, g: Gc) -> MapData {
    let mut d = MapData::default();
    for (k, v) in set_data(rt, g).entries.iter().flatten() {
        d.set(MapKey::from_value(k, &rt.heap), k.clone(), v.clone());
    }
    d
}

fn union(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = this_set(rt, this, "union")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    let (it, next) = keys_iterator(rt, &rec)?;
    let mut result = copy_data(rt, o);
    while let Some(v) = rt.iterator_step_value(&it, &next)? {
        let v = canonical(v);
        let key = MapKey::from_value(&v, &rt.heap);
        if result.find(&key).is_none() {
            result.set(key, v, Value::Undefined);
        }
    }
    Ok(new_set(rt, result))
}

fn intersection(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = this_set(rt, this, "intersection")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    let mut result = MapData::default();
    if size_of(rt, o) <= rec.size {
        each_element(rt, o, |rt, e| {
            if other_has(rt, &rec, e.clone())? {
                let key = MapKey::from_value(&e, &rt.heap);
                if result.find(&key).is_none() {
                    result.set(key, e, Value::Undefined);
                }
            }
            Ok(None::<()>)
        })?;
    } else {
        let (it, next) = keys_iterator(rt, &rec)?;
        while let Some(v) = rt.iterator_step_value(&it, &next)? {
            let v = canonical(v);
            let key = MapKey::from_value(&v, &rt.heap);
            if contains(rt, o, &v) && result.find(&key).is_none() {
                result.set(key, v, Value::Undefined);
            }
        }
    }
    Ok(new_set(rt, result))
}

fn difference(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = this_set(rt, this, "difference")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    let mut result = copy_data(rt, o);
    if size_of(rt, o) <= rec.size {
        let elements: Vec<Value> = result
            .entries
            .iter()
            .flatten()
            .map(|e| e.0.clone())
            .collect();
        for e in elements {
            let key = MapKey::from_value(&e, &rt.heap);
            if result.find(&key).is_some() && other_has(rt, &rec, e.clone())? {
                result.delete(&key);
            }
        }
    } else {
        let (it, next) = keys_iterator(rt, &rec)?;
        while let Some(v) = rt.iterator_step_value(&it, &next)? {
            let key = MapKey::from_value(&canonical(v), &rt.heap);
            result.delete(&key);
        }
    }
    Ok(new_set(rt, result))
}

fn symmetric_difference(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = this_set(rt, this, "symmetricDifference")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    let (it, next) = keys_iterator(rt, &rec)?;
    let mut result = copy_data(rt, o);
    while let Some(v) = rt.iterator_step_value(&it, &next)? {
        let v = canonical(v);
        let key = MapKey::from_value(&v, &rt.heap);
        let in_result = result.find(&key).is_some();
        if contains(rt, o, &v) {
            if in_result {
                result.delete(&key);
            }
        } else if !in_result {
            result.set(key, v, Value::Undefined);
        }
    }
    Ok(new_set(rt, result))
}

fn is_subset_of(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = this_set(rt, this, "isSubsetOf")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    if size_of(rt, o) > rec.size {
        return Ok(Value::Bool(false));
    }
    let missing = each_element(rt, o, |rt, e| Ok((!other_has(rt, &rec, e)?).then_some(())))?;
    Ok(Value::Bool(missing.is_none()))
}

fn is_superset_of(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = this_set(rt, this, "isSupersetOf")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    if size_of(rt, o) < rec.size {
        return Ok(Value::Bool(false));
    }
    let (it, next) = keys_iterator(rt, &rec)?;
    while let Some(v) = rt.iterator_step_value(&it, &next)? {
        if !contains(rt, o, &v) {
            rt.iterator_close(&it)?;
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn is_disjoint_from(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let o = this_set(rt, this, "isDisjointFrom")?;
    let rec = get_set_record(rt, &arg(args, 0))?;
    if size_of(rt, o) <= rec.size {
        if each_element(rt, o, |rt, e| Ok(other_has(rt, &rec, e)?.then_some(())))?.is_some() {
            return Ok(Value::Bool(false));
        }
    } else {
        let (it, next) = keys_iterator(rt, &rec)?;
        while let Some(v) = rt.iterator_step_value(&it, &next)? {
            if contains(rt, o, &v) {
                rt.iterator_close(&it)?;
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(true))
}

/// `IteratorClose` with a throw completion: calls `return` (ignoring what it does) and gives
/// back the original error.
pub(super) fn close_on_throw(rt: &mut Runtime, it: &Value, err: Throw) -> Throw {
    if matches!(err, Throw::Value(_))
        && let Ok(Some(m)) = rt.get_method(it, names::RETURN.into())
        && let Err(Throw::Terminate(t)) = rt.call(&m, it, &[])
    {
        return Throw::Terminate(t);
    }
    err
}
