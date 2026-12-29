//! The functions of the host under Node's `tty` and the standard streams of `process`.

use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use bmux_js::value::Throw;
use bmux_js::{Gc, JsResult, Runtime, Value};

use crate::colors::{self, Depth};
use crate::host::State;
use crate::inspect::width;
use crate::machine::files::error_number;
use crate::system::Stream;

/// The number of a file, which scripts check.
fn file(rt: &mut Runtime, args: &[Value]) -> JsResult<i32> {
    rt.to_int32(&args.first().cloned().unwrap_or_default())
}

/// 0, or the number of the error.
fn error(result: &io::Result<()>) -> Value {
    Value::from(result.as_ref().map_or_else(error_number, |()| 0))
}

pub fn define(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    let own = Rc::clone(state);
    rt.define_function(natives, "isTerminal", 1, move |rt, _, args| {
        Ok(Value::Bool(own.machine.is_terminal(file(rt, args)?)))
    });
    // `[columns, rows]`, or the number of the error.
    let own = Rc::clone(state);
    rt.define_function(natives, "terminalSize", 1, move |rt, _, args| {
        let number = file(rt, args)?;
        Ok(match own.machine.terminal_size(number) {
            Ok((columns, rows)) => {
                let size = vec![
                    Value::from(u32::from(columns)),
                    Value::from(u32::from(rows)),
                ];
                Value::Object(rt.new_array(size))
            }
            Err(error) => Value::from(error_number(&error)),
        })
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "setRaw", 2, move |rt, _, args| {
        let number = file(rt, args)?;
        let is_raw = matches!(args.get(1), Some(Value::Bool(true)));
        Ok(error(&own.machine.set_raw(number, is_raw)))
    });
    // How many columns a terminal gives a text.
    rt.define_function(natives, "textWidth", 1, |rt, _, args| {
        let text = rt.to_string(&args.first().cloned().unwrap_or_default())?;
        let columns = width(&rt.string_text(text));
        Ok(Value::from(u32::try_from(columns).unwrap_or(u32::MAX)))
    });
    // `(environment)`
    rt.define_function(natives, "colorDepth", 1, |rt, _, args| {
        let environment = args.first().cloned().unwrap_or_default();
        color_depth(rt, &environment).map(Value::from)
    });
    // `(1 or 2, text or bytes)`
    let own = Rc::clone(state);
    rt.define_function(natives, "print", 2, move |rt, _, args| {
        let stream = if file(rt, args)? == 1 {
            Stream::Out
        } else {
            Stream::Err
        };
        let chunk = args.get(1).cloned().unwrap_or_default();
        own.write_chunk(rt, stream, &chunk)?;
        Ok(Value::Undefined)
    });
}

/// How many bits of color `environment`, an object like `process.env`, asks for.
pub fn color_depth(rt: &mut Runtime, environment: &Value) -> JsResult<Depth> {
    let mut known = BTreeMap::new();
    for name in colors::NAMES {
        let key = rt.key(name);
        let value = rt.get_v(environment, key)?;
        if !matches!(value, Value::Undefined) {
            let text = rt.to_string(&value)?;
            known.insert(*name, rt.string_text(text));
        }
    }
    Ok(colors::depth(
        |name| known.get(name).cloned(),
        cfg!(windows),
    ))
}

impl State {
    /// Writes what scripts give to an output stream: text or bytes. Whether it is either.
    pub fn write_chunk(&self, rt: &Runtime, stream: Stream, chunk: &Value) -> Result<bool, Throw> {
        let bytes = match (chunk, rt.view_bytes(chunk)) {
            (Value::String(text), _) => rt.string_text(*text).into_bytes(),
            (_, Some(bytes)) => bytes,
            _ => return Ok(false),
        };
        self.write(stream, &bytes)?;
        Ok(true)
    }
}
