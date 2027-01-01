//! The global `process`: arguments, environment, exit code and output streams.

use std::cell::RefCell;
use std::rc::Rc;

use bmux_js::host::{HostProperty, Rooted};
use bmux_js::value::{Termination, Throw};
use bmux_js::{Gc, JsResult, Runtime, Value};

use crate::builtins::terminals::color_depth;
use crate::host::{HostOptions, State};
use crate::inspect::InspectOptions;
use crate::system::Stream;

/// `process.platform` as Node names it.
const PLATFORM: &str = if cfg!(target_os = "macos") {
    "darwin"
} else if cfg!(windows) {
    "win32"
} else {
    std::env::consts::OS
};

/// `process.arch` as Node names it.
const ARCH: &str = if cfg!(target_arch = "x86_64") {
    "x64"
} else if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    std::env::consts::ARCH
};

/// An exit code as Node takes it: an integer or a string of one.
fn exit_code(rt: &mut Runtime, value: &Value) -> JsResult<Option<u8>> {
    let number = match value {
        Value::Undefined | Value::Null => return Ok(None),
        Value::Number(n) => *n,
        Value::String(s) if !rt.string_text(*s).trim().is_empty() => rt.to_number(value)?,
        _ => f64::NAN,
    };
    if number.fract() != 0.0 || !number.is_finite() {
        let shown = rt.display_value(value);
        let error = rt.new_error(
            "TypeError",
            &format!("The exit code must be an integer, not {shown}"),
        );
        return Err(Throw::Value(error));
    }
    let code = rt.to_int32(&Value::Number(number))?;
    // What a process can report.
    Ok(Some(code.to_le_bytes()[0]))
}

/// `process.exitCode`, 0 when it was not set.
pub fn chosen_exit_code(rt: &mut Runtime, process: &Rooted) -> JsResult<u8> {
    let key = rt.key("exitCode");
    let value = rt.get_v(&process.value(), key)?;
    Ok(exit_code(rt, &value)?.unwrap_or(0))
}

/// Standard output or error, as scripts have it: an object that only can write, until a script asks
/// for more. Then `builtins/internal/standard.js` makes it a stream.
pub struct Output {
    object: Rooted,
    /// The functions of ours that are its `write`, unless a script put its own there: first the
    /// one here, then that of streams.
    writes: RefCell<Vec<Rooted>>,
}

impl Output {
    /// The function a script put in place of ours.
    fn replaced(&self, rt: &mut Runtime) -> JsResult<Option<Value>> {
        let key = rt.key("write");
        let write = rt.get_v(&self.object.value(), key)?;
        let writes = self.writes.borrow();
        let is_ours = writes.iter().any(|one| rt.same_value(&one.value(), &write));
        Ok((!is_ours && rt.is_callable(&write)).then_some(write))
    }
}

impl State {
    /// Writes text of the console: through what a script put in place of
    /// `process.stdout.write`, if it did.
    pub fn print_through(&self, rt: &mut Runtime, stream: Stream, text: &str) -> JsResult<()> {
        let output = self.outputs.borrow().get(stream as usize).cloned();
        if let Some(output) = output
            && let Some(write) = output.replaced(rt)?
        {
            let text = rt.string_value(text);
            return match rt.call(&write, &output.object.value(), &[text]) {
                // Nobody can handle it, but one that comes from printing in there must end.
                Err(Throw::Value(error)) if rt.object_type(&error) != "RangeError" => Ok(()),
                result => result.map(drop),
            };
        }
        self.write(stream, text.as_bytes())
    }

    /// Makes an output a stream, once. Returns its `write` then.
    fn complete_output(&self, rt: &mut Runtime, stream: Stream) -> JsResult<Value> {
        let output = Rc::clone(&self.outputs.borrow()[stream as usize]);
        if let Some(write) = output.writes.borrow().get(1) {
            return Ok(write.value());
        }
        let complete = self.shared().builtin(rt, "internal/standard")?;
        let key = rt.key("complete");
        let complete = rt.get_v(&complete, key)?;
        let write = output.writes.borrow()[0].value();
        let number = Value::from(number_of(stream));
        let args = [output.object.value(), number, write];
        let write = rt.call(&complete, &Value::Undefined, &args)?;
        let write = rt.root_table().root(write);
        output.writes.borrow_mut().push(write.clone());
        Ok(write.value())
    }

    /// `process.stdout` or `process.stderr`.
    pub fn output(&self, stream: Stream) -> Value {
        let outputs = self.outputs.borrow();
        let output = outputs.get(stream as usize);
        output.map_or(Value::Undefined, |output| output.object.value())
    }

    /// How values are shown on an output: in colors on a terminal that has some, and wherever
    /// `FORCE_COLOR` asks for them.
    pub fn shown_on(&self, rt: &mut Runtime, stream: Stream) -> JsResult<InspectOptions> {
        let mut options = self.shown_as();
        if !options.colors {
            let process = rt.get_global("process")?;
            let key = rt.key("env");
            let environment = rt.get_v(&process, key)?;
            if matches!(environment, Value::Object(_)) {
                let key = rt.key("FORCE_COLOR");
                let asks = self.machine.is_terminal(number_of(stream))
                    || !matches!(rt.get_v(&environment, key)?, Value::Undefined);
                options.colors = asks && color_depth(rt, &environment)? > 2;
            }
        }
        Ok(options)
    }
}

const fn number_of(stream: Stream) -> i32 {
    match stream {
        Stream::Out => 1,
        Stream::Err => 2,
    }
}

fn define_output(rt: &mut Runtime, state: &Rc<State>, stream: Stream) -> Rc<Output> {
    let roots = rt.root_table();
    let object = rt.new_object();
    let rooted = roots.root(Value::Object(object));
    let own = Rc::clone(state);
    rt.define_function(object, "write", 1, move |rt, this, args| {
        // Text or bytes and nothing else.
        if let [chunk] = args
            && own.write_chunk(rt, stream, chunk)?
        {
            return Ok(Value::Bool(true));
        }
        let _kept = rt.root_table().root(this.clone());
        let write = own.complete_output(rt, stream)?;
        let object = own.outputs.borrow()[stream as usize].object.value();
        rt.call(&write, &object, args)
    });
    let key = rt.key("write");
    // Plain properties of a plain object: that cannot fail.
    let write = rt.get(object, key).unwrap_or_default();
    let number = number_of(stream);
    let is_terminal = state.machine.is_terminal(number);
    let set = |rt: &mut Runtime, name: &str, value: Value| {
        let key = rt.key(name);
        let _ = rt.create_data_property(object, key, value);
    };
    set(rt, "fd", Value::from(number));
    if is_terminal {
        set(rt, "isTTY", Value::Bool(true));
    } else {
        // Asked for often, and nothing to make a stream for.
        for name in ["isTTY", "columns", "rows"] {
            set(rt, name, Value::Undefined);
        }
    }
    Rc::new(Output {
        object: rooted,
        writes: RefCell::new(vec![roots.root(write)]),
    })
}

/// Lets the outputs become streams when a script asks for what they do not have yet: `later` is
/// that function of the prelude.
pub fn complete_outputs(rt: &mut Runtime, state: &Rc<State>, later: &Rooted) {
    for stream in [Stream::Out, Stream::Err] {
        let own = Rc::clone(state);
        let load = rt.create_function("", 0, move |rt, _, _| own.complete_output(rt, stream));
        let load = rt.root_table().root(load);
        let object = state.outputs.borrow()[stream as usize].object.value();
        let ready = rt.call(&later.value(), &Value::Undefined, &[object, load.value()]);
        debug_assert!(matches!(ready, Ok(_) | Err(Throw::Terminate(_))));
    }
}

/// `process.argv`, whose first text is looked for later.
fn define_later_argv(rt: &mut Runtime, state: &Rc<State>, process: &Rooted, argv: &[String]) {
    let own = Rc::clone(state);
    let rest: Vec<_> = argv.iter().skip(1).cloned().collect();
    define_later(rt, process, "argv", move |rt| {
        let argv = std::iter::once(own.program.path()).chain(rest.iter().map(String::as_str));
        let argv = argv.map(|text| rt.string_value(text)).collect();
        Ok(Value::Object(rt.new_array(argv)))
    });
}

/// `process.env`, which makes text of what is put there.
fn variables(rt: &mut Runtime, state: &Rc<State>, all: &[(String, String)]) -> Value {
    let own = Rc::clone(state);
    let text_of = rt.create_function("", 0, move |rt, _, args| {
        let text_of = own.builtin(rt, "internal/variable-text")?;
        rt.call(&text_of, &Value::Undefined, args)
    });
    let values = all.iter().map(|(_, value)| rt.string_value(value));
    let values: Vec<_> = values.collect();
    let names = all.iter().map(|(name, _)| name.as_str());
    rt.new_guarded_object(&text_of, names.zip(values))
}

/// `process.env` where the names of variables have no case.
fn define_env_of_any_case(rt: &mut Runtime, state: &Rc<State>, process: &Rooted, env: &Rooted) {
    let own = Rc::clone(state);
    let env = env.clone();
    define_later(rt, process, "env", move |rt| {
        let any_case = own.builtin(rt, "internal/any-case")?;
        rt.call(&any_case, &Value::Undefined, &[env.value()])
    });
}

/// A property of `process` that is made when a script reads it or puts something in its place.
/// From then on it is a plain one.
fn define_later(
    rt: &mut Runtime,
    process: &Rooted,
    name: &'static str,
    value_of: impl Fn(&mut Runtime) -> JsResult<Value> + 'static,
) {
    let put = move |rt: &mut Runtime, process: &Rooted, value: Value| {
        let property = HostProperty {
            value: Some(value),
            writable: true,
            enumerable: true,
            configurable: true,
            ..HostProperty::default()
        };
        rt.define_host_property(&process.value(), name, property)
    };
    let object = process.clone();
    let get = rt.create_function(name, 0, move |rt, _, _| {
        let value = value_of(rt)?;
        let value = rt.root_table().root(value);
        put(rt, &object, value.value())?;
        Ok(value.value())
    });
    let get = rt.root_table().root(get);
    let object = process.clone();
    let set = rt.create_function(name, 1, move |rt, _, args| {
        put(rt, &object, args.first().cloned().unwrap_or_default())?;
        Ok(Value::Undefined)
    });
    let set = rt.root_table().root(set);
    let property = HostProperty {
        get: Some(get.value()),
        set: Some(set.value()),
        enumerable: true,
        configurable: true,
        ..HostProperty::default()
    };
    let defined = rt.define_host_property(&process.value(), name, property);
    debug_assert!(defined.is_ok(), "a new property of a plain object");
}

/// Defines the global `process`; returns the object.
///
/// (Raw cells are fine while this runs: only running script collects.)
pub fn install(rt: &mut Runtime, state: &Rc<State>, options: &HostOptions) -> Rooted {
    let process = rt.new_object();
    let rooted = rt.root_table().root(Value::Object(process));
    let set = |rt: &mut Runtime, object: Gc, name: &str, value: Value| {
        let key = rt.key(name);
        // A plain new property of a plain object: it cannot fail.
        let _ = rt.create_data_property(object, key, value);
    };
    if state.program.is_found_later() {
        define_later_argv(rt, state, &rooted, &options.argv);
    } else {
        let argv = options.argv.iter().map(|a| rt.string_value(a)).collect();
        let argv = Value::Object(rt.new_array(argv));
        set(rt, process, "argv", argv);
    }
    if cfg!(windows) {
        let env = rt.new_object();
        for (name, value) in &options.env {
            let value = rt.string_value(value);
            set(rt, env, name, value);
        }
        let env = rt.root_table().root(Value::Object(env));
        define_env_of_any_case(rt, state, &rooted, &env);
    } else {
        let env = variables(rt, state, &options.env);
        set(rt, process, "env", env);
    }
    if !options.exec_argv.is_empty() {
        let argv = options.exec_argv.iter().map(|a| rt.string_value(a));
        let argv = argv.collect();
        let argv = Value::Object(rt.new_array(argv));
        set(rt, process, "execArgv", argv);
    }
    set(rt, process, "exitCode", Value::Undefined);
    for (name, value) in [("platform", PLATFORM), ("arch", ARCH)] {
        let value = rt.string_value(value);
        set(rt, process, name, value);
    }
    set(rt, process, "pid", Value::from(std::process::id()));
    for (name, which) in [("stdout", Stream::Out), ("stderr", Stream::Err)] {
        let output = define_output(rt, state, which);
        set(rt, process, name, output.object.value());
        state.outputs.borrow_mut().push(output);
    }
    let directory = Rc::clone(state);
    rt.define_function(process, "cwd", 0, move |rt, _, _| {
        let directory = directory.current.borrow().to_string_lossy().into_owned();
        Ok(rt.string_value(&directory))
    });
    let exiting = Rc::clone(state);
    let exit_process = rooted.clone();
    rt.define_function(process, "exit", 1, move |rt, _, args| {
        let given = args.first().cloned().unwrap_or_default();
        // A code that is none is an error before anything hears of the end.
        let code = exit_code(rt, &given)?;
        let told = code.map_or(Value::Undefined, |code| Value::from(u32::from(code)));
        let heard = exiting.hook(rt, "exit", &[told])?;
        let code = match code {
            Some(code) if heard.is_none() => code,
            _ => chosen_exit_code(rt, &exit_process)?,
        };
        exiting.exit(code);
        Err(Throw::Terminate(Termination::Interrupted))
    });
    let tag = Value::Symbol(bmux_js::atoms::symbols::TO_STRING_TAG);
    let name = rt.string_value("process");
    let _ = rt.define_hidden(&Value::Object(process), &tag, name);
    rt.set_global("process", Value::Object(process));
    rooted
}
