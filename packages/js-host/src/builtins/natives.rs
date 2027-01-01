//! The functions of the host under Node's `process`, `os` and `module`.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use bmux_js::host::Rooted;
use bmux_js::module::ModuleFailure;
use bmux_js::{Gc, JsResult, Runtime, Value};
use bmux_js_resolve::{FileKind, NAMES, Resolved, WITH_SCHEME, parse_json, shown, url_to_path};
use switchy_url::Url;

use super::text;
use crate::access::Need;
use crate::commonjs::quoted;
use crate::context::Numbers;
use crate::host::State;
use crate::machine::{self, Failure};
use crate::modules::{denied, exception};
use crate::source_maps::{Map, Support};
use crate::typescript::Code;

fn list(rt: &mut Runtime, values: Vec<Value>) -> Value {
    Value::Object(rt.new_array(values))
}

#[allow(clippy::cast_precision_loss)] // Sizes and times are far below 2^53.
const fn number(value: u64) -> Value {
    Value::Number(value as f64)
}

fn async_ids(rt: &mut Runtime, numbers: Numbers) -> Value {
    list(rt, vec![number(numbers.own), number(numbers.trigger)])
}

fn optional(rt: &mut Runtime, text: Option<&str>) -> Value {
    text.map_or(Value::Undefined, |text| rt.string_value(text))
}

/// A number that was checked.
fn integer(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<i32>> {
    match args.get(at) {
        None | Some(Value::Undefined) => Ok(None),
        Some(value) => rt.to_int32(value).map(Some),
    }
}

pub fn define(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // The object `async_hooks` keeps the stores in, and another in its place.
    rt.define_function(
        natives,
        "asyncContext",
        0,
        |rt, _, _| Ok(rt.async_context()),
    );
    rt.define_function(natives, "enterAsyncContext", 1, |rt, _, args| {
        Ok(rt.set_async_context(args.first().unwrap_or(&Value::Undefined)))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "console", 0, move |_, _, _| {
        let console = own.global_console.borrow();
        Ok(console.as_ref().map(Rooted::value).unwrap_or_default())
    });
    // Numbers for `async_hooks`, as `[own, trigger]`: those of what runs, of something new, and to
    // be those of what runs.
    let own = Rc::clone(state);
    rt.define_function(natives, "asyncIds", 0, move |rt, _, _| {
        Ok(async_ids(rt, own.works.ids.now()))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "nextAsyncIds", 0, move |rt, _, _| {
        Ok(async_ids(rt, own.works.ids.next()))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "enterAsyncIds", 2, move |_, _, args| {
        let number = |at: usize| match args.get(at) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
            Some(Value::Number(number)) => *number as u64,
            _ => 0,
        };
        own.works.ids.enter(Numbers {
            own: number(0),
            trigger: number(1),
        });
        Ok(Value::Undefined)
    });
    let is_node = Value::Bool(state.threads.like.reads_node_options);
    let key = rt.key("isNode");
    let _ = rt.create_data_property(natives, key, is_node);
    for (name, value) in [
        ("version", env!("CARGO_PKG_VERSION")),
        ("unicode", bmux_js::UNICODE_VERSION),
    ] {
        let value = rt.string_value(value);
        let key = rt.key(name);
        // A plain new property of a plain object: it cannot fail.
        let _ = rt.create_data_property(natives, key, value);
    }
    let own = Rc::clone(state);
    rt.define_function(natives, "execPath", 0, move |rt, _, _| {
        Ok(rt.string_value(own.program.path()))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "isOwn", 1, move |rt, _, args| {
        let file = text(rt, args, 0)?;
        Ok(Value::Bool(own.program.is_own(&file)))
    });
    // `(file)`: the argument that has to come first for it to run a script, if one has to.
    let own = Rc::clone(state);
    rt.define_function(natives, "commandOf", 1, move |rt, _, args| {
        let file = text(rt, args, 0)?;
        Ok(optional(rt, own.program.command_of(&file)))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "conditions", 0, move |rt, _, _| {
        let all = &own.threads.like.conditions;
        let all = all.iter().map(|one| rt.string_value(one)).collect();
        Ok(list(rt, all))
    });
    let key = rt.key("startsWithSourceMaps");
    let starts = Value::Bool(state.threads.like.source_maps);
    let _ = rt.create_data_property(natives, key, starts);
    // `(count)`: the function, script, line and column of each of the innermost calls, in turn.
    rt.define_function(natives, "callSites", 1, |rt, _, args| {
        let count = integer(rt, args, 0)?.unwrap_or_default();
        let calls = rt.running_calls(usize::try_from(count).unwrap_or_default())?;
        let mut all = Vec::with_capacity(calls.len() * 4);
        for call in calls {
            all.push(rt.string_value(&call.function));
            all.push(rt.string_value(&call.script));
            all.extend([call.line, call.column].map(|at| Value::Number(at.into())));
        }
        Ok(list(rt, all))
    });
    // Whether this program was started with a channel.
    let own = Rc::clone(state);
    rt.define_function(natives, "isForked", 0, move |_, _, _| {
        Ok(Value::Bool(own.channel.borrow().is_some()))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "evaluatedCode", 0, move |rt, _, _| {
        Ok(optional(rt, own.evaluated_code.borrow().as_deref()))
    });
    define_machine(rt, state, natives);
    define_process(rt, state, natives);
    define_signals(rt, state, natives);
    define_modules(rt, state, natives);
    crate::hooks::define(rt, state, natives);
}

/// Facts of the machine.
fn define_machine(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    rt.define_function(natives, "machineMemory", 0, |rt, _, _| {
        let memory = machine::memory();
        Ok(list(rt, vec![number(memory.total), number(memory.free)]))
    });
    rt.define_function(natives, "machineUptime", 0, |_, _, _| {
        Ok(number(machine::uptime()))
    });
    rt.define_function(natives, "machineNames", 0, |rt, _, _| {
        let names = machine::names();
        let names = [
            &names.system,
            &names.release,
            &names.version,
            &names.machine,
            &names.host,
        ]
        .map(|name| rt.string_value(name));
        Ok(list(rt, names.into()))
    });
    rt.define_function(natives, "load", 0, |rt, _, _| {
        Ok(list(rt, machine::load().map(Value::Number).into()))
    });
    rt.define_function(natives, "parallelism", 0, |_, _, _| {
        let count = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Ok(number(count as u64))
    });
    rt.define_function(natives, "cpus", 0, |rt, _, _| {
        let roots = rt.root_table();
        let mut all = Vec::new();
        for cpu in machine::cpus() {
            let mut one = vec![rt.string_value(&cpu.model), number(cpu.speed)];
            one.extend(cpu.times.map(Value::Number));
            let one = list(rt, one);
            all.push(roots.root(one));
        }
        let all = all.iter().map(Rooted::value).collect();
        Ok(list(rt, all))
    });
    rt.define_function(natives, "addresses", 0, |rt, _, _| {
        let roots = rt.root_table();
        let mut all = Vec::new();
        for one in machine::addresses() {
            let one = vec![
                rt.string_value(&one.interface),
                rt.string_value(&one.ip.to_string()),
                Value::from(u32::from(one.prefix)),
                rt.string_value(&one.mac),
                Value::Bool(one.ip.is_loopback()),
            ];
            let one = list(rt, one);
            all.push(roots.root(one));
        }
        let all = all.iter().map(Rooted::value).collect();
        Ok(list(rt, all))
    });
    rt.define_function(natives, "user", 0, |rt, _, _| {
        let user = machine::user();
        let parts = [&user.name, &user.home, &user.shell].map(|part| optional(rt, part.as_deref()));
        Ok(list(rt, parts.into()))
    });
    // `(pid, priority)`: `[error, priority]`.
    let own = Rc::clone(state);
    rt.define_function(natives, "priority", 2, move |rt, _, args| {
        let pid = integer(rt, args, 0)?.unwrap_or(0);
        let result = match integer(rt, args, 1)? {
            None => own.machine.priority(pid),
            Some(wanted) => own
                .machine
                .set_priority(pid, wanted)
                .map_err(|why| denied(rt, &why))?,
        };
        let (error, priority) = match result {
            Ok(priority) => (0, priority),
            Err(error) => (error, 0),
        };
        let parts = vec![
            Value::Number(f64::from(error)),
            Value::Number(f64::from(priority)),
        ];
        Ok(list(rt, parts))
    });
}

/// What the script may do, and how others are restricted as it is.
fn define_permissions(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // `(scope, path)` of `process.permission.has`; without arguments, whether anything is
    // restricted.
    let own = Rc::clone(state);
    rt.define_function(natives, "permits", 2, move |rt, _, args| {
        if args.is_empty() {
            return Ok(Value::Bool(!own.machine.is_restricted()));
        }
        let needs: &[Need] = match text(rt, args, 0)?.as_str() {
            "fs" => &[Need::Read, Need::Write],
            "fs.read" => &[Need::Read],
            "fs.write" => &[Need::Write],
            "net" => &[Need::Network],
            "listen" => &[Need::Listen],
            "child" => &[Need::ChildProcess],
            "worker" => &[Need::Worker],
            _ => return Ok(Value::Bool(false)),
        };
        let path = match args.get(1) {
            None | Some(Value::Undefined) => None,
            Some(_) => Some(PathBuf::from(text(rt, args, 1)?)),
        };
        let permits = |need: &Need| own.machine.permits(*need, path.as_deref());
        Ok(Value::Bool(needs.iter().all(permits)))
    });
    // The options for programs that a restricted run starts: Node's, and those of its own.
    let own = Rc::clone(state);
    rt.define_function(natives, "restrictions", 0, move |rt, _, _| {
        let Some(both) = own.machine.restrictions() else {
            return Ok(Value::Undefined);
        };
        let both = both.map(|text| rt.string_value(&text));
        Ok(list(rt, both.into()))
    });
}

/// What the process used, and what it is made of.
fn define_measures(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // `[user, system]` of this thread, in microseconds.
    rt.define_function(natives, "threadTimes", 0, |rt, _, _| {
        Ok(list(rt, machine::thread_times().map(number).into()))
    });
    // The numbers of `process.resourceUsage` that are counted, in its order.
    rt.define_function(natives, "usage", 0, |rt, _, _| {
        let used = machine::usage();
        let numbers = [
            used.user,
            used.system,
            used.memory,
            used.minor_faults,
            used.major_faults,
            used.swaps,
            used.reads,
            used.writes,
            used.sent,
            used.received,
            used.signals,
            used.voluntary_switches,
            used.involuntary_switches,
        ];
        Ok(list(rt, numbers.map(number).into()))
    });
    rt.define_function(natives, "libcVersion", 0, |rt, _, _| {
        Ok(optional(rt, machine::libc_version().as_deref()))
    });
    // The files of shared libraries, if that is known. They tell of directories: a restricted
    // run may only ask if it may read everything.
    let own = Rc::clone(state);
    rt.define_function(natives, "sharedObjects", 0, move |rt, _, _| {
        if !own.machine.permits(Need::Read, None) {
            return Ok(Value::Undefined);
        }
        let Some(files) = machine::shared_objects() else {
            return Ok(Value::Undefined);
        };
        let files = files.iter().map(|file| rt.string_value(file)).collect();
        Ok(list(rt, files))
    });
    // When the program could run, and when its event loop began and ended, in milliseconds; -1
    // before.
    let own = Rc::clone(state);
    rt.define_function(natives, "startTimes", 0, move |rt, _, _| {
        let times = [
            Some(own.ready.get()),
            own.loop_start.get(),
            own.loop_exit.get(),
        ];
        let shown = |time: Option<Duration>| time.map_or(-1.0, |time| time.as_secs_f64() * 1000.0);
        Ok(list(
            rt,
            times.map(|time| Value::Number(shown(time))).into(),
        ))
    });
    // When the event loop began and how long it waited, in milliseconds; nothing before.
    let own = Rc::clone(state);
    rt.define_function(natives, "loopTimes", 0, move |rt, _, _| {
        let Some(start) = own.loop_start.get() else {
            return Ok(Value::Undefined);
        };
        let times = [start, own.loop_idle.get(), own.machine.elapsed()];
        let times = times.map(|time| Value::Number(time.as_secs_f64() * 1000.0));
        Ok(list(rt, times.into()))
    });
    // Whether a text is a script, which may await.
    rt.define_function(natives, "isInput", 1, |rt, _, args| {
        let source = text(rt, args, 0)?;
        Ok(Value::Bool(rt.check_input(&source, true).is_ok()))
    });
}

/// What concerns the process.
fn define_process(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    rt.define_function(natives, "id", 1, |rt, _, args| {
        let which = text(rt, args, 0)?;
        Ok(machine::id(&which).map_or(Value::Undefined, Value::from))
    });
    rt.define_function(natives, "groups", 0, |rt, _, _| {
        let groups = machine::groups().into_iter().map(Value::from).collect();
        Ok(list(rt, groups))
    });
    rt.define_function(natives, "umask", 1, |rt, _, args| {
        let mask = integer(rt, args, 0)?.map(i32::cast_unsigned);
        Ok(Value::from(machine::umask(mask)))
    });
    rt.define_function(natives, "memoryUsage", 0, |rt, _, _| {
        let used = rt.memory_in_use() as u64;
        // What is reserved, in whole megabytes.
        let held = used.next_multiple_of(1 << 20);
        let parts = vec![number(machine::resident()), number(held), number(used)];
        Ok(list(rt, parts))
    });
    // Whether another thread started this one.
    let own = Rc::clone(state);
    rt.define_function(natives, "isWorker", 0, move |_, _, _| {
        Ok(Value::Bool(own.threads.worker.is_some()))
    });
    // The most that scripts may hold: all there is, without a limit.
    let own = Rc::clone(state);
    rt.define_function(natives, "memoryLimit", 0, move |_, _, _| {
        let limit = own.heap_bytes.map(|bytes| bytes as u64);
        Ok(number(limit.unwrap_or_else(|| machine::memory().total)))
    });
    // `(pid, signal)`: 0 or the number of the error.
    let own = Rc::clone(state);
    rt.define_function(natives, "kill", 2, move |rt, _, args| {
        let pid = integer(rt, args, 0)?.unwrap_or(0);
        let signal = integer(rt, args, 1)?.unwrap_or(0);
        // It may be the end.
        if signal != 0 && u32::try_from(pid) == Ok(std::process::id()) {
            own.write_coverage(rt);
        }
        let sent = own.machine.kill(pid, signal);
        let error = sent.map_err(|why| denied(rt, &why))?.err().unwrap_or(0);
        Ok(Value::Number(f64::from(error)))
    });
    define_coverage(rt, state, natives);
    define_source_maps(rt, state, natives);
    define_permissions(rt, state, natives);
    define_measures(rt, state, natives);
    let clock = Rc::clone(state);
    rt.define_function(natives, "elapsed", 0, move |rt, _, _| {
        let time = clock.machine.elapsed();
        let parts = vec![number(time.as_secs()), Value::from(time.subsec_nanos())];
        Ok(list(rt, parts))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "chdir", 1, move |rt, _, args| {
        let path = text(rt, args, 0)?;
        let path = Path::new(&path);
        let kind = own.machine.kind(path).map_err(|why| denied(rt, &why))?;
        if kind != Some(FileKind::Directory) {
            return Ok(Value::Bool(false));
        }
        let Ok(path) = own.machine.canonicalize(path) else {
            return Ok(Value::Bool(false));
        };
        *own.current.borrow_mut() = path;
        Ok(Value::Bool(true))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "hooks", 1, move |rt, _, args| {
        let hooks = args.first().cloned().unwrap_or_default();
        *own.hooks.borrow_mut() = Some(rt.root_table().root(hooks));
        Ok(Value::Undefined)
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "readText", 1, move |rt, _, args| {
        let path = text(rt, args, 0)?;
        match own.machine.read(Path::new(&path)) {
            Ok(text) => Ok(rt.string_value(&text)),
            Err(Failure::Denied(why)) => Err(denied(rt, &why)),
            Err(Failure::System(error)) => {
                let error = rt.new_error("Error", &format!("Cannot read '{path}': {error}"));
                Err(bmux_js::value::Throw::Value(error))
            }
        }
    });
}

/// What `internal/source-maps.js` needs (see [`crate::source_maps`]).
fn define_source_maps(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // `(json)`: of each entry its line and column, and the number of its source, the line and
    // column there and the number of its name, -1 for none; the sources; the names.
    rt.define_function(natives, "readSourceMap", 1, |rt, _, args| {
        const NONE: Value = Value::Number(-1.0);
        let json = text(rt, args, 0)?;
        let map = parse_json(&json).map_or_else(|_| Map::default(), |json| Map::read(&json));
        let index = |n: Option<usize>| n.map_or(NONE, |n| number(n as u64));
        let mut entries = Vec::with_capacity(map.entries.len() * 6);
        for entry in &map.entries {
            let from = entry.from.as_ref();
            entries.extend([
                Value::from(entry.line),
                Value::from(entry.column),
                index(from.map(|from| from.source)),
                from.map_or(NONE, |from| Value::from(from.line)),
                from.map_or(NONE, |from| Value::from(from.column)),
                index(from.and_then(|from| from.name)),
            ]);
        }
        let entries = list(rt, entries);
        let sources = map.sources.iter().map(Option::as_ref);
        let sources = sources
            .map(|source| source.map_or(Value::Null, |source| rt.string_value(source)))
            .collect();
        let sources = list(rt, sources);
        let names = map.names.iter().map(|name| rt.string_value(name)).collect();
        let names = list(rt, names);
        Ok(list(rt, vec![entries, sources, names]))
    });
    // `(name)`: the map of the script as JSON, and the lengths of the lines of that.
    let own = Rc::clone(state);
    rt.define_function(natives, "foundSourceMap", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let Some(found) = own.known_source_map(&name) else {
            return Ok(Value::Undefined);
        };
        let json = rt.string_value(&found.json.to_string());
        let lengths = found.lengths.iter().map(|length| number(*length as u64));
        let lengths = list(rt, lengths.collect());
        Ok(list(rt, vec![json, lengths]))
    });
    // `(isOn, nodeModules, generatedCode)`, for what is loaded from now on.
    let own = Rc::clone(state);
    rt.define_function(natives, "supportSourceMaps", 3, move |_, _, args| {
        let is = |at| matches!(args.get(at), Some(Value::Bool(true)));
        own.source_maps.support.set(Support {
            is_on: is(0),
            node_modules: is(1),
            generated_code: is(2),
        });
        Ok(Value::Undefined)
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "sourceMapsSupport", 0, move |rt, _, _| {
        let support = own.source_maps.support.get();
        let all = [support.is_on, support.node_modules, support.generated_code];
        Ok(list(rt, all.map(Value::Bool).to_vec()))
    });
}

/// What tells which code ran (see [`crate::coverage`]).
fn define_coverage(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    let own = Rc::clone(state);
    rt.define_function(natives, "takeCoverage", 0, move |rt, _, _| {
        own.write_coverage(rt);
        Ok(Value::Undefined)
    });
    // Where the counts go, if they are written.
    let own = Rc::clone(state);
    rt.define_function(natives, "coverageDirectory", 0, move |rt, _, _| {
        let directory = own.counting.directory();
        Ok(directory.map_or(Value::Undefined, |path| {
            rt.string_value(&path.to_string_lossy())
        }))
    });
    // From now on, for a session of `inspector`.
    let own = Rc::clone(state);
    rt.define_function(natives, "startCounts", 0, move |rt, _, _| {
        own.start_counts(rt);
        Ok(Value::Undefined)
    });
    // The counts since the last time, as in a file.
    let own = Rc::clone(state);
    rt.define_function(natives, "takeCounts", 0, move |rt, _, _| {
        let text = own.take_counts(rt);
        Ok(rt.string_value(&text))
    });
    // `(directory)`: from now on, for what is loaded from now on.
    let own = Rc::clone(state);
    rt.define_function(natives, "startCoverage", 1, move |rt, _, args| {
        let directory = text(rt, args, 0)?;
        own.counting.start(rt, directory.into());
        Ok(Value::Undefined)
    });
    // `(whether)`: leaves out what is loaded from now on.
    let own = Rc::clone(state);
    rt.define_function(natives, "pauseCoverage", 1, move |_, _, args| {
        own.counting
            .pause(matches!(args.first(), Some(Value::Bool(true))));
        Ok(Value::Undefined)
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "stopCoverage", 0, move |_, _, _| {
        own.counting.stop();
        Ok(Value::Undefined)
    });
}

/// The signals that `process` listens for.
fn define_signals(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    // `(signal, tell)`: a number for `unlisten`, or that of the error, which is below 0. `tell()`
    // is called for each such signal. The program does not go on for it.
    let own = Rc::clone(state);
    rt.define_function(natives, "listen", 2, move |rt, _, args| {
        let signal = integer(rt, args, 0)?.unwrap_or(0);
        let tell = args.get(1).cloned().unwrap_or_default();
        let tell = rt.root_table().root(tell);
        let (id, sender) = own.works.signal();
        if let Err(error) = own.machine.signals().listen(signal, sender) {
            return Ok(Value::Number(f64::from(machine::files::error_number(
                &error,
            ))));
        }
        let signals = own.machine.signals().clone();
        own.works.last(rt, id, tell, move |_| {
            signals.told(signal);
            Ok(Value::Undefined)
        });
        own.works.keep_lasting(id, false);
        Ok(number(id))
    });
    // `(signal, number)`
    let own = Rc::clone(state);
    rt.define_function(natives, "unlisten", 2, move |rt, _, args| {
        let signal = integer(rt, args, 0)?.unwrap_or(0);
        own.machine.signals().forget(signal);
        if let Some(id) = integer(rt, args, 1)? {
            own.works.end_lasting(u64::from(id.cast_unsigned()));
        }
        Ok(Value::Undefined)
    });
}

/// What concerns modules.
fn define_modules(rt: &mut Runtime, state: &Rc<State>, natives: Gc) {
    let own = Rc::clone(state);
    rt.define_function(natives, "loader", 0, move |rt, _, _| {
        own.loader(rt, "parts", &[])
    });
    rt.define_function(natives, "moduleNames", 0, |rt, _, _| {
        let bare = NAMES.iter().map(|name| (*name).to_string());
        let others = WITH_SCHEME.iter().map(|name| format!("node:{name}"));
        let names = bare
            .chain(others)
            .map(|name| rt.string_value(&name))
            .collect();
        Ok(list(rt, names))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "isBuiltin", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let found = own.resolver.require(&name, &own.directory);
        Ok(Value::Bool(
            !Path::new(&name).is_absolute() && matches!(found, Ok(Resolved::Builtin(_))),
        ))
    });
    let own = Rc::clone(state);
    rt.define_function(natives, "isFile", 1, move |rt, _, args| {
        let path = text(rt, args, 0)?;
        // What may not be read is not there, as for `require`.
        let kind = own.machine.kind(Path::new(&path));
        Ok(Value::Bool(kind == Ok(Some(FileKind::File))))
    });
    // `(name, line)`: that line of a script or module, as it was written.
    let own = Rc::clone(state);
    rt.define_function(natives, "sourceLine", 2, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let line = integer(rt, args, 1)?.and_then(|line| usize::try_from(line).ok());
        let line = line.and_then(|line| line.checked_sub(1)).unwrap_or(0);
        let compiled = {
            let compiling = own.compiling.borrow();
            let same = compiling.0 == name;
            let found = compiling.1.source().lines().nth(line);
            found.filter(|_| same).map(str::to_string)
        };
        let found = compiled.or_else(|| {
            let path = PathBuf::from(shown(&name));
            let source = path.is_absolute().then(|| own.machine.read(&path).ok());
            source??.lines().nth(line).map(str::to_string)
        });
        Ok(optional(rt, found.as_deref()))
    });
    // `(name)`: a promise of the module that this names in the working directory.
    let own = Rc::clone(state);
    rt.define_function(natives, "importModule", 1, move |rt, _, args| {
        let name = quoted(&text(rt, args, 0)?);
        let started = rt.eval_script(&format!("import({name})"), "[test]");
        started.map_err(|error| own.thrown(rt, error))
    });
    // The names and values of the options for tests.
    let own = Rc::clone(state);
    rt.define_function(natives, "testOptions", 0, move |rt, _, _| {
        let options = own.test_options.borrow();
        let words = options.iter().map(|word| rt.string_value(word)).collect();
        Ok(list(rt, words))
    });
    // `(code)`: the JavaScript of TypeScript, and whether there is more in it than blanks and
    // brackets that moved into them.
    rt.define_function(natives, "eraseTypes", 1, |rt, _, args| {
        let code = text(rt, args, 0)?;
        match Code::typescript(code, true) {
            Ok(code) => {
                let length = |text: &str| text.encode_utf16().count();
                let is_other = length(code.source()) != length(code.javascript());
                let is_changed = code.has_generated_code() && is_other;
                let javascript = rt.string_value(code.javascript());
                Ok(list(rt, vec![javascript, Value::Bool(is_changed)]))
            }
            Err(error) => {
                let failure = ModuleFailure {
                    class: "SyntaxError",
                    message: error.message,
                    code: Some("ERR_INVALID_TYPESCRIPT_SYNTAX"),
                };
                Err(exception(rt, &failure))
            }
        }
    });
    // The path that a `file:` URL names.
    rt.define_function(natives, "urlToPath", 1, |rt, _, args| {
        let url = text(rt, args, 0)?;
        let path = Url::parse(&url).ok().and_then(|url| url_to_path(&url).ok());
        let path = path.map(|path| path.to_string_lossy().into_owned());
        Ok(optional(rt, path.as_deref()))
    });
    // A module, if it is one of Node's and there is one here.
    let own = Rc::clone(state);
    rt.define_function(natives, "builtinModule", 1, move |rt, _, args| {
        let name = text(rt, args, 0)?;
        let name = name.strip_prefix("node:").unwrap_or(&name);
        if super::names(name).is_none() {
            return Ok(Value::Undefined);
        }
        own.builtin(rt, name)
    });
}
