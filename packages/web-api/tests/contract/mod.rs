//! The `JsRuntime` contract, written against the traits only so every engine
//! runs the same checks: values, objects, functions, classes, exceptions,
//! promises and microtasks, persistent handles, and module loading.

use std::cell::RefCell;
use std::rc::Rc;

use bmux_web_api::{
    Call, ClassSpec, EngineLimits, JsEngine, JsError, JsRuntime, ModuleLoader, PromiseState,
    Property, ValueKind,
};

/// Every contract check, as `#[test]` functions for the engine type `$engine`.
#[macro_export]
macro_rules! contract_tests {
    ($engine:ty) => {
        #[test]
        fn values_round_trip_with_their_kinds() {
            contract::values_round_trip_with_their_kinds::<$engine>();
        }

        #[test]
        fn objects_take_properties_and_accessors() {
            contract::objects_take_properties_and_accessors::<$engine>();
        }

        #[test]
        fn native_functions_see_this_and_arguments_and_throw() {
            contract::native_functions_see_this_and_arguments_and_throw::<$engine>();
        }

        #[test]
        fn classes_have_prototypes_inheritance_and_statics() {
            contract::classes_have_prototypes_inheritance_and_statics::<$engine>();
        }

        #[test]
        fn promises_and_microtasks_run_at_checkpoints_in_order() {
            contract::promises_and_microtasks_run_at_checkpoints_in_order::<$engine>();
        }

        #[test]
        fn promise_rejections_are_tracked() {
            contract::promise_rejections_are_tracked::<$engine>();
        }

        #[test]
        fn random_numbers_differ_between_engines() {
            contract::random_numbers_differ_between_engines::<$engine>();
        }

        #[test]
        fn errors_carry_stacks() {
            contract::errors_carry_stacks::<$engine>();
        }

        // The persistent handle type is only nameable for a concrete engine.
        #[test]
        fn persistent_handles_outlive_their_scope() {
            use bmux_web_api::{JsEngine as _, JsRuntime as _};
            let engine = contract::engine::<$engine>();
            let handle = engine.enter(|rt| {
                let object = rt.eval_script("({ kept: 'yes' })", "t.js").unwrap();
                rt.persist(object)
            });
            engine.collect_garbage();
            engine.enter(|rt| {
                let object = rt.restore(&handle).unwrap();
                let kept = rt.get(&object, "kept").unwrap();
                assert_eq!(rt.to_string(&kept).unwrap(), "yes");
            });
        }

        #[test]
        fn modules_load_statically_and_dynamically_through_the_loader() {
            contract::modules_load_statically_and_dynamically_through_the_loader::<$engine>();
        }
    };
}

pub fn engine<E: JsEngine>() -> E {
    E::new(EngineLimits {
        memory_bytes: 64 * 1024 * 1024,
        stack_bytes: 1024 * 1024,
    })
    .expect("engine")
}

fn eval_text<E: JsEngine>(engine: &E, source: &str) -> String {
    engine.enter(|rt| {
        let value = rt.eval_script(source, "test.js").expect("eval");
        rt.to_string(&value).expect("string")
    })
}

pub fn values_round_trip_with_their_kinds<E: JsEngine>() {
    let engine = engine::<E>();
    engine.enter(|rt| {
        assert_eq!(rt.kind(&rt.undefined()), ValueKind::Undefined);
        assert_eq!(rt.kind(&rt.null()), ValueKind::Null);
        assert_eq!(rt.kind(&rt.boolean(true)), ValueKind::Boolean);
        assert_eq!(rt.kind(&rt.number(1.5)), ValueKind::Number);
        let text = rt.string("héllo").unwrap();
        assert_eq!(rt.kind(&text), ValueKind::String);
        assert_eq!(rt.to_string(&text).unwrap(), "héllo");
        assert!((rt.to_number(&rt.string("42").unwrap()).unwrap() - 42.0).abs() < f64::EPSILON);
        assert!(!rt.to_bool(&rt.string("").unwrap()));
        let array = rt
            .new_array(vec![rt.number(1.0), rt.string("two").unwrap()])
            .unwrap();
        assert_eq!(rt.kind(&array), ValueKind::Array);
        assert_eq!(rt.array_items(&array).unwrap().len(), 2);
        let bytes = rt.new_bytes(&[1, 2, 255]).unwrap();
        assert_eq!(rt.bytes(&bytes), Some(vec![1, 2, 255]));
        let view = rt
            .eval_script("new Uint8Array([9, 8, 7, 6]).subarray(1, 3)", "t.js")
            .unwrap();
        assert_eq!(rt.bytes(&view), Some(vec![8, 7]));
        assert_eq!(
            rt.json_stringify(&rt.json_parse(r#"{"a":[1,true]}"#).unwrap())
                .unwrap()
                .as_deref(),
            Some(r#"{"a":[1,true]}"#)
        );
    });
}

pub fn objects_take_properties_and_accessors<E: JsEngine>() {
    let engine = engine::<E>();
    engine.enter(|rt| {
        let object = rt.new_object().unwrap();
        rt.set(&object, "plain", rt.number(1.0)).unwrap();
        let getter = rt
            .new_function(
                "get",
                0,
                Box::new(|rt, _call: Call<_>| rt.string("computed")),
            )
            .unwrap();
        rt.define(&object, "lazy", Property::accessor(Some(getter), None))
            .unwrap();
        rt.define(
            &object,
            "fixed",
            Property::value(rt.number(7.0)).hidden().frozen(),
        )
        .unwrap();
        rt.set(&rt.global(), "probe", object.clone()).unwrap();
        assert_eq!(rt.keys(&object).unwrap(), vec!["plain".to_string()]);
    });
    assert_eq!(eval_text(&engine, "probe.lazy"), "computed");
    assert_eq!(
        eval_text(&engine, "probe.fixed = 1; String(probe.fixed)"),
        "7"
    );
}

pub fn native_functions_see_this_and_arguments_and_throw<E: JsEngine>() {
    let engine = engine::<E>();
    engine.enter(|rt| {
        let add = rt
            .new_function(
                "add",
                2,
                Box::new(|rt, call| {
                    let base = if rt.kind(&call.this) == ValueKind::Object {
                        rt.to_number(&rt.get(&call.this, "base")?)?
                    } else {
                        f64::NAN
                    };
                    let mut total = if base.is_nan() { 0.0 } else { base };
                    for arg in &call.args {
                        total += rt.to_number(arg)?;
                    }
                    Ok(rt.number(total))
                }),
            )
            .unwrap();
        let fail = rt
            .new_function(
                "fail",
                0,
                Box::new(|rt, _call| Err(rt.throw_dom_exception("NotFoundError", "missing"))),
            )
            .unwrap();
        rt.set(&rt.global(), "add", add).unwrap();
        rt.set(&rt.global(), "fail", fail).unwrap();
    });
    assert_eq!(eval_text(&engine, "String(add(1, 2, 3))"), "6");
    assert_eq!(eval_text(&engine, "String(add.length)"), "2");
    assert_eq!(
        eval_text(&engine, "String(add.call({ base: 10 }, 5))"),
        "15"
    );
    assert_eq!(
        eval_text(
            &engine,
            "try { fail(); 'no' } catch (e) { e.name + ':' + e.message }"
        ),
        "NotFoundError:missing"
    );
    engine.enter(|rt| {
        let Err(error) = rt.eval_script("throw new TypeError('bad')", "t.js") else {
            panic!("the script should throw");
        };
        assert_eq!(error, JsError::Exception);
        let thrown = rt.catch(error);
        let message = rt.get(&thrown, "message").unwrap();
        assert_eq!(rt.to_string(&message).unwrap(), "bad");
    });
}

pub fn classes_have_prototypes_inheritance_and_statics<E: JsEngine>() {
    let engine = engine::<E>();
    engine.enter(|rt| define_shapes(rt));
    check_shapes(&engine);
}

/// Written against the trait only, as bindings are.
fn define_shapes<'js, R: JsRuntime<'js>>(rt: &R) {
    {
        let mut base = ClassSpec::<R>::new("Shape");
        base.constructor = Some(Box::new(|rt: &R, call: Call<R::Value>| {
            let sides = call.arg(0).cloned().unwrap_or_else(|| rt.number(0.0));
            rt.set(&call.this, "sides", sides)?;
            Ok(rt.undefined())
        }));
        base.methods.push((
            "describe".into(),
            Box::new(|rt: &R, call: Call<R::Value>| {
                let sides = rt.get(&call.this, "sides")?;
                rt.string(&format!("{} sides", rt.to_string(&sides)?))
            }),
        ));
        base.accessors.push((
            "kind".into(),
            Some(Box::new(|rt: &R, _call: Call<R::Value>| rt.string("shape"))),
            None,
        ));
        base.statics.push(("SIDES_MAX".into(), rt.number(12.0)));
        let shape = rt.define_class(base).unwrap();
        rt.set(&rt.global(), "Shape", shape.clone()).unwrap();
        let mut sub = ClassSpec::<R>::new("Fixed");
        sub.parent = Some(shape);
        sub.constructor = Some(Box::new(|rt: &R, call: Call<R::Value>| {
            rt.set(&call.this, "sides", rt.number(3.0))?;
            Ok(rt.undefined())
        }));
        let fixed = rt.define_class(sub).unwrap();
        rt.set(&rt.global(), "Fixed", fixed).unwrap();
        let mut hidden = ClassSpec::<R>::new("Interface");
        hidden.methods.push((
            "noop".into(),
            Box::new(|rt: &R, _: Call<R::Value>| Ok(rt.undefined())),
        ));
        let interface = rt.define_class(hidden).unwrap();
        rt.set(&rt.global(), "Interface", interface).unwrap();
    }
}

fn check_shapes<E: JsEngine>(engine: &E) {
    assert_eq!(eval_text(engine, "new Shape(4).describe()"), "4 sides");
    assert_eq!(eval_text(engine, "new Shape(4).kind"), "shape");
    assert_eq!(eval_text(engine, "String(Shape.SIDES_MAX)"), "12");
    assert_eq!(
        eval_text(
            engine,
            "const f = new Fixed(); [f instanceof Shape, f.describe(), Fixed.name].join(',')"
        ),
        "true,3 sides,Fixed"
    );
    assert_eq!(
        eval_text(
            engine,
            "class Square extends Shape { constructor() { super(4); } } new Square().describe()"
        ),
        "4 sides"
    );
    assert_eq!(
        eval_text(
            engine,
            "try { new Interface(); 'made' } catch (e) { e.name }"
        ),
        "TypeError"
    );
    engine.enter(|rt| {
        let shape = rt.get(&rt.global(), "Shape").unwrap();
        let made = rt.construct(&shape, vec![rt.number(5.0)]).unwrap();
        assert!(rt.instance_of(&made, &shape).unwrap());
    });
}

pub fn promises_and_microtasks_run_at_checkpoints_in_order<E: JsEngine>() {
    let engine = engine::<E>();
    engine.enter(|rt| {
        rt.eval_script("globalThis.order = [];", "t.js").unwrap();
        let capability = rt.new_promise().unwrap();
        rt.set(&rt.global(), "pending", capability.promise.clone())
            .unwrap();
        rt.eval_script("pending.then((v) => order.push('then:' + v));", "t.js")
            .unwrap();
        let task = rt.eval_script("() => order.push('task')", "t.js").unwrap();
        rt.enqueue_microtask(&task).unwrap();
        let fails = rt
            .eval_script("() => { throw new Error('job failed') }", "t.js")
            .unwrap();
        rt.enqueue_microtask(&fails).unwrap();
        rt.call(&capability.resolve, rt.undefined(), vec![rt.number(1.0)])
            .unwrap();
        assert!(matches!(
            rt.promise_state(&capability.promise),
            Some(PromiseState::Fulfilled(_))
        ));
        let thrown = rt.perform_microtask_checkpoint();
        assert_eq!(thrown.len(), 1);
        let message = rt.get(&thrown[0], "message").unwrap();
        assert_eq!(rt.to_string(&message).unwrap(), "job failed");
        let rejected = rt
            .eval_script("Promise.reject(new Error('no'))", "t.js")
            .unwrap();
        assert!(matches!(
            rt.promise_state(&rejected),
            Some(PromiseState::Rejected(_))
        ));
        assert!(rt.promise_state(&rt.number(1.0)).is_none());
    });
    assert_eq!(eval_text(&engine, "order.join(',')"), "task,then:1");
}

pub fn promise_rejections_are_tracked<E: JsEngine>() {
    let engine = engine::<E>();
    engine.enter(|rt| {
        rt.eval_script(
            "globalThis.late = Promise.reject(new Error('late')); \
             Promise.reject(new Error('caught')).catch(() => {});",
            "t.js",
        )
        .unwrap();
        assert!(rt.perform_microtask_checkpoint().is_empty());
        let tracked = rt.take_rejections();
        let text = |v| message_of(rt, v);
        // The caught one may be reported as rejected and then handled, or not at all.
        let unhandled: Vec<String> = tracked
            .iter()
            .filter(|r| !r.handled)
            .map(|r| text(&r.reason))
            .filter(|m| m != "caught")
            .collect();
        assert_eq!(unhandled, ["late"]);
        assert!(rt.take_rejections().is_empty());
        rt.eval_script("late.catch(() => {})", "t.js").unwrap();
        rt.perform_microtask_checkpoint();
        let tracked = rt.take_rejections();
        assert_eq!(tracked.len(), 1);
        assert!(tracked[0].handled);
        assert_eq!(text(&tracked[0].reason), "late");
    });
}

fn message_of<'js, R: JsRuntime<'js>>(rt: &R, value: &R::Value) -> String {
    let message = rt.get(value, "message").unwrap();
    rt.to_string(&message).unwrap()
}

/// Two documents do not get the same "random" identifiers.
pub fn random_numbers_differ_between_engines<E: JsEngine>() {
    let first = || eval_text(&engine::<E>(), "String(Math.random())");
    assert_ne!(first(), first());
}

pub fn errors_carry_stacks<E: JsEngine>() {
    let engine = engine::<E>();
    let stack = eval_text(
        &engine,
        "function thrower() { throw new Error('boom'); }\n\
         let s; try { thrower(); } catch (e) { s = e.stack; } s",
    );
    assert!(stack.contains("at thrower (test.js:1:"), "{stack}");
    assert!(stack.contains("test.js:2:"), "{stack}");
}

struct Modules {
    loaded: RefCell<Vec<String>>,
}

impl ModuleLoader for Modules {
    fn resolve(&self, base: &str, specifier: &str) -> Result<String, String> {
        specifier.strip_prefix("./").map_or_else(
            || Err(format!("cannot resolve {specifier}")),
            |rest| {
                let dir = base.rsplit_once('/').map_or("", |(dir, _)| dir);
                Ok(format!("{dir}/{rest}"))
            },
        )
    }

    fn load(&self, url: &str) -> Result<String, String> {
        self.loaded.borrow_mut().push(url.to_string());
        match url {
            "https://x.test/lib.js" => Ok("export const answer = 42;".to_string()),
            "https://x.test/late.js" => Ok("export default 'late';".to_string()),
            _ => Err(format!("no module at {url}")),
        }
    }
}

pub fn modules_load_statically_and_dynamically_through_the_loader<E: JsEngine>() {
    let engine = engine::<E>();
    let loader = Rc::new(Modules {
        loaded: RefCell::new(Vec::new()),
    });
    engine.set_module_loader(Rc::clone(&loader) as Rc<dyn ModuleLoader>);
    engine.enter(|rt| {
        let promise = rt
            .eval_module(
                "import { answer } from './lib.js';\n\
                 globalThis.result = answer;\n\
                 globalThis.meta = import.meta.url;\n\
                 import('./late.js').then((m) => { globalThis.late = m.default; });\n\
                 import('missing').catch((e) => { globalThis.missing = e.message; });",
                "https://x.test/main.js",
            )
            .unwrap();
        let _ = rt.perform_microtask_checkpoint();
        assert!(matches!(
            rt.promise_state(&promise),
            Some(PromiseState::Fulfilled(_))
        ));
    });
    assert_eq!(
        eval_text(&engine, "[result, late, missing, meta].join(',')"),
        "42,late,cannot resolve missing,https://x.test/main.js"
    );
    assert_eq!(
        *loader.loaded.borrow(),
        vec![
            "https://x.test/lib.js".to_string(),
            "https://x.test/late.js".to_string()
        ]
    );
    engine.enter(|rt| {
        let failed = rt.eval_module("import './nowhere.js';", "https://x.test/bad.js");
        let failed = match failed {
            Ok(promise) => {
                let _ = rt.perform_microtask_checkpoint();
                matches!(rt.promise_state(&promise), Some(PromiseState::Rejected(_)))
            }
            Err(error) => {
                let _ = rt.catch(error);
                true
            }
        };
        assert!(failed);
    });
}
