//! The functions of the host under Node's `zlib`. `zlib.js` checks what scripts give, and does
//! one thing at a time with each handle.

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bmux_js::{JsResult, Runtime, Value};

use super::files::{Define, stop_if_asked};
use super::{Unreachable, copied, reach};
use crate::host::State;
use crate::machine::tasks::Task;
use crate::packing::{self, Broken, Mode, Options, Packer, Progress};
use crate::works::{Kind, Start};

/// How many bytes handles may take before it is worth looking for those that nobody has any
/// longer. The engine does not know of these bytes.
const MANY: usize = 64 << 20;

/// A change that the next work begins with.
enum Order {
    Reset,
    Params { level: i32, strategy: i32 },
}

/// What works, and what it still has to do.
struct Job {
    packer: Packer,
    input: Vec<u8>,
    /// How much of the input is used.
    at: usize,
}

/// What a handle has in common with the thread that works for it.
struct Shared {
    job: Mutex<Job>,
    orders: Mutex<Vec<Order>>,
    /// Nobody wants the rest.
    is_closed: AtomicBool,
}

fn locked<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    // What a panic may have left is not used again: see `Packer::advance`.
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// The job, once the orders are done. Only what works for the handle waits here.
    fn begin(&self) -> MutexGuard<'_, Job> {
        let mut job = locked(&self.job);
        for order in locked(&self.orders).drain(..) {
            match order {
                Order::Reset => {
                    job.packer.reset();
                    job.input = Vec::new();
                    job.at = 0;
                }
                Order::Params { level, strategy } => job.packer.set_params(level, strategy),
            }
        }
        job
    }
}

/// The bytes that all handles take together.
#[derive(Default)]
struct Total {
    bytes: Cell<usize>,
    /// Those of handles that nothing works for: only they can be lost.
    idle: Cell<usize>,
    /// How many idle ones there were after the last look for lost handles.
    before: Cell<usize>,
}

impl Total {
    /// Looks for lost handles if there are many more idle ones than after the last time. (Those
    /// that wait for a thread do not count: many do on a busy machine, and nobody would look.)
    fn look(&self, rt: &mut Runtime, state: &State) {
        let idle = self.idle.get();
        self.before.set(self.before.get().min(idle));
        if idle > MANY.max(self.before.get().saturating_mul(2)) {
            rt.collect_garbage();
            state.held.sweep(rt);
            self.before.set(self.idle.get());
        }
    }

    /// Fails, which ends the script, if it holds too much with `more` bytes: they count like
    /// those of its own.
    fn want(&self, rt: &mut Runtime, state: &State, more: usize) -> JsResult<()> {
        self.look(rt, state);
        rt.want_room(self.bytes.get().saturating_add(more))
    }
}

/// What a script has for one that compresses or decompresses.
struct Handle {
    shared: Arc<Shared>,
    /// What was asked for, to know its weight.
    options: Options,
    /// How many bytes it is counted with.
    weight: Cell<usize>,
    /// Something works for it, or is to.
    is_working: Cell<bool>,
    total: Rc<Total>,
}

impl Handle {
    fn set(&self, weight: usize, is_working: bool) {
        let before = self.weight.replace(weight);
        let others = self.total.bytes.get() - before;
        self.total.bytes.set(others.saturating_add(weight));
        let was_idle = !self.is_working.replace(is_working);
        let others = self.total.idle.get() - if was_idle { before } else { 0 };
        let own = if is_working { 0 } else { weight };
        self.total.idle.set(others.saturating_add(own));
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shared.is_closed.store(true, Ordering::Relaxed);
        self.set(0, false);
    }
}

/// What came of some work.
#[derive(Default)]
struct Outcome {
    out: Vec<u8>,
    /// How much of the input is left.
    left: usize,
    /// There may be more to come.
    is_full: bool,
    broken: Option<Broken>,
    /// How many bytes the handle takes now.
    weight: usize,
}

impl Outcome {
    /// `[bytes, bytes left, whether there may be more, number of the error, its message]`
    fn value(self, rt: &mut Runtime) -> JsResult<Value> {
        let roots = rt.root_table();
        let out = rt.new_uint8_array_of(self.out)?;
        let out = roots.root(out);
        let mut all = vec![
            Value::Undefined,
            count(self.left),
            Value::Bool(self.is_full),
        ];
        if let Some(broken) = self.broken {
            all.push(broken.number.into());
            if let Some(message) = broken.message {
                all.push(rt.string_value(message));
            }
        }
        if let Some(first) = all.first_mut() {
            *first = out.value();
        }
        Ok(Value::Object(rt.new_array(all)))
    }
}

#[allow(clippy::cast_precision_loss)] // No buffer is that long.
const fn count(size: usize) -> Value {
    Value::Number(size as f64)
}

/// A number as `zlib.js` checked it; what is after the point does not count.
#[allow(clippy::cast_possible_truncation)] // It saturates.
fn number(args: &[Value], at: usize) -> i64 {
    match args.get(at) {
        Some(Value::Number(number)) => *number as i64,
        _ => 0,
    }
}

fn small(args: &[Value], at: usize) -> i32 {
    i32::try_from(number(args, at)).unwrap_or(0)
}

fn bits(args: &[Value], at: usize) -> u32 {
    u32::try_from(number(args, at)).unwrap_or(0)
}

fn size(args: &[Value], at: usize) -> usize {
    usize::try_from(number(args, at)).unwrap_or(0)
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define_handles(define);
        define_work(define);
        // `(bytes, value)`
        define.now("crc32", |rt, _, args| {
            let sum = reach(rt, args.first()).map(|bytes| packing::crc32(bits(args, 1), &bytes));
            let sum = sum.map_err(|_| Unreachable::thrown(rt))?;
            Ok(Value::Number(sum.into()))
        });
    })
}

fn define_handles(define: &mut Define<'_>) {
    // `(mode, windowBits, level, memLevel, strategy, dictionary, params)`: the last is an
    // `Uint32Array` of numbers and values in turn.
    let total = Rc::<Total>::default();
    define.now("open", move |rt, state, args| {
        let Some(mode) = Mode::of(bits(args, 0)) else {
            return Ok(Value::Undefined);
        };
        let params = copied(rt, args.get(6))?;
        let (words, _) = params.as_chunks::<4>();
        let (pairs, _) = words.as_chunks::<2>();
        let options = Options {
            mode,
            window_bits: u8::try_from(number(args, 1)).unwrap_or(15),
            level: small(args, 2),
            mem_level: small(args, 3),
            strategy: small(args, 4),
            dictionary: copied(rt, args.get(5))?,
            params: pairs
                .iter()
                .map(|pair| pair.map(u32::from_ne_bytes).into())
                .collect(),
        };
        let handle = Handle {
            shared: Arc::new(Shared {
                job: Mutex::new(Job {
                    packer: Packer::new(options.clone()),
                    input: Vec::new(),
                    at: 0,
                }),
                orders: Mutex::default(),
                is_closed: AtomicBool::new(false),
            }),
            options,
            weight: Cell::default(),
            is_working: Cell::default(),
            total: Rc::clone(&total),
        };
        Ok(state.held.add(rt, Rc::new(handle)))
    });
    define.now("close", |rt, state, args| {
        drop(state.held.take::<Handle>(rt, args.first()));
        Ok(Value::Undefined)
    });
    let order = |rt: &Runtime, state: &State, args: &[Value], order: Order| {
        if let Some(handle) = state.held.get::<Handle>(rt, args.first()) {
            locked(&handle.shared.orders).push(order);
        }
        Ok(Value::Undefined)
    };
    // What works now is not disturbed: these count from the next work on.
    define.now("reset", move |rt, state, args| {
        order(rt, state, args, Order::Reset)
    });
    // `(handle, level, strategy)`
    define.now("params", move |rt, state, args| {
        let (level, strategy) = (small(args, 1), small(args, 2));
        order(rt, state, args, Order::Params { level, strategy })
    });
}

fn define_work(define: &mut Define<'_>) {
    // `(handle, bytes, flush, most)`: does it at once, and all of it unless it is more than
    // `most` bytes.
    define.now("run", |rt, state, args| {
        let Some(handle) = state.held.get::<Handle>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        let (flush, most) = (bits(args, 2), size(args, 3));
        // Of memory that threads share, one copy for all steps.
        let (length, copy) = match reach(rt, args.get(1)) {
            Ok(Cow::Borrowed(input)) => (input.len(), None),
            Ok(Cow::Owned(input)) => (input.len(), Some(input)),
            Err(_) => return Err(Unreachable::thrown(rt)),
        };
        let weight = handle.options.weight(length, true);
        let mut job = handle.shared.begin();
        let (mut out, mut at) = (Vec::new(), 0);
        let progress = loop {
            stop_if_asked(rt, state)?;
            handle
                .total
                .want(rt, state, weight.saturating_add(out.len()))?;
            let input = copy
                .as_deref()
                .map_or_else(|| reach(rt, args.get(1)).unwrap_or_default(), Cow::Borrowed);
            match job.packer.advance(&input, &mut at, &mut out, most, flush) {
                Ok(Progress::More) => {}
                Ok(progress) => break Ok(progress),
                Err(broken) => break Err(broken),
            }
        };
        handle.set(job.packer.weight(), false);
        drop(job);
        out.shrink_to_fit();
        let outcome = Outcome {
            out,
            left: length.saturating_sub(at),
            is_full: progress == Ok(Progress::Full),
            broken: progress.err(),
            weight: 0,
        };
        outcome.value(rt)
    });
    // `(handle, bytes, flush, most)`: does as much as gives `most` bytes. Without bytes it goes
    // on with those it has.
    define.later_holding("step", |rt, state, args| {
        let handle = state.held.get::<Handle>(rt, args.first());
        let (flush, most) = (bits(args, 2), size(args, 3));
        let input = args
            .get(1)
            .filter(|value| !matches!(value, Value::Undefined));
        let input = input.map(|value| rt.root_table().root(value.clone()));
        let length = match &input {
            None => 0,
            Some(input) => match reach(rt, Some(&input.value())) {
                Ok(bytes) => bytes.len(),
                Err(_) => return Err(Unreachable::thrown(rt)),
            },
        };
        let mut weight = most.min(MANY).saturating_add(length);
        if let Some(handle) = &handle {
            let mut own = handle.weight.get();
            if own == 0 {
                own = handle.options.weight(length, false);
                weight = weight.saturating_add(own);
            }
            handle.total.want(rt, state, weight)?;
            handle.set(own.saturating_add(length), true);
        }
        let shared = handle.as_ref().map(|handle| Arc::clone(&handle.shared));
        let start =
            Start::holding(weight, Kind::Computing, move |rt| {
                // Its buffer may have been given away or cut meanwhile.
                let input = input.map(|input| {
                    let bytes = reach(rt, Some(&input.value())).unwrap_or_default();
                    bytes.into_owned()
                });
                Task::computing(move || {
                    Ok(shared
                        .map_or_else(Outcome::default, |shared| step(&shared, input, flush, most)))
                })
            });
        let handle = handle.map(|handle| Rc::downgrade(&handle));
        let finish = move |rt: &mut Runtime, state: &State, outcome: Outcome| {
            if let Some(handle) = handle.and_then(|handle| handle.upgrade()) {
                handle.set(outcome.weight, false);
                // (Others may be lost: nobody has to start more work.)
                handle.total.look(rt, state);
            }
            outcome.value(rt)
        };
        Ok((Ok(start), finish))
    });
}

/// Works until there are `most` bytes or all input is used, on any thread.
fn step(shared: &Shared, input: Option<Vec<u8>>, flush: u32, most: usize) -> Outcome {
    let mut job = shared.begin();
    let Job {
        packer,
        input: all,
        at,
    } = &mut *job;
    if let Some(input) = input {
        *all = input;
        *at = 0;
    }
    let mut out = Vec::new();
    let mut progress = Ok(Progress::More);
    while progress == Ok(Progress::More) && !shared.is_closed.load(Ordering::Relaxed) {
        progress = packer.advance(all, at, &mut out, most, flush);
    }
    let left = all.len() - *at;
    if progress != Ok(Progress::Full) {
        // Its memory goes too, not only its contents.
        drop(std::mem::take(all));
        *at = 0;
    }
    let weight = packer.weight().saturating_add(all.capacity());
    drop(job);
    out.shrink_to_fit();
    Outcome {
        out,
        left,
        is_full: progress == Ok(Progress::Full),
        broken: progress.err(),
        weight,
    }
}
