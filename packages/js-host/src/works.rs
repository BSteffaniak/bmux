//! What was started on other threads, and the functions of the script that hear of its end.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bmux_js::host::Rooted;
use bmux_js::value::Throw;
use bmux_js::{JsResult, Runtime, Value};

use crate::context::{AsyncIds, Context, Numbers};
use crate::host::State;
use crate::machine::Failure;
use crate::machine::tasks::{Outcome, Pool, Reply, Signal, Task};

/// What the end of the program waits for work that runs. Node waits without a bound, which a
/// pipe nobody reads makes forever.
const END_TIME: Duration = Duration::from_millis(500);

/// How many bytes unfinished work may hold together, outside of the script's memory: that much on
/// files, and as much on what may wait for another, such as pipes. One that needs more is alone.
const HELD: usize = 16 * 1024 * 1024;

/// The same for what only computes: four times the memory that `scrypt` takes unless it is told
/// that it may take more, as there are four threads.
const COMPUTING: usize = 4 * 32 * 1024 * 1024;

/// What work holds bytes for. Each kind has room of its own, so that none waits for another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Files,
    /// What another has to go on for, who may need other work of this program: such as what
    /// empties a pipe.
    Pipes,
    Computing,
}

/// Makes something with what is in the script's memory then.
type Make<T> = Box<dyn FnOnce(&Runtime) -> T>;

/// A task that is made when there is room for the bytes it holds until it is finished.
pub struct Start<T> {
    weight: usize,
    kind: Kind,
    quit: Option<Arc<AtomicBool>>,
    task: Make<Task<T>>,
}

impl<T: 'static> Start<T> {
    pub fn holding(
        weight: usize,
        kind: Kind,
        task: impl FnOnce(&Runtime) -> Task<T> + 'static,
    ) -> Self {
        Self {
            weight,
            kind,
            quit: None,
            task: Box::new(task),
        }
    }

    /// What ends early when `quit` is set, by [`Works::quit`].
    pub fn until(mut self, quit: Arc<AtomicBool>) -> Self {
        self.quit = Some(quit);
        self
    }
}

impl<T: Send + 'static> From<Task<T>> for Start<T> {
    fn from(task: Task<T>) -> Self {
        Self {
            weight: 0,
            kind: Kind::Files,
            quit: None,
            task: Box::new(move |_| task),
        }
    }
}

/// Makes a value of what a task found.
type Finish = Box<dyn FnOnce(&mut Runtime, &State, Outcome) -> JsResult<Value>>;

struct Work {
    /// `(error, value)`
    done: Rooted,
    context: Context,
    ids: Numbers,
    finish: Finish,
    weight: usize,
    kind: Kind,
    quit: Option<Arc<AtomicBool>>,
    /// The program goes on for it.
    keeps: bool,
}

/// Starts a task in the pool.
type Begin = Box<dyn FnOnce(&Runtime, &Pool)>;

/// Work that waits for room.
struct Delayed {
    weight: usize,
    start: Begin,
}

/// What holds bytes, and what waits until it can.
struct Room {
    /// How many bytes may be held.
    size: usize,
    /// The bytes held by what was started and is not finished.
    held: Cell<usize>,
    /// In the order the script asked for it.
    delayed: RefCell<VecDeque<Delayed>>,
}

impl Room {
    fn new(size: usize) -> Self {
        Self {
            size,
            held: Cell::default(),
            delayed: RefCell::default(),
        }
    }

    const fn is_enough(&self, weight: usize) -> bool {
        let held = self.held.get();
        held == 0 || held.saturating_add(weight) <= self.size
    }

    /// The first that waits, if there is room for it now, which it then has.
    fn next(&self) -> Option<Delayed> {
        let mut delayed = self.delayed.borrow_mut();
        let first = delayed.pop_front_if(|first| self.is_enough(first.weight))?;
        self.held.set(self.held.get() + first.weight);
        Some(first)
    }
}

/// Makes what is told of a signal.
type Hear = Rc<dyn Fn(&mut Runtime) -> JsResult<Value>>;

/// What goes on until the script ends it, and tells it something now and then.
struct Lasting {
    /// `(undefined, value)`
    tell: Rooted,
    context: Context,
    ids: Numbers,
    /// Makes the value, when there is a signal.
    hear: Hear,
    /// The program goes on for it.
    keeps: bool,
}

/// The work that the event loop waits for. The values of the script stay here.
pub struct Works {
    pool: Pool,
    waiting: RefCell<BTreeMap<u64, Work>>,
    lasting: RefCell<BTreeMap<u64, Lasting>>,
    next: Cell<u64>,
    files: Room,
    pipes: Room,
    computing: Room,
    /// The numbers of all that calls the script back, work or not.
    pub ids: AsyncIds,
}

impl Default for Works {
    fn default() -> Self {
        Self {
            pool: Pool::default(),
            waiting: RefCell::default(),
            lasting: RefCell::default(),
            next: Cell::default(),
            files: Room::new(HELD),
            pipes: Room::new(HELD),
            computing: Room::new(COMPUTING),
            ids: AsyncIds::default(),
        }
    }
}

impl Works {
    /// Does what `start` makes, then calls `done` from the event loop: with an error, or with
    /// nothing and what `finish` makes of the result. That it is not permitted is told the same
    /// way. What holds bytes starts when there is room for it and for all such work before it;
    /// the rest never waits for that. Returns its number.
    pub fn start<T: Send + 'static>(
        &self,
        rt: &Runtime,
        done: Rooted,
        start: Result<Start<T>, Failure>,
        finish: impl FnOnce(&mut Runtime, &State, Result<T, Failure>) -> JsResult<Value> + 'static,
    ) -> u64 {
        let id = self.number();
        let (weight, kind) = start
            .as_ref()
            .map_or((0, Kind::Files), |start| (start.weight, start.kind));
        let work = Work {
            done,
            context: Context::now(rt),
            ids: self.ids.next(),
            finish: finishing(finish),
            weight,
            kind,
            quit: start.as_ref().ok().and_then(|start| start.quit.clone()),
            keeps: true,
        };
        self.waiting.borrow_mut().insert(id, work);
        let start = match start {
            Ok(start) => start,
            Err(failure) => {
                self.pool.done(id, Box::new(failure));
                return id;
            }
        };
        if weight == 0 {
            (start.task)(rt).later(&self.pool, id);
            return id;
        }
        let task = start.task;
        let room = self.room(kind);
        room.delayed.borrow_mut().push_back(Delayed {
            weight,
            start: Box::new(move |rt, pool| task(rt).later(pool, id)),
        });
        self.start_delayed(rt, room);
        id
    }

    /// [`Self::start`] for what is done elsewhere: `begin` gets what sends the result. Returns its
    /// number, too.
    pub fn expect<T: Send + 'static>(
        &self,
        rt: &Runtime,
        done: Rooted,
        begin: Result<impl FnOnce(Reply<T>), Failure>,
        finish: impl FnOnce(&mut Runtime, &State, Result<T, Failure>) -> JsResult<Value> + 'static,
    ) -> u64 {
        let id = self.number();
        let work = Work {
            done,
            context: Context::now(rt),
            ids: self.ids.next(),
            finish: finishing(finish),
            weight: 0,
            kind: Kind::Files,
            quit: None,
            keeps: true,
        };
        self.waiting.borrow_mut().insert(id, work);
        match begin {
            Ok(begin) => begin(self.pool.reply(id)),
            Err(failure) => self.pool.done(id, Box::new(failure)),
        }
        id
    }

    /// Whether the program goes on for this work.
    pub fn keep(&self, id: u64, keeps: bool) {
        if let Some(work) = self.waiting.borrow_mut().get_mut(&id) {
            work.keeps = keeps;
        }
    }

    /// Lets work end early that can. Who started it still hears of its end.
    pub fn quit(&self, id: u64) {
        let waiting = self.waiting.borrow();
        if let Some(quit) = waiting.get(&id).and_then(|work| work.quit.as_ref()) {
            quit.store(true, Ordering::Relaxed);
        }
    }

    const fn room(&self, kind: Kind) -> &Room {
        match kind {
            Kind::Files => &self.files,
            Kind::Pipes => &self.pipes,
            Kind::Computing => &self.computing,
        }
    }

    /// Starts what there is room for now.
    fn start_delayed(&self, rt: &Runtime, room: &Room) {
        while let Some(next) = room.next() {
            (next.start)(rt, &self.pool);
        }
    }

    /// Takes the result or signal that was there first.
    fn take(&self) -> Option<Taken> {
        let (id, outcome) = self.pool.take()?;
        if let Some(work) = self.waiting.borrow_mut().remove(&id) {
            return Some(Taken::Done(work, outcome));
        }
        let lasting = self.lasting.borrow();
        // It may have ended since.
        Some(lasting.get(&id).map_or(Taken::Nothing, |one| {
            Taken::Heard(
                one.context.clone(),
                one.ids,
                one.tell.clone(),
                Rc::clone(&one.hear),
            )
        }))
    }

    /// For when work is finished: gives the room for what it held to what waits for it.
    fn release(&self, rt: &Runtime, weight: usize, kind: Kind) {
        if weight == 0 {
            return;
        }
        let room = self.room(kind);
        room.held.set(room.held.get() - weight);
        self.start_delayed(rt, room);
    }

    fn has_delayed(&self) -> bool {
        let any = |room: &Room| !room.delayed.borrow().is_empty();
        any(&self.files) || any(&self.pipes) || any(&self.computing)
    }

    /// A number for [`Self::last`], and what makes it tell the script something, from any
    /// thread.
    pub fn signal(&self) -> (u64, Signal) {
        let id = self.number();
        (id, self.pool.signal(id))
    }

    /// What makes number `id` tell the script something, from any thread.
    pub fn signal_of(&self, id: u64) -> Signal {
        self.pool.signal(id)
    }

    /// A number for [`Self::last`] that only [`Self::tell`] signals.
    pub fn number(&self) -> u64 {
        let id = self.next.get();
        self.next.set(id + 1);
        id
    }

    /// Has the event loop tell the script something once.
    pub fn tell(&self, id: u64) {
        self.pool.signal(id).send();
    }

    /// Calls `tell` with what `hear` gives for each signal, until [`Self::end_lasting`]. The
    /// program goes on for it.
    pub fn last(
        &self,
        rt: &Runtime,
        id: u64,
        tell: Rooted,
        hear: impl Fn(&mut Runtime) -> JsResult<Value> + 'static,
    ) {
        let lasting = Lasting {
            tell,
            context: Context::now(rt),
            ids: self.ids.next(),
            hear: Rc::new(hear),
            keeps: true,
        };
        self.lasting.borrow_mut().insert(id, lasting);
    }

    pub fn end_lasting(&self, id: u64) {
        let ended = self.lasting.borrow_mut().remove(&id);
        // Outside the borrow: values go with it.
        drop(ended);
    }

    /// Whether the program goes on for it.
    pub fn keep_lasting(&self, id: u64, keeps: bool) {
        if let Some(lasting) = self.lasting.borrow_mut().get_mut(&id) {
            lasting.keeps = keeps;
        }
    }

    /// Whether the program goes on for something.
    pub fn is_working(&self) -> bool {
        self.waiting.borrow().values().any(|one| one.keeps)
            || self.lasting.borrow().values().any(|one| one.keeps)
    }

    /// Whether there can be something to finish or to tell.
    pub fn is_heard(&self) -> bool {
        !self.waiting.borrow().is_empty() || !self.lasting.borrow().is_empty()
    }

    /// How many can be finished now.
    pub fn count_done(&self) -> usize {
        if !self.is_heard() {
            return 0;
        }
        self.pool.count_done()
    }

    /// Waits until one can be finished, for `time` at most. Whether one can.
    pub fn wait(&self, time: Duration) -> bool {
        self.pool.wait(time)
    }

    /// Ends all, for the end of the program: nobody is told any more. What waits for a thread
    /// is still done if it `starts`.
    pub fn end(&self, rt: &Runtime, state: &State, starts: bool) {
        if self.next.get() == 0 {
            return;
        }
        state.machine.end_waiting();
        let until = Instant::now() + END_TIME;
        while starts && self.has_delayed() {
            let time = until.saturating_duration_since(Instant::now());
            if time.is_zero() || !self.pool.wait(time) {
                break;
            }
            while let Some(taken) = self.take() {
                if let Taken::Done(work, _) = taken {
                    self.release(rt, work.weight, work.kind);
                }
            }
        }
        let time = until.saturating_duration_since(Instant::now());
        self.pool.end(starts, time);
        // Outside the borrow: values go with it.
        for room in [&self.files, &self.pipes, &self.computing] {
            drop(room.delayed.take());
        }
        drop(self.waiting.take());
        drop(self.lasting.take());
    }
}

/// What [`Works::take`] found.
enum Taken {
    Done(Work, Outcome),
    Heard(Context, Numbers, Rooted, Hear),
    /// A signal of what ended.
    Nothing,
}

/// What makes a value of the outcome of work.
fn finishing<T: Send + 'static>(
    finish: impl FnOnce(&mut Runtime, &State, Result<T, Failure>) -> JsResult<Value> + 'static,
) -> Finish {
    Box::new(move |rt, state, outcome| {
        let result = match outcome.downcast::<std::io::Result<T>>() {
            Ok(result) => result.map_err(Failure::System),
            // Only refusals are anything else.
            Err(other) => Err(refusal(other)),
        };
        finish(rt, state, result)
    })
}

fn refusal(outcome: Box<dyn Any + Send>) -> Failure {
    let failure = outcome.downcast::<Failure>();
    failure.map_or_else(
        |_| std::io::Error::other("an unknown result").into(),
        |failure| *failure,
    )
}

impl State {
    /// Finishes the work that was done first, or tells what there was a signal for: calls the
    /// script's function.
    pub fn finish_work(&self, rt: &mut Runtime) -> JsResult<()> {
        let (context, ids, tell, result) = match self.works.take() {
            None | Some(Taken::Nothing) => return Ok(()),
            Some(Taken::Done(work, outcome)) => {
                let result = work.context.run(rt, |rt| (work.finish)(rt, self, outcome));
                self.works.release(rt, work.weight, work.kind);
                (work.context, work.ids, work.done, result)
            }
            Some(Taken::Heard(context, ids, tell, hear)) => (context, ids, tell, hear(rt)),
        };
        let args = match result {
            Ok(value) => vec![Value::Undefined, value],
            Err(Throw::Value(error)) => vec![error],
            Err(stop) => return Err(stop),
        };
        let roots = rt.root_table();
        let _kept: Vec<_> = args.iter().map(|arg| roots.root(arg.clone())).collect();
        context.enter(rt);
        self.works.ids.enter(ids);
        rt.call(&tell.value(), &Value::Undefined, &args).map(drop)
    }
}
