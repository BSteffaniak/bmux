//! The functions of the host for threads and for channels between them.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use bmux_js::host::Rooted;
use bmux_js::value::{Termination, Throw};
use bmux_js::{JsResult, Runtime, Value};

use super::files::{Define, given, number_of};
use super::text;
use crate::access::{Access, Need};
use crate::copies::{Crossing, take_moved};
use crate::coverage::is_variable;
use crate::host::{HostOptions, Limits, State};
use crate::machine::threads::{
    Environment, Full, Group, Half, Letter, Life, Parcel, Received, Why,
};
use crate::modules::denied;
use crate::node_options::{conditions_in, option_words};
use crate::startup::Preload;
use crate::system::Stream;
use crate::workers::{Job, Run, work};

fn list(rt: &mut Runtime, values: Vec<Value>) -> Value {
    Value::Object(rt.new_array(values))
}

/// Texts that each end with a zero character, which none of them has.
fn texts(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Vec<String>> {
    let all = text(rt, args, at)?;
    Ok(all.split_terminator('\0').map(str::to_string).collect())
}

const NODE_OPTIONS: &str = "NODE_OPTIONS";

fn pairs(all: Vec<String>) -> Vec<(String, String)> {
    let mut all = all.into_iter();
    std::iter::from_fn(|| all.next().zip(all.next())).collect()
}

/// The values of a list of ours.
fn elements(rt: &mut Runtime, list: &Value) -> JsResult<Vec<Value>> {
    let Value::Object(object) = list else {
        return Ok(Vec::new());
    };
    let key = rt.key("length");
    let length = rt.get(*object, key)?;
    let length = rt.to_int32(&length)?;
    let mut all = Vec::new();
    for at in 0..length {
        all.push(rt.get_by_value(list, &Value::from(at))?);
    }
    Ok(all)
}

/// The least bound for the memory of a thread, in bytes: what starts it has to fit.
const LEAST_HEAP: usize = 8 << 20;

/// The functions of scripts for messages.
#[derive(Clone)]
pub struct Known {
    values: Crossing,
    give: Rooted,
    port_of: Rooted,
}

/// An end that an object of the script has.
struct Kept(Arc<Half>);

/// Keeps an end for an object, which it gives.
fn kept(rt: &mut Runtime, state: &State, half: Half) -> Value {
    state.held.add(rt, Rc::new(Kept(Arc::new(half))))
}

/// The end that is the first argument.
fn half_of(rt: &Runtime, state: &State, args: &[Value]) -> Option<Arc<Half>> {
    let kept = state.held.get::<Kept>(rt, args.first())?;
    Some(Arc::clone(&kept.0))
}

/// The end `end`, which is not kept any longer: whoever gets it has it alone.
fn taken(rt: &Runtime, state: &State, end: &Value) -> Option<Half> {
    let kept = state.held.take::<Kept>(rt, Some(end))?;
    kept.0.unhear();
    Arc::into_inner(Rc::into_inner(kept)?.0)
}

const fn full(_: Full) -> Throw {
    Throw::Terminate(Termination::HeapLimit)
}

fn no_messages(rt: &mut Runtime) -> Throw {
    Throw::Value(rt.new_error("TypeError", "There are no messages yet"))
}

/// What `crossing` was told, or an error for a thread that has no channels yet.
fn crossing(rt: &mut Runtime, state: &State) -> JsResult<Crossing> {
    let known = state.threads.crossing.borrow().clone();
    match known {
        Some(known) => Ok(known.values),
        None => Err(no_messages(rt)),
    }
}

/// `(half, value, buffers, ports)`: sends a value, with the buffers and ports in the last two lists
/// if there are any, which move there unless this fails.
fn send(rt: &mut Runtime, state: &State, args: &[Value]) -> JsResult<Value> {
    let crossing = crossing(rt, state)?;
    let list = given(args, 3);
    let buffers = elements(rt, &given(args, 2))?;
    let kinds = (state.threads.asks_all.get(), false);
    let mut parcel = crossing.pack(rt, &given(args, 1), &buffers, &list, kinds)?;
    if !buffers.is_empty() {
        take_moved(rt, &mut parcel, &buffers);
    }
    for port in elements(rt, &list)? {
        let give = state
            .threads
            .crossing
            .borrow()
            .as_ref()
            .map(|all| all.give.value());
        let half = rt.call(&give.unwrap_or_default(), &Value::Undefined, &[port])?;
        // One that is none any longer looks closed.
        let half = taken(rt, state, &half);
        parcel.ports.push(half.unwrap_or_else(|| {
            let [half, _] = Half::pair();
            half
        }));
    }
    if let Some(half) = half_of(rt, state, args) {
        let sent = half.send(Letter::Parcel(parcel), state.heap_bytes);
        sent.map_err(full)?;
    }
    Ok(Value::Undefined)
}

/// The value of a parcel, and its ports.
fn opened(rt: &mut Runtime, state: &State, mut parcel: Parcel) -> JsResult<[Value; 2]> {
    let all = state.threads.crossing.borrow().clone();
    let Some(all) = all else {
        return Err(no_messages(rt));
    };
    let mut ports = Vec::new();
    for half in std::mem::take(&mut parcel.ports) {
        let half = kept(rt, state, half);
        ports.push(rt.call(&all.port_of.value(), &Value::Undefined, &[half])?);
    }
    let data = all.values.open(rt, parcel, &ports)?;
    Ok([data, list(rt, ports)])
}

/// `(half)`: nothing if there is nothing, `null` when nothing comes any more, or a list that
/// starts with what it is: 0 (the value, its ports), 1 or 2 (what was printed there) or 3 (the code,
/// why, and more of that). Fails if the value cannot be read.
fn receive(rt: &mut Runtime, state: &State, args: &[Value]) -> JsResult<Value> {
    let half = half_of(rt, state, args);
    let letter = loop {
        let received = half
            .as_ref()
            .map_or(Received::Closed, |half| half.receive());
        match received {
            Received::Letter(Letter::File(path, stamp)) => state.tell_file(&path, stamp),
            Received::Letter(letter) => break letter,
            Received::Nothing => return Ok(Value::Undefined),
            Received::Closed => return Ok(Value::Null),
        }
    };
    // Reading a value runs script, which may give the end away.
    drop(half);
    let values = match letter {
        // (Told above.)
        Letter::File(..) => return Ok(Value::Undefined),
        Letter::Parcel(parcel) => {
            let [data, ports] = opened(rt, state, parcel)?;
            vec![Value::from(0), data, ports]
        }
        Letter::Output(stream, bytes) => {
            let number = match stream {
                Stream::Out => 1,
                Stream::Err => 2,
            };
            vec![Value::from(number), rt.new_uint8_array_of(bytes)?]
        }
        Letter::End(end) => {
            let (why, more) = match end.why {
                Why::Told => ("", String::new()),
                Why::Error(report) => ("error", report),
                Why::Memory => ("memory", String::new()),
                Why::NotStarted(why) => ("start", why),
            };
            let why = rt.string_value(why);
            let more = rt.string_value(&more);
            vec![Value::from(3), Value::from(u32::from(end.code)), why, more]
        }
    };
    Ok(list(rt, values))
}

fn define_channels(define: &mut Define<'_>) {
    define.now("pair", |rt, state, _| {
        let roots = rt.root_table();
        let both = Half::pair().map(|half| roots.root(kept(rt, state, half)));
        let both = both.iter().map(bmux_js::host::Rooted::value).collect();
        Ok(list(rt, both))
    });
    // `(own, refuse, make, give, portOf)`: `give(port)` takes the end out of a port, and
    // `portOf(half)` makes one of an end. For the others see [`Crossing`].
    define.now("crossing", |rt, state, args| {
        let roots = rt.root_table();
        let known = Known {
            values: Crossing::new(rt, args),
            give: roots.root(given(args, 3)),
            port_of: roots.root(given(args, 4)),
        };
        *state.threads.crossing.borrow_mut() = Some(known);
        Ok(Value::Undefined)
    });
    // From now on `own` is asked for every object.
    define.now("askAll", |_, state, _| {
        state.threads.asks_all.set(true);
        Ok(Value::Undefined)
    });
    // `(value)`: fails if it cannot be sent.
    define.now("tryOut", |rt, state, args| {
        let crossing = crossing(rt, state)?;
        let kinds = (state.threads.asks_all.get(), false);
        crossing.pack(rt, &given(args, 0), &[], &Value::Undefined, kinds)?;
        Ok(Value::Undefined)
    });
    define.now("send", send);
    define.now("receive", receive);
    // `(half)`: how often `receive` gives something.
    define.now("waiting", |rt, state, args| {
        let half = half_of(rt, state, args);
        Ok(number_of(half.map_or(0, |half| half.waiting() as u64)))
    });
    define.now("isClosed", |rt, state, args| {
        let half = half_of(rt, state, args);
        Ok(Value::Bool(half.is_none_or(|half| half.is_closed())))
    });
    // `(half, number)`: calls the function of that number (`openPort`) once for all that waits
    // and comes.
    define.now("hear", |rt, state, args| {
        let id = text(rt, args, 1)?.parse().unwrap_or(u64::MAX);
        if let Some(half) = half_of(rt, state, args) {
            half.hear(state.works.signal_of(id));
        }
        Ok(Value::Undefined)
    });
    define.now("close", |rt, state, args| {
        drop(taken(rt, state, &given(args, 0)));
        Ok(Value::Undefined)
    });
    // `(name)`: the number of a new member, and where it hears the others.
    define.now("join", |rt, state, args| {
        let name = text(rt, args, 0)?;
        let (id, half) = state.threads.group.join(&name);
        let roots = rt.root_table();
        let half = roots.root(kept(rt, state, half));
        Ok(list(rt, vec![number_of(id), half.value()]))
    });
    // `(name, number, value)`
    define.now("tellOthers", |rt, state, args| {
        let (name, id) = (text(rt, args, 0)?, member(rt, args)?);
        let crossing = crossing(rt, state)?;
        let kinds = (state.threads.asks_all.get(), true);
        let parcel = crossing.pack(rt, &given(args, 2), &[], &Value::Undefined, kinds)?;
        let group = &state.threads.group;
        let told = group.tell(&name, id, &parcel.bytes, &parcel.shared, state.heap_bytes);
        told.map_err(full)?;
        Ok(Value::Undefined)
    });
    define.now("leave", |rt, state, args| {
        let (name, id) = (text(rt, args, 0)?, member(rt, args)?);
        state.threads.group.leave(&name, id);
        Ok(Value::Undefined)
    });
}

fn member(rt: &mut Runtime, args: &[Value]) -> JsResult<u64> {
    Ok(text(rt, args, 1)?.parse().unwrap_or(u64::MAX))
}

/// The conditions of a thread of a program with the options `like`: those of `NODE_OPTIONS` in its
/// variables, shared or its own, if that counts, and of its `execArgv`.
fn conditions(
    like: &HostOptions,
    shared: Option<&Environment>,
    own: &[(String, String)],
    exec_argv: &[String],
) -> Vec<String> {
    let variable = shared.map_or_else(
        || {
            let mut own = own.iter();
            let found = own.find(|(name, _)| name == NODE_OPTIONS);
            found.map(|(_, value)| value.clone())
        },
        |all| all.get(NODE_OPTIONS),
    );
    let words = variable.filter(|_| like.reads_node_options);
    let words = words.and_then(|text| option_words(&text).ok());
    let mut conditions = conditions_in(&words.unwrap_or_default());
    conditions.extend(conditions_in(exec_argv));
    conditions
}

/// `(control, port, how, what, address, name, args, options, variables, preload, megabytes)`:
/// starts a thread with the first two, which are ends of channels. `how` is 0 for a file, 1 for
/// code and 2 for a module with an address. Without variables, it shares those of this one.
/// Without a list of modules to preload, those of this one are. Gives its number and what stops
/// it, or why the system has no thread.
fn start(rt: &mut Runtime, state: &State, args: &[Value]) -> JsResult<Value> {
    let threads = &state.threads;
    let what = text(rt, args, 3)?;
    let run = match rt.to_int32(&given(args, 2))? {
        0 => Run::File(PathBuf::from(what)),
        1 => Run::Code(what),
        3 => Run::Hooks,
        _ => Run::Module(what, text(rt, args, 4)?),
    };
    let name = text(rt, args, 5)?;
    let mut arguments = threads.like.argv.clone();
    arguments.extend(texts(rt, args, 6)?);
    let (env, environment) = match args.get(8) {
        None | Some(Value::Undefined) => (Vec::new(), threads.environment.borrow().clone()),
        Some(_) => (pairs(texts(rt, args, 8)?), None),
    };
    let preload = match args.get(9) {
        None | Some(Value::Undefined) => threads.preload.borrow().clone(),
        Some(_) => pairs(texts(rt, args, 9)?)
            .into_iter()
            .map(|(kind, name)| match kind.as_str() {
                "require" => Preload::Require(name),
                _ => Preload::Import(name),
            })
            .collect(),
    };
    let bound = match args.get(10) {
        Some(Value::Number(megabytes)) => {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates.
            let bytes = (megabytes * f64::from(1 << 20)) as usize;
            Some(bytes.max(LEAST_HEAP))
        }
        _ => None,
    };
    // One that a script chooses never opens more than its own.
    let own = threads.like.limits.heap_bytes;
    let limits = Limits {
        heap_bytes: bound.into_iter().chain(own).min(),
        run_time: threads
            .until
            .map(|at| at.saturating_duration_since(Instant::now())),
        turn_time: threads.like.limits.turn_time,
    };
    let exec_argv = texts(rt, args, 7)?;
    // One that got variables of its own counts only if it is among them.
    let coverage = threads.like.coverage.clone();
    let coverage =
        coverage.filter(|_| environment.is_some() || env.iter().any(|(name, _)| is_variable(name)));
    let conditions = conditions(&threads.like, environment.as_deref(), &env, &exec_argv);
    let options = HostOptions {
        argv: arguments,
        conditions,
        reads_node_options: threads.like.reads_node_options,
        vm_modules: threads.like.vm_modules
            || exec_argv
                .iter()
                .any(|one| one == "--experimental-vm-modules"),
        source_maps: threads.like.source_maps
            || exec_argv.iter().any(|one| one == "--enable-source-maps"),
        exec_argv,
        env,
        directory: state.current.borrow().clone(),
        limits,
        runner: threads.like.runner.clone(),
        access: Access::Open,
        coverage,
        gc_interval: threads.like.gc_interval,
    };
    let lost = |rt: &Runtime, at| {
        taken(rt, state, &given(args, at)).unwrap_or_else(|| {
            let [half, _] = Half::pair();
            half
        })
    };
    let life = Arc::<Life>::default();
    let id = threads.group.next_thread();
    let job = Job {
        options,
        // (The options say nothing of it.)
        may: state.machine.allowance(),
        run,
        preload,
        id,
        name,
        control: Arc::new(lost(rt, 0)),
        port: lost(rt, 1),
        group: Arc::<Group>::clone(&threads.group),
        environment,
        life: Arc::clone(&life),
    };
    let started = state.machine.start_thread(move || work(job));
    if let Err(error) = started.map_err(|why| denied(rt, &why))? {
        return Ok(rt.string_value(&error.to_string()));
    }
    threads.add(Arc::clone(&life));
    let life = state.held.add(rt, Rc::new(life));
    let life = rt.root_table().root(life);
    Ok(list(rt, vec![Value::from(id), life.value()]))
}

fn define_threads(define: &mut Define<'_>) {
    define.now("start", start);
    // Fails if this script may not start threads.
    define.now("check", |rt, state, _| {
        let checked = state.machine.needs(Need::Worker);
        checked.map_err(|why| denied(rt, &why))?;
        Ok(Value::Undefined)
    });
    // `(what stops it)`
    define.now("stop", |rt, state, args| {
        if let Some(life) = state.held.get::<Arc<Life>>(rt, args.first()) {
            life.stop();
        }
        Ok(Value::Undefined)
    });
    // `(what stops it)`
    define.now("hasEnded", |rt, state, args| {
        let life = state.held.get::<Arc<Life>>(rt, args.first());
        Ok(Value::Bool(life.is_none_or(|life| life.has_ended())))
    });
    // `[number, name, control, port]` in a thread that a script started.
    define.now("own", |rt, state, _| {
        let Some(worker) = &state.threads.worker else {
            return Ok(Value::Undefined);
        };
        let Some(port) = worker.port.borrow_mut().take() else {
            return Ok(Value::Undefined);
        };
        let roots = rt.root_table();
        let name = roots.root(rt.string_value(&worker.name));
        let port = roots.root(kept(rt, state, port));
        let control = roots.root(
            state
                .held
                .add(rt, Rc::new(Kept(Arc::clone(&worker.control)))),
        );
        let id = Value::from(worker.id);
        let all = vec![id, name.value(), control.value(), port.value()];
        Ok(list(rt, all))
    });
    // An error that ends this thread was told.
    define.now("toldError", |_, state, _| {
        if let Some(worker) = &state.threads.worker {
            worker.is_told.set(true);
        }
        Ok(Value::Undefined)
    });
}

/// The variables that threads share.
fn define_environment(define: &mut Define<'_>) {
    // `(variables)`: shares them from now on, unless they are already.
    define.now("share", |rt, state, args| {
        let variables = pairs(texts(rt, args, 0)?);
        let mut shared = state.threads.environment.borrow_mut();
        shared.get_or_insert_with(|| Arc::new(Environment::new(variables)));
        Ok(Value::Undefined)
    });
    define.now("isShared", |_, state, _| {
        Ok(Value::Bool(state.threads.environment.borrow().is_some()))
    });
    define.now("variable", |rt, state, args| {
        let name = text(rt, args, 0)?;
        let shared = state.threads.environment.borrow().clone();
        let value = shared.and_then(|shared| shared.get(&name));
        Ok(value.map_or(Value::Undefined, |value| rt.string_value(&value)))
    });
    // `(name, value)`: without a value, it is removed.
    define.now("setVariable", |rt, state, args| {
        let name = text(rt, args, 0)?;
        let value = match args.get(1) {
            None | Some(Value::Undefined) => None,
            Some(_) => Some(text(rt, args, 1)?),
        };
        if let Some(shared) = &*state.threads.environment.borrow() {
            shared.set(name, value);
        }
        Ok(Value::Undefined)
    });
    define.now("variables", |rt, state, _| {
        let shared = state.threads.environment.borrow().clone();
        let names = shared.map_or_default(|shared| shared.names());
        let names = names.iter().map(|name| rt.string_value(name)).collect();
        Ok(list(rt, names))
    });
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define_channels(define);
        define_threads(define);
        define_environment(define);
    })
}
