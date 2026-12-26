//! The functions of the host under Node's `fs`.
//!
//! They return the negative number of the system's error (`errno`) when something fails, for
//! which `fs.js` makes the exception. What a restricted run may not do throws here.

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bmux_js::host::Rooted;
use bmux_js::value::{Termination, Throw};
use bmux_js::{Gc, JsResult, Runtime, Value};

use super::text;
use crate::host::State;
use crate::machine::Failure;
use crate::machine::files::{Change, Copy, Flags, Stat, Subject, error_number};
use crate::modules::denied;

/// What `f` makes of what was done, or the number of the error.
fn done<T, E: Into<Failure>>(
    rt: &mut Runtime,
    result: Result<T, E>,
    f: impl FnOnce(&mut Runtime, T) -> JsResult<Value>,
) -> JsResult<Value> {
    match result.map_err(Into::into) {
        Ok(value) => f(rt, value),
        Err(Failure::Denied(why)) => Err(denied(rt, &why)),
        Err(Failure::System(error)) => Ok(Value::Number(error_number(&error).into())),
    }
}

/// [`done`] for what has no result.
fn act<E: Into<Failure>>(rt: &mut Runtime, result: Result<(), E>) -> JsResult<Value> {
    done(rt, result, |_, ()| Ok(Value::Undefined))
}

fn given(args: &[Value], at: usize) -> Value {
    args.get(at).cloned().unwrap_or_default()
}

fn flag(args: &[Value], at: usize) -> bool {
    matches!(args.get(at), Some(Value::Bool(true)))
}

/// The text or bytes of a path, as they are.
fn plain_path(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<PathBuf> {
    let value = given(args, at);
    if let Some(bytes) = rt.bytes_of(&value) {
        #[cfg(unix)]
        return Ok(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes).into());
        #[cfg(not(unix))]
        return Ok(String::from_utf8_lossy(bytes).into_owned().into());
    }
    text(rt, args, at).map(PathBuf::from)
}

/// A path from the script's working directory. An empty one stays that: it names nothing.
fn path(rt: &mut Runtime, state: &State, args: &[Value], at: usize) -> JsResult<PathBuf> {
    let path = plain_path(rt, args, at)?;
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Ok(path);
    }
    Ok(state.current.borrow().join(path))
}

#[allow(clippy::cast_possible_truncation)] // The callers checked it.
fn integer(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<i64> {
    rt.to_number(&given(args, at)).map(|number| number as i64)
}

fn small(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<i32> {
    integer(rt, args, at).map(|n| i32::try_from(n).unwrap_or(-1))
}

/// The bits of a mode.
fn bits(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<u32> {
    integer(rt, args, at).map(|n| u32::try_from(n).unwrap_or(0))
}

/// The number of a user or group; -1 is none.
fn owner(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<u32>> {
    let number = integer(rt, args, at)?;
    Ok(u32::try_from(number).ok().filter(|n| *n != u32::MAX))
}

/// A place in a file; a negative one is where it stands.
fn position(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<u64>> {
    integer(rt, args, at).map(|n| u64::try_from(n).ok())
}

/// The range of `size` bytes that an offset and a length name.
fn range(rt: &mut Runtime, args: &[Value], size: usize) -> JsResult<std::ops::Range<usize>> {
    let from = usize::try_from(integer(rt, args, 2)?).map_or(0, |from| from.min(size));
    let length = usize::try_from(integer(rt, args, 3)?).unwrap_or(0);
    Ok(from..from.saturating_add(length).min(size))
}

/// Text for a name, or its bytes if it is none.
fn name(rt: &mut Runtime, name: &OsStr) -> JsResult<Value> {
    match name.to_str() {
        Some(name) => Ok(rt.string_value(name)),
        None => rt.new_uint8_array(name.as_encoded_bytes()),
    }
}

/// A list of numbers, as text if they have to be `exact`: those of `Stats`, then the seconds and
/// nanoseconds of each time.
fn numbers(rt: &mut Runtime, all: impl IntoIterator<Item = i128>, exact: bool) -> Value {
    let list = all
        .into_iter()
        .map(|number| {
            if exact {
                rt.string_value(&number.to_string())
            } else {
                #[allow(clippy::cast_precision_loss)] // `exact` is for those who mind.
                Value::Number(number as f64)
            }
        })
        .collect();
    Value::Object(rt.new_array(list))
}

fn stat(rt: &mut Runtime, stat: &Stat, exact: bool) -> Value {
    let times = stat.times.iter().flat_map(|&(s, n)| [s.into(), n.into()]);
    let numbers_ = stat.numbers.iter().map(|&n| i128::from(n));
    numbers(rt, numbers_.chain(times), exact)
}

/// Defines functions that take the state.
struct Define<'a> {
    rt: &'a mut Runtime,
    state: &'a Rc<State>,
    object: Gc,
}

impl Define<'_> {
    fn add(
        &mut self,
        name: &str,
        function: impl Fn(&mut Runtime, &State, &[Value]) -> JsResult<Value> + 'static,
    ) {
        let state = Rc::clone(self.state);
        self.rt
            .define_function(self.object, name, 0, move |rt, _, args| {
                function(rt, &state, args)
            });
    }
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    let object = rt.new_object();
    let object = rt.root_table().root(Value::Object(object));
    if let Value::Object(gc) = object.value() {
        let mut define = Define {
            rt,
            state,
            object: gc,
        };
        define_looking(&mut define);
        define_changing(&mut define);
        define_open(&mut define);
    }
    object.value()
}

/// What only looks.
fn define_looking(define: &mut Define<'_>) {
    // `(path, itself, exact)`
    define.add("stat", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let found = state.machine.stat(&path, flag(args, 1));
        done(rt, found, |rt, found| Ok(stat(rt, &found, flag(args, 2))))
    });
    // `(path)`: whether that is a directory, if one may know.
    define.add("isDirectory", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let found = state.machine.stat(&path, false);
        let kind = found.map(|found| found.numbers[1] & 0o170_000);
        Ok(Value::Bool(kind.is_ok_and(|kind| kind == 0o040_000)))
    });
    // `(path, mode)`
    define.add("access", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let mode = bits(rt, args, 1)?;
        act(rt, state.machine.access(&path, mode))
    });
    // `(path)`: names and types in turn.
    define.add("list", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        done(rt, state.machine.list(&path), |rt, found| {
            let roots = rt.root_table();
            let mut all = Vec::with_capacity(found.len() * 2);
            for (file, kind) in found {
                let file = name(rt, &file)?;
                all.push(roots.root(file));
                all.push(roots.root(Value::from(u32::from(kind))));
            }
            let all = all.iter().map(Rooted::value).collect();
            Ok(Value::Object(rt.new_array(all)))
        })
    });
    define.add("readLink", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let found = state.machine.read_link(&path);
        done(rt, found, |rt, found| name(rt, &found))
    });
    define.add("realPath", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let found = state.machine.canonicalize(&path);
        done(rt, found, |rt, found| name(rt, found.as_os_str()))
    });
    // `(path, exact)`
    define.add("space", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        done(rt, state.machine.space(&path), |rt, found| {
            Ok(numbers(rt, found.map(i128::from), flag(args, 1)))
        })
    });
}

/// What changes things by their paths.
fn define_changing(define: &mut Define<'_>) {
    // `(path, mode)`
    define.add("makeDirectory", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let mode = bits(rt, args, 1)?;
        act(rt, state.machine.make_directory(&path, mode))
    });
    // `(path, mode)`: the first directory it made, as it was named.
    define.add("makeDirectories", |rt, state, args| {
        let named = plain_path(rt, args, 0)?;
        let path = path(rt, state, args, 0)?;
        let mode = bits(rt, args, 1)?;
        let result = state.machine.make_directories(&path, mode);
        done(rt, result, |rt, first| {
            let first = first.and_then(|above| named.ancestors().nth(above));
            first.map_or(Ok(Value::Undefined), |first| {
                name(rt, first.components().as_path().as_os_str())
            })
        })
    });
    define.add("removeDirectory", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        act(rt, state.machine.remove_directory(&path))
    });
    define.add("removeFile", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        act(rt, state.machine.remove_file(&path))
    });
    define.add("removeAll", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        act(rt, state.machine.remove_all(&path))
    });
    define.add("rename", |rt, state, args| {
        let (from, to) = (path(rt, state, args, 0)?, path(rt, state, args, 1)?);
        act(rt, state.machine.rename(&from, &to))
    });
    define.add("link", |rt, state, args| {
        let (from, to) = (path(rt, state, args, 0)?, path(rt, state, args, 1)?);
        act(rt, state.machine.hard_link(&from, &to))
    });
    // `(target, path, directory)`
    define.add("symbolicLink", |rt, state, args| {
        let (target, path) = (plain_path(rt, args, 0)?, path(rt, state, args, 1)?);
        let made = state.machine.symbolic_link(&target, &path, flag(args, 2));
        act(rt, made)
    });
    // `(from, to, exclusive, shared)`
    define.add("copy", |rt, state, args| {
        let (from, to) = (path(rt, state, args, 0)?, path(rt, state, args, 1)?);
        let how = Copy {
            exclusive: flag(args, 2),
            shared: flag(args, 3),
        };
        act(rt, state.machine.copy(&from, &to, how))
    });
    // `(path or number, itself, ...)`: what `chmod`, `chown` and `utimes` do.
    define.add("setRights", |rt, state, args| {
        let change = Change::Rights(bits(rt, args, 2)?);
        apply(rt, state, args, change)
    });
    define.add("setOwner", |rt, state, args| {
        let change = Change::Owner(owner(rt, args, 2)?, owner(rt, args, 3)?);
        apply(rt, state, args, change)
    });
    define.add("setTimes", |rt, state, args| {
        let accessed = rt.to_number(&given(args, 2))?;
        let change = Change::Times(accessed, rt.to_number(&given(args, 3))?);
        apply(rt, state, args, change)
    });
}

fn apply(rt: &mut Runtime, state: &State, args: &[Value], change: Change) -> JsResult<Value> {
    if matches!(args.first(), Some(Value::Number(_))) {
        let number = small(rt, args, 0)?;
        return act(rt, state.machine.change(Subject::Open(number), change));
    }
    let path = path(rt, state, args, 0)?;
    let subject = if flag(args, 1) {
        Subject::Link(&path)
    } else {
        Subject::Path(&path)
    };
    act(rt, state.machine.change(subject, change))
}

/// What concerns open files.
fn define_open(define: &mut Define<'_>) {
    // `(path, flags, mode)`: a number.
    define.add("open", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let flags = Flags(small(rt, args, 1)?);
        let mode = bits(rt, args, 2)?;
        let opened = state.machine.open(&path, flags, mode);
        done(rt, opened, |_, number| Ok(Value::Number(number.into())))
    });
    define.add("close", |rt, state, args| {
        let number = small(rt, args, 0)?;
        act(rt, state.machine.close(number))
    });
    // `(number, exact)`
    define.add("openStat", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let found = state.machine.stat_open(number);
        done(rt, found, |rt, found| Ok(stat(rt, &found, flag(args, 1))))
    });
    // `(number, bytes, offset, length, position)`: how many bytes it read, 0 at the end.
    define.add("read", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let place = position(rt, args, 4)?;
        let into = given(args, 1);
        let size = rt.bytes_of(&into).map_or(0, <[u8]>::len);
        let range = range(rt, args, size)?;
        let read = wait(rt, state, number)?.and_then(|()| {
            let into = rt.bytes_of_mut(&into).and_then(|all| all.get_mut(range));
            let into = into.unwrap_or_default();
            state.machine.read_open(number, into, place)
        });
        done(rt, read, |_, count| Ok(size_value(count)))
    });
    // `(number, bytes, offset, length, position)`: how many bytes it wrote.
    define.add("write", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let place = position(rt, args, 4)?;
        let from = given(args, 1);
        let size = rt.bytes_of(&from).map_or(0, <[u8]>::len);
        let range = range(rt, args, size)?;
        let bytes = rt.bytes_of(&from).and_then(|all| all.get(range));
        let bytes = bytes.unwrap_or_default();
        let written = state.machine.write_open(number, bytes, place);
        done(rt, written, |_, count| Ok(size_value(count)))
    });
    // `(number, dataOnly)`
    define.add("sync", |rt, state, args| {
        let number = small(rt, args, 0)?;
        act(rt, state.machine.sync_open(number, flag(args, 1)))
    });
    // `(number, length)`
    define.add("cut", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let length = u64::try_from(integer(rt, args, 1)?).unwrap_or(0);
        act(rt, state.machine.cut_open(number, length))
    });
    // `(milliseconds)`: waits so long.
    define.add("pause", |rt, state, args| {
        let time = u64::try_from(integer(rt, args, 0)?).unwrap_or(0);
        let mut left = Duration::from_millis(time);
        while !left.is_zero() {
            stop_if_asked(rt, state)?;
            let part = left.min(Duration::from_millis(50));
            state.machine.sleep(part);
            left -= part;
        }
        Ok(Value::Undefined)
    });
}

#[allow(clippy::cast_precision_loss)] // No buffer is that long.
const fn size_value(size: usize) -> Value {
    Value::Number(size as f64)
}

/// Ends the script, as the engine does while it runs, when its time is over or somebody
/// interrupts it.
fn stop_if_asked(rt: &Runtime, state: &State) -> JsResult<()> {
    let is_late = state.deadline.get().is_some_and(|at| Instant::now() >= at);
    if is_late || rt.interrupt_handle().swap(false, Ordering::Relaxed) {
        return Err(Throw::Terminate(Termination::Interrupted));
    }
    Ok(())
}

/// Waits until an open file has something to read, unless the script has to end.
fn wait(rt: &Runtime, state: &State, number: i32) -> JsResult<io::Result<()>> {
    match state.machine.may_wait(number) {
        Ok(true) => {}
        other => return Ok(other.map(drop)),
    }
    loop {
        match state.machine.wait_for(number) {
            Ok(false) => stop_if_asked(rt, state)?,
            other => return Ok(other.map(drop)),
        }
    }
}
