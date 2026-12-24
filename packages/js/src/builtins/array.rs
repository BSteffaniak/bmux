//! `Array` and `Array.prototype`.

use super::iterator::create_array_iterator;
use super::object::is_array_value;
use super::{arg, getter, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::{IterKind, ObjectKind, Slot};
use crate::runtime::ops::{PropDesc, index_key};
use crate::runtime::{Callback, Runtime};
use crate::shape::{CONFIGURABLE, WEC, WRITABLE};
use crate::string::JsStr;
use crate::value::Val;
use crate::value::{Gc, JsResult, PropertyKey, Value};

const MAX_SAFE: u64 = 9_007_199_254_740_991;

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let ap = rt.new_object_with(
        Some(op),
        ObjectKind::Array {
            length: 0,
            length_writable: true,
        },
    );
    rt.intrinsics.array_prototype = ap;
    let a = make_ctor(rt, "Array", 1, array_ctor, ap);
    rt.intrinsics.array = a;
    rt.define_method(a, "from", 1, from);
    rt.define_method(a, "isArray", 1, is_array);
    rt.define_method(a, "of", 0, of);
    rt.intrinsics.array_species_getter =
        getter(rt, a, symbols::SPECIES.into(), "[Symbol.species]", species);
    let methods: &[(&str, u32, crate::object::NativeFnPtr)] = &[
        ("at", 1, at),
        ("concat", 1, concat),
        ("copyWithin", 2, copy_within),
        ("entries", 0, entries),
        ("every", 1, every),
        ("fill", 1, fill),
        ("filter", 1, filter),
        ("find", 1, find),
        ("findIndex", 1, find_index),
        ("findLast", 1, find_last),
        ("findLastIndex", 1, find_last_index),
        ("flat", 0, flat),
        ("flatMap", 1, flat_map),
        ("forEach", 1, for_each),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("join", 1, join),
        ("keys", 0, keys),
        ("lastIndexOf", 1, last_index_of),
        ("map", 1, map),
        ("pop", 0, pop),
        ("push", 1, push),
        ("reduce", 1, reduce),
        ("reduceRight", 1, reduce_right),
        ("reverse", 0, reverse),
        ("shift", 0, shift),
        ("slice", 2, slice),
        ("some", 1, some),
        ("sort", 1, sort),
        ("splice", 2, splice),
        ("toLocaleString", 0, to_locale_string),
        ("toReversed", 0, to_reversed),
        ("toSorted", 1, to_sorted),
        ("toSpliced", 2, to_spliced),
        ("toString", 0, to_string),
        ("unshift", 1, unshift),
        ("with", 2, with),
    ];
    for (n, l, f) in methods {
        rt.define_method(ap, n, *l, *f);
    }
    let values = rt.define_method_eager(ap, "values", 0, values);
    rt.intrinsics.array_values = values;
    rt.define_value(
        ap,
        symbols::ITERATOR.into(),
        Value::Object(values),
        WRITABLE | CONFIGURABLE,
    );
    let unscopables = rt.new_object_with(None, ObjectKind::Ordinary);
    for n in [
        "at",
        "copyWithin",
        "entries",
        "fill",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "includes",
        "keys",
        "toReversed",
        "toSorted",
        "toSpliced",
        "values",
    ] {
        let k = rt.atoms.key_str(n);
        rt.define_value(unscopables, k, Value::Bool(true), WEC);
    }
    rt.define_value(
        ap,
        symbols::UNSCOPABLES.into(),
        Value::Object(unscopables),
        CONFIGURABLE,
    );
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

#[allow(clippy::cast_precision_loss)]
const fn num(i: u64) -> Value {
    Value::Number(i as f64)
}

fn key(rt: &mut Runtime, i: u64) -> PropertyKey {
    index_key(i, &mut rt.atoms)
}

/// The dense elements of a plain array: an extensible `Array` with a writable length whose
/// prototype chain is the intrinsic `Array.prototype` and `Object.prototype` with no indexed
/// properties. Element reads and writes on it need no prototype lookups: a hole reads as
/// `undefined` and is absent.
fn plain_dense(rt: &Runtime, o: Gc) -> Option<&crate::heap::DenseVec> {
    let obj = rt.heap.obj(o);
    if !matches!(
        obj.kind,
        ObjectKind::Array {
            length_writable: true,
            ..
        }
    ) || !obj.extensible()
        || obj.proto != Some(rt.intrinsics.array_prototype)
    {
        return None;
    }
    let ap = rt.heap.obj(rt.intrinsics.array_prototype);
    if ap.proto != Some(rt.intrinsics.object_prototype) || !ap.has_no_elements() {
        return None;
    }
    let op = rt.heap.obj(rt.intrinsics.object_prototype);
    if op.proto.is_some() || !op.has_no_elements() {
        return None;
    }
    obj.dense()
}

fn get_i(rt: &mut Runtime, o: Gc, i: u64) -> JsResult<Value> {
    if let Some(d) = plain_dense(rt, o) {
        return Ok(usize::try_from(i)
            .ok()
            .and_then(|i| d.get(i))
            .filter(|v| !v.is_empty())
            .map_or(Value::Undefined, Val::into_value));
    }
    let k = key(rt, i);
    rt.get(o, k)
}

fn has_i(rt: &mut Runtime, o: Gc, i: u64) -> JsResult<bool> {
    if let Some(d) = plain_dense(rt, o) {
        return Ok(usize::try_from(i).is_ok_and(|i| d.has(i)));
    }
    let k = key(rt, i);
    rt.has_property(o, k)
}

fn set_i(rt: &mut Runtime, o: Gc, i: u64, v: Value) -> JsResult<()> {
    if let Some(d) = plain_dense(rt, o)
        && usize::try_from(i).is_ok_and(|i| i < d.len())
    {
        if let Some(d) = rt.heap.obj_mut(o).elements.dense_mut() {
            d.set(usize::try_from(i).unwrap_or(0), Val::from(v));
        }
        return Ok(());
    }
    let k = key(rt, i);
    rt.put_v(&Value::Object(o), k, v, true)
}

fn delete_i(rt: &mut Runtime, o: Gc, i: u64) -> JsResult<()> {
    if plain_dense(rt, o).is_some() {
        rt.heap
            .obj_mut(o)
            .remove_element(u32::try_from(i).unwrap_or(u32::MAX));
        return Ok(());
    }
    let k = key(rt, i);
    if !rt.delete(o, k)? {
        return rt.type_error(&format!("Cannot delete property '{i}'"));
    }
    Ok(())
}

fn create_i(rt: &mut Runtime, o: Gc, i: u64, v: Value) -> JsResult<()> {
    let k = key(rt, i);
    rt.create_data_property_or_throw(o, k, v)
}

fn set_len(rt: &mut Runtime, o: Gc, n: u64) -> JsResult<()> {
    rt.put_v(&Value::Object(o), names::LENGTH.into(), num(n), true)
}

/// `ArrayCreate(len)`.
pub fn array_create(rt: &mut Runtime, len: u64, proto: Option<Gc>) -> JsResult<Gc> {
    if len > 4_294_967_295 {
        return rt.range_error("Invalid array length");
    }
    let p = proto.unwrap_or(rt.intrinsics.array_prototype);
    Ok(rt.new_object_with(
        Some(p),
        ObjectKind::Array {
            length: u32::try_from(len).unwrap_or(u32::MAX),
            length_writable: true,
        },
    ))
}

/// Whether `ArraySpeciesCreate(orig, len)` is `ArrayCreate(len)` with no observable step: an
/// array of this realm's `Array.prototype` with no own `constructor`, whose prototype's
/// `constructor` is the data property `%Array%`, and `%Array%[@@species]` is still the
/// original getter (which returns `%Array%`).
///
/// Where the two properties are is cached by the shapes of `Array.prototype` and `%Array%`
/// (`Runtime::species_slots`; shape ids are never reused, so a shape names one layout), and
/// their values are read from those slots each time.
fn plain_species(rt: &Runtime, orig: Gc) -> bool {
    let i = &rt.intrinsics;
    let o = rt.heap.obj(orig);
    if !matches!(o.kind, ObjectKind::Array { .. })
        || o.proto != Some(i.array_prototype)
        || (o.shape() != Some(crate::shape::ROOT)
            && o.get_named(&rt.shapes, names::CONSTRUCTOR).is_some())
    {
        return false;
    }
    let (ap, array) = (rt.heap.obj(i.array_prototype), rt.heap.obj(i.array));
    let (Some(ap_shape), Some(array_shape)) = (ap.shape(), array.shape()) else {
        return false;
    };
    let [cached_ap, ctor_slot, cached_array, species_slot] = rt.species_slots.get();
    let (ctor_slot, species_slot) = if cached_ap == ap_shape + 1 && cached_array == array_shape + 1
    {
        (ctor_slot, species_slot)
    } else {
        let (Some((c, _)), Some((s, _))) = (
            ap.get_named(&rt.shapes, names::CONSTRUCTOR),
            array.get_named(&rt.shapes, symbols::SPECIES),
        ) else {
            return false;
        };
        rt.species_slots.set([ap_shape + 1, c, array_shape + 1, s]);
        (c, s)
    };
    ap.data_at(ctor_slot).and_then(|v| v.as_object()) == Some(i.array)
        && matches!(array.slot_at(species_slot), Some(Slot::Accessor { get: Some(g), .. }) if g == i.array_species_getter)
}

/// `ArraySpeciesCreate`.
fn species_create(rt: &mut Runtime, orig: Gc, len: u64) -> JsResult<Gc> {
    if plain_species(rt, orig) {
        return array_create(rt, len, None);
    }
    if !is_array_value(rt, &Value::Object(orig))? {
        return array_create(rt, len, None);
    }
    let mut c = rt.get(orig, names::CONSTRUCTOR.into())?;
    if rt.is_constructor(&c)
        && let Value::Object(cg) = c
        && cg != rt.intrinsics.array
    {
        // Another realm's `%Array%` makes an array of this realm.
        let realm = rt.function_realm(cg)?;
        if realm != rt.realm && cg == rt.realm_intrinsics(realm).array {
            c = Value::Undefined;
        }
    }
    if let Value::Object(cg) = c {
        c = rt.get(cg, symbols::SPECIES.into())?;
        if matches!(c, Value::Null) {
            c = Value::Undefined;
        }
    }
    // `new %Array%(len)` of this realm is `ArrayCreate(len)` (its `prototype` cannot change,
    // and both throw a RangeError past 2^32 - 1), so the usual species skips the call.
    if c.is_undefined() || matches!(c, Value::Object(cg) if cg == rt.intrinsics.array) {
        return array_create(rt, len, None);
    }
    if !rt.is_constructor(&c) {
        return rt.type_error("species is not a constructor");
    }
    let r = rt.construct(&c, &[num(len)], None)?;
    rt.require_object(&r, "species result")
}

fn array_ctor(rt: &mut Runtime, _: &Value, args: &[Value], nt: Option<&Value>) -> JsResult<Value> {
    let ap = rt.intrinsics.array_prototype;
    let nt = nt
        .cloned()
        .or_else(|| rt.current_callee().map(Value::Object));
    let proto = rt.proto_from_ctor(nt.as_ref(), ap)?;
    if args.len() == 1 {
        let len = &args[0];
        let a = array_create(rt, 0, Some(proto))?;
        let n = if let Value::Number(n) = len {
            let u = crate::number::to_uint32(*n);
            #[allow(clippy::float_cmp)]
            if f64::from(u) != *n {
                return rt.range_error("Invalid array length");
            }
            u
        } else {
            rt.create_data_property_or_throw(a, PropertyKey::Index(0), len.clone())?;
            1
        };
        if let ObjectKind::Array { length, .. } = &mut rt.heap.obj_mut(a).kind {
            *length = n;
        }
        return Ok(Value::Object(a));
    }
    let a = array_create(rt, args.len() as u64, Some(proto))?;
    for (i, v) in args.iter().enumerate() {
        rt.create_data_property_or_throw(
            a,
            PropertyKey::Index(u32::try_from(i).unwrap_or(0)),
            v.clone(),
        )?;
    }
    Ok(Value::Object(a))
}

fn from(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let items = arg(args, 0);
    let mapfn = arg(args, 1);
    let this_arg = arg(args, 2);
    let mapping = !mapfn.is_undefined();
    if mapping && !rt.is_callable(&mapfn) {
        return rt.type_error("Array.from: mapper is not a function");
    }
    let mut mapper = rt.callback(&mapfn, &this_arg);
    let using_iter = rt.get_method(&items, symbols::ITERATOR.into())?;
    if let Some(m) = using_iter {
        let a = if rt.is_constructor(this) {
            let r = rt.construct(this, &[], None)?;
            rt.require_object(&r, "Array.from result")?
        } else {
            array_create(rt, 0, None)?
        };
        let it = rt.call(&m, &items, &[])?;
        if !it.is_object() {
            return rt.type_error("iterator is not an object");
        }
        let next = rt.get_v(&it, names::NEXT.into())?;
        let mut k: u64 = 0;
        loop {
            if k >= MAX_SAFE {
                let _ = rt.iterator_close(&it);
                return rt.type_error("too many elements");
            }
            let Some(v) = rt.iterator_step_value(&it, &next)? else {
                set_len(rt, a, k)?;
                return Ok(Value::Object(a));
            };
            let mv = if mapping {
                match rt.call_callback(&mut mapper, &[Val::from(v), num_v(k)]) {
                    Ok(x) => x.into_value(),
                    Err(e) => {
                        let _ = rt.iterator_close(&it);
                        return Err(e);
                    }
                }
            } else {
                v
            };
            if let Err(e) = create_i(rt, a, k, mv) {
                let _ = rt.iterator_close(&it);
                return Err(e);
            }
            k += 1;
        }
    }
    let src = rt.to_object(&items)?;
    let len = rt.length_of_array_like(src)?;
    let a = if rt.is_constructor(this) {
        let r = rt.construct(this, &[num(len)], None)?;
        rt.require_object(&r, "Array.from result")?
    } else {
        array_create(rt, len, None)?
    };
    for k in 0..len {
        rt.loop_tick(k)?;
        let v = get_i(rt, src, k)?;
        let mv = if mapping {
            rt.call_callback(&mut mapper, &[Val::from(v), num_v(k)])?
                .into_value()
        } else {
            v
        };
        create_i(rt, a, k, mv)?;
    }
    set_len(rt, a, len)?;
    Ok(Value::Object(a))
}

fn is_array(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(Value::Bool(is_array_value(rt, &arg(args, 0))?))
}

fn of(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let len = args.len() as u64;
    let a = if rt.is_constructor(this) {
        let r = rt.construct(this, &[num(len)], None)?;
        rt.require_object(&r, "Array.of result")?
    } else {
        array_create(rt, len, None)?
    };
    for (i, v) in args.iter().enumerate() {
        create_i(rt, a, i as u64, v.clone())?;
    }
    set_len(rt, a, len)?;
    Ok(Value::Object(a))
}

/// `this` as an object and its length, for a builtin that loops over it. The call counts once
/// on the runtime's shared tick counter and each loop checks the bounds by its own index
/// ([`Runtime::loop_tick`]): a script-chosen length cannot run a loop past the bounds, and
/// builtins nested through native callbacks (each loop shorter than a check's period) are
/// still counted call by call.
fn this_obj(rt: &mut Runtime, this: &Value) -> JsResult<(Gc, u64)> {
    rt.native_tick()?;
    let o = rt.to_object(this)?;
    let len = rt.length_of_array_like(o)?;
    Ok((o, len))
}

/// Relative index helper: `ToIntegerOrInfinity` then clamp into `0..=len`.
fn rel(rt: &mut Runtime, v: &Value, len: u64, default: u64) -> JsResult<u64> {
    if v.is_undefined() {
        return Ok(default);
    }
    let n = rt.to_integer(v)?;
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    Ok(if n < 0.0 {
        let r = len as f64 + n;
        if r < 0.0 { 0 } else { r as u64 }
    } else if n > len as f64 {
        len
    } else {
        n as u64
    })
}

fn at(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let n = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    let k = if n >= 0.0 { n } else { len as f64 + n };
    #[allow(clippy::cast_precision_loss)]
    if k < 0.0 || k >= len as f64 {
        return Ok(Value::Undefined);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    get_i(rt, o, k as u64)
}

fn is_concat_spreadable(rt: &mut Runtime, v: &Value) -> JsResult<bool> {
    let Value::Object(g) = v else {
        return Ok(false);
    };
    let s = rt.get(*g, symbols::IS_CONCAT_SPREADABLE.into())?;
    if !s.is_undefined() {
        return Ok(s.truthy(&rt.heap));
    }
    is_array_value(rt, v)
}

fn concat(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    let a = species_create(rt, o, 0)?;
    let mut n: u64 = 0;
    let mut items = vec![Value::Object(o)];
    items.extend_from_slice(args);
    for e in items {
        if is_concat_spreadable(rt, &e)? {
            let Value::Object(eg) = e else { continue };
            let len = rt.length_of_array_like(eg)?;
            if n + len > MAX_SAFE {
                return rt.type_error("array too long");
            }
            for k in 0..len {
                rt.loop_tick(k)?;
                if let Some(v) = present_i(rt, eg, k)? {
                    let v = v.into_value();
                    create_i(rt, a, n, v)?;
                }
                n += 1;
            }
        } else {
            if n >= MAX_SAFE {
                return rt.type_error("array too long");
            }
            create_i(rt, a, n, e)?;
            n += 1;
        }
    }
    set_len(rt, a, n)?;
    Ok(Value::Object(a))
}

fn copy_within(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let to = rel(rt, &arg(args, 0), len, 0)?;
    let from = rel(rt, &arg(args, 1), len, 0)?;
    let fin = rel(rt, &arg(args, 2), len, len)?;
    let mut count = fin.saturating_sub(from).min(len - to);
    let (mut from, mut to, dir): (i128, i128, i128) = if from < to && to < from + count {
        (i128::from(from + count - 1), i128::from(to + count - 1), -1)
    } else {
        (i128::from(from), i128::from(to), 1)
    };
    while count > 0 {
        rt.loop_tick(count)?;
        let (f, t) = (
            u64::try_from(from).unwrap_or(0),
            u64::try_from(to).unwrap_or(0),
        );
        if let Some(v) = present_i(rt, o, f)? {
            let v = v.into_value();
            set_i(rt, o, t, v)?;
        } else {
            delete_i(rt, o, t)?;
        }
        from += dir;
        to += dir;
        count -= 1;
    }
    Ok(Value::Object(o))
}

fn entries(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    Ok(create_array_iterator(rt, o, IterKind::Entries))
}

fn keys(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    Ok(create_array_iterator(rt, o, IterKind::Keys))
}

fn values(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    Ok(create_array_iterator(rt, o, IterKind::Values))
}

fn callback(rt: &mut Runtime, args: &[Value], what: &str) -> JsResult<Callback> {
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return rt.type_error(&format!("{what}: callback is not a function"));
    }
    Ok(rt.callback(&f, &arg(args, 1)))
}

/// Element `k` of `o` when it is present (`HasProperty`, then `Get`).
fn present_i(rt: &mut Runtime, o: Gc, k: u64) -> JsResult<Option<Val>> {
    // Every loop that calls this checks the native loop bounds itself (`Runtime::loop_tick`),
    // so a holey plain array with a script-chosen length stays bounded without a tick here.
    if let Some(d) = plain_dense(rt, o) {
        return Ok(usize::try_from(k)
            .ok()
            .and_then(|i| d.get(i))
            .filter(|v| !v.is_empty()));
    }
    if !has_i(rt, o, k)? {
        return Ok(None);
    }
    get_i(rt, o, k).map(|v| Some(Val::from(v)))
}

/// A number argument for a callback.
#[allow(clippy::cast_precision_loss)] // Indices are below 2^53.
const fn num_v(i: u64) -> Val {
    Val::number(i as f64)
}

fn every(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.every")?;
    for k in 0..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)?
            && !rt
                .call_callback(&mut f, &[v, num_v(k), Val::object(o)])?
                .truthy(&rt.heap)
        {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn some(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.some")?;
    for k in 0..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)?
            && rt
                .call_callback(&mut f, &[v, num_v(k), Val::object(o)])?
                .truthy(&rt.heap)
        {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn for_each(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.forEach")?;
    for k in 0..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)? {
            rt.call_callback(&mut f, &[v, num_v(k), Val::object(o)])?;
        }
    }
    Ok(Value::Undefined)
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn map(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.map")?;
    let a =
        if len <= 1 << 16 && plain_species(rt, o) && rt.heap.obj(o).element_slots() as u64 >= len {
            // The result will hold a value per present element of this filled array: room for
            // them up front.
            let mut arr = crate::object::Object::new(
                Some(rt.intrinsics.array_prototype),
                ObjectKind::Array {
                    length: u32::try_from(len).unwrap_or(u32::MAX),
                    length_writable: true,
                },
            );
            if len > 0 {
                arr.elements = crate::object::Elements::dense(
                    crate::heap::DenseVec::with_capacity(usize::try_from(len).unwrap_or(0)),
                );
            }
            // Rooted for the callbacks to come (`Runtime::alloc` roots what natives make).
            rt.alloc(arr)
        } else {
            species_create(rt, o, len)?
        };
    for k in 0..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)? {
            let m = rt.call_callback(&mut f, &[v, num_v(k), Val::object(o)])?;
            create_i(rt, a, k, m.into_value())?;
        }
    }
    Ok(Value::Object(a))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn filter(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.filter")?;
    let a = species_create(rt, o, 0)?;
    let mut to = 0;
    for k in 0..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)?
            && rt
                .call_callback(&mut f, &[v.clone(), num_v(k), Val::object(o)])?
                .truthy(&rt.heap)
        {
            create_i(rt, a, to, v.into_value())?;
            to += 1;
        }
    }
    Ok(Value::Object(a))
}

fn fill(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let v = arg(args, 0);
    let start = rel(rt, &arg(args, 1), len, 0)?;
    let end = rel(rt, &arg(args, 2), len, len)?;
    // A plain dense array filled from within its dense part: the stores, in bulk (each is an
    // ordinary data element on an array whose prototypes have none), bounded like the loop.
    if plain_dense(rt, o).is_some_and(|d| start <= d.len() as u64) {
        let v = Val::from(&v);
        let mut k = start;
        while k < end {
            let stop = end.min(k + 65_536);
            let n = stop - k;
            rt.native_ticks(n, usize::try_from(n * 8).unwrap_or(usize::MAX))?;
            let (from, to) = (
                usize::try_from(k).unwrap_or(usize::MAX),
                usize::try_from(stop).unwrap_or(usize::MAX),
            );
            if let Some(d) = rt.heap.obj_mut_storing(o, &v).elements.dense_mut() {
                d.fill(from, to, &v);
            }
            k = stop;
        }
        return Ok(Value::Object(o));
    }
    for k in start..end {
        rt.loop_tick(k)?;
        set_i(rt, o, k, v.clone())?;
    }
    Ok(Value::Object(o))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn find_generic(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    reverse: bool,
    want_index: bool,
) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.find")?;
    let mut k: i128 = if reverse { i128::from(len) - 1 } else { 0 };
    while (reverse && k >= 0) || (!reverse && k < i128::from(len)) {
        let ku = u64::try_from(k).unwrap_or(0);
        rt.loop_tick(ku)?;
        let v = get_i(rt, o, ku)?;
        if rt
            .call_callback(&mut f, &[Val::from(&v), num_v(ku), Val::object(o)])?
            .truthy(&rt.heap)
        {
            return Ok(if want_index { num(ku) } else { v });
        }
        k += if reverse { -1 } else { 1 };
    }
    Ok(if want_index {
        Value::Number(-1.0)
    } else {
        Value::Undefined
    })
}

fn find(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    find_generic(rt, this, args, false, false)
}

fn find_index(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    find_generic(rt, this, args, false, true)
}

fn find_last(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    find_generic(rt, this, args, true, false)
}

fn find_last_index(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    find_generic(rt, this, args, true, true)
}

/// How deep `flat` recurses into nested arrays (as deep as native calls may nest).
const FLAT_NESTING_LIMIT: u32 = 400;

/// Where `FlattenIntoArray` writes: the target array and its next index.
struct FlatTarget {
    array: Gc,
    next: u64,
}

fn flatten_into(
    rt: &mut Runtime,
    out: &mut FlatTarget,
    source: Gc,
    source_len: u64,
    depth: f64,
    mut mapper: Option<&mut Callback>,
    level: u32,
) -> JsResult<()> {
    for k in 0..source_len {
        // The shared counter, not `loop_tick`: each nested array runs its own short loop.
        rt.native_tick()?;
        let Some(el) = present_i(rt, source, k)? else {
            continue;
        };
        let mut el = el.into_value();
        if let Some(f) = mapper.as_deref_mut() {
            el = rt
                .call_callback(f, &[Val::from(el), num_v(k), Val::object(source)])?
                .into_value();
        }
        if depth > 0.0 && is_array_value(rt, &el)? {
            let Value::Object(eg) = el else { continue };
            let l = rt.length_of_array_like(eg)?;
            // Each level recurses on the Rust stack: a deep (or self-containing) array under
            // `flat(Infinity)` stops with the call-depth error instead of overflowing it.
            if level >= FLAT_NESTING_LIMIT {
                return rt.range_error("Maximum call stack size exceeded");
            }
            flatten_into(rt, out, eg, l, depth - 1.0, None, level + 1)?;
        } else {
            if out.next >= MAX_SAFE {
                return rt.type_error("array too long");
            }
            create_i(rt, out.array, out.next, el)?;
            out.next += 1;
        }
    }
    Ok(())
}

fn flat(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let d = arg(args, 0);
    let depth = if d.is_undefined() {
        1.0
    } else {
        rt.to_integer(&d)?.max(0.0)
    };
    let a = species_create(rt, o, 0)?;
    flatten_into(
        rt,
        &mut FlatTarget { array: a, next: 0 },
        o,
        len,
        depth,
        None,
        0,
    )?;
    Ok(Value::Object(a))
}

fn flat_map(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mut f = callback(rt, args, "Array.prototype.flatMap")?;
    let a = species_create(rt, o, 0)?;
    flatten_into(
        rt,
        &mut FlatTarget { array: a, next: 0 },
        o,
        len,
        1.0,
        Some(&mut f),
        0,
    )?;
    Ok(Value::Object(a))
}

fn includes(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    if len == 0 {
        return Ok(Value::Bool(false));
    }
    let start = rel(rt, &arg(args, 1), len, 0)?;
    let target = arg(args, 0);
    for k in start..len {
        rt.loop_tick(k)?;
        let v = get_i(rt, o, k)?;
        if v.same_value_zero(&target, &rt.heap) {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn index_of(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    if len == 0 {
        return Ok(Value::Number(-1.0));
    }
    let start = rel(rt, &arg(args, 1), len, 0)?;
    let target = arg(args, 0);
    for k in start..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)? {
            let v = v.into_value();
            if v.strict_equals(&target, &rt.heap) {
                return Ok(num(k));
            }
        }
    }
    Ok(Value::Number(-1.0))
}

fn last_index_of(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    if len == 0 {
        return Ok(Value::Number(-1.0));
    }
    #[allow(clippy::cast_precision_loss)]
    let n = if args.len() > 1 {
        rt.to_integer(&args[1])?
    } else {
        len as f64 - 1.0
    };
    #[allow(clippy::cast_precision_loss)]
    let k = if n >= 0.0 {
        n.min(len as f64 - 1.0)
    } else {
        len as f64 + n
    };
    let target = arg(args, 0);
    #[allow(clippy::cast_possible_truncation)]
    let mut k = k as i128;
    while k >= 0 {
        let ku = u64::try_from(k).unwrap_or(0);
        rt.loop_tick(ku)?;
        if let Some(v) = present_i(rt, o, ku)? {
            let v = v.into_value();
            if v.strict_equals(&target, &rt.heap) {
                return Ok(num(ku));
            }
        }
        k -= 1;
    }
    Ok(Value::Number(-1.0))
}

fn join_impl(rt: &mut Runtime, o: Gc, len: u64, sep: JsStr) -> JsResult<JsStr> {
    if !rt.join_stack.insert(o.index()) {
        return Ok(JsStr::empty(&rt.heap));
    }
    let r = (|| {
        let mut out: Vec<u16> = Vec::new();
        let mut checked = 0;
        for k in 0..len {
            if k > 0 {
                sep.append_to(&mut out, &rt.heap);
            }
            let v = get_i(rt, o, k)?;
            if !v.is_nullish() {
                let s = rt.to_string(&v)?;
                s.append_to(&mut out, &rt.heap);
            }
            if out.len() > (1 << 30) {
                return rt.range_error("Invalid string length");
            }
            rt.building(out.len(), &mut checked)?;
            rt.loop_tick_building(k, out.len() * 4)?;
        }
        Ok(JsStr::from_units(out, &mut rt.heap))
    })();
    rt.join_stack.remove(&o.index());
    r
}

fn join(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let s = arg(args, 0);
    let sep = if s.is_undefined() {
        JsStr::from_text(",", &mut rt.heap)
    } else {
        rt.to_string(&s)?
    };
    Ok(Value::String(join_impl(rt, o, len, sep)?))
}

fn to_string(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let o = rt.to_object(this)?;
    let f = rt.get(o, names::JOIN.into())?;
    if rt.is_callable(&f) {
        return rt.call(&f, &Value::Object(o), &[]);
    }
    super::object::to_string(rt, &Value::Object(o), &[], None)
}

fn to_locale_string(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    // ECMA-402: the locales and options are passed on to each element.
    let pass = [arg(args, 0), arg(args, 1)];
    if !rt.join_stack.insert(o.index()) {
        return Ok(Value::string_in("", &mut rt.heap));
    }
    let r = (|| {
        let mut out = JsStr::empty(&rt.heap);
        for k in 0..len {
            if k > 0 {
                let comma = JsStr::from_text(",", &mut rt.heap);
                out = rt.concat_strings(out, comma)?;
            }
            let v = get_i(rt, o, k)?;
            rt.loop_tick(k)?;
            if !v.is_nullish() {
                let k = rt_atom_tls(rt);
                let s = rt.invoke(&v, k, &pass)?;
                let s = rt.to_string(&s)?;
                out = rt.concat_strings(out, s)?;
            }
        }
        Ok(Value::String(out))
    })();
    rt.join_stack.remove(&o.index());
    r
}

fn rt_atom_tls(rt: &mut Runtime) -> PropertyKey {
    rt.atoms.key_str("toLocaleString")
}

fn pop(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Value::Object(g) = this
        && let Some(d) = plain_dense(rt, *g)
        && let ObjectKind::Array { length, .. } = rt.heap.obj(*g).kind
        && length > 0
    {
        let last = d
            .get(length as usize - 1)
            .filter(|v| !v.is_empty())
            .map_or(Value::Undefined, Val::into_value);
        set_plain_len(rt, *g, length - 1);
        return Ok(last);
    }
    let (o, len) = this_obj(rt, this)?;
    if len == 0 {
        set_len(rt, o, 0)?;
        return Ok(Value::Undefined);
    }
    let v = get_i(rt, o, len - 1)?;
    delete_i(rt, o, len - 1)?;
    set_len(rt, o, len - 1)?;
    Ok(v)
}

fn push(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    // Fast path for ordinary dense arrays whose prototypes have no indexed properties.
    if let Value::Object(g) = this
        && let ObjectKind::Array { length, .. } = rt.heap.obj(*g).kind
        && plain_dense(rt, *g).is_some_and(|d| d.len() == length as usize)
        && u64::from(length) + (args.len() as u64) < 4_294_967_295
    {
        let o = rt.heap.obj_mut(*g);
        for (i, v) in args.iter().enumerate() {
            o.put_element(
                length + u32::try_from(i).unwrap_or(0),
                crate::object::Slot::Data(Val::from(v)),
                WEC,
            );
        }
        let n = length + u32::try_from(args.len()).unwrap_or(0);
        if let ObjectKind::Array { length, .. } = &mut o.kind {
            *length = n;
        }
        return Ok(Value::from(n));
    }
    let (o, len) = this_obj(rt, this)?;
    if len + args.len() as u64 > MAX_SAFE {
        return rt.type_error("array length exceeds the maximum");
    }
    for (i, v) in args.iter().enumerate() {
        set_i(rt, o, len + i as u64, v.clone())?;
    }
    let n = len + args.len() as u64;
    set_len(rt, o, n)?;
    Ok(num(n))
}

fn reduce_generic(rt: &mut Runtime, this: &Value, args: &[Value], right: bool) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let f = arg(args, 0);
    if !rt.is_callable(&f) {
        return rt.type_error("reduce: callback is not a function");
    }
    let mut f = rt.callback(&f, &Value::Undefined);
    let mut k: i128 = if right { i128::from(len) - 1 } else { 0 };
    let step: i128 = if right { -1 } else { 1 };
    let in_range = |k: i128| k >= 0 && k < i128::from(len);
    let mut acc = Val::from(if args.len() > 1 {
        args[1].clone()
    } else {
        loop {
            if !in_range(k) {
                return rt.type_error("Reduce of empty array with no initial value");
            }
            let ku = u64::try_from(k).unwrap_or(0);
            rt.loop_tick(ku)?;
            k += step;
            if let Some(v) = present_i(rt, o, ku)? {
                break v.into_value();
            }
        }
    });
    while in_range(k) {
        let ku = u64::try_from(k).unwrap_or(0);
        rt.loop_tick(ku)?;
        if let Some(v) = present_i(rt, o, ku)? {
            acc = rt.call_callback(&mut f, &[acc, v, num_v(ku), Val::object(o)])?;
        }
        k += step;
    }
    Ok(acc.into_value())
}

fn reduce(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    reduce_generic(rt, this, args, false)
}

fn reduce_right(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    reduce_generic(rt, this, args, true)
}

fn reverse(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let mid = len / 2;
    for lower in 0..mid {
        rt.loop_tick(lower)?;
        let upper = len - lower - 1;
        let le = has_i(rt, o, lower)?;
        let lv = if le {
            get_i(rt, o, lower)?
        } else {
            Value::Undefined
        };
        let ue = has_i(rt, o, upper)?;
        let uv = if ue {
            get_i(rt, o, upper)?
        } else {
            Value::Undefined
        };
        match (le, ue) {
            (true, true) => {
                set_i(rt, o, lower, uv)?;
                set_i(rt, o, upper, lv)?;
            }
            (false, true) => {
                set_i(rt, o, lower, uv)?;
                delete_i(rt, o, upper)?;
            }
            (true, false) => {
                delete_i(rt, o, lower)?;
                set_i(rt, o, upper, lv)?;
            }
            (false, false) => {}
        }
    }
    Ok(Value::Object(o))
}

/// Sets a plain array's length after a fast-path edit of its dense elements.
fn set_plain_len(rt: &mut Runtime, o: Gc, n: u32) {
    let obj = rt.heap.obj_mut(o);
    if let Some(d) = obj.elements.dense_mut() {
        d.truncate(n as usize);
        while d.last().is_some_and(|v| v.is_empty()) {
            d.pop();
        }
    }
    if let ObjectKind::Array { length, .. } = &mut obj.kind {
        *length = n;
    }
}

fn shift(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if let Value::Object(g) = this
        && plain_dense(rt, *g).is_some()
        && let ObjectKind::Array { length, .. } = rt.heap.obj(*g).kind
        && length > 0
    {
        let first = match rt.heap.obj_mut(*g).elements.dense_mut() {
            Some(d) if !d.is_empty() => d.remove(0),
            _ => Val::EMPTY,
        };
        set_plain_len(rt, *g, length - 1);
        return Ok(if first.is_empty() {
            Value::Undefined
        } else {
            first.into_value()
        });
    }
    let (o, len) = this_obj(rt, this)?;
    if len == 0 {
        set_len(rt, o, 0)?;
        return Ok(Value::Undefined);
    }
    let first = get_i(rt, o, 0)?;
    for k in 1..len {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, k)? {
            let v = v.into_value();
            set_i(rt, o, k - 1, v)?;
        } else {
            delete_i(rt, o, k - 1)?;
        }
    }
    delete_i(rt, o, len - 1)?;
    set_len(rt, o, len - 1)?;
    Ok(first)
}

fn unshift(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let n = args.len() as u64;
    if n > 0 {
        if len + n > MAX_SAFE {
            return rt.type_error("array length exceeds the maximum");
        }
        let mut k = len;
        while k > 0 {
            rt.loop_tick(k)?;
            if let Some(v) = present_i(rt, o, k - 1)? {
                let v = v.into_value();
                set_i(rt, o, k + n - 1, v)?;
            } else {
                delete_i(rt, o, k + n - 1)?;
            }
            k -= 1;
        }
        for (j, v) in args.iter().enumerate() {
            set_i(rt, o, j as u64, v.clone())?;
        }
    }
    set_len(rt, o, len + n)?;
    Ok(num(len + n))
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn slice(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let k = rel(rt, &arg(args, 0), len, 0)?;
    let fin = rel(rt, &arg(args, 1), len, len)?;
    let count = fin.saturating_sub(k);
    let a = species_create(rt, o, count)?;
    // A plain dense array copied into a new plain array: the values' bytes, holes included
    // (each would be skipped and left a hole), without a lookup per element.
    if let Some(d) = plain_dense(rt, o)
        && let (Ok(start), Ok(end)) = (usize::try_from(k), usize::try_from(fin))
    {
        let target = rt.heap.obj(a);
        if matches!(
            target.kind,
            ObjectKind::Array {
                length_writable: true,
                ..
            }
        ) && target.extensible()
            && target.elements.is_unallocated()
        {
            let copy = d.slice(start, end);
            let target = rt.heap.obj_mut(a);
            target.elements = crate::object::Elements::dense(copy);
            if let ObjectKind::Array { length, .. } = &mut target.kind {
                *length = u32::try_from(count).unwrap_or(u32::MAX);
            }
            return Ok(Value::Object(a));
        }
    }
    let mut n = 0;
    for i in k..fin {
        rt.loop_tick(i)?;
        if let Some(v) = present_i(rt, o, i)? {
            let v = v.into_value();
            create_i(rt, a, n, v)?;
        }
        n += 1;
    }
    set_len(rt, a, n)?;
    Ok(Value::Object(a))
}

/// `SortCompare` + merge sort (stable), with an optional comparator.
fn sort_values(rt: &mut Runtime, items: Vec<Value>, cmp: &Value) -> JsResult<Vec<Value>> {
    fn compare(
        rt: &mut Runtime,
        a: &Value,
        b: &Value,
        cmp: &mut Option<Callback>,
    ) -> JsResult<std::cmp::Ordering> {
        use std::cmp::Ordering;
        match (a.is_undefined(), b.is_undefined()) {
            (true, true) => return Ok(Ordering::Equal),
            (true, false) => return Ok(Ordering::Greater),
            (false, true) => return Ok(Ordering::Less),
            _ => {}
        }
        if let Some(cmp) = cmp {
            let r = rt.call_callback(cmp, &[Val::from(a), Val::from(b)])?;
            let n = rt.to_number(&r.into_value())?;
            return Ok(if n < 0.0 {
                Ordering::Less
            } else if n > 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            });
        }
        let sa = rt.to_string(a)?;
        let sb = rt.to_string(b)?;
        Ok(rt.heap.str_cmp(sa, sb))
    }
    // Bottom-up merge sort: comparisons may call user code and throw.
    let mut cmp = (!cmp.is_undefined()).then(|| rt.callback(cmp, &Value::Undefined));
    let n = items.len();
    let mut src = items;
    let mut width = 1;
    while width < n {
        let mut dst = Vec::with_capacity(n);
        let mut i = 0;
        while i < n {
            let mid = (i + width).min(n);
            let hi = (i + 2 * width).min(n);
            let (mut l, mut r) = (i, mid);
            while l < mid && r < hi {
                if compare(rt, &src[r], &src[l], &mut cmp)? == std::cmp::Ordering::Less {
                    dst.push(src[r].clone());
                    r += 1;
                } else {
                    dst.push(src[l].clone());
                    l += 1;
                }
            }
            dst.extend_from_slice(&src[l..mid]);
            dst.extend_from_slice(&src[r..hi]);
            i = hi;
        }
        src = dst;
        width *= 2;
    }
    Ok(src)
}

fn sort(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let cmp = arg(args, 0);
    if !cmp.is_undefined() && !rt.is_callable(&cmp) {
        return rt.type_error("The comparison function must be either a function or undefined");
    }
    let (o, len) = this_obj(rt, this)?;
    // ES2026: nothing to sort, and no element is read or written.
    if len <= 1 {
        return Ok(Value::Object(o));
    }
    let mut items: Vec<Value> = Vec::new();
    for k in 0..len {
        if k & 1023 == 1023 {
            // The list and the one it is merged into.
            rt.native_ticks(1024, 2 * items.capacity() * size_of::<Value>())?;
        }
        if let Some(v) = present_i(rt, o, k)? {
            items.push(v.into_value());
        }
    }
    let n = items.len() as u64;
    let sorted = sort_values(rt, items, &cmp)?;
    for (i, v) in sorted.into_iter().enumerate() {
        set_i(rt, o, i as u64, v)?;
    }
    // Every hole found before sorting is deleted afterwards (DeletePropertyOrThrow).
    for k in n..len {
        rt.loop_tick(k)?;
        delete_i(rt, o, k)?;
    }
    Ok(Value::Object(o))
}

fn splice(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let start = rel(rt, &arg(args, 0), len, 0)?;
    let items: Vec<Value> = args.iter().skip(2).cloned().collect();
    let del = if args.is_empty() {
        0
    } else if args.len() == 1 {
        len - start
    } else {
        let dc = rt.to_integer(&args[1])?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let d = dc.max(0.0).min((len - start) as f64) as u64;
        d
    };
    if len + items.len() as u64 - del > MAX_SAFE {
        return rt.type_error("array length exceeds the maximum");
    }
    let a = species_create(rt, o, del)?;
    for k in 0..del {
        rt.loop_tick(k)?;
        if let Some(v) = present_i(rt, o, start + k)? {
            let v = v.into_value();
            create_i(rt, a, k, v)?;
        }
    }
    set_len(rt, a, del)?;
    let ic = items.len() as u64;
    if ic < del {
        for k in start..len - del {
            rt.loop_tick(k)?;
            if let Some(v) = present_i(rt, o, k + del)? {
                let v = v.into_value();
                set_i(rt, o, k + ic, v)?;
            } else {
                delete_i(rt, o, k + ic)?;
            }
        }
        let mut k = len;
        while k > len - del + ic {
            rt.loop_tick(k)?;
            delete_i(rt, o, k - 1)?;
            k -= 1;
        }
    } else if ic > del {
        let mut k = len - del;
        while k > start {
            rt.loop_tick(k)?;
            if let Some(v) = present_i(rt, o, k + del - 1)? {
                let v = v.into_value();
                set_i(rt, o, k + ic - 1, v)?;
            } else {
                delete_i(rt, o, k + ic - 1)?;
            }
            k -= 1;
        }
    }
    for (i, v) in items.into_iter().enumerate() {
        set_i(rt, o, start + i as u64, v)?;
    }
    set_len(rt, o, len - del + ic)?;
    Ok(Value::Object(a))
}

fn to_reversed(rt: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let a = array_create(rt, len, None)?;
    for k in 0..len {
        rt.loop_tick(k)?;
        let v = get_i(rt, o, len - k - 1)?;
        create_i(rt, a, k, v)?;
    }
    Ok(Value::Object(a))
}

fn to_sorted(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let cmp = arg(args, 0);
    if !cmp.is_undefined() && !rt.is_callable(&cmp) {
        return rt.type_error("The comparison function must be either a function or undefined");
    }
    let (o, len) = this_obj(rt, this)?;
    let a = array_create(rt, len, None)?;
    let mut items = Vec::new();
    for k in 0..len {
        rt.loop_tick_building(k, items.capacity() * size_of::<Value>())?;
        items.push(get_i(rt, o, k)?);
    }
    let sorted = sort_values(rt, items, &cmp)?;
    for (i, v) in sorted.into_iter().enumerate() {
        create_i(rt, a, i as u64, v)?;
    }
    Ok(Value::Object(a))
}

fn to_spliced(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let start = rel(rt, &arg(args, 0), len, 0)?;
    let items: Vec<Value> = args.iter().skip(2).cloned().collect();
    let skip = if args.is_empty() {
        0
    } else if args.len() == 1 {
        len - start
    } else {
        let dc = rt.to_integer(&args[1])?;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let d = dc.max(0.0).min((len - start) as f64) as u64;
        d
    };
    let new_len = len + items.len() as u64 - skip;
    if new_len > MAX_SAFE {
        return rt.type_error("array length exceeds the maximum");
    }
    let a = array_create(rt, new_len, None)?;
    let mut i = 0;
    for k in 0..start {
        rt.loop_tick(k)?;
        let v = get_i(rt, o, k)?;
        create_i(rt, a, i, v)?;
        i += 1;
    }
    for v in items {
        create_i(rt, a, i, v)?;
        i += 1;
    }
    for k in start + skip..len {
        rt.loop_tick(k)?;
        let v = get_i(rt, o, k)?;
        create_i(rt, a, i, v)?;
        i += 1;
    }
    Ok(Value::Object(a))
}

fn with(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let (o, len) = this_obj(rt, this)?;
    let rel_i = rt.to_integer(&arg(args, 0))?;
    #[allow(clippy::cast_precision_loss)]
    let actual = if rel_i >= 0.0 {
        rel_i
    } else {
        len as f64 + rel_i
    };
    #[allow(clippy::cast_precision_loss)]
    if actual >= len as f64 || actual < 0.0 {
        return rt.range_error("Invalid index");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let actual = actual as u64;
    let a = array_create(rt, len, None)?;
    let v = arg(args, 1);
    for k in 0..len {
        rt.loop_tick(k)?;
        let x = if k == actual {
            v.clone()
        } else {
            get_i(rt, o, k)?
        };
        create_i(rt, a, k, x)?;
    }
    Ok(Value::Object(a))
}

#[allow(dead_code)]
const fn _unused(d: PropDesc) -> PropDesc {
    d
}
