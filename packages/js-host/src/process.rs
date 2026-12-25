//! The global `process`: arguments, environment, exit code and output streams.

use std::rc::Rc;

use bmux_js::host::Rooted;
use bmux_js::value::{PropertyKey, Termination, Throw};
use bmux_js::{Gc, JsResult, Runtime, Value};

use crate::host::{HostOptions, State};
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

fn stream(rt: &mut Runtime, state: &Rc<State>, stream: Stream) -> Value {
    let object = rt.new_object();
    let state = Rc::clone(state);
    rt.define_function(object, "write", 1, move |rt, _, args| {
        let chunk = args.first().cloned().unwrap_or_default();
        let bytes = match (&chunk, rt.view_bytes(&chunk)) {
            (Value::String(text), _) => rt.string_text(*text).into_bytes(),
            (_, Some(bytes)) => bytes,
            _ => {
                let error = rt.new_error(
                    "TypeError",
                    "The chunk to write must be a string or a view of bytes",
                );
                return Err(Throw::Value(error));
            }
        };
        state.write(stream, &bytes)?;
        Ok(Value::Bool(true))
    });
    Value::Object(object)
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
    let argv = options.argv.iter().map(|a| rt.string_value(a)).collect();
    let argv = Value::Object(rt.new_array(argv));
    set(rt, process, "argv", argv);
    let env = rt.new_object();
    for (name, value) in &options.env {
        let value = rt.string_value(value);
        set(rt, env, name, value);
    }
    set(rt, process, "env", Value::Object(env));
    set(rt, process, "exitCode", Value::Undefined);
    for (name, value) in [("platform", PLATFORM), ("arch", ARCH)] {
        let value = rt.string_value(value);
        set(rt, process, name, value);
    }
    set(rt, process, "pid", Value::from(std::process::id()));
    for (name, which) in [("stdout", Stream::Out), ("stderr", Stream::Err)] {
        let value = stream(rt, state, which);
        set(rt, process, name, value);
    }
    let directory = options.directory.to_string_lossy().into_owned();
    rt.define_function(process, "cwd", 0, move |rt, _, _| {
        Ok(rt.string_value(&directory))
    });
    let exiting = Rc::clone(state);
    let exit_process = rooted.clone();
    rt.define_function(process, "exit", 1, move |rt, _, args| {
        let given = args.first().cloned().unwrap_or_default();
        let code = match exit_code(rt, &given)? {
            Some(code) => code,
            None => chosen_exit_code(rt, &exit_process)?,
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

/// Whether `key` holds a string property of the JSON object `value`, and which.
pub fn string_property(rt: &mut Runtime, value: &Value, key: PropertyKey) -> Option<String> {
    let Value::Object(object) = value else {
        return None;
    };
    match rt.get(*object, key) {
        Ok(Value::String(s)) => Some(rt.string_text(s)),
        _ => None,
    }
}
