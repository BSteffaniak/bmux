//! The modules under `vm.SourceTextModule` and `vm.SyntheticModule`. Scripts know a module of the
//! engine by its number, and only `internal/vm-modules.js` has that.

use std::rc::Rc;
use std::sync::Arc;

use bmux_js::host::Rooted;
use bmux_js::{GivenModule, GivenState, JsError, JsResult, Realm, Runtime, Throw, Value};

use super::{Plain, Unit, milliseconds, realm_of, text, timed_out, within};
use crate::host::State;

/// What `vm` has with the option for modules.
pub const MODULES: &str = "Module() SourceTextModule() SyntheticModule()";

/// How the referrers begin of scripts that have a function for `import()`, and of modules.
pub const OWN: &str = "bmux:vm/own/";

fn module_at(rt: &mut Runtime, value: Option<&Value>) -> JsResult<GivenModule> {
    let index = rt.to_int32(&value.cloned().unwrap_or_default())?;
    Ok(GivenModule::from_index(
        usize::try_from(index).unwrap_or(usize::MAX),
    ))
}

#[allow(clippy::cast_precision_loss)] // There are not so many.
const fn number_of(module: GivenModule) -> Value {
    Value::Number(module.index() as f64)
}

fn thrown(rt: &mut Runtime, error: JsError) -> Throw {
    match error {
        JsError::Thrown { value, .. } => Throw::Value(value),
        JsError::Terminated(why) => Throw::Terminate(why),
        JsError::Syntax(error) => Throw::Value(rt.new_error("SyntaxError", &error.message)),
    }
}

fn list(rt: &mut Runtime, values: Vec<Value>) -> Value {
    Value::Object(rt.new_array(values))
}

/// A list of keys and values in turn.
fn pairs(rt: &mut Runtime, attributes: &[(Rc<str>, Rc<str>)]) -> Value {
    let roots = rt.root_table();
    let mut texts = Vec::new();
    for text in attributes.iter().flat_map(|(key, value)| [key, value]) {
        texts.push(roots.root(rt.string_value(text)));
    }
    let texts = texts.iter().map(Rooted::value).collect();
    list(rt, texts)
}

/// Defines what `internal/vm-modules.js` is made of.
#[allow(clippy::too_many_lines)] // A list of small functions.
pub fn define(rt: &mut Runtime, functions: bmux_js::Gc, plain: &Plain) {
    // `(context)`: the global object, which lives as long as anything of the context.
    let known = Rc::clone(plain);
    rt.define_function(functions, "globalOf", 1, move |rt, _, args| {
        let context = args.first().cloned().unwrap_or_default();
        let realm = realm_of(rt, &known, &context).unwrap_or(Realm::MAIN);
        Ok(Value::Object(rt.realm_global(realm)))
    });
    // `(source, name, line, column, referrer, context)`
    let known = Rc::clone(plain);
    rt.define_function(functions, "sourceModule", 6, move |rt, _, args| {
        let unit = Unit::of(rt, args, 0)?;
        let context = args.get(5).cloned().unwrap_or_default();
        let realm = realm_of(rt, &known, &context).unwrap_or(Realm::MAIN);
        rt.with_realm(realm, |rt| {
            let placement = Some(Arc::clone(&unit.placement));
            rt.give_module(&unit.source, &unit.name, placement)
                .map(number_of)
                .map_err(|error| unit.thrown(rt, error))
        })
    });
    // `(names, name, steps, context)`
    let known = Rc::clone(plain);
    rt.define_function(functions, "syntheticModule", 4, move |rt, _, args| {
        let mut names = Vec::new();
        for name in rt.list_from_array_like(&args.first().cloned().unwrap_or_default())? {
            let name = rt.to_string(&name)?;
            names.push(rt.string_text(name));
        }
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let name = text(rt, args, 1)?;
        let steps = args.get(2).cloned().unwrap_or_default();
        let context = args.get(3).cloned().unwrap_or_default();
        let realm = realm_of(rt, &known, &context).unwrap_or(Realm::MAIN);
        rt.with_realm(realm, |rt| rt.give_synthetic_module(&names, &name, &steps))
            .map(number_of)
            .map_err(|error| thrown(rt, error))
    });
    // `(module)`: for each request its specifier, and a list of keys and values.
    rt.define_function(functions, "requests", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        let roots = rt.root_table();
        let mut all = Vec::new();
        for (specifier, attributes) in rt.module_requests(module) {
            all.push(roots.root(rt.string_value(&specifier)));
            let attributes = pairs(rt, &attributes);
            all.push(roots.root(attributes));
        }
        let all = all.iter().map(Rooted::value).collect();
        Ok(list(rt, all))
    });
    // `(module, imported)`
    rt.define_function(functions, "connect", 2, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        let mut imported = Vec::new();
        for one in rt.list_from_array_like(&args.get(1).cloned().unwrap_or_default())? {
            imported.push(module_at(rt, Some(&one))?);
        }
        rt.connect_module(module, &imported);
        Ok(Value::Undefined)
    });
    // `(module)`: a module of its graph that is not connected: what it imports, and its name.
    rt.define_function(functions, "unconnected", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        let Some(found) = rt.unconnected_module(module) else {
            return Ok(Value::Undefined);
        };
        let requests = rt.module_requests(found);
        let request = requests.first().map_or("", |(specifier, _)| specifier);
        let request = rt.string_value(request);
        let request = rt.root_table().root(request);
        let name = rt.module_name(found).to_string();
        let name = rt.string_value(&name);
        Ok(list(rt, vec![request.value(), name]))
    });
    rt.define_function(functions, "instantiate", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        rt.instantiate_module(module)
            .map(|()| Value::Undefined)
            .map_err(|error| thrown(rt, error))
    });
    // `(module, milliseconds)`: the promise.
    rt.define_function(functions, "evaluate", 2, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        let limit = milliseconds(rt, args.get(1))?;
        if let Some(ran) = within(rt, limit, |rt| rt.evaluate_module(module)) {
            return ran.map_err(|error| thrown(rt, error));
        }
        let why = timed_out(rt, limit);
        if let Throw::Value(error) = &why {
            rt.fail_stopped_modules(error);
        }
        Err(why)
    });
    // `(module)`: its status, and what it threw.
    rt.define_function(functions, "state", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        let (status, error) = match rt.module_state(module) {
            GivenState::Unlinked => ("unlinked", None),
            GivenState::Linked => ("linked", None),
            GivenState::Evaluating => ("evaluating", None),
            GivenState::Evaluated => ("evaluated", None),
            GivenState::Failed(error) => ("errored", Some(error)),
        };
        let status = rt.string_value(status);
        Ok(list(rt, std::iter::once(status).chain(error).collect()))
    });
    rt.define_function(functions, "namespace", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        Ok(rt.module_namespace(module))
    });
    // `(module, name, value)`: whether it exports that.
    rt.define_function(functions, "setExport", 3, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        let name = text(rt, args, 1)?;
        let value = args.get(2).cloned().unwrap_or_default();
        Ok(Value::Bool(rt.set_module_export(module, &name, &value)))
    });
    rt.define_function(functions, "awaits", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        Ok(Value::Bool(rt.module_awaits(module)))
    });
    rt.define_function(functions, "graphAwaits", 1, |rt, _, args| {
        let module = module_at(rt, args.first())?;
        Ok(Value::Bool(rt.module_graph_awaits(module)))
    });
    // `(answer)`: what answers `import()` where the referrer begins with [`OWN`], as
    // `(global object, referrer, specifier, keys and values of the attributes)`.
    rt.define_function(functions, "setImport", 1, |rt, _, args| {
        let answer = args.first().cloned().unwrap_or_default();
        let answer = rt.root_table().root(answer);
        rt.set_import_hook(Some(Rc::new(move |rt, specifier, attributes, referrer| {
            if !referrer.starts_with(OWN) {
                return Ok(None);
            }
            let roots = rt.root_table();
            let attributes = pairs(rt, attributes);
            let attributes = roots.root(attributes);
            let referrer = rt.string_value(referrer);
            let referrer = roots.root(referrer);
            let specifier = rt.string_value(specifier);
            let global = Value::Object(rt.global_object());
            let args = [global, referrer.value(), specifier, attributes.value()];
            rt.call(&answer.value(), &Value::Undefined, &args).map(Some)
        })));
        Ok(Value::Undefined)
    });
}

/// Lets the program fill the `import.meta` of a module of its own, whose referrer is `name`.
pub fn meta_of_own(state: &State, rt: &mut Runtime, meta: bmux_js::Gc, name: &str) -> JsResult<()> {
    let Some(functions) = state.builtins.borrow().contexts.clone() else {
        return Ok(());
    };
    let key = rt.key("fillMeta");
    let fill = rt.get_v(&functions.value(), key)?;
    let fill = rt.root_table().root(fill);
    let name = rt.string_value(name);
    let global = Value::Object(rt.global_object());
    let args = [global, name, Value::Object(meta)];
    rt.call(&fill.value(), &Value::Undefined, &args).map(|_| ())
}
