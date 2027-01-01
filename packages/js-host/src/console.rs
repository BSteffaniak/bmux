//! The `console` object, printing as Node's does: `log`, `info` and `debug` to standard
//! output, `warn`, `error`, `trace` and `assert` to standard error.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use bmux_js::host::HostProperty;
use bmux_js::inspect::ObjectView;
use bmux_js::value::{PropertyKey, Throw};
use bmux_js::{Gc, JsResult, Runtime, Value};

use crate::builtins::read_options;
use crate::host::State;
use crate::inspect::{InspectOptions, width};
use crate::system::Stream;

/// What the console remembers between calls.
#[derive(Debug, Default)]
pub struct Console {
    /// Spaces `console.group` puts before each line.
    indentation: usize,
    counts: BTreeMap<String, u64>,
    timers: BTreeMap<String, Duration>,
}

/// `args` as one line of output on `stream`: `%` substitutions in a leading format string, strings as they
/// are, and everything else inspected.
///
/// # Errors
///
/// * A conversion the format string asks for throws, or the script is being stopped.
pub fn format(rt: &mut Runtime, state: &State, stream: Stream, args: &[Value]) -> JsResult<String> {
    // Most is one text.
    if let [Value::String(text)] = args {
        return Ok(rt.string_text(*text));
    }
    let options = state.shown_on(rt, stream)?;
    format_with(rt, state, args, &options)
}

/// [`format`] with other options for what is inspected.
///
/// # Errors
///
/// * As for [`format`].
pub fn format_with(
    rt: &mut Runtime,
    state: &State,
    args: &[Value],
    options: &InspectOptions,
) -> JsResult<String> {
    let mut out = String::new();
    let mut rest = args;
    if let [Value::String(first), others @ ..] = args {
        let first = rt.string_text(*first);
        if others.is_empty() {
            return Ok(first);
        }
        rest = substitute(rt, state, &first, others, options, &mut out)?;
        if !rest.is_empty() {
            out.push(' ');
        }
    }
    for (i, value) in rest.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if let Value::String(s) = value {
            out.push_str(&rt.string_text(*s));
        } else {
            out.push_str(&state.inspect(rt, value, options)?);
        }
    }
    Ok(out)
}

/// Writes `template` to `out` with its `%` sequences replaced by `args`; returns those left.
fn substitute<'a>(
    rt: &mut Runtime,
    state: &State,
    template: &str,
    args: &'a [Value],
    options: &InspectOptions,
    out: &mut String,
) -> JsResult<&'a [Value]> {
    let mut args = args;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(&kind) = chars.peek() else {
            out.push('%');
            break;
        };
        if kind == '%' {
            chars.next();
            out.push('%');
            continue;
        }
        let [value, others @ ..] = args else {
            out.push('%');
            continue;
        };
        let text = match kind {
            's' => to_text(rt, state, value)?,
            'd' | 'i' | 'f' => number_text(rt, value, kind)?,
            'j' => json(rt, value)?,
            'o' | 'O' => {
                let mut options = options.clone();
                if kind == 'o' {
                    options.depth = 4;
                    options.show_hidden = true;
                    options.show_proxy = true;
                }
                state.inspect(rt, value, &options)?
            }
            'c' => String::new(),
            _ => {
                out.push('%');
                continue;
            }
        };
        chars.next();
        out.push_str(&text);
        args = others;
    }
    Ok(args)
}

/// `%s`: `String(value)`, except for objects whose `toString` is a built-in.
fn to_text(rt: &mut Runtime, state: &State, value: &Value) -> JsResult<String> {
    let shallow = InspectOptions {
        depth: 0,
        ..InspectOptions::default()
    };
    match value {
        Value::Number(_) | Value::BigInt(_) => state.inspect(rt, value, &shallow),
        Value::Object(object) if !rt.is_callable(value) && !has_own_text(rt, *object)? => {
            state.inspect(rt, value, &shallow)
        }
        Value::Symbol(_) => Ok(rt.display_value(value)),
        _ => {
            let text = rt.to_string(value)?;
            Ok(rt.string_text(text))
        }
    }
}

/// Whether a script (not the engine) says what the text of `object` is.
fn has_own_text(rt: &mut Runtime, object: Gc) -> JsResult<bool> {
    let keys = [
        rt.key("toString"),
        PropertyKey::Atom(bmux_js::atoms::symbols::TO_PRIMITIVE),
    ];
    let mut at = Some(object);
    while let Some(holder) = at {
        if matches!(
            rt.object_view(&Value::Object(holder)),
            Some(ObjectView::Proxy(_))
        ) {
            return Ok(false);
        }
        for key in keys {
            if let Some(found) = rt.get_own_property(holder, key)?.and_then(|d| d.value) {
                return Ok(matches!(
                    rt.object_view(&found),
                    Some(ObjectView::Function { native: false, .. })
                ));
            }
        }
        at = rt.get_prototype_of(holder)?;
    }
    Ok(false)
}

/// `%d`, `%i` and `%f`.
fn number_text(rt: &mut Runtime, value: &Value, kind: char) -> JsResult<String> {
    let number = match value {
        Value::Symbol(_) => return Ok("NaN".to_string()),
        Value::BigInt(_) if kind != 'f' => return Ok(format!("{}n", rt.display_value(value))),
        _ if kind == 'd' => rt.to_number(value)?,
        _ => {
            let name = if kind == 'i' {
                "parseInt"
            } else {
                "parseFloat"
            };
            let number = rt.get_global("Number")?;
            let key = rt.key(name);
            let parse = rt.get_v(&number, key)?;
            let parsed = rt.call(&parse, &Value::Undefined, std::slice::from_ref(value))?;
            rt.to_number(&parsed)?
        }
    };
    if number == 0.0 && number.is_sign_negative() {
        return Ok("-0".to_string());
    }
    Ok(rt.display_value(&Value::Number(number)))
}

/// `%j`.
fn json(rt: &mut Runtime, value: &Value) -> JsResult<String> {
    let json = rt.get_global("JSON")?;
    let key = rt.key("stringify");
    match rt.invoke(&json, key, std::slice::from_ref(value)) {
        Ok(text) => Ok(rt.display_value(&text)),
        Err(Throw::Value(error)) => {
            // As Node: a cycle is not an error here.
            if rt.display_value(&error).contains("circular") {
                return Ok("[Circular]".to_string());
            }
            Err(Throw::Value(error))
        }
        Err(stop) => Err(stop),
    }
}

/// The label argument of `console.time` and `console.count`.
fn label(rt: &mut Runtime, args: &[Value]) -> JsResult<String> {
    match args.first() {
        None | Some(Value::Undefined) => Ok("default".to_string()),
        Some(value) => {
            let text = rt.to_string(value)?;
            Ok(rt.string_text(text))
        }
    }
}

/// How long something took, in the unit that suits it.
pub fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds >= 60.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole minutes.
        let minutes = (seconds / 60.0) as u64;
        return format!("{minutes}:{:06.3} (m:ss.mmm)", seconds % 60.0);
    }
    if seconds >= 1.0 {
        return format!("{seconds:.3}s");
    }
    let text = format!("{:.3}", seconds * 1000.0);
    format!("{}ms", text.trim_end_matches('0').trim_end_matches('.'))
}

/// Warns about a use of the console that does nothing.
fn warn(rt: &mut Runtime, message: &str) -> JsResult<()> {
    let process = rt.get_global("process")?;
    let key = rt.key("emitWarning");
    let warn = rt.get_v(&process, key)?;
    let message = rt.string_value(message);
    rt.call(&warn, &process, &[message]).map(drop)
}

impl State {
    /// Prints `text` and a line feed, inside the current groups.
    fn print(&self, rt: &mut Runtime, stream: Stream, text: &str) -> JsResult<()> {
        let indentation = self.console.borrow().indentation;
        let mut line = String::with_capacity(text.len() + indentation + 1);
        if indentation == 0 {
            line.push_str(text);
        } else {
            let spaces = " ".repeat(indentation);
            line.push_str(&spaces);
            line.push_str(&text.replace('\n', &format!("\n{spaces}")));
        }
        line.push('\n');
        self.print_through(rt, stream, &line)
    }

    fn log(&self, rt: &mut Runtime, stream: Stream, args: &[Value]) -> JsResult<()> {
        let text = format(rt, self, stream, args)?;
        self.print(rt, stream, &text)
    }

    fn timer_line(
        &self,
        rt: &mut Runtime,
        args: &[Value],
        method: &str,
        end: bool,
    ) -> JsResult<()> {
        let label = label(rt, args)?;
        let start = self.console.borrow().timers.get(&label).copied();
        let Some(start) = start else {
            return warn(
                rt,
                &format!("No such label '{label}' for console.{method}()"),
            );
        };
        let took = self.machine.elapsed().saturating_sub(start);
        let mut text = format!("{label}: {}", duration_text(took));
        if let Some(rest) = args.get(1..).filter(|r| !r.is_empty() && !end) {
            text.push(' ');
            text.push_str(&format(rt, self, Stream::Out, rest)?);
        }
        if end {
            self.console.borrow_mut().timers.remove(&label);
        }
        self.print(rt, Stream::Out, &text)
    }
}

/// The methods of the global `console` in the order of Node's.
const METHODS: &[&str] = &[
    "log",
    "info",
    "debug",
    "warn",
    "error",
    "dir",
    "time",
    "timeEnd",
    "timeLog",
    "trace",
    "assert",
    "clear",
    "count",
    "countReset",
    "group",
    "groupEnd",
    "table",
    "dirxml",
    "groupCollapsed",
    "Console",
    "profile",
    "profileEnd",
    "timeStamp",
    "context",
    "createTask",
];

/// Those that `builtins/internal/consoles.js` has for it when a script asks for one.
const LATE: &[&str] = &["Console", "context", "createTask"];

/// A property that a script sees in `for...in`, as all methods of Node's `console` are.
fn method(rt: &mut Runtime, console: &Value, name: &str, value: Value) {
    let property = HostProperty {
        value: Some(value),
        writable: true,
        enumerable: true,
        configurable: true,
        ..HostProperty::default()
    };
    // A plain object: it cannot fail.
    let _ = rt.define_host_property(console, name, property);
}

/// The properties that are made when a script asks for them, and the streams.
fn install_late(rt: &mut Runtime, state: &Rc<State>, console: &Value) {
    let accessor = |get: Value, set: Value, enumerable: bool| HostProperty {
        get: Some(get),
        set: Some(set),
        enumerable,
        configurable: true,
        ..HostProperty::default()
    };
    for &name in LATE {
        let own = Rc::clone(state);
        let get = rt.create_function(&format!("get {name}"), 0, move |rt, this, _| {
            let _this = rt.root_table().root(this.clone());
            let late = own.builtin(rt, "internal/consoles")?;
            let key = rt.key(name);
            let value = rt.get_v(&late, key)?;
            method(rt, this, name, value.clone());
            Ok(value)
        });
        let set = rt.create_function(&format!("set {name}"), 1, move |rt, this, args| {
            method(rt, this, name, args.first().cloned().unwrap_or_default());
            Ok(Value::Undefined)
        });
        let _ = rt.define_host_property(console, name, accessor(get, set, true));
    }
    for (name, stream) in [("_stdout", Stream::Out), ("_stderr", Stream::Err)] {
        let own = Rc::clone(state);
        let get = rt.create_function("get", 0, move |_, _, _| Ok(own.output(stream)));
        let set = rt.create_function("set", 1, move |rt, this, args| {
            let value = args.first().cloned().unwrap_or_default();
            let property = HostProperty {
                value: Some(value),
                writable: true,
                configurable: true,
                ..HostProperty::default()
            };
            rt.define_host_property(this, name, property)?;
            Ok(Value::Undefined)
        });
        let _ = rt.define_host_property(console, name, accessor(get, set, false));
    }
}

/// Defines the global `console`.
#[allow(clippy::too_many_lines)] // One definition per method.
pub fn install(rt: &mut Runtime, state: &Rc<State>) {
    let console = Value::Object(rt.new_object());
    let _console = rt.root_table().root(console.clone());
    for name in METHODS {
        method(rt, &console, name, Value::Undefined);
    }
    let define =
        |rt: &mut Runtime, name: &str, f: fn(&mut Runtime, &State, &[Value]) -> JsResult<()>| {
            let state = Rc::clone(state);
            let function = rt.create_function(name, 0, move |rt, _, args| {
                f(rt, &state, args).map(|()| Value::Undefined)
            });
            method(rt, &console, name, function);
        };
    // Only for the debugger of Node.
    for name in ["profile", "profileEnd", "timeStamp"] {
        define(rt, name, |_, _, _| Ok(()));
    }
    for name in ["log", "info", "debug", "dirxml"] {
        define(rt, name, |rt, state, args| state.log(rt, Stream::Out, args));
    }
    for name in ["warn", "error"] {
        define(rt, name, |rt, state, args| state.log(rt, Stream::Err, args));
    }
    define(rt, "trace", |rt, state, args| {
        let message = format(rt, state, Stream::Err, args)?;
        let error = rt.new_error("Error", &message);
        let Value::Object(object) = error else {
            return Ok(());
        };
        let name = rt.key("name");
        let trace = rt.string_value("Trace");
        rt.create_data_property(object, name, trace)?;
        let stack = rt.key("stack");
        let stack = rt.get(object, stack)?;
        let stack = rt.display_value(&stack);
        state.print(rt, Stream::Err, &stack)
    });
    define(rt, "assert", |rt, state, args| {
        if args.first().is_some_and(|v| rt.truthy(v)) {
            return Ok(());
        }
        let rest = args.get(1..).unwrap_or_default();
        let text = match rest {
            [] => "Assertion failed".to_string(),
            [Value::String(_), ..] => {
                format!(
                    "Assertion failed: {}",
                    format(rt, state, Stream::Err, rest)?
                )
            }
            _ => format!("Assertion failed {}", format(rt, state, Stream::Err, rest)?),
        };
        state.print(rt, Stream::Err, &text)
    });
    define(rt, "dir", |rt, state, args| {
        let mut options = state.shown_on(rt, Stream::Out)?;
        options.custom = false;
        if let Some(given @ Value::Object(_)) = args.get(1) {
            read_options(rt, given, &mut options)?;
        }
        let value = args.first().cloned().unwrap_or_default();
        let text = state.inspect(rt, &value, &options)?;
        state.print(rt, Stream::Out, &text)
    });
    define(rt, "count", |rt, state, args| {
        let label = label(rt, args)?;
        let count = {
            let mut console = state.console.borrow_mut();
            let count = console.counts.entry(label.clone()).or_default();
            *count += 1;
            *count
        };
        state.print(rt, Stream::Out, &format!("{label}: {count}"))
    });
    define(rt, "countReset", |rt, state, args| {
        let label = label(rt, args)?;
        let known = state.console.borrow_mut().counts.remove(&label).is_some();
        if known {
            return Ok(());
        }
        warn(rt, &format!("Count for '{label}' does not exist"))
    });
    define(rt, "time", |rt, state, args| {
        let label = label(rt, args)?;
        let now = state.machine.elapsed();
        let known = state.console.borrow().timers.contains_key(&label);
        if known {
            return warn(
                rt,
                &format!("Label '{label}' already exists for console.time()"),
            );
        }
        state.console.borrow_mut().timers.insert(label, now);
        Ok(())
    });
    define(rt, "timeEnd", |rt, state, args| {
        state.timer_line(rt, args, "timeEnd", true)
    });
    define(rt, "timeLog", |rt, state, args| {
        state.timer_line(rt, args, "timeLog", false)
    });
    for name in ["group", "groupCollapsed"] {
        define(rt, name, |rt, state, args| {
            if !args.is_empty() {
                state.log(rt, Stream::Out, args)?;
            }
            state.console.borrow_mut().indentation += 2;
            Ok(())
        });
    }
    define(rt, "groupEnd", |_, state, _| {
        let mut console = state.console.borrow_mut();
        console.indentation = console.indentation.saturating_sub(2);
        Ok(())
    });
    define(rt, "clear", |rt, state, _| {
        let dumb = |rt: &mut Runtime| {
            let term = rt.get_global("process")?;
            let key = rt.key("env");
            let env = rt.get_v(&term, key)?;
            let key = rt.key("TERM");
            let term = rt.get_v(&env, key)?;
            Ok::<_, Throw>(rt.display_value(&term) == "dumb")
        };
        if state.machine.is_terminal(1) && !dumb(rt)? {
            state.print_through(rt, Stream::Out, "\x1b[1;1H\x1b[0J")?;
        }
        Ok(())
    });
    define(rt, "table", |rt, state, args| {
        let text = match table(rt, state, args)? {
            Some(text) => text,
            None => format(rt, state, Stream::Out, args.get(..1).unwrap_or_default())?,
        };
        state.print(rt, Stream::Out, &text)
    });
    install_late(rt, state, &console);
    let name = rt.string_value("console");
    let tag = Value::Symbol(bmux_js::atoms::symbols::TO_STRING_TAG);
    let _ = rt.define_hidden(&console, &tag, name);
    *state.global_console.borrow_mut() = Some(rt.root_table().root(console.clone()));
    rt.set_global("console", console);
}

/// A cell of `console.table`.
fn table_cell(rt: &mut Runtime, state: &State, value: &Value) -> JsResult<String> {
    let nested = matches!(
        rt.object_view(value),
        Some(view) if !matches!(view, ObjectView::Array { .. } | ObjectView::TypedArray { .. })
    ) && rt.own_enumerable_keys(value)?.len() > 2;
    let options = InspectOptions {
        max_entries: 3,
        break_length: usize::MAX,
        ..InspectOptions::default()
    };
    if nested {
        return Ok("[Object]".to_string());
    }
    state.inspect(
        rt,
        value,
        &InspectOptions {
            depth: 0,
            ..options
        },
    )
}

/// `console.table`: the rows of an array, object, map or set; `None` for a primitive.
pub fn table(rt: &mut Runtime, state: &State, args: &[Value]) -> JsResult<Option<String>> {
    const VALUES: &str = "Values";
    let Some(data @ Value::Object(object)) = args.first() else {
        return Ok(None);
    };
    // Showing a cell can run script, which may take the other rows out of `data`.
    let roots = rt.root_table();
    let keep = |value: &Value| roots.root(value.clone());
    match rt.object_view(data) {
        Some(ObjectView::Map(entries)) => {
            let _kept: Vec<_> = entries.iter().map(|(k, v)| (keep(k), keep(v))).collect();
            let mut rows = Vec::new();
            for (i, (key, value)) in entries.iter().enumerate() {
                rows.push(vec![
                    i.to_string(),
                    table_cell(rt, state, key)?,
                    table_cell(rt, state, value)?,
                ]);
            }
            return Ok(Some(draw(&["(iteration index)", "Key", VALUES], &rows)));
        }
        Some(ObjectView::Set(values)) => {
            let _kept: Vec<_> = values.iter().map(keep).collect();
            let mut rows = Vec::new();
            for (i, value) in values.iter().enumerate() {
                rows.push(vec![i.to_string(), table_cell(rt, state, value)?]);
            }
            return Ok(Some(draw(&["(iteration index)", VALUES], &rows)));
        }
        _ => {}
    }
    let only: Option<Vec<String>> = match args.get(1) {
        None | Some(Value::Undefined) => None,
        Some(names) => {
            let mut only = Vec::new();
            for name in rt.list_from_array_like(names)? {
                only.push(rt.display_value(&name));
            }
            Some(only)
        }
    };
    let mut columns: Vec<String> = only.clone().unwrap_or_default();
    let mut rows: Vec<(String, BTreeMap<String, String>, Option<String>)> = Vec::new();
    for index in rt.own_enumerable_keys(data)? {
        let key = rt.key(&index);
        let item = rt.get(*object, key)?;
        let _kept = keep(&item);
        let mut cells = BTreeMap::new();
        let mut value = None;
        if let Value::Object(row) = &item {
            let names = match &only {
                Some(only) => only.clone(),
                None => rt.own_enumerable_keys(&item)?,
            };
            for name in names {
                let key = rt.key(&name);
                if rt.has_own_property(*row, key)? {
                    let shown = rt.get(*row, key)?;
                    let _kept = keep(&shown);
                    cells.insert(name.clone(), table_cell(rt, state, &shown)?);
                }
                if !columns.contains(&name) {
                    columns.push(name);
                }
            }
        } else if only.is_none() {
            value = Some(table_cell(rt, state, &item)?);
        }
        rows.push((index, cells, value));
    }
    let has_values = rows.iter().any(|(_, _, value)| value.is_some());
    let mut head = vec!["(index)"];
    head.extend(columns.iter().map(String::as_str));
    if has_values {
        head.push(VALUES);
    }
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|(index, mut cells, value)| {
            let mut row = vec![index];
            row.extend(columns.iter().map(|c| cells.remove(c).unwrap_or_default()));
            if has_values {
                row.push(value.unwrap_or_default());
            }
            row
        })
        .collect();
    Ok(Some(draw(&head, &rows)))
}

/// A table with box drawing characters. Names from the script are escaped.
fn draw(head: &[&str], rows: &[Vec<String>]) -> String {
    let escape = |text: &str| crate::inspect::escape_controls(text, false);
    let head: Vec<String> = head.iter().map(|h| escape(h)).collect();
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| escape(cell)).collect())
        .collect();
    let widths: Vec<usize> = (0..head.len())
        .map(|i| {
            rows.iter()
                .map(|row| width(&row[i]))
                .chain([width(&head[i])])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |row: &[String]| {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell}{}", " ".repeat(w - width(cell))))
            .collect();
        format!("\u{2502} {} \u{2502}\n", cells.join(" \u{2502} "))
    };
    let rule = |left: char, middle: &str, right: char| {
        let parts: Vec<String> = widths.iter().map(|w| "\u{2500}".repeat(w + 2)).collect();
        format!("{left}{}{right}", parts.join(middle))
    };
    let mut out = rule('\u{250c}', "\u{252c}", '\u{2510}');
    out.push('\n');
    out.push_str(&line(&head));
    out.push_str(&rule('\u{251c}', "\u{253c}", '\u{2524}'));
    out.push('\n');
    for row in &rows {
        out.push_str(&line(row));
    }
    out.push_str(&rule('\u{2514}', "\u{2534}", '\u{2518}'));
    out
}

#[cfg(test)]
mod tests {
    use super::duration_text;
    use std::time::Duration;

    #[test]
    fn durations_read_well() {
        assert_eq!(duration_text(Duration::from_micros(1500)), "1.5ms");
        assert_eq!(duration_text(Duration::from_millis(20)), "20ms");
        assert_eq!(duration_text(Duration::from_millis(1234)), "1.234s");
        assert_eq!(
            duration_text(Duration::from_millis(61_500)),
            "1:01.500 (m:ss.mmm)"
        );
    }
}
