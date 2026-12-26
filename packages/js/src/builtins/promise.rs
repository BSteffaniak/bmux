//! Promises: the job machinery and the `Promise` built-in.

use super::{arg, getter, make_ctor};
use crate::atoms::{names, symbols};
use crate::object::{NativeImpl, ObjectKind, PromiseData, PromiseState, Reaction, ReactionHandler};
use crate::runtime::{Job, Runtime, native_data};
use crate::shape::{CONFIGURABLE, WEC};
use crate::value::Val;
use crate::value::{Gc, JsResult, PropertyKey, Throw, Value};

pub(super) fn install(rt: &mut Runtime) {
    let op = rt.intrinsics.object_prototype;
    let pp = rt.new_object_with(Some(op), ObjectKind::Ordinary);
    rt.intrinsics.promise_prototype = pp;
    let p = make_ctor(rt, "Promise", 1, promise_ctor, pp);
    rt.intrinsics.promise = p;
    rt.define_method(p, "all", 1, promise_all);
    rt.define_method(p, "allSettled", 1, promise_all_settled);
    rt.define_method(p, "any", 1, promise_any);
    rt.define_method(p, "race", 1, promise_race);
    rt.define_method(p, "reject", 1, promise_reject_static);
    rt.define_method(p, "resolve", 1, promise_resolve_static);
    rt.define_method(p, "withResolvers", 0, with_resolvers);
    getter(rt, p, symbols::SPECIES.into(), "[Symbol.species]", species);
    rt.define_method(pp, "then", 2, then);
    rt.define_method(pp, "catch", 1, catch);
    rt.define_method(pp, "finally", 1, finally);
    let string_value = Value::string_in("Promise", &mut rt.heap);
    rt.define_value(
        pp,
        symbols::TO_STRING_TAG.into(),
        string_value,
        CONFIGURABLE,
    );
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn species(_: &mut Runtime, this: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(this.clone())
}

/// A one-slot mutable cell object (for shared closure state).
fn make_cell(rt: &mut Runtime, v: Value) -> Gc {
    let g = rt.new_object_with(None, ObjectKind::Ordinary);
    rt.heap
        .obj_mut(g)
        .put_element(0, crate::object::Slot::Data(Val::from(v)), WEC);
    g
}

fn cell_get(rt: &Runtime, g: Gc) -> Value {
    rt.heap
        .obj(g)
        .get_element(0)
        .map_or_default(|p| p.slot.value())
}

fn cell_set(rt: &mut Runtime, g: Gc, v: Value) {
    rt.heap
        .obj_mut(g)
        .put_element(0, crate::object::Slot::Data(Val::from(v)), WEC);
}

impl Runtime {
    /// A new pending promise with `%Promise.prototype%`.
    pub(crate) fn new_promise_object(&mut self) -> Gc {
        let p = self.intrinsics.promise_prototype;
        self.new_object_payload(
            Some(p),
            PromiseData {
                state: PromiseState::Pending {
                    fulfill: Vec::new(),
                    reject: Vec::new(),
                },
                handled: false,
            },
            ObjectKind::Promise,
            0,
        )
    }

    pub(crate) fn is_promise(&self, v: &Value) -> bool {
        matches!(v, Value::Object(g) if matches!(self.heap.obj(*g).kind, ObjectKind::Promise(_)))
    }

    /// `CreateResolvingFunctions`.
    pub(crate) fn create_resolving_functions(&mut self, p: Gc) -> (Value, Value) {
        let flag = make_cell(self, Value::Bool(false));
        let data = vec![Value::Object(p), Value::Object(flag)];
        let res = self.native_fn_with("", 1, NativeImpl::Builtin(resolve_fn), false, data.clone());
        let rej = self.native_fn_with("", 1, NativeImpl::Builtin(reject_fn), false, data);
        (Value::Object(res), Value::Object(rej))
    }

    fn settle(&mut self, p: Gc, state: PromiseState) {
        let reactions = match &mut self.heap.obj_mut(p).kind {
            ObjectKind::Promise(d) => match std::mem::replace(&mut d.state, state) {
                PromiseState::Pending { fulfill, reject } => Some((fulfill, reject)),
                other => {
                    d.state = other;
                    None
                }
            },
            _ => None,
        };
        let Some((fulfill, reject)) = reactions else {
            return;
        };
        let (value, ok) = match &self.heap.obj(p).kind {
            ObjectKind::Promise(d) => match &d.state {
                PromiseState::Fulfilled(v) => (v.clone(), true),
                PromiseState::Rejected(v) => (v.clone(), false),
                PromiseState::Pending { .. } => return,
            },
            _ => return,
        };
        for r in if ok { fulfill } else { reject } {
            self.enqueue_job(Job::Reaction {
                handler: r.handler,
                argument: value.clone(),
                fulfill: ok,
                context: r.context,
                capability: r.capability,
            });
        }
    }

    /// `FulfillPromise`.
    pub(crate) fn fulfill_promise(&mut self, p: Gc, v: Value) {
        self.settle(p, PromiseState::Fulfilled(v));
    }

    /// `RejectPromise`.
    pub(crate) fn reject_promise(&mut self, p: Gc, v: Value) {
        let unhandled = matches!(
            &self.heap.obj(p).kind,
            ObjectKind::Promise(d) if !d.handled && matches!(d.state, PromiseState::Pending { .. })
        );
        if unhandled {
            self.track_rejection(p, &v, false);
        }
        self.settle(p, PromiseState::Rejected(v));
    }

    /// The resolve-function algorithm applied to a pending promise.
    pub(crate) fn resolve_promise_value(&mut self, p: Gc, v: Value) {
        if v.as_object() == Some(p) {
            let tp = self.intrinsics.type_error_prototype;
            let e = self.make_error(tp, "Chaining cycle detected for promise");
            self.reject_promise(p, e);
            return;
        }
        let Value::Object(o) = v else {
            self.fulfill_promise(p, v);
            return;
        };
        let then = match self.get(o, names::THEN.into()) {
            Ok(t) => t,
            Err(Throw::Value(e)) => {
                self.reject_promise(p, e);
                return;
            }
            Err(_) => return,
        };
        if !self.is_callable(&then) {
            self.fulfill_promise(p, v);
            return;
        }
        let context = self.async_context;
        self.enqueue_job(Job::ResolveThenable {
            context,
            promise: p,
            thenable: v,
            then,
        });
    }

    /// `PerformPromiseThen` with internal handlers and no derived promise.
    pub(crate) fn perform_then_internal(
        &mut self,
        p: Gc,
        on_ok: ReactionHandler,
        on_err: ReactionHandler,
    ) {
        self.add_reactions(p, on_ok, on_err, None);
    }

    /// `PerformPromiseThen` with callables and a capability.
    pub(crate) fn perform_then_with_capability(
        &mut self,
        p: Gc,
        on_ok: Value,
        on_err: Value,
        cap: (Value, Value, Value),
    ) {
        let f = if self.is_callable(&on_ok) {
            Some(on_ok)
        } else {
            None
        };
        let r = if self.is_callable(&on_err) {
            Some(on_err)
        } else {
            None
        };
        self.add_reactions(
            p,
            ReactionHandler::Callable(f),
            ReactionHandler::Callable(r),
            Some(cap),
        );
    }

    fn add_reactions(
        &mut self,
        p: Gc,
        on_ok: ReactionHandler,
        on_err: ReactionHandler,
        cap: Option<(Value, Value, Value)>,
    ) {
        let context = self.async_context;
        let settled = match &mut self.heap.obj_mut(p).kind {
            ObjectKind::Promise(d) => {
                let was_handled = std::mem::replace(&mut d.handled, true);
                match &mut d.state {
                    PromiseState::Pending { fulfill, reject } => {
                        let before = fulfill.capacity() + reject.capacity();
                        // Nearly every promise is waited for once.
                        if fulfill.is_empty() {
                            fulfill.reserve_exact(1);
                            reject.reserve_exact(1);
                        }
                        fulfill.push(Reaction {
                            capability: cap.clone(),
                            fulfill: true,
                            context,
                            handler: on_ok.clone(),
                        });
                        reject.push(Reaction {
                            capability: cap.clone(),
                            fulfill: false,
                            context,
                            handler: on_err.clone(),
                        });
                        let after = fulfill.capacity() + reject.capacity();
                        crate::heap::external::note_vec::<Reaction>(before, after);
                        None
                    }
                    PromiseState::Fulfilled(v) => Some((v.clone(), true, was_handled)),
                    PromiseState::Rejected(v) => Some((v.clone(), false, was_handled)),
                }
            }
            _ => None,
        };
        if let Some((v, ok, was_handled)) = settled {
            if !ok && !was_handled {
                self.track_rejection(p, &v, true);
            }
            self.enqueue_job(Job::Reaction {
                handler: if ok { on_ok } else { on_err },
                argument: v,
                fulfill: ok,
                context,
                capability: cap,
            });
        }
    }

    pub(crate) fn run_reaction(
        &mut self,
        handler: ReactionHandler,
        argument: Value,
        fulfill: bool,
        capability: Option<(Value, Value, Value)>,
    ) -> JsResult<()> {
        let result: Result<Value, Value> = match handler {
            ReactionHandler::Resume { coroutine, throw } => {
                return self.resume_coroutine(coroutine, argument, throw);
            }
            ReactionHandler::Callable(None) => {
                if fulfill {
                    Ok(argument)
                } else {
                    Err(argument)
                }
            }
            ReactionHandler::Callable(Some(f)) => {
                match self.call(&f, &Value::Undefined, &[argument]) {
                    Ok(v) => Ok(v),
                    Err(Throw::Value(e)) => Err(e),
                    Err(t) => return Err(t),
                }
            }
        };
        if let Some((_, res, rej)) = capability {
            match result {
                Ok(v) => {
                    self.call(&res, &Value::Undefined, &[v])?;
                }
                Err(e) => {
                    self.call(&rej, &Value::Undefined, &[e])?;
                }
            }
        }
        Ok(())
    }

    /// `NewPromiseCapability(C)`.
    pub(crate) fn new_promise_capability(&mut self, c: &Value) -> JsResult<(Value, Value, Value)> {
        if c.as_object() == Some(self.intrinsics.promise) {
            let p = self.new_promise_object();
            let (res, rej) = self.create_resolving_functions(p);
            return Ok((Value::Object(p), res, rej));
        }
        if !self.is_constructor(c) {
            return self.type_error("Promise capability constructor is not a constructor");
        }
        let cell = make_cell(self, Value::Undefined);
        let cell2 = make_cell(self, Value::Undefined);
        let executor = self.native_fn_with(
            "",
            2,
            NativeImpl::Builtin(capability_executor),
            false,
            vec![Value::Object(cell), Value::Object(cell2)],
        );
        let p = self.construct(c, &[Value::Object(executor)], None)?;
        let res = cell_get(self, cell);
        let rej = cell_get(self, cell2);
        if !self.is_callable(&res) || !self.is_callable(&rej) {
            return self.type_error("Promise resolve or reject function is not callable");
        }
        Ok((p, res, rej))
    }

    /// `PromiseResolve(C, x)`.
    pub(crate) fn promise_resolve(&mut self, c: &Value, x: Value) -> JsResult<Value> {
        if self.is_promise(&x)
            && let Value::Object(xg) = &x
        {
            let ctor = self.get(*xg, names::CONSTRUCTOR.into())?;
            if ctor.same_value(c, &self.heap) {
                return Ok(x);
            }
        }
        if c.as_object() == Some(self.intrinsics.promise) {
            let p = self.new_promise_object();
            self.resolve_promise_value(p, x);
            return Ok(Value::Object(p));
        }
        let (p, res, _) = self.new_promise_capability(c)?;
        self.call(&res, &Value::Undefined, &[x])?;
        Ok(p)
    }
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn resolve_fn(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let p = native_data(rt, 0);
    let flag = native_data(rt, 1);
    let (Value::Object(p), Value::Object(flag)) = (p, flag) else {
        return Ok(Value::Undefined);
    };
    if cell_get(rt, flag).truthy(&rt.heap) {
        return Ok(Value::Undefined);
    }
    cell_set(rt, flag, Value::Bool(true));
    rt.resolve_promise_value(p, arg(args, 0));
    Ok(Value::Undefined)
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn reject_fn(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let p = native_data(rt, 0);
    let flag = native_data(rt, 1);
    let (Value::Object(p), Value::Object(flag)) = (p, flag) else {
        return Ok(Value::Undefined);
    };
    if cell_get(rt, flag).truthy(&rt.heap) {
        return Ok(Value::Undefined);
    }
    cell_set(rt, flag, Value::Bool(true));
    rt.reject_promise(p, arg(args, 0));
    Ok(Value::Undefined)
}

fn capability_executor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (Value::Object(c1), Value::Object(c2)) = (native_data(rt, 0), native_data(rt, 1)) else {
        return Ok(Value::Undefined);
    };
    if !cell_get(rt, c1).is_undefined() || !cell_get(rt, c2).is_undefined() {
        return rt.type_error("Promise executor has already been invoked");
    }
    cell_set(rt, c1, arg(args, 0));
    cell_set(rt, c2, arg(args, 1));
    Ok(Value::Undefined)
}

fn promise_ctor(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    nt: Option<&Value>,
) -> JsResult<Value> {
    let Some(nt) = nt else {
        return rt.type_error("Promise constructor cannot be invoked without 'new'");
    };
    let executor = arg(args, 0);
    if !rt.is_callable(&executor) {
        return rt.type_error("Promise resolver is not a function");
    }
    let pp = rt.intrinsics.promise_prototype;
    let proto = rt.proto_from_ctor(Some(nt), pp)?;
    let p = rt.new_promise_object();
    rt.heap.set_proto(p, Some(proto), &rt.shapes);
    let (res, rej) = rt.create_resolving_functions(p);
    if let Err(Throw::Value(e)) = rt.call(&executor, &Value::Undefined, &[res, rej.clone()]) {
        rt.call(&rej, &Value::Undefined, &[e])?;
    }
    Ok(Value::Object(p))
}

fn then(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    if !rt.is_promise(this) {
        return rt.type_error("Promise.prototype.then called on incompatible receiver");
    }
    let Value::Object(p) = this else {
        unreachable!()
    };
    let p = *p;
    let default = rt.intrinsics.promise;
    let c = rt.species_constructor(p, default)?;
    let cap = rt.new_promise_capability(&c)?;
    let result = cap.0.clone();
    rt.perform_then_with_capability(p, arg(args, 0), arg(args, 1), cap);
    Ok(result)
}

fn catch(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    rt.invoke(this, names::THEN.into(), &[Value::Undefined, arg(args, 0)])
}

fn finally(rt: &mut Runtime, this: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let Value::Object(p) = this else {
        return rt.type_error("Promise.prototype.finally called on non-object");
    };
    let p = *p;
    let default = rt.intrinsics.promise;
    let c = rt.species_constructor(p, default)?;
    let on_finally = arg(args, 0);
    let handlers: [Value; 2] = if rt.is_callable(&on_finally) {
        let tf = rt.native_fn_with(
            "",
            1,
            NativeImpl::Builtin(then_finally),
            false,
            vec![on_finally.clone(), c.clone()],
        );
        let cf = rt.native_fn_with(
            "",
            1,
            NativeImpl::Builtin(catch_finally),
            false,
            vec![on_finally, c],
        );
        [Value::Object(tf), Value::Object(cf)]
    } else {
        let catch_f = on_finally.clone();
        [on_finally, catch_f]
    };
    rt.invoke(this, names::THEN.into(), &handlers)
}

#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn then_finally(rt: &mut Runtime, _: &Value, args: &[Value], _: Option<&Value>) -> JsResult<Value> {
    let f = native_data(rt, 0);
    let c = native_data(rt, 1);
    let r = rt.call(&f, &Value::Undefined, &[])?;
    let p = rt.promise_resolve(&c, r)?;
    let v = arg(args, 0);
    let value_thunk = rt.native_fn_with("", 0, NativeImpl::Builtin(return_data), false, vec![v]);
    rt.invoke(&p, names::THEN.into(), &[Value::Object(value_thunk)])
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn catch_finally(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let f = native_data(rt, 0);
    let c = native_data(rt, 1);
    let r = rt.call(&f, &Value::Undefined, &[])?;
    let p = rt.promise_resolve(&c, r)?;
    let v = arg(args, 0);
    let thrower = rt.native_fn_with("", 0, NativeImpl::Builtin(throw_data), false, vec![v]);
    rt.invoke(&p, names::THEN.into(), &[Value::Object(thrower)])
}

#[allow(clippy::unnecessary_wraps)] // Native functions share one signature.
fn return_data(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Ok(native_data(rt, 0))
}

fn throw_data(rt: &mut Runtime, _: &Value, _: &[Value], _: Option<&Value>) -> JsResult<Value> {
    Err(Throw::Value(native_data(rt, 0)))
}

fn promise_resolve_static(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    if !this.is_object() {
        return rt.type_error("Promise.resolve called on non-object");
    }
    rt.promise_resolve(this, arg(args, 0))
}

fn promise_reject_static(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (p, _, rej) = rt.new_promise_capability(this)?;
    rt.call(&rej, &Value::Undefined, &[arg(args, 0)])?;
    Ok(p)
}

fn with_resolvers(
    rt: &mut Runtime,
    this: &Value,
    _: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let (p, res, rej) = rt.new_promise_capability(this)?;
    let o = rt.new_object();
    let pk = rt.atoms.key_str("promise");
    rt.create_data_property_or_throw(o, pk, p)?;
    rt.create_data_property_or_throw(o, names::RESOLVE.into(), res)?;
    let rk = rt.atoms.key_str("reject");
    rt.create_data_property_or_throw(o, rk, rej)?;
    Ok(Value::Object(o))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Combinator {
    All,
    AllSettled,
    Any,
}

#[allow(clippy::too_many_lines)] // A flat list of definitions / one arm per case.
#[allow(clippy::many_single_char_names)] // Short names follow the spec's algorithm steps.
fn combinator(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    kind: Option<Combinator>,
) -> JsResult<Value> {
    let c = this.clone();
    let (p, res, rej) = rt.new_promise_capability(&c)?;
    let reject_with = |rt: &mut Runtime, e: Throw| -> JsResult<Value> {
        match e {
            Throw::Value(v) => {
                rt.call(&rej, &Value::Undefined, &[v])?;
                Ok(p.clone())
            }
            t @ Throw::Terminate(_) => Err(t),
        }
    };
    let resolve_fn = match rt.get_v(&c, names::RESOLVE.into()) {
        Ok(f) => f,
        Err(e) => return reject_with(rt, e),
    };
    if !rt.is_callable(&resolve_fn) {
        let tp = rt.intrinsics.type_error_prototype;
        let e = rt.make_error(tp, "Promise resolve is not a function");
        return reject_with(rt, Throw::Value(e));
    }
    let iterable = arg(args, 0);
    let (iter, next) = match rt.get_iterator(&iterable) {
        Ok(x) => x,
        Err(e) => return reject_with(rt, e),
    };
    let values = rt.new_array(Vec::new());
    let remaining = make_cell(rt, Value::Number(1.0));
    let mut index: u32 = 0;
    let r = (|| -> Result<(), Abrupt> {
        loop {
            let next_v = match rt.iterator_step_value(&iter, &next) {
                Ok(Some(v)) => v,
                Ok(None) => break,
                Err(e) => return Err(Abrupt::NoClose(e)),
            };
            let Some(kind) = kind else {
                // race
                let np = rt.call(&resolve_fn, &c, &[next_v]).map_err(Abrupt::Close)?;
                rt.invoke(&np, names::THEN.into(), &[res.clone(), rej.clone()])
                    .map_err(Abrupt::Close)?;
                continue;
            };
            rt.define_value(values, PropertyKey::Index(index), Value::Undefined, WEC);
            let np = rt.call(&resolve_fn, &c, &[next_v]).map_err(Abrupt::Close)?;
            let called = make_cell(rt, Value::Bool(false));
            let data = vec![
                Value::Object(values),
                Value::from(index),
                Value::Object(remaining),
                if kind == Combinator::Any {
                    rej.clone()
                } else {
                    res.clone()
                },
                Value::Object(called),
            ];
            if let Value::Number(n) = cell_get(rt, remaining) {
                cell_set(rt, remaining, Value::Number(n + 1.0));
            }
            let handlers: [Value; 2] = match kind {
                Combinator::All => {
                    let f = rt.native_fn_with(
                        "",
                        1,
                        NativeImpl::Builtin(all_resolve_element),
                        false,
                        data,
                    );
                    [Value::Object(f), rej.clone()]
                }
                Combinator::AllSettled => {
                    let f = rt.native_fn_with(
                        "",
                        1,
                        NativeImpl::Builtin(settled_fulfilled),
                        false,
                        data.clone(),
                    );
                    let g = rt.native_fn_with(
                        "",
                        1,
                        NativeImpl::Builtin(settled_rejected),
                        false,
                        data,
                    );
                    [Value::Object(f), Value::Object(g)]
                }
                Combinator::Any => {
                    let g = rt.native_fn_with(
                        "",
                        1,
                        NativeImpl::Builtin(any_reject_element),
                        false,
                        data,
                    );
                    [res.clone(), Value::Object(g)]
                }
            };
            rt.invoke(&np, names::THEN.into(), &handlers)
                .map_err(Abrupt::Close)?;
            index += 1;
        }
        if let Some(kind) = kind
            && let Value::Number(n) = cell_get(rt, remaining)
        {
            cell_set(rt, remaining, Value::Number(n - 1.0));
            if n - 1.0 == 0.0 {
                finish_combinator(rt, kind, values, &res, &rej).map_err(Abrupt::NoClose)?;
            }
        }
        Ok(())
    })();
    let (e, close) = match r {
        Ok(()) => return Ok(p),
        Err(Abrupt::Close(e)) => (e, true),
        Err(Abrupt::NoClose(e)) => (e, false),
    };
    match e {
        Throw::Value(v) => {
            if close {
                let _ = rt.iterator_close(&iter);
            }
            rt.call(&rej, &Value::Undefined, &[v])?;
            Ok(p)
        }
        t @ Throw::Terminate(_) => Err(t),
    }
}

enum Abrupt {
    Close(Throw),
    NoClose(Throw),
}

fn finish_combinator(
    rt: &mut Runtime,
    kind: Combinator,
    values: Gc,
    res: &Value,
    rej: &Value,
) -> JsResult<()> {
    if kind == Combinator::Any {
        let ap = rt.intrinsics.aggregate_error_prototype;
        let e = rt.make_error(ap, "All promises were rejected");
        if let Value::Object(eg) = e {
            rt.define_value(
                eg,
                names::ERRORS.into(),
                Value::Object(values),
                crate::shape::WRITABLE | CONFIGURABLE,
            );
        }
        rt.call(rej, &Value::Undefined, &[e])?;
    } else {
        rt.call(res, &Value::Undefined, &[Value::Object(values)])?;
    }
    Ok(())
}

fn element_common(rt: &mut Runtime, v: Value, kind: Combinator) -> JsResult<Value> {
    let (
        Value::Object(values),
        Value::Number(idx),
        Value::Object(remaining),
        target,
        Value::Object(called),
    ) = (
        native_data(rt, 0),
        native_data(rt, 1),
        native_data(rt, 2),
        native_data(rt, 3),
        native_data(rt, 4),
    )
    else {
        return Ok(Value::Undefined);
    };
    if cell_get(rt, called).truthy(&rt.heap) {
        return Ok(Value::Undefined);
    }
    cell_set(rt, called, Value::Bool(true));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let i = idx as u32;
    rt.define_value(values, PropertyKey::Index(i), v, WEC);
    if let Value::Number(n) = cell_get(rt, remaining) {
        cell_set(rt, remaining, Value::Number(n - 1.0));
        if n - 1.0 == 0.0 {
            if kind == Combinator::Any {
                finish_combinator(rt, kind, values, &Value::Undefined, &target)?;
            } else {
                finish_combinator(rt, kind, values, &target, &Value::Undefined)?;
            }
        }
    }
    Ok(Value::Undefined)
}

fn all_resolve_element(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    element_common(rt, arg(args, 0), Combinator::All)
}

fn settled_record(rt: &mut Runtime, status: &str, key: crate::value::Atom, v: Value) -> Value {
    let o = rt.new_object();
    let string_value = Value::string_in(status, &mut rt.heap);
    rt.define_value(o, names::STATUS.into(), string_value, WEC);
    rt.define_value(o, key.into(), v, WEC);
    Value::Object(o)
}

fn settled_fulfilled(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = settled_record(rt, "fulfilled", names::VALUE, arg(args, 0));
    element_common(rt, r, Combinator::AllSettled)
}

fn settled_rejected(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    let r = settled_record(rt, "rejected", names::REASON, arg(args, 0));
    element_common(rt, r, Combinator::AllSettled)
}

fn any_reject_element(
    rt: &mut Runtime,
    _: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    element_common(rt, arg(args, 0), Combinator::Any)
}

fn promise_all(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    combinator(rt, this, args, Some(Combinator::All))
}

fn promise_all_settled(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    combinator(rt, this, args, Some(Combinator::AllSettled))
}

fn promise_any(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    combinator(rt, this, args, Some(Combinator::Any))
}

fn promise_race(
    rt: &mut Runtime,
    this: &Value,
    args: &[Value],
    _: Option<&Value>,
) -> JsResult<Value> {
    combinator(rt, this, args, None)
}
