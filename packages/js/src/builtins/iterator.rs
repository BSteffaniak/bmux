//! Iterator prototypes, array / string iterators, generators and async functions.

use super::{arg, incompatible};
use crate::atoms::{names, symbols};
use crate::object::{CoroutineKind, IterKind, NativeImpl, ObjectKind};
use crate::runtime::{DynamicKind, Runtime};
use crate::shape::{CONFIGURABLE, WRITABLE};
use crate::string::JsStr;
use crate::value::{Gc, JsResult, PropertyKey, Throw, Value};

#[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
#[allow(clippy::similar_names)] // Names mirror the intrinsics they hold.
pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let fp = rt.intrinsics.function_prototype;
    let ip = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.iterator_prototype = ip;
    rt.define_symbol_method(ip, symbols::ITERATOR, "[Symbol.iterator]", 0, return_this);
    let aip = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.async_iterator_prototype = aip;
    rt.define_symbol_method(
        aip,
        symbols::ASYNC_ITERATOR,
        "[Symbol.asyncIterator]",
        0,
        return_this,
    );

    let aitp = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.array_iterator_prototype = aitp;
    let next = rt.define_method_eager(aitp, "next", 0, array_iterator_next);
    rt.intrinsics.array_iterator_next = next;
    let string_value = Value::string_in("Array Iterator", &mut rt.heap);
    rt.define_value(
        aitp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    let sitp = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.string_iterator_prototype = sitp;
    rt.define_method(sitp, "next", 0, string_iterator_next);
    let string_value = Value::string_in("String Iterator", &mut rt.heap);
    rt.define_value(
        sitp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );

    // Generators.
    let gfp = rt.new_object_with(Some(fp), ObjectKind::Ordinary);
    rt.intrinsics.generator_function_prototype = gfp;
    let gp = rt.new_object_with(Some(ip), ObjectKind::Ordinary);
    rt.intrinsics.generator_prototype = gp;
    rt.define_value(
        gfp,
        names::PROTOTYPE.into(),
        Value::Object(gp),
        CONFIGURABLE,
    );
    rt.define_value(
        gp,
        names::CONSTRUCTOR.into(),
        Value::Object(gfp),
        CONFIGURABLE,
    );
    let string_value = Value::string_in("GeneratorFunction", &mut rt.heap);
    rt.define_value(
        gfp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let string_value = Value::string_in("Generator", &mut rt.heap);
    rt.define_value(
        gp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    rt.define_method(gp, "next", 1, generator_next);
    rt.define_method(gp, "return", 1, generator_return);
    rt.define_method(gp, "throw", 1, generator_throw);
    let gf = dynamic_ctor(rt, "GeneratorFunction", generator_function_ctor, gfp);
    rt.intrinsics.generator_function = gf;

    // Async generators.
    let agfp = rt.new_object_with(Some(fp), ObjectKind::Ordinary);
    rt.intrinsics.async_generator_function_prototype = agfp;
    let agp = rt.new_object_with(Some(aip), ObjectKind::Ordinary);
    rt.intrinsics.async_generator_prototype = agp;
    rt.define_value(
        agfp,
        names::PROTOTYPE.into(),
        Value::Object(agp),
        CONFIGURABLE,
    );
    rt.define_value(
        agp,
        names::CONSTRUCTOR.into(),
        Value::Object(agfp),
        CONFIGURABLE,
    );
    let string_value = Value::string_in("AsyncGeneratorFunction", &mut rt.heap);
    rt.define_value(
        agfp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let string_value = Value::string_in("AsyncGenerator", &mut rt.heap);
    rt.define_value(
        agp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    rt.define_method(agp, "next", 1, async_generator_next);
    rt.define_method(agp, "return", 1, async_generator_return);
    rt.define_method(agp, "throw", 1, async_generator_throw);
    let agf = dynamic_ctor(
        rt,
        "AsyncGeneratorFunction",
        async_generator_function_ctor,
        agfp,
    );
    rt.intrinsics.async_generator_function = agf;

    // Async functions.
    let afp = rt.new_object_with(Some(fp), ObjectKind::Ordinary);
    rt.intrinsics.async_function_prototype = afp;
    let string_value = Value::string_in("AsyncFunction", &mut rt.heap);
    rt.define_value(
        afp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
    let af = dynamic_ctor(rt, "AsyncFunction", async_function_ctor, afp);
    rt.intrinsics.async_function = af;

    // %AsyncFromSyncIteratorPrototype%.
    let afs = rt.new_object_with(Some(aip), ObjectKind::Ordinary);
    rt.intrinsics.async_from_sync_iterator_prototype = afs;
    rt.define_method(afs, "next", 1, afs_next);
    rt.define_method(afs, "return", 1, afs_return);
    rt.define_method(afs, "throw", 1, afs_throw);
}

fn dynamic_ctor(rt: &mut Runtime, name: &str, f: crate::object::NativeFnPtr, proto: Gc) -> Gc {
    let c = rt.native_fn(name, 1, f, true);
    let fc = rt.intrinsics.function;
    rt.heap.set_proto(c, Some(fc), &rt.shapes);
    rt.define_value(c, names::PROTOTYPE.into(), Value::Object(proto), 0);
    rt.define_value(
        proto,
        names::CONSTRUCTOR.into(),
        Value::Object(c),
        CONFIGURABLE,
    );
    c
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn return_this(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

fn generator_function_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    rt.create_dynamic_function(args, nt, DynamicKind::Generator)
}

fn async_generator_function_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    rt.create_dynamic_function(args, nt, DynamicKind::AsyncGenerator)
}

fn async_function_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    rt.create_dynamic_function(args, nt, DynamicKind::Async)
}

/// Creates an array iterator over `target`.
pub fn create_array_iterator(rt: &mut Runtime, target: Gc, kind: IterKind) -> Value {
    let p = rt.intrinsics.array_iterator_prototype;
    Value::Object(rt.new_object_with(
        Some(p),
        ObjectKind::ArrayIterator {
            target: Some(target),
            index: 0,
            kind,
        },
    ))
}

fn array_iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return incompatible(rt, "Array Iterator.prototype.next");
    };
    let g = *g;
    let (target, index, kind) = match &rt.heap.obj(g).kind {
        ObjectKind::ArrayIterator {
            target,
            index,
            kind,
        } => (*target, *index, *kind),
        _ => return incompatible(rt, "Array Iterator.prototype.next"),
    };
    let Some(tg) = target else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    let len = if matches!(rt.heap.obj(tg).kind, ObjectKind::TypedArray(_)) {
        match rt.ta_length(tg) {
            Some(l) => l as u64,
            None => return rt.type_error("typed array is detached or out of bounds"),
        }
    } else {
        rt.length_of_array_like(tg)?
    };
    if u64::from(index) >= len {
        if let ObjectKind::ArrayIterator { target, .. } = &mut rt.heap.obj_mut(g).kind {
            *target = None;
        }
        return Ok(rt.iter_result(Value::Undefined, true));
    }
    if let ObjectKind::ArrayIterator { index: i, .. } = &mut rt.heap.obj_mut(g).kind {
        *i += 1;
    }
    let iv = Value::from(index);
    let v = match kind {
        IterKind::Keys => iv,
        IterKind::Values => rt.get(tg, PropertyKey::Index(index))?,
        IterKind::Entries => {
            let e = rt.get(tg, PropertyKey::Index(index))?;
            Value::Object(rt.new_array(vec![iv, e]))
        }
    };
    Ok(rt.iter_result(v, false))
}

fn string_iterator_next(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let Value::Object(g) = this else {
        return incompatible(rt, "String Iterator.prototype.next");
    };
    let g = *g;
    let (s, i) = match &rt.heap.obj(g).kind {
        ObjectKind::StringIterator(it) => (it.0, it.1),
        _ => return incompatible(rt, "String Iterator.prototype.next"),
    };
    let Some(s) = s else {
        return Ok(rt.iter_result(Value::Undefined, true));
    };
    match s.code_point_at(i, &rt.heap) {
        None => {
            if let ObjectKind::StringIterator(it) = &mut rt.heap.obj_mut(g).kind {
                it.0 = None;
            }
            Ok(rt.iter_result(Value::Undefined, true))
        }
        Some((_, n)) => {
            if let ObjectKind::StringIterator(it) = &mut rt.heap.obj_mut(g).kind {
                it.1 += n;
            }
            let piece = s.slice(i, i + n, &mut rt.heap);
            Ok(rt.iter_result(Value::String(piece), false))
        }
    }
}

fn this_generator(
    rt: &mut Runtime,
    this: &Value,
    kind: CoroutineKind,
    method: &str,
) -> JsResult<Gc> {
    if let Value::Object(g) = this
        && let ObjectKind::Generator(d) = &rt.heap.obj(*g).kind
        && d.kind == kind
    {
        return Ok(*g);
    }
    incompatible(rt, method)
}

fn generator_next(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_generator(
        rt,
        this,
        CoroutineKind::Generator,
        "Generator.prototype.next",
    )?;
    rt.generator_resume(g, arg(args, 0), 0)
}

fn generator_return(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_generator(
        rt,
        this,
        CoroutineKind::Generator,
        "Generator.prototype.return",
    )?;
    rt.generator_resume(g, arg(args, 0), 2)
}

fn generator_throw(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let g = this_generator(
        rt,
        this,
        CoroutineKind::Generator,
        "Generator.prototype.throw",
    )?;
    rt.generator_resume(g, arg(args, 0), 1)
}

fn async_gen_request(rt: &mut Runtime, this: &Value, args: &[Value], kind: u8) -> JsResult<Value> {
    if let Value::Object(g) = this
        && let ObjectKind::Generator(d) = &rt.heap.obj(*g).kind
        && d.kind == CoroutineKind::AsyncGenerator
    {
        return rt.async_gen_enqueue(*g, kind, arg(args, 0));
    }
    let p = rt.new_promise_object();
    let tp = rt.intrinsics.type_error_prototype;
    let e = rt.make_error(tp, "not an async generator");
    rt.reject_promise(p, e);
    Ok(Value::Object(p))
}

fn async_generator_next(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    async_gen_request(rt, this, args, 0)
}

fn async_generator_return(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    async_gen_request(rt, this, args, 2)
}

fn async_generator_throw(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    async_gen_request(rt, this, args, 1)
}

// ----- %AsyncFromSyncIteratorPrototype% -----

fn afs_parts(rt: &mut Runtime, this: &Value) -> JsResult<(Value, Value)> {
    if let Value::Object(g) = this
        && let ObjectKind::AsyncFromSyncIterator(p) = &rt.heap.obj(*g).kind
    {
        return Ok((p.0.clone(), p.1.clone()));
    }
    rt.type_error("not an async-from-sync iterator")
}

fn rejected(rt: &mut Runtime, p: Gc, e: Throw) -> JsResult<Value> {
    match e {
        Throw::Value(v) => {
            rt.reject_promise(p, v);
            Ok(Value::Object(p))
        }
        t @ Throw::Terminate(_) => Err(t),
    }
}

fn afs_continuation(
    rt: &mut Runtime,
    result: &Value,
    p: Gc,
    sync_iter: &Value,
    close_on_reject: bool,
) -> JsResult<Value> {
    let Value::Object(r) = result else {
        let tp = rt.intrinsics.type_error_prototype;
        let e = rt.make_error(tp, "iterator result is not an object");
        rt.reject_promise(p, e);
        return Ok(Value::Object(p));
    };
    let r = *r;
    let done = match rt.get(r, names::DONE.into()) {
        Ok(d) => d.truthy(&rt.heap),
        Err(e) => return rejected(rt, p, e),
    };
    let value = match rt.get(r, names::VALUE.into()) {
        Ok(v) => v,
        Err(e) => return rejected(rt, p, e),
    };
    let ctor = Value::Object(rt.intrinsics.promise);
    let wrapper = match rt.promise_resolve(&ctor, value) {
        Ok(w) => w,
        Err(e) => {
            if !done && close_on_reject {
                let _ = rt.iterator_close(sync_iter);
            }
            return rejected(rt, p, e);
        }
    };
    let on_ok = rt.native_fn_with(
        "",
        1,
        NativeImpl::Builtin(afs_unwrap),
        false,
        vec![Value::Bool(done)],
    );
    let on_err = if done || !close_on_reject {
        None
    } else {
        Some(rt.native_fn_with(
            "",
            1,
            NativeImpl::Builtin(afs_close_and_rethrow),
            false,
            vec![sync_iter.clone()],
        ))
    };
    let Value::Object(wg) = wrapper else {
        return Ok(Value::Object(p));
    };
    let (res, rej) = rt.create_resolving_functions(p);
    let on_err_v = on_err.map_or(Value::Undefined, Value::Object);
    rt.perform_then_with_capability(
        wg,
        Value::Object(on_ok),
        on_err_v,
        (Value::Object(p), res, rej),
    );
    Ok(Value::Object(p))
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn afs_unwrap(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let done = crate::runtime::native_data(rt, 0).truthy(&rt.heap);
    Ok(rt.iter_result(arg(args, 0), done))
}

fn afs_close_and_rethrow(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let it = crate::runtime::native_data(rt, 0);
    let _ = rt.iterator_close(&it);
    Err(Throw::Value(arg(args, 0)))
}

fn afs_next(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let p = rt.new_promise_object();
    let (it, next) = afs_parts(rt, this)?;
    let r = if args.is_empty() {
        rt.call(&next, &it, &[])
    } else {
        rt.call(&next, &it, &[arg(args, 0)])
    };
    match r {
        Ok(r) => afs_continuation(rt, &r, p, &it, true),
        Err(e) => rejected(rt, p, e),
    }
}

fn afs_return(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let p = rt.new_promise_object();
    let (it, _) = afs_parts(rt, this)?;
    let m = match rt.get_method(&it, names::RETURN.into()) {
        Ok(m) => m,
        Err(e) => return rejected(rt, p, e),
    };
    let Some(m) = m else {
        let r = rt.iter_result(arg(args, 0), true);
        rt.resolve_promise_value(p, r);
        return Ok(Value::Object(p));
    };
    let r = if args.is_empty() {
        rt.call(&m, &it, &[])
    } else {
        rt.call(&m, &it, &[arg(args, 0)])
    };
    match r {
        Ok(r) => afs_continuation(rt, &r, p, &it, false),
        Err(e) => rejected(rt, p, e),
    }
}

fn afs_throw(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let p = rt.new_promise_object();
    let (it, _) = afs_parts(rt, this)?;
    let m = match rt.get_method(&it, names::THROW.into()) {
        Ok(m) => m,
        Err(e) => return rejected(rt, p, e),
    };
    let Some(m) = m else {
        if let Err(e) = rt.iterator_close(&it) {
            return rejected(rt, p, e);
        }
        let tp = rt.intrinsics.type_error_prototype;
        let e = rt.make_error(tp, "iterator does not have a throw method");
        rt.reject_promise(p, e);
        return Ok(Value::Object(p));
    };
    let r = if args.is_empty() {
        rt.call(&m, &it, &[])
    } else {
        rt.call(&m, &it, &[arg(args, 0)])
    };
    match r {
        Ok(r) => afs_continuation(rt, &r, p, &it, true),
        Err(e) => rejected(rt, p, e),
    }
}

/// Creates a string iterator.
pub fn create_string_iterator(rt: &mut Runtime, s: JsStr) -> Value {
    let p = rt.intrinsics.string_iterator_prototype;
    Value::Object(rt.new_object_with(Some(p), ObjectKind::StringIterator(Box::new((Some(s), 0)))))
}

#[allow(dead_code)]
const _W: u8 = WRITABLE;
