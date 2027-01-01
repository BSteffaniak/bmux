//! The timer functions, and the objects of Node's timers.

use std::rc::Rc;

use bmux_js::host::Rooted;
use bmux_js::value::{PropertyKey, Throw};
use bmux_js::{Gc, JsResult, Runtime, Value};

use crate::context::Context;
use crate::host::State;
use crate::timers::{Callback, Timer, delay, is_delay};

/// What `builtins/internal/timers.js` has for the host, from the first timer on.
#[derive(Clone)]
pub struct Shapes {
    timeout: Rooted,
    immediate: Rooted,
    /// The symbol a timer has its number under.
    id: Rooted,
    /// And its context, if it has one.
    context: Rooted,
}

fn at(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or_default()
}

fn shapes(rt: &mut Runtime, state: &Rc<State>) -> JsResult<Shapes> {
    if let Some(shapes) = state.timer_shapes.borrow().as_ref() {
        return Ok(shapes.clone());
    }
    let module = state.builtin(rt, "internal/timers")?;
    let mut part = |name: &str| -> JsResult<Rooted> {
        let key = rt.key(name);
        let value = rt.get_v(&module, key)?;
        Ok(rt.root_table().root(value))
    };
    let shapes = Shapes {
        timeout: part("timeout")?,
        immediate: part("immediate")?,
        id: part("id")?,
        context: part("context")?,
    };
    *state.timer_shapes.borrow_mut() = Some(shapes.clone());
    Ok(shapes)
}

/// The function argument of a timer, or Node's error for what is none.
fn function(rt: &mut Runtime, state: &Rc<State>, args: &[Value]) -> JsResult<Rooted> {
    let function = at(args, 0);
    if !rt.is_callable(&function) {
        let module = state.builtin(rt, "internal/timers")?;
        let key = rt.key("refuse");
        let refuse = rt.get_v(&module, key)?;
        rt.call(&refuse, &Value::Undefined, std::slice::from_ref(&function))?;
    }
    Ok(rt.root_table().root(function))
}

fn rooted(rt: &Runtime, args: &[Value], from: usize) -> Vec<Rooted> {
    let roots = rt.root_table();
    let args = args.iter().skip(from);
    args.map(|arg| roots.root(arg.clone())).collect()
}

/// A new object for a timer, with these properties.
fn object(
    rt: &mut Runtime,
    prototype: &Rooted,
    properties: impl IntoIterator<Item = (&'static str, Value)>,
) -> JsResult<Rooted> {
    let object = rt.new_object_with_proto(Some(&prototype.value()));
    let object = rt.root_table().root(object);
    if let Value::Object(place) = object.value() {
        for (name, value) in properties {
            let key = rt.key(name);
            rt.create_data_property(place, key, value)?;
        }
    }
    Ok(object)
}

/// The arguments for the callback as the object keeps them.
fn kept_args(rt: &mut Runtime, args: &[Value], from: usize) -> Value {
    match args.get(from..) {
        None | Some([]) => Value::Undefined,
        Some(args) => Value::Object(rt.new_array(args.to_vec())),
    }
}

fn set_timer(rt: &mut Runtime, state: &Rc<State>, args: &[Value], repeat: bool) -> JsResult<Value> {
    let function = function(rt, state, args)?;
    let shapes = shapes(rt, state)?;
    let ms = match args.get(1) {
        None | Some(Value::Undefined) => 1.0,
        Some(ms) => rt.to_number(ms)?,
    };
    let ms = if is_delay(ms) {
        ms
    } else {
        // Node warns, but not of what is only less than a millisecond.
        if !(0.0..1.0).contains(&ms) {
            let module = state.builtin(rt, "internal/timers")?;
            let key = rt.key("warn");
            let warn = rt.get_v(&module, key)?;
            rt.call(&warn, &Value::Undefined, &[Value::Number(ms)])?;
        }
        1.0
    };
    let given = kept_args(rt, args, 2);
    let object = object(
        rt,
        &shapes.timeout,
        [
            ("_timerArgs", given),
            ("_idleTimeout", Value::Number(ms)),
            ("_onTimeout", function.value()),
            (
                "_repeat",
                if repeat {
                    Value::Number(ms)
                } else {
                    Value::Null
                },
            ),
        ],
    )?;
    let context = Context::now(rt);
    if let value @ Value::Object(_) = context.value() {
        // For when it is started again.
        rt.define_hidden(&object.value(), &shapes.context.value(), value)?;
    }
    let timer = Timer {
        callback: Callback {
            function,
            this: Some(object.clone()),
            args: rooted(rt, args, 2),
            context,
            ids: state.works.ids.next(),
        },
        delay: delay(ms),
        repeat,
        held: true,
    };
    let now = state.machine.elapsed();
    let id = state.timers.borrow_mut().set(timer, now);
    rt.define_hidden(&object.value(), &shapes.id.value(), Value::from(id))?;
    Ok(object.value())
}

fn set_immediate(rt: &mut Runtime, state: &Rc<State>, args: &[Value]) -> JsResult<Value> {
    let function = function(rt, state, args)?;
    let shapes = shapes(rt, state)?;
    let given = kept_args(rt, args, 1);
    let object = object(
        rt,
        &shapes.immediate,
        [("_argv", given), ("_onImmediate", function.value())],
    )?;
    let ids = state.works.ids.next();
    let id = state.timers.borrow_mut().set_immediate(Callback {
        ids,
        function,
        this: Some(object.clone()),
        args: rooted(rt, args, 1),
        context: Context::now(rt),
    });
    rt.define_hidden(&object.value(), &shapes.id.value(), Value::from(id))?;
    Ok(object.value())
}

/// Clears what an argument stands for: an object of ours that has `callback`, or its number.
fn clear(rt: &mut Runtime, state: &Rc<State>, timer: &Value, callback: &str) -> JsResult<()> {
    let id = match timer {
        Value::Number(_) | Value::String(_) => rt.to_uint32(timer)?,
        Value::Object(object) => {
            let shapes = state.timer_shapes.borrow().clone();
            let Some(shapes) = shapes else {
                return Ok(());
            };
            let key = rt.to_property_key(&shapes.id.value())?;
            let callback = rt.key(callback);
            let Some(id) = own_number(rt, *object, key)? else {
                return Ok(());
            };
            if rt.get_own_property(*object, callback)?.is_none() {
                return Ok(());
            }
            // Nothing holds the function any longer, and it is not started again.
            rt.create_data_property(*object, callback, Value::Null)?;
            let delay = rt.key("_idleTimeout");
            if rt.get_own_property(*object, delay)?.is_some() {
                rt.create_data_property(*object, delay, Value::Number(-1.0))?;
            }
            id
        }
        _ => return Ok(()),
    };
    state.timers.borrow_mut().clear(id);
    Ok(())
}

fn own_number(rt: &mut Runtime, object: Gc, key: PropertyKey) -> JsResult<Option<u32>> {
    match rt.get_own_property(object, key)?.and_then(|p| p.value) {
        Some(id @ Value::Number(_)) => rt.to_uint32(&id).map(Some),
        _ => Ok(None),
    }
}

/// Defines the global functions.
pub fn install(rt: &mut Runtime, state: &Rc<State>) {
    let global = rt.global_object();
    for (name, repeat) in [("setTimeout", false), ("setInterval", true)] {
        let state = Rc::clone(state);
        rt.define_function(global, name, 2, move |rt, _, args| {
            set_timer(rt, &state, args, repeat)
        });
    }
    let immediate = Rc::clone(state);
    rt.define_function(global, "setImmediate", 1, move |rt, _, args| {
        set_immediate(rt, &immediate, args)
    });
    for (name, callback) in [
        ("clearTimeout", "_onTimeout"),
        ("clearInterval", "_onTimeout"),
        ("clearImmediate", "_onImmediate"),
    ] {
        let state = Rc::clone(state);
        rt.define_function(global, name, 1, move |rt, _, args| {
            clear(rt, &state, &at(args, 0), callback)?;
            Ok(Value::Undefined)
        });
    }
}

/// Defines what the objects' methods use on `natives`.
pub fn define(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    let own = Rc::clone(state);
    rt.define_function(natives, "timerRefresh", 1, move |rt, _, args| {
        let id = rt.to_uint32(&at(args, 0))?;
        let now = own.machine.elapsed();
        Ok(Value::Bool(own.timers.borrow_mut().refresh(id, now)))
    });
    // `(object, id, callback, delay, args, held, context)`
    let own = Rc::clone(state);
    rt.define_function(natives, "timerAgain", 7, move |rt, _, args| {
        let id = rt.to_uint32(&at(args, 1))?;
        let ms = rt.to_number(&at(args, 3))?;
        if !rt.is_callable(&at(args, 2)) {
            return Err(Throw::Value(
                rt.new_error("TypeError", "The timer has no callback"),
            ));
        }
        let given = match at(args, 4) {
            list @ Value::Object(_) => rt.list_from_array_like(&list)?,
            _ => Vec::new(),
        };
        let callback = Callback {
            function: rt.root_table().root(at(args, 2)),
            this: Some(rt.root_table().root(at(args, 0))),
            args: rooted(rt, &given, 0),
            context: Context::of(rt, at(args, 6)),
            ids: own.works.ids.next(),
        };
        let held = matches!(args.get(5), Some(Value::Bool(true)));
        own.timers.borrow_mut().set_again(
            id,
            Timer {
                callback,
                delay: delay(ms),
                repeat: false,
                held,
            },
            own.machine.elapsed(),
        );
        Ok(Value::Undefined)
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "timerHold", 2, move |rt, _, args| {
        let id = rt.to_uint32(&at(args, 0))?;
        let held = matches!(args.get(1), Some(Value::Bool(true)));
        own.timers.borrow_mut().hold(id, held);
        Ok(Value::Undefined)
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "timerWaits", 1, move |rt, _, args| {
        let id = rt.to_uint32(&at(args, 0))?;
        Ok(Value::Bool(own.timers.borrow().waits(id)))
    });
}
