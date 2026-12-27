//! The functions of the host under Node's `fs`.
//!
//! Each is there twice: to be done at once, and in the object `later` with a function in front of
//! its arguments that is told the result, `(error, value)`, from the event loop. Arguments are
//! read and permissions are checked before either starts.
//!
//! They return the negative number of the system's error (`errno`) when something fails, for
//! which `fs.js` makes the exception. What a restricted run may not do throws here.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bmux_js::host::Rooted;
use bmux_js::value::{Termination, Throw};
use bmux_js::{Gc, JsResult, Runtime, Value};

use super::text;
use crate::host::State;
use crate::machine::files::{Change, Copy, Flags, SmallFile, Stat, Subject, error_number};
use crate::machine::tasks::{Reply, Task};
use crate::machine::{Failure, Machine};
use crate::modules::denied;
use crate::works::{Kind, Start};

/// How often what takes long looks whether the script has to end.
const WAIT: Duration = Duration::from_millis(20);

/// What `finish` makes of what was done, or the number of the error.
pub fn done<T>(
    rt: &mut Runtime,
    state: &State,
    result: Result<T, Failure>,
    finish: impl FnOnce(&mut Runtime, &State, T) -> JsResult<Value>,
) -> JsResult<Value> {
    match result {
        Ok(value) => finish(rt, state, value),
        Err(Failure::Denied(why)) => Err(denied(rt, &why)),
        Err(Failure::System(error)) => Ok(Value::Number(error_number(&error).into())),
    }
}

pub fn given(args: &[Value], at: usize) -> Value {
    args.get(at).cloned().unwrap_or_default()
}

pub fn flag(args: &[Value], at: usize) -> bool {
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
pub fn bits(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<u32> {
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
    let first = stat.numbers.iter().map(|&n| i128::from(n));
    if exact {
        let times = stat.times.iter().flat_map(|&(s, n)| [s.into(), n.into()]);
        return numbers(rt, first.chain(times), true);
    }
    #[allow(clippy::cast_precision_loss)] // As in Node.
    let list = {
        let times = stat.times.iter();
        // Milliseconds. (In two steps, the last digits are Node's.)
        #[allow(clippy::suboptimal_flops)]
        let times = times.map(|&(s, n)| s as f64 * 1000.0 + f64::from(n) / 1e6);
        let all = first.map(|n| n as f64).chain(times);
        all.map(Value::Number).collect()
    };
    Value::Object(rt.new_array(list))
}

/// A task, or why there is none.
type Checked<T> = Result<Task<T>, Failure>;

/// Defines functions that take the state.
pub struct Define<'a> {
    rt: &'a mut Runtime,
    state: &'a Rc<State>,
    object: Gc,
    later: Gc,
}

impl Define<'_> {
    /// An object with the functions that `define` defines.
    pub fn object(
        rt: &mut Runtime,
        state: &Rc<State>,
        define: impl FnOnce(&mut Define<'_>),
    ) -> Value {
        let object = rt.new_object();
        let rooted = rt.root_table().root(Value::Object(object));
        let later = rt.new_object();
        let key = rt.key("later");
        // A plain new property of a plain object: it cannot fail.
        let _ = rt.create_data_property(object, key, Value::Object(later));
        define(&mut Define {
            rt,
            state,
            object,
            later,
        });
        rooted.value()
    }

    /// Defines a function that is done at once.
    pub fn now(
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

    /// Defines the `later` form of a function: `prepare` checks everything and gives the task,
    /// and what makes a value of its result.
    pub fn later<T: Send + 'static, F>(
        &mut self,
        name: &str,
        prepare: impl Fn(&mut Runtime, &State, &[Value]) -> JsResult<(Checked<T>, F)> + 'static,
    ) where
        F: FnOnce(&mut Runtime, &State, T) -> JsResult<Value> + 'static,
    {
        self.later_holding(name, move |rt, state, args| {
            let (task, finish) = prepare(rt, state, args)?;
            Ok((task.map(Start::from), finish))
        });
    }

    /// [`Self::later`] for what holds bytes.
    pub fn later_holding<T: Send + 'static, F>(
        &mut self,
        name: &str,
        prepare: impl Fn(&mut Runtime, &State, &[Value]) -> JsResult<(Result<Start<T>, Failure>, F)>
        + 'static,
    ) where
        F: FnOnce(&mut Runtime, &State, T) -> JsResult<Value> + 'static,
    {
        let state = Rc::clone(self.state);
        self.rt
            .define_function(self.later, name, 0, move |rt, _, args| {
                let tell = rt.root_table().root(given(args, 0));
                let args = args.get(1..).unwrap_or_default();
                let (start, finish) = prepare(rt, &state, args)?;
                let id = state.works.start(rt, tell, start, |rt, state, result| {
                    done(rt, state, result, finish)
                });
                Ok(number_of(id))
            });
    }

    /// Defines the `later` form of a function that is done by no thread of the pool: `prepare`
    /// checks everything and gives what begins it.
    pub fn elsewhere<T: Send + 'static, B: FnOnce(Reply<T>)>(
        &mut self,
        name: &str,
        prepare: impl for<'a> Fn(&mut Runtime, &'a State, &[Value]) -> JsResult<Result<B, Failure>>
        + 'static,
        finish: fn(&mut Runtime, &State, T) -> JsResult<Value>,
    ) {
        let state = Rc::clone(self.state);
        self.rt
            .define_function(self.later, name, 0, move |rt, _, args| {
                let tell = rt.root_table().root(given(args, 0));
                let args = args.get(1..).unwrap_or_default();
                let begin = prepare(rt, &state, args)?;
                let id = state
                    .works
                    .expect(rt, tell, begin, move |rt, state, result| {
                        done(rt, state, result, finish)
                    });
                Ok(number_of(id))
            });
    }

    /// Defines both, for what computes for long: at once, it still ends when the script has to.
    /// `prepare` says how many bytes it takes, too.
    pub fn add_long<T: Send + 'static, F>(
        &mut self,
        name: &str,
        prepare: impl Fn(&mut Runtime, &[Value]) -> JsResult<(usize, Task<T>, F)> + 'static,
    ) where
        F: FnOnce(&mut Runtime, &State, T) -> JsResult<Value> + 'static,
    {
        let prepare = Rc::new(prepare);
        let same = Rc::clone(&prepare);
        self.now(name, move |rt, state, args| {
            let (_, task, finish) = same(rt, args)?;
            let mut running = task.aside();
            let result = loop {
                match running.wait(WAIT) {
                    Ok(result) => break result.map_err(Failure::from),
                    Err(same) => running = same,
                }
                stop_if_asked(rt, state)?;
            };
            done(rt, state, result, finish)
        });
        self.later_holding(name, move |rt, _, args| {
            let (weight, task, finish) = prepare(rt, args)?;
            let start = Start::holding(weight, Kind::Computing, move |_| task);
            Ok((Ok(start), finish))
        });
    }

    /// Defines both.
    fn add<T: Send + 'static, F>(
        &mut self,
        name: &str,
        prepare: impl Fn(&mut Runtime, &State, &[Value]) -> JsResult<(Checked<T>, F)> + 'static,
    ) where
        F: FnOnce(&mut Runtime, &State, T) -> JsResult<Value> + 'static,
    {
        let prepare = Rc::new(prepare);
        let same = Rc::clone(&prepare);
        self.now(name, move |rt, state, args| {
            let (task, finish) = same(rt, state, args)?;
            let result = task.and_then(|task| Ok(task.now()?));
            done(rt, state, result, finish)
        });
        self.later(name, move |rt, state, args| prepare(rt, state, args));
    }
}

/// A task and what makes a value of its result, for [`Define::add`].
#[allow(clippy::unnecessary_wraps)] // What `prepare` returns.
pub fn then<T, E: Into<Failure>, F>(
    task: Result<Task<T>, E>,
    finish: F,
) -> JsResult<(Checked<T>, F)>
where
    F: FnOnce(&mut Runtime, &State, T) -> JsResult<Value> + 'static,
{
    Ok((task.map_err(Into::into), finish))
}

/// For what has no result.
#[allow(clippy::unnecessary_wraps)] // As what has one.
pub const fn nothing(_rt: &mut Runtime, _state: &State, (): ()) -> JsResult<Value> {
    Ok(Value::Undefined)
}

/// Hearing of changes.
fn define_watching(define: &mut Define<'_>) {
    define.now("watchesTrees", |_, state, _| {
        Ok(Value::Bool(state.machine.watches_trees()))
    });
    // `(path, whole, tell)`: a number for the others. `tell(undefined, changes)` hears of whether
    // a content changed and of the name, in turn.
    define.now("watch", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let tell = rt.root_table().root(given(args, 2));
        let (id, signal) = state.works.signal();
        let watch = state
            .machine
            .watch(&path, flag(args, 1), move || signal.send());
        done(rt, state, watch, |rt, state, watch| {
            state.works.last(rt, id, tell, move |rt| {
                let roots = rt.root_table();
                let mut all = Vec::new();
                for change in watch.changes().take() {
                    all.push(roots.root(Value::Bool(change.is_content)));
                    let name = change.name.map(|file| name(rt, &file)).transpose()?;
                    all.push(roots.root(name.unwrap_or(Value::Null)));
                }
                let all = all.iter().map(Rooted::value).collect();
                Ok(Value::Object(rt.new_array(all)))
            });
            Ok(number_of(id))
        })
    });
    define.now("unwatch", |rt, state, args| {
        state.works.end_lasting(u64::from(bits(rt, args, 0)?));
        Ok(Value::Undefined)
    });
    // `(number, whether the program goes on for it)`
    define.now("keepWatching", |rt, state, args| {
        let id = u64::from(bits(rt, args, 0)?);
        state.works.keep_lasting(id, flag(args, 1));
        Ok(Value::Undefined)
    });
}

/// The number of some work, for scripts.
#[allow(clippy::cast_precision_loss)] // Far fewer than what a number can hold.
pub const fn number_of(id: u64) -> Value {
    Value::Number(id as f64)
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define_looking(define);
        define_changing(define);
        define_open(define);
        define_watching(define);
        define_works(define);
    })
}

/// What only looks.
fn define_looking(define: &mut Define<'_>) {
    // `(path, itself, exact)`
    define.add("stat", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let exact = flag(args, 2);
        then(
            state.machine.stat(&path, flag(args, 1)),
            move |rt, _, found| Ok(stat(rt, &found, exact)),
        )
    });
    // `(path, mode)`
    define.add("access", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let mode = bits(rt, args, 1)?;
        then(state.machine.access(&path, mode), nothing)
    });
    // `(path)`: names and types in turn.
    define.add("list", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        then(state.machine.list(&path), |rt, _, found| names(rt, found))
    });
    define.add("readLink", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        then(state.machine.read_link(&path), |rt, _, found| {
            name(rt, &found)
        })
    });
    define.add("realPath", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        then(state.machine.real_path(&path), |rt, _, found| {
            name(rt, found.as_os_str())
        })
    });
    // `(path, exact)`
    define.add("space", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let exact = flag(args, 1);
        then(state.machine.space(&path), move |rt, _, found| {
            Ok(numbers(rt, found.map(i128::from), exact))
        })
    });
}

fn names(rt: &mut Runtime, found: Vec<(OsString, u8)>) -> JsResult<Value> {
    let roots = rt.root_table();
    let mut all = Vec::with_capacity(found.len() * 2);
    for (file, kind) in found {
        let file = name(rt, &file)?;
        all.push(roots.root(file));
        all.push(roots.root(Value::from(u32::from(kind))));
    }
    let all = all.iter().map(Rooted::value).collect();
    Ok(Value::Object(rt.new_array(all)))
}

/// What changes things by their paths.
fn define_changing(define: &mut Define<'_>) {
    // `(path, mode)`
    define.add("makeDirectory", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let mode = bits(rt, args, 1)?;
        then(state.machine.make_directory(&path, mode), nothing)
    });
    // `(path, mode)`: the first directory it made, as it was named.
    define.add("makeDirectories", |rt, state, args| {
        let named = plain_path(rt, args, 0)?;
        let path = path(rt, state, args, 0)?;
        let mode = bits(rt, args, 1)?;
        let task = state.machine.make_directories(&path, mode);
        then(task, move |rt, _, first| {
            let first = first.and_then(|above| named.ancestors().nth(above));
            first.map_or(Ok(Value::Undefined), |first| {
                name(rt, first.components().as_path().as_os_str())
            })
        })
    });
    define.add("removeDirectory", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        then(state.machine.remove_directory(&path), nothing)
    });
    define.add("removeFile", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        then(state.machine.remove_file(&path), nothing)
    });
    define.add("removeAll", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        then(state.machine.remove_all(&path), nothing)
    });
    define.add("rename", |rt, state, args| {
        let (from, to) = (path(rt, state, args, 0)?, path(rt, state, args, 1)?);
        then(state.machine.rename(&from, &to), nothing)
    });
    define.add("link", |rt, state, args| {
        let (from, to) = (path(rt, state, args, 0)?, path(rt, state, args, 1)?);
        then(state.machine.hard_link(&from, &to), nothing)
    });
    // `(target, path, directory)`
    define.add("symbolicLink", |rt, state, args| {
        let (target, path) = (plain_path(rt, args, 0)?, path(rt, state, args, 1)?);
        let made = state.machine.symbolic_link(&target, &path, flag(args, 2));
        then(made, nothing)
    });
    // `(from, to, exclusive, shared)`
    define.add("copy", |rt, state, args| {
        let (from, to) = (path(rt, state, args, 0)?, path(rt, state, args, 1)?);
        let how = Copy {
            exclusive: flag(args, 2),
            shared: flag(args, 3),
        };
        then(state.machine.copy(&from, &to, how), nothing)
    });
    // `(path or number, itself, ...)`: what `chmod`, `chown` and `utimes` do.
    define.add("setRights", |rt, state, args| {
        let change = Change::Rights(bits(rt, args, 2)?);
        then(apply(rt, state, args, change)?, nothing)
    });
    define.add("setOwner", |rt, state, args| {
        let change = Change::Owner(owner(rt, args, 2)?, owner(rt, args, 3)?);
        then(apply(rt, state, args, change)?, nothing)
    });
    define.add("setTimes", |rt, state, args| {
        let accessed = rt.to_number(&given(args, 2))?;
        let change = Change::Times(accessed, rt.to_number(&given(args, 3))?);
        then(apply(rt, state, args, change)?, nothing)
    });
}

fn apply(rt: &mut Runtime, state: &State, args: &[Value], change: Change) -> JsResult<Checked<()>> {
    if matches!(args.first(), Some(Value::Number(_))) {
        let number = small(rt, args, 0)?;
        return Ok(state.machine.change(Subject::Open(number), change));
    }
    let path = path(rt, state, args, 0)?;
    let subject = if flag(args, 1) {
        Subject::Link(&path)
    } else {
        Subject::Path(&path)
    };
    Ok(state.machine.change(subject, change))
}

/// What concerns open files.
fn define_open(define: &mut Define<'_>) {
    // `(path, flags, mode)`: a number.
    define.add("open", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let flags = Flags(small(rt, args, 1)?);
        let mode = bits(rt, args, 2)?;
        then(state.machine.open(&path, flags, mode), |_, state, open| {
            Ok(Value::Number(state.machine.keep(open).into()))
        })
    });
    // `(path, flags, into)`: reads a small file at once, and gives how many bytes it has; for any
    // other, an array with the number of the file, which is open.
    define.now("readSmall", |rt, state, args| {
        let path = path(rt, state, args, 0)?;
        let flags = Flags(small(rt, args, 1)?);
        let into = given(args, 2);
        let into = rt.bytes_of_mut(&into).unwrap_or_default();
        let found = state.machine.read_small(&path, flags, into);
        done(rt, state, found, |rt, _, found| {
            Ok(match found {
                SmallFile::Read(count) => size_value(count),
                SmallFile::Open(number) => Value::Object(rt.new_array(vec![number.into()])),
            })
        })
    });
    define.add("close", |rt, state, args| {
        let number = small(rt, args, 0)?;
        then(state.machine.close(number), nothing)
    });
    // `(number, exact)`
    define.add("openStat", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let exact = flag(args, 1);
        then(state.machine.stat_open(number), move |rt, _, found| {
            Ok(stat(rt, &found, exact))
        })
    });
    // `(number, dataOnly)`
    define.add("sync", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let task = state.machine.sync_open(number, flag(args, 1));
        then(task, nothing)
    });
    // `(number, length)`
    define.add("cut", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let length = u64::try_from(integer(rt, args, 1)?).unwrap_or(0);
        let task = state.machine.cut_open(number, length);
        then(task, nothing)
    });
    define_reading(define);
    // `(milliseconds)`: waits so long.
    define.now("pause", |rt, state, args| {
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

/// What goes on with work that was started, by its number.
fn define_works(define: &mut Define<'_>) {
    define.now("keepWork", |rt, state, args| {
        let id = u64::from(bits(rt, args, 0)?);
        state.works.keep(id, flag(args, 1));
        Ok(Value::Undefined)
    });
    define.now("quitWork", |rt, state, args| {
        state.works.quit(u64::from(bits(rt, args, 0)?));
        Ok(Value::Undefined)
    });
}

/// Reading and writing: at once without a copy of the bytes, later with one.
fn define_reading(define: &mut Define<'_>) {
    // `(number, bytes, offset, length, position)`: how many bytes it read, 0 at the end.
    define.now("read", |rt, state, args| {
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
        let read = read.map_err(Into::into);
        done(rt, state, read, |_, _, count| Ok(size_value(count)))
    });
    define.later_holding("read", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let place = position(rt, args, 4)?;
        let into = rt.root_table().root(given(args, 1));
        let size = rt.bytes_of(&into.value()).map_or(0, <[u8]>::len);
        let range = range(rt, args, size)?;
        let quit = Arc::<AtomicBool>::default();
        let until = Arc::clone(&quit);
        let start = state
            .machine
            .read_open_later(number, range.len(), place, until);
        let start = start
            .map(|(weight, task)| Start::holding(weight, Kind::Files, move |_| task).until(quit));
        let finish = move |rt: &mut Runtime, _: &State, bytes: Vec<u8>| {
            // Its buffer may have been given away or cut meanwhile.
            let into = into.value();
            let into = rt.bytes_of_mut(&into);
            let into = into.and_then(|all| all.get_mut(range.start..range.start + bytes.len()));
            if let Some(into) = into {
                into.copy_from_slice(&bytes);
            }
            Ok(size_value(bytes.len()))
        };
        Ok((start.map_err(Into::into), finish))
    });
    // `(number, bytes, offset, length, position)`: how many bytes it wrote.
    define.now("write", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let place = position(rt, args, 4)?;
        let from = given(args, 1);
        let size = rt.bytes_of(&from).map_or(0, <[u8]>::len);
        let range = range(rt, args, size)?;
        let bytes = rt.bytes_of(&from).and_then(|all| all.get(range));
        let bytes = bytes.unwrap_or_default();
        let written = state.machine.write_open(number, bytes, place);
        let written = written.map_err(Into::into);
        done(rt, state, written, |_, _, count| Ok(size_value(count)))
    });
    define.later_holding("write", |rt, state, args| {
        let number = small(rt, args, 0)?;
        let place = position(rt, args, 4)?;
        let from = given(args, 1);
        let size = rt.bytes_of(&from).map_or(0, <[u8]>::len);
        let range = range(rt, args, size)?;
        let finish = |_: &mut Runtime, _: &State, count| Ok(size_value(count));
        if Machine::is_written_at_once(number, place) {
            let bytes = rt.bytes_of(&from).and_then(|all| all.get(range));
            let written = state
                .machine
                .write_open(number, bytes.unwrap_or_default(), None);
            return Ok((Ok(Task::ready(written).into()), finish));
        }
        let from = rt.root_table().root(from);
        let kind = if state.machine.may_wait(number).unwrap_or(false) {
            Kind::Pipes
        } else {
            Kind::Files
        };
        let start = state.machine.write_open_later(number, place).map(|task| {
            Start::holding(range.len(), kind, move |rt| {
                // Its buffer may have been given away or cut meanwhile.
                let from = from.value();
                let bytes = rt.bytes_of(&from).and_then(|all| all.get(range));
                task(bytes.unwrap_or_default().to_vec())
            })
        });
        Ok((start.map_err(Into::into), finish))
    });
}

#[allow(clippy::cast_precision_loss)] // No buffer is that long.
const fn size_value(size: usize) -> Value {
    Value::Number(size as f64)
}

/// Ends the script, as the engine does while it runs, when its time is over or somebody
/// interrupts it.
pub fn stop_if_asked(rt: &Runtime, state: &State) -> JsResult<()> {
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
