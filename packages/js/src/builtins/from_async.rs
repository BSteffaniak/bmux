//! `Array.fromAsync` (ES2026).
//!
//! The algorithm is an async closure whose awaits must interleave with other jobs exactly as
//! the spec's `Await` steps do, so it is written as an async function in JavaScript, compiled
//! on first use. It reaches the spec's abstract operations only through native helpers it
//! receives as an argument (never through globals or prototypes a page could change).

use super::arg;
use crate::atoms::{names, symbols};
use crate::object::{NativeImpl, ObjectKind};
use crate::runtime::Runtime;
use crate::shape::WEC;
use crate::value::{JsResult, PropertyKey, Value};

const SOURCE: &str = r#"(async function fromAsync(C, items, mapfn, thisArg, H) {
  "use strict";
  if (mapfn !== undefined && !H.isCallable(mapfn)) H.typeError("Array.fromAsync: the mapper is not a function");
  const mapping = mapfn !== undefined;
  const rec = H.iterator(items);
  if (rec !== undefined) {
    const iter = rec.iterator, next = rec.next;
    const A = H.isConstructor(C) ? new C() : H.arrayCreate(0);
    for (let k = 0; ; k++) {
      if (k >= 9007199254740991) {
        const e = H.makeTypeError("Array.fromAsync: too many values");
        const c = H.closeCall(iter);
        if (c !== undefined) { try { await c.v; } catch (_) {} }
        throw e;
      }
      let r = await H.call(next, iter);
      if (!H.isObject(r)) H.typeError("Array.fromAsync: the iterator result is not an object");
      if (r.done) {
        A.length = k;
        return A;
      }
      let v = r.value;
      try {
        if (mapping) v = await H.call(mapfn, thisArg, v, k);
        H.define(A, k, v);
      } catch (e) {
        // AsyncIteratorClose with a throw completion: `return`'s own failure is ignored.
        const c = H.closeCall(iter);
        if (c !== undefined) { try { await c.v; } catch (_) {} }
        throw e;
      }
    }
  }
  const arrayLike = H.toObject(items);
  const len = H.lengthOf(arrayLike);
  const A = H.isConstructor(C) ? new C(len) : H.arrayCreate(len);
  for (let k = 0; k < len; k++) {
    let v = await arrayLike[k];
    if (mapping) v = await H.call(mapfn, thisArg, v, k);
    H.define(A, k, v);
  }
  A.length = len;
  return A;
})"#;

pub(super) fn install(rt: &mut Runtime) {
    let a = rt.intrinsics.array;
    let f = rt.native_fn_with(
        "fromAsync",
        1,
        NativeImpl::Builtin(from_async),
        false,
        vec![Value::Undefined, Value::Undefined],
    );
    let k = rt.atoms.key_str("fromAsync");
    rt.define_value(
        a,
        k,
        Value::Object(f),
        crate::shape::WRITABLE | crate::shape::CONFIGURABLE,
    );
}

fn from_async(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let me = rt.current_callee().expect("native callee");
    let (mut imp, mut helpers) = (
        crate::runtime::native_data(rt, 0),
        crate::runtime::native_data(rt, 1),
    );
    if imp.is_undefined() {
        imp = match rt.eval_script(SOURCE, "native") {
            Ok(v) => v,
            Err(_) => return rt.type_error("Array.fromAsync is unavailable"),
        };
        helpers = Value::Object(make_helpers(rt));
        if let ObjectKind::Native(n) = &mut rt.heap.obj_mut(me).kind {
            n.data = vec![imp.clone(), helpers.clone()];
        }
    }
    let call_args = [
        this.clone(),
        arg(args, 0),
        arg(args, 1),
        arg(args, 2),
        helpers,
    ];
    rt.call(&imp, &Value::Undefined, &call_args)
}

fn make_helpers(rt: &mut Runtime) -> crate::value::Gc {
    let h = rt.new_object_with(None, ObjectKind::Ordinary);
    let fns: [(&str, u32, crate::object::NativeFnPtr); 12] = [
        ("isCallable", 1, |rt, _, a, _| {
            Ok(Value::Bool(rt.is_callable(&arg(a, 0))))
        }),
        ("isConstructor", 1, |rt, _, a, _| {
            Ok(Value::Bool(rt.is_constructor(&arg(a, 0))))
        }),
        ("isObject", 1, |_, _, a, _| {
            Ok(Value::Bool(arg(a, 0).is_object()))
        }),
        ("typeError", 1, |rt, _, a, _| {
            let m = rt.display_value(&arg(a, 0));
            rt.type_error(&m)
        }),
        ("makeTypeError", 1, |rt, _, a, _| {
            let m = rt.display_value(&arg(a, 0));
            let p = rt.intrinsics.type_error_prototype;
            Ok(rt.make_error(p, &m))
        }),
        ("call", 2, |rt, _, a, _| {
            rt.call(&arg(a, 0), &arg(a, 1), a.get(2..).unwrap_or_default())
        }),
        ("iterator", 1, |rt, _, a, _| iterator_record(rt, &arg(a, 0))),
        ("closeCall", 1, |rt, _, a, _| {
            // `{ v }` holding what `return` gave (to await), or undefined.
            let it = arg(a, 0);
            if let Ok(Some(m)) = rt.get_method(&it, names::RETURN.into())
                && let Ok(r) = rt.call(&m, &it, &[])
            {
                let o = rt.new_object_with(None, ObjectKind::Ordinary);
                let k = rt.atoms.key_str("v");
                rt.define_value(o, k, r, WEC);
                return Ok(Value::Object(o));
            }
            Ok(Value::Undefined)
        }),
        ("define", 3, |rt, _, a, _| {
            let Value::Object(o) = arg(a, 0) else {
                return rt.type_error("not an object");
            };
            let k = rt.to_property_key(&arg(a, 1))?;
            rt.create_data_property_or_throw(o, k, arg(a, 2))?;
            Ok(Value::Undefined)
        }),
        ("toObject", 1, |rt, _, a, _| {
            Ok(Value::Object(rt.to_object(&arg(a, 0))?))
        }),
        ("lengthOf", 1, |rt, _, a, _| {
            let o = rt.to_object(&arg(a, 0))?;
            #[allow(clippy::cast_precision_loss)] // Lengths are at most 2^53 - 1.
            let n = rt.length_of_array_like(o)? as f64;
            Ok(Value::Number(n))
        }),
        ("arrayCreate", 1, |rt, _, a, _| {
            let n = rt.to_number(&arg(a, 0))?;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Range-checked.
            let len = if n > 4_294_967_295.0 {
                u64::MAX
            } else {
                n as u64
            };
            Ok(Value::Object(super::array::array_create(rt, len, None)?))
        }),
    ];
    for (name, len, f) in fns {
        let g = rt.native_fn(name, len, f, false);
        let k = rt.atoms.key_str(name);
        rt.define_value(h, k, Value::Object(g), WEC);
    }
    h
}

/// `{ iterator, next }` from `@@asyncIterator`, else from `@@iterator` wrapped by
/// `CreateAsyncFromSyncIterator`, else `undefined` (array-likes).
fn iterator_record(rt: &mut Runtime, items: &Value) -> JsResult<Value> {
    let (it, next) = if let Some(m) = rt.get_method(items, symbols::ASYNC_ITERATOR.into())? {
        let it = rt.call(&m, items, &[])?;
        if !it.is_object() {
            return rt.type_error("Result of the Symbol.asyncIterator method is not an object");
        }
        let next = rt.get_v(&it, names::NEXT.into())?;
        (it, next)
    } else if let Some(m) = rt.get_method(items, symbols::ITERATOR.into())? {
        let sync = rt.call(&m, items, &[])?;
        if !sync.is_object() {
            return rt.type_error("Result of the Symbol.iterator method is not an object");
        }
        let sync_next = rt.get_v(&sync, names::NEXT.into())?;
        let p = rt.intrinsics.async_from_sync_iterator_prototype;
        let g = rt.new_object_with(
            Some(p),
            ObjectKind::AsyncFromSyncIterator(Box::new((sync, sync_next))),
        );
        let next = rt.get(g, names::NEXT.into())?;
        (Value::Object(g), next)
    } else {
        return Ok(Value::Undefined);
    };
    let r = rt.new_object_with(None, ObjectKind::Ordinary);
    let ik = rt.atoms.key_str("iterator");
    rt.define_value(r, ik, it, WEC);
    rt.define_value(r, PropertyKey::Atom(names::NEXT), next, WEC);
    Ok(Value::Object(r))
}
