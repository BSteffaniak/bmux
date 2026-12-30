//! The functions of the host under `child_process`. As those under `fs`, they return the negative
//! number of the system's error when something fails.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bmux_js::value::{Termination, Throw};
use bmux_js::{JsResult, Runtime, Value};

use super::files::{Define, bits, done, flag, given, nothing, number_of, stop_if_asked};
use super::{copied, text};
use crate::host::State;
use crate::machine::channel::{Channel, Messages};
use crate::machine::children::{Bounds, Broken, Child, End, KILL, Leads, Pipe, Plan, Started};
use crate::machine::files::error_number;
use crate::machine::jobs::Job;
use crate::machine::sharing::Guest;
#[cfg(unix)]
use crate::machine::sharing::Shared;
use crate::machine::tasks::Reply;

/// How many arguments [`plan`] reads.
const PLAN: usize = 10;

/// Texts that each end with a zero character, which no argument or variable has.
fn list(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Vec<String>> {
    let all = text(rt, args, at)?;
    Ok(all.split_terminator('\0').map(str::to_string).collect())
}

/// `(file, name, args, variables, directory, bits, user, group, streams, channel)`: a user or group of -1
/// is none, and the streams are three numbers, -1 for a pipe and -2 for nothing.
fn plan(rt: &mut Runtime, state: &State, args: &[Value]) -> JsResult<Plan> {
    let directory = text(rt, args, 4)?;
    let how = bits(rt, args, 5)?;
    let mut leads = [Leads::Nowhere; 3];
    for (lead, number) in leads.iter_mut().zip(list(rt, args, 8)?) {
        *lead = match number.parse() {
            Ok(-1) => Leads::Here,
            Ok(number @ 0..) => Leads::To(number),
            _ => Leads::Nowhere,
        };
    }
    let env = list(rt, args, 3)?;
    let env = env.iter().filter_map(|pair| {
        // On Windows, some begin with `=`.
        let at = pair.get(1..)?.find('=')? + 1;
        Some((pair.get(..at)?.to_string(), pair.get(at + 1..)?.to_string()))
    });
    let file = text(rt, args, 0)?;
    Ok(Plan {
        is_own: state.program.is_own(&file),
        file,
        name: text(rt, args, 1)?,
        args: list(rt, args, 2)?,
        env: env.collect(),
        directory: state.current.borrow().join(PathBuf::from(directory)),
        is_detached: how & 1 != 0,
        is_hidden: how & 2 != 0,
        is_verbatim: how & 4 != 0,
        user: owner(rt, args, 6)?,
        group: owner(rt, args, 7)?,
        streams: leads,
        channel: Messages::named(&text(rt, args, 9)?),
    })
}

fn owner(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<u32>> {
    // (A negative number is a user of the same bits, as for the system.)
    match args.get(at) {
        None | Some(Value::Undefined) => Ok(None),
        Some(value) => rt.to_int32(value).map(|id| Some(id.cast_unsigned())),
    }
}

/// `[code, number of the signal]`, where one is `null`.
fn end(rt: &mut Runtime, end: End) -> Value {
    #[allow(clippy::cast_precision_loss)] // It has 32 bits at most.
    let code = end
        .code
        .map_or(Value::Null, |code| Value::Number(code as f64));
    let signal = end.signal.map_or(Value::Null, Value::from);
    Value::Object(rt.new_array(vec![code, signal]))
}

/// `[what reads, what writes, whether messages are "advanced", the process at the other end]`: the
/// first two are pipes, and the last is there if it started this one and is `bmux js`.
/// With them comes the second.
fn both(rt: &mut Runtime, state: &State, channel: Channel) -> (Value, Rc<Pipe>) {
    let roots = rt.root_table();
    let is_advanced = channel.messages == Messages::Advanced;
    let peer = channel.peer.map_or(Value::Undefined, Value::from);
    let ends = Pipe::both(channel).map(Rc::new);
    let writer = Rc::clone(&ends[1]);
    let ends = ends.map(|end| roots.root(state.held.add(rt, end)));
    let ends = ends.iter().map(bmux_js::host::Rooted::value);
    let all = ends.chain([Value::Bool(is_advanced), peer]).collect();
    (Value::Object(rt.new_array(all)), writer)
}

/// What starts something with the pipe that is the first argument. A closed one only gives an
/// error.
fn on_pipe<T: Send + 'static, A: FnOnce(&Pipe, Reply<T>)>(
    rt: &Runtime,
    state: &State,
    args: &[Value],
    act: A,
) -> impl FnOnce(Reply<T>) + use<T, A> {
    let pipe = state.held.get::<Pipe>(rt, args.first());
    move |reply| {
        if let Some(pipe) = pipe {
            act(&pipe, reply);
        }
    }
}

/// What goes along with bytes: the socket that is the third argument, on Unix.
#[cfg_attr(
    not(unix),
    allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)
)]
fn guest(rt: &Runtime, state: &State, args: &[Value]) -> std::io::Result<Guest> {
    #[cfg(unix)]
    if let Some(shared) = state.held.get::<Shared>(rt, args.get(2)) {
        return shared.guest();
    }
    let _ = (rt, state, args);
    Ok(None)
}

/// Why a script does not go on, or an error of the system.
enum Stop {
    Script(Throw),
    System(std::io::Error),
}

impl From<std::io::Error> for Stop {
    fn from(error: std::io::Error) -> Self {
        Self::System(error)
    }
}

/// Waits for a program: `[pid, [code, signal], output, errors, what broke it off]`.
fn finish(
    rt: &mut Runtime,
    state: &State,
    started: Started,
    input: Vec<u8>,
    bounds: &Bounds,
) -> JsResult<Value> {
    let id = started.child.id;
    state.machine.signals().set_in_program(true);
    let result = started.finish(input, bounds, |child, held| {
        let asked = rt.want_room(held).and_then(|()| stop_if_asked(rt, state));
        asked.map_err(|why| {
            // Who presses Ctrl-C does that to the program, too. The limits are only ours.
            let is_late = state.deadline.get().is_some_and(|at| Instant::now() >= at);
            if is_late || !matches!(why, Throw::Terminate(Termination::Interrupted)) {
                let _ = child.signal(KILL);
            }
            Stop::Script(why)
        })
    });
    state.machine.signals().set_in_program(false);
    let whole = match result {
        Ok(whole) => whole,
        Err(Stop::Script(why)) => return Err(why),
        Err(Stop::System(error)) => return Ok(error_number(&error).into()),
    };
    let roots = rt.root_table();
    let ended = end(rt, whole.end);
    let mut all = vec![roots.root(id.into()), roots.root(ended)];
    for written in whole.written {
        let written = match written {
            Some(bytes) => rt.new_uint8_array_of(bytes)?,
            None => Value::Null,
        };
        all.push(roots.root(written));
    }
    let broken = whole.broken.map_or(Value::Undefined, |why| {
        rt.string_value(match why {
            Broken::Time => "ETIMEDOUT",
            Broken::Size => "ENOBUFS",
        })
    });
    all.push(roots.root(broken));
    let all = all.iter().map(bmux_js::host::Rooted::value).collect();
    Ok(Value::Object(rt.new_array(all)))
}

/// A bound; none if it is not a number or 0.
fn bound(args: &[Value], at: usize) -> Option<u64> {
    match args.get(at) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It is large.
        Some(Value::Number(number)) if *number >= 1.0 && number.is_finite() => Some(*number as u64),
        _ => None,
    }
}

/// `(ended, ...plan)`: `[child, pid, number of the work, input, output, errors, channel]`.
/// The channel is that of [`both`], or `null`.
/// `ended(undefined, [code, signal])`.
fn spawn(rt: &mut Runtime, state: &State, args: &[Value]) -> JsResult<Value> {
    let ended = rt.root_table().root(given(args, 0));
    let plan = plan(rt, state, args.get(1..).unwrap_or_default())?;
    let started = state.machine.spawn(&plan);
    done(rt, state, started, |rt, state, started| {
        let Started {
            child,
            pipes,
            end: ending,
            channel,
        } = started;
        let begin = |reply: Reply<End>| ending.tell(move |end| reply.send(end));
        let work = state
            .works
            .expect(rt, ended, Ok(begin), |rt, state, ended| {
                done(rt, state, ended, |rt, _, ended| Ok(end(rt, ended)))
            });
        let id = child.id;
        let roots = rt.root_table();
        let child = state.held.add(rt, Rc::new(child));
        let mut all = vec![
            roots.root(child),
            roots.root(id.into()),
            roots.root(number_of(work)),
        ];
        for pipe in pipes {
            let pipe = pipe.map_or(Value::Null, |pipe| state.held.add(rt, Rc::new(pipe)));
            all.push(roots.root(pipe));
        }
        let channel = channel.map_or(Value::Null, |channel| both(rt, state, channel).0);
        all.push(roots.root(channel));
        let all = all.iter().map(bmux_js::host::Rooted::value).collect();
        Ok(Value::Object(rt.new_array(all)))
    })
}

/// Those for jobs of Windows (`machine/jobs.rs`).
fn define_jobs(define: &mut Define<'_>) {
    // `(name)`
    define.now("makeJob", |rt, state, args| {
        let job = state.machine.make_job(&text(rt, args, 0)?);
        done(rt, state, job, |rt, state, job| {
            Ok(state.held.add(rt, Rc::new(job)))
        })
    });
    // `(job, whether it is ended)`: how many programs of it run.
    define.now("askJob", |rt, state, args| {
        let job = state.held.get::<Job>(rt, args.first());
        let count = job.map_or(0, |job| {
            if flag(args, 1) {
                job.end();
            }
            job.count()
        });
        Ok(Value::from(count))
    });
    define.now("closeJob", |rt, state, args| {
        drop(state.held.take::<Job>(rt, args.first()));
        Ok(Value::Undefined)
    });
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define.now("spawn", spawn);
        define_jobs(define);
        // The channel to what started this program: that of [`both`], or `null`.
        define.now("parent", |rt, state, _| {
            let channel = state.channel.take();
            Ok(channel.map_or(Value::Null, |channel| {
                let (ends, writer) = both(rt, state, channel);
                state.told.go_to(&writer);
                ends
            }))
        });
        // `(...plan, input, time, bytes, signal)`
        define.now("finish", |rt, state, args| {
            let plan = plan(rt, state, args)?;
            let input = match args.get(PLAN) {
                None | Some(Value::Undefined) => Vec::new(),
                input => copied(rt, input)?,
            };
            let bounds = Bounds {
                time: bound(args, PLAN + 1).map(Duration::from_millis),
                size: match args.get(PLAN + 2) {
                    Some(Value::Number(0.0)) => Some(0),
                    _ => bound(args, PLAN + 2)
                        .map(|size| usize::try_from(size).unwrap_or(usize::MAX)),
                },
                signal: i32::try_from(bits(rt, args, PLAN + 3)?).unwrap_or(0),
            };
            let started = state.machine.spawn(&plan);
            done(rt, state, started, |rt, state, started| {
                finish(rt, state, started, input, &bounds)
            })
        });
        // `(child, signal)`: 0 or the number of the error.
        define.now("kill", |rt, state, args| {
            let signal = i32::try_from(bits(rt, args, 1)?).unwrap_or(0);
            let child = state.held.get::<Child>(rt, args.first());
            let sent = child.map_or(Ok(()), |child| child.signal(signal));
            Ok(Value::from(sent.err().unwrap_or(0)))
        });
        // `(number of the work, whether the program goes on for it)`
        define.now("keep", |rt, state, args| {
            let id = u64::from(bits(rt, args, 0)?);
            state.works.keep(id, flag(args, 1));
            Ok(Value::Undefined)
        });
        // `(pipe)`: a piece, `null` at the end.
        define.elsewhere(
            "read",
            |rt, state, args| Ok(Ok(on_pipe(rt, state, args, Pipe::read))),
            |rt, _, piece: Vec<u8>| {
                if piece.is_empty() {
                    return Ok(Value::Null);
                }
                rt.new_uint8_array_of(piece)
            },
        );
        // `(reader of a channel, description)`: the socket that came with a message, if there is one.
        define.now("arrived", |rt, state, args| {
            let about = text(rt, args, 1)?;
            let channel = state.held.get::<Pipe>(rt, args.first());
            let shared = channel.and_then(|channel| channel.guests.next(&about));
            Ok(shared.map_or(Value::Undefined, |shared| {
                state.held.add(rt, Rc::new(shared))
            }))
        });
        // `(reader)`: closes the sockets that no message told of.
        define.now("forgetArrived", |rt, state, args| {
            if let Some(channel) = state.held.get::<Pipe>(rt, args.first()) {
                channel.guests.forget();
            }
            Ok(Value::Undefined)
        });
        // `(pipe, bytes, shared or undefined)`: how many of the bytes there was room for. `write` is
        // for the others. The socket went along if there were any.
        define.now("writeNow", |rt, state, args| {
            let pipe = state.held.get::<Pipe>(rt, args.first());
            let bytes = args.get(1).and_then(|bytes| rt.bytes_of(bytes));
            let guest = guest(rt, state, args);
            let count = pipe
                .zip(bytes)
                .zip(guest.ok())
                .map_or(0, |((pipe, bytes), guest)| pipe.write_now(&bytes, &guest));
            #[allow(clippy::cast_precision_loss)] // No array is that long.
            Ok(Value::Number(count as f64))
        });
        // `(pipe, bytes, shared or undefined)`: with the socket along, on Unix.
        define.elsewhere(
            "write",
            |rt, state, args| {
                let bytes = copied(rt, args.get(1))?;
                rt.want_room(bytes.len())?;
                let guest = match guest(rt, state, args) {
                    Ok(guest) => guest,
                    Err(error) => return Ok(Err(error.into())),
                };
                Ok(Ok(on_pipe(rt, state, args, move |pipe, reply| {
                    pipe.write(bytes, guest, reply);
                })))
            },
            nothing,
        );
        define.now("close", |rt, state, args| {
            drop(state.held.take::<Pipe>(rt, args.first()));
            Ok(Value::Undefined)
        });
    })
}
