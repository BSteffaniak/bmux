//! `WeakRef` and `FinalizationRegistry`.
//!
//! Targets are traced weakly: a collected target reads as `undefined` from `deref`, and a
//! registry queues its cleanup callback (as a job) for each collected registration.

use super::{arg, incompatible, make_ctor};
use crate::atoms::symbols;
use crate::object::{ObjectKind, RegistryData};
use crate::runtime::Runtime;
use crate::shape::CONFIGURABLE;
use crate::value::{JsResult, Value};

use super::collections::can_be_held_weakly;

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let wrp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    make_ctor(rt, "WeakRef", 1, weak_ref_ctor, wrp);
    rt.define_method(wrp, "deref", 0, weak_ref_deref);
    let string_value = Value::string_in("WeakRef", &mut rt.heap);
    rt.define_value(
        wrp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let frp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    make_ctor(rt, "FinalizationRegistry", 1, registry_ctor, frp);
    rt.define_method(frp, "register", 2, registry_register);
    rt.define_method(frp, "unregister", 1, registry_unregister);
    let string_value = Value::string_in("FinalizationRegistry", &mut rt.heap);
    rt.define_value(
        frp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
}

fn weak_ref_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor WeakRef requires 'new'");
    };
    let target = arg(args, 0);
    if !can_be_held_weakly(rt, &target) {
        return rt.type_error("WeakRef: invalid target");
    }
    let op = rt.intrinsics.object_prototype;
    let proto = rt.proto_from_ctor(Some(nt), op)?;
    Ok(Value::Object(rt.new_object_with(
        Some(proto),
        ObjectKind::WeakRef(Box::new(target)),
    )))
}

fn weak_ref_deref(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    if let Value::Object(g) = this
        && let ObjectKind::WeakRef(t) = &rt.heap.obj(*g).kind
    {
        return Ok((**t).clone());
    }
    incompatible(rt, "WeakRef.prototype.deref")
}

fn registry_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Constructor FinalizationRegistry requires 'new'");
    };
    let cleanup = arg(args, 0);
    if !rt.is_callable(&cleanup) {
        return rt.type_error("FinalizationRegistry: cleanup must be callable");
    }
    let op = rt.intrinsics.object_prototype;
    let proto = rt.proto_from_ctor(Some(nt), op)?;
    Ok(Value::Object(rt.new_object_with(
        Some(proto),
        ObjectKind::FinalizationRegistry(Box::new(RegistryData {
            cleanup,
            cells: Vec::new(),
        })),
    )))
}

fn this_registry(rt: &mut Runtime, this: &Value, method: &str) -> JsResult<crate::value::Gc> {
    if let Value::Object(g) = this
        && matches!(rt.heap.obj(*g).kind, ObjectKind::FinalizationRegistry(_))
    {
        return Ok(*g);
    }
    incompatible(rt, method)
}

fn registry_register(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_registry(rt, this, "FinalizationRegistry.prototype.register")?;
    let (target, held, token) = (arg(args, 0), arg(args, 1), arg(args, 2));
    if !can_be_held_weakly(rt, &target) {
        return rt.type_error("FinalizationRegistry.prototype.register: invalid target");
    }
    if target.same_value(&held, &rt.heap) {
        return rt.type_error(
            "FinalizationRegistry.prototype.register: target and held value are the same",
        );
    }
    if !token.is_undefined() && !can_be_held_weakly(rt, &token) {
        return rt.type_error("FinalizationRegistry.prototype.register: invalid unregister token");
    }
    if let ObjectKind::FinalizationRegistry(r) = &mut rt.heap.obj_mut(g).kind {
        let before = r.cells.capacity();
        r.cells.push((target, held, token));
        crate::heap::external::note_vec::<(Value, Value, Value)>(before, r.cells.capacity());
    }
    Ok(Value::Undefined)
}

fn registry_unregister(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_registry(rt, this, "FinalizationRegistry.prototype.unregister")?;
    let token = arg(args, 0);
    if !can_be_held_weakly(rt, &token) {
        return rt
            .type_error("FinalizationRegistry.prototype.unregister: invalid unregister token");
    }
    let keep: Vec<bool> = match &rt.heap.obj(g).kind {
        ObjectKind::FinalizationRegistry(r) => r
            .cells
            .iter()
            .map(|(_, _, t)| !t.same_value(&token, &rt.heap))
            .collect(),
        _ => Vec::new(),
    };
    let removed = if let ObjectKind::FinalizationRegistry(r) = &mut rt.heap.obj_mut(g).kind {
        let before = r.cells.len();
        let mut keep = keep.into_iter();
        r.cells.retain(|_| keep.next().unwrap_or(true));
        r.cells.len() != before
    } else {
        false
    };
    Ok(Value::Bool(removed))
}
