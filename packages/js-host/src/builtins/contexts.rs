//! The contexts and scripts under Node's `vm`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_js::bytecode::Placement;
use bmux_js::host::HostProperty;
use bmux_js::lexer::SyntaxError;
use bmux_js::module::ModuleFailure;
use bmux_js::value::Termination;
use bmux_js::{CompiledScript, JsError, JsResult, Realm, Runtime, Throw, Value};

use super::text;
use crate::host::{State, excerpt, position};
use crate::modules::exception;

/// The referrers of `import()` in a script that did not say how to import, and in one with a
/// function for it, which only works with modules that Node hides behind an option.
const NO_IMPORTS: &str = "bmux:vm/imports-nothing";
const OWN_IMPORTS: &str = "bmux:vm/imports-itself";

/// Why a script in `realm` cannot import, if `referrer` says so.
pub fn import_failure(realm: Realm, referrer: &str) -> Option<ModuleFailure> {
    let (code, message) = match referrer {
        OWN_IMPORTS => (
            "ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING_FLAG",
            "A dynamic import callback was invoked without --experimental-vm-modules",
        ),
        // Modules are only in the realm that the program started in.
        _ if referrer == NO_IMPORTS || realm != Realm::MAIN => (
            "ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING",
            "A dynamic import callback was not specified.",
        ),
        _ => return None,
    };
    Some(ModuleFailure {
        class: "TypeError",
        message: message.to_string(),
        code: Some(code),
    })
}

/// What the `console` of a new context has, which prints nothing.
const CONSOLE: [&str; 24] = [
    "debug",
    "error",
    "info",
    "log",
    "warn",
    "dir",
    "dirxml",
    "table",
    "trace",
    "group",
    "groupCollapsed",
    "groupEnd",
    "clear",
    "count",
    "countReset",
    "assert",
    "profile",
    "profileEnd",
    "time",
    "timeLog",
    "timeEnd",
    "timeStamp",
    "context",
    "createTask",
];

/// The realms whose global object is what the program has, by that object.
type Plain = Rc<RefCell<Vec<(Value, Realm)>>>;

fn realm_of(rt: &Runtime, plain: &Plain, object: &Value) -> Option<Realm> {
    rt.context_of(object).or_else(|| {
        let Value::Object(object) = object else {
            return None;
        };
        let plain = plain.borrow();
        let mut plain = plain.iter();
        plain
            .find(|(global, _)| matches!(global, Value::Object(global) if global == object))
            .map(|(_, realm)| *realm)
    })
}

/// The functions `vm.js` is made of.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    let plain = Plain::default();
    let scripts = RefCell::new(Scripts::within(state.max_heap));
    let functions = rt.new_object();
    let held = rt.root_table().root(Value::Object(functions));
    // `(object, strings)`: makes a context of the object, or a new one without. Code may be made
    // from strings in it if `strings` is true.
    let known = Rc::clone(&plain);
    rt.define_function(functions, "create", 2, move |rt, _, args| {
        let object = args.first().cloned().unwrap_or_default();
        let realm = rt.create_realm();
        let has_strings = matches!(args.get(1), Some(Value::Bool(true)));
        rt.with_realm(realm, |rt| prepare(rt, has_strings))?;
        if matches!(object, Value::Object(_)) {
            rt.show_in_realm(realm, &object);
            return Ok(object);
        }
        // (The realm keeps its global object, and nothing frees the realm.)
        let global = Value::Object(rt.realm_global(realm));
        known.borrow_mut().push((global.clone(), realm));
        Ok(global)
    });
    let known = Rc::clone(&plain);
    rt.define_function(functions, "isContext", 1, move |rt, _, args| {
        let object = args.first().cloned().unwrap_or_default();
        Ok(Value::Bool(realm_of(rt, &known, &object).is_some()))
    });
    // `(source, name, line, column, referrer, context)`: a function `(context, milliseconds)`
    // that runs the script each time. (`context` only says whose errors a syntax error is.)
    let known = Rc::clone(&plain);
    rt.define_function(functions, "script", 6, move |rt, _, args| {
        let unit = Unit::of(rt, args, 0)?;
        let context = args.get(5).cloned().unwrap_or_default();
        let realm = realm_of(rt, &known, &context).unwrap_or(Realm::MAIN);
        let kept = scripts.borrow_mut().get(&unit);
        let script = if let Some(script) = kept {
            script
        } else {
            let script = rt.with_realm(realm, |rt| {
                let placement = Some(Arc::clone(&unit.placement));
                rt.compile_kept_script(&unit.source, &unit.name, placement)
                    .map_err(|error| unit.thrown(rt, error))
            })?;
            scripts.borrow_mut().keep(&unit, &script);
            script
        };
        let known = Rc::clone(&known);
        Ok(rt.create_function("", 2, move |rt, _, args| {
            let context = args.first().cloned().unwrap_or_default();
            let realm = realm_of(rt, &known, &context).unwrap_or(Realm::MAIN);
            let limit = match args.get(1) {
                None | Some(Value::Undefined) => None,
                Some(limit) => Some(rt.to_number(limit)?),
            };
            rt.with_realm(realm, |rt| unit.run(rt, &script, limit))
        }))
    });
    // `(source, name, line, column, referrer, context, parameters)`: the function.
    rt.define_function(functions, "function", 7, move |rt, _, args| {
        let unit = Unit::of(rt, args, 0)?;
        let context = args.get(5).cloned().unwrap_or_default();
        let realm = realm_of(rt, &plain, &context).unwrap_or(Realm::MAIN);
        let mut parameters = Vec::new();
        for name in rt.list_from_array_like(&args.get(6).cloned().unwrap_or_default())? {
            let name = rt.to_string(&name)?;
            parameters.push(rt.string_text(name));
        }
        let parameters: Vec<&str> = parameters.iter().map(String::as_str).collect();
        rt.with_realm(realm, |rt| {
            let placement = Some(Arc::clone(&unit.placement));
            rt.compile_placed_function(&unit.source, &parameters, &unit.name, placement)
                .map_err(|error| unit.thrown(rt, error))
        })
    });
    held.value()
}

/// Gives a new realm what contexts have in Node besides the language.
fn prepare(rt: &mut Runtime, has_strings: bool) -> JsResult<()> {
    if !has_strings {
        rt.set_compile_hook(Some(Rc::new(|rt, _| {
            let message = "Code generation from strings disallowed for this context";
            Err(Throw::Value(rt.new_error("EvalError", message)))
        })));
    }
    let console = rt.new_object();
    let held = rt.root_table().root(Value::Object(console));
    for name in CONSOLE {
        let function = rt.create_function(name, 0, |_, _, _| Ok(Value::Undefined));
        let key = rt.key(name);
        rt.create_data_property(console, key, function)?;
    }
    let global = Value::Object(rt.global_object());
    let property = HostProperty {
        value: Some(held.value()),
        writable: true,
        configurable: true,
        ..HostProperty::default()
    };
    rt.define_host_property(&global, "console", property)
}

/// Scripts that were compiled, for the next `Script` of the same text: test runners make one of
/// each module for every file of tests.
struct Scripts {
    /// By a hash of all that makes them the same.
    kept: BTreeMap<u64, Kept>,
    /// Their keys by the last use.
    by_use: BTreeMap<u64, u64>,
    /// What they weigh, and how much that may be.
    weight: usize,
    most: usize,
    /// Counts the uses.
    now: u64,
}

struct Kept {
    source: Arc<str>,
    name: String,
    placement: Arc<Placement>,
    script: CompiledScript,
    used: u64,
}

impl Scripts {
    /// Compiled code takes several times its text, and counts for the limit of the heap.
    fn within(max_heap: Option<usize>) -> Self {
        Self {
            kept: BTreeMap::new(),
            by_use: BTreeMap::new(),
            weight: 0,
            most: max_heap.map_or(usize::MAX, |max| max / 64).min(32 << 20),
            now: 0,
        }
    }

    fn key(unit: &Unit) -> u64 {
        let mut hasher = DefaultHasher::new();
        (&unit.source, &unit.name).hash(&mut hasher);
        (unit.placement.lines, unit.placement.columns).hash(&mut hasher);
        unit.placement.referrer.hash(&mut hasher);
        hasher.finish()
    }

    fn get(&mut self, unit: &Unit) -> Option<CompiledScript> {
        let key = Self::key(unit);
        let kept = self.kept.get_mut(&key)?;
        if kept.source != unit.source || kept.name != unit.name || kept.placement != unit.placement
        {
            return None;
        }
        self.now += 1;
        self.by_use.remove(&kept.used);
        self.by_use.insert(self.now, key);
        kept.used = self.now;
        Some(kept.script.clone())
    }

    /// Keeps `script`, and drops the ones not used for longest where they weigh too much.
    fn keep(&mut self, unit: &Unit, script: &CompiledScript) {
        self.now += 1;
        let kept = Kept {
            source: Arc::clone(&unit.source),
            name: unit.name.clone(),
            placement: Arc::clone(&unit.placement),
            script: script.clone(),
            used: self.now,
        };
        if kept.weight() > self.most {
            return;
        }
        let key = Self::key(unit);
        self.remove(key);
        self.weight += kept.weight();
        self.by_use.insert(kept.used, key);
        self.kept.insert(key, kept);
        while self.weight > self.most
            && let Some((_, &key)) = self.by_use.first_key_value()
        {
            self.remove(key);
        }
    }

    fn remove(&mut self, key: u64) {
        if let Some(kept) = self.kept.remove(&key) {
            self.by_use.remove(&kept.used);
            self.weight -= kept.weight();
        }
    }
}

impl Kept {
    /// The bytes of its texts, and about what the rest of the shortest script takes.
    fn weight(&self) -> usize {
        self.source.len() + self.name.len() + 2048
    }
}

/// The text of a script or function, and where it is from.
struct Unit {
    source: Arc<str>,
    name: String,
    placement: Arc<Placement>,
}

impl Unit {
    /// `(source, name, line, column, referrer)`, from `at` on.
    fn of(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Self> {
        let mut offset = |at: usize| rt.to_int32(&args.get(at).cloned().unwrap_or_default());
        let (lines, columns) = (offset(at + 2)?, offset(at + 3)?);
        Ok(Self {
            source: Arc::from(text(rt, args, at)?),
            name: text(rt, args, at + 1)?,
            placement: Arc::new(Placement {
                lines,
                columns,
                referrer: Some(Arc::from(text(rt, args, at + 4)?)),
            }),
        })
    }

    /// Runs the script, for so many milliseconds.
    fn run(
        &self,
        rt: &mut Runtime,
        script: &CompiledScript,
        limit: Option<f64>,
    ) -> JsResult<Value> {
        let outer = rt.deadline_handle().get();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked in vm.js.
        let own = limit.map(|limit| Instant::now() + Duration::from_millis(limit as u64));
        if own.is_some() {
            rt.set_deadline(own.into_iter().chain(outer).min());
        }
        let result = rt.run_compiled_script(script);
        if own.is_some() {
            rt.set_deadline(outer);
        }
        let passed = |at: Option<Instant>| at.is_some_and(|at| Instant::now() >= at);
        match result {
            Ok(value) => Ok(value),
            Err(JsError::Terminated(Termination::Interrupted)) if passed(own) && !passed(outer) => {
                let limit = limit.unwrap_or_default();
                let failure = ModuleFailure {
                    class: "Error",
                    message: format!("Script execution timed out after {limit}ms"),
                    code: Some("ERR_SCRIPT_EXECUTION_TIMEOUT"),
                };
                Err(exception(rt, &failure))
            }
            Err(error) => Err(self.thrown(rt, error)),
        }
    }

    fn thrown(&self, rt: &mut Runtime, error: JsError) -> Throw {
        match error {
            JsError::Thrown { value, .. } => Throw::Value(value),
            JsError::Terminated(why) => Throw::Terminate(why),
            JsError::Syntax(error) => self.not_compiled(rt, &error),
        }
    }

    /// The exception for a syntax error, whose stack shows where it is, as Node's.
    fn not_compiled(&self, rt: &mut Runtime, error: &SyntaxError) -> Throw {
        let class = if error.too_deep {
            "RangeError"
        } else {
            "SyntaxError"
        };
        let made = rt.new_error(class, &error.message);
        let made = rt.root_table().root(made);
        let (line, _) = position(error, &self.source);
        let line = i64::try_from(line).unwrap_or(i64::MAX);
        let line = line.saturating_add(self.placement.lines.into()).max(1);
        let head = format!("{}:{line}\n{}\n\n", self.name, excerpt(error, &self.source));
        match head_stack(rt, &made.value(), &head) {
            Ok(()) => Throw::Value(made.value()),
            Err(throw) => throw,
        }
    }
}

/// Puts `head` before the stack of an error.
fn head_stack(rt: &mut Runtime, error: &Value, head: &str) -> JsResult<()> {
    let key = rt.key("stack");
    let stack = rt.get_v(error, key)?;
    let stack = rt.to_string(&stack)?;
    let stack = format!("{head}{}", rt.string_text(stack));
    let property = HostProperty {
        value: Some(rt.string_value(&stack)),
        writable: true,
        configurable: true,
        ..HostProperty::default()
    };
    rt.define_host_property(error, "stack", property)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str, lines: i32) -> Unit {
        Unit {
            source: Arc::from("1".repeat(1000)),
            name: name.to_string(),
            placement: Arc::new(Placement {
                lines,
                ..Placement::default()
            }),
        }
    }

    #[test]
    fn scripts_are_kept_until_others_need_the_room() {
        let mut rt = Runtime::new(bmux_js::RuntimeOptions::default());
        // Room for three.
        let mut scripts = Scripts::within(Some(10_000 * 64));
        let units = ["a", "b", "c", "d"].map(|name| unit(name, 0));
        for unit in &units[..3] {
            let script = rt
                .compile_kept_script(&unit.source, &unit.name, None)
                .unwrap();
            scripts.keep(unit, &script);
        }
        assert!(scripts.get(&units[0]).is_some());
        assert!(scripts.get(&unit("a", 1)).is_none());
        let script = rt.compile_kept_script(&units[3].source, "d", None).unwrap();
        scripts.keep(&units[3], &script);
        scripts.keep(&units[3], &script);
        let left = units.each_ref().map(|unit| scripts.get(unit).is_some());
        assert_eq!(left, [true, false, true, true]);
        // Only those hold their texts.
        assert_eq!(Arc::strong_count(&units[1].source), 1);
        assert_eq!(scripts.kept.len(), scripts.by_use.len());
        // One that is too long pushes no others out.
        let long = Unit {
            source: Arc::from(" ".repeat(10_000)),
            ..unit("long", 0)
        };
        let script = rt.compile_kept_script(&long.source, "long", None).unwrap();
        scripts.keep(&long, &script);
        assert!(scripts.get(&long).is_none());
        assert_eq!(scripts.kept.len(), 3);
    }
}
