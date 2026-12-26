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

use crate::host::State;
use crate::machine::Failure;
use crate::machine::tasks::{Outcome, Pool, Signal, Task};

/// What the end of the program waits for work that runs. Node waits without a bound, which a
/// pipe nobody reads makes forever.
const END_TIME: Duration = Duration::from_millis(500);

/// How many bytes unfinished work may hold together, outside of the script's memory: that much on
/// files, and as much on what may wait for another, such as pipes. One that needs more is alone.
const HELD: usize = 16 * 1024 * 1024;

/// Makes something with what is in the script's memory then.
type Make<T> = Box<dyn FnOnce(&Runtime) -> T>;

/// A task that is made when there is room for the bytes it holds until it is finished.
pub struct Start<T> {
    weight: usize,
    may_wait: bool,
    quit: Option<Arc<AtomicBool>>,
    task: Make<Task<T>>,
}

impl<T: 'static> Start<T> {
    /// `may_wait` is for what another has to go on for, who may need other work of this program.
    pub fn holding(
        weight: usize,
        may_wait: bool,
        task: impl FnOnce(&Runtime) -> Task<T> + 'static,
    ) -> Self {
        Self {
            weight,
            may_wait,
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
            may_wait: false,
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
    finish: Finish,
    weight: usize,
    may_wait: bool,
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
#[derive(Default)]
struct Room {
    /// The bytes held by what was started and is not finished.
    held: Cell<usize>,
    /// In the order the script asked for it.
    delayed: RefCell<VecDeque<Delayed>>,
}

impl Room {
    const fn is_enough(&self, weight: usize) -> bool {
        let held = self.held.get();
        held == 0 || held.saturating_add(weight) <= HELD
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
    /// Makes the value, when there is a signal.
    hear: Hear,
    /// The program goes on for it.
    keeps: bool,
}

/// The work that the event loop waits for. The values of the script stay here.
#[derive(Default)]
pub struct Works {
    pool: Pool,
    waiting: RefCell<BTreeMap<u64, Work>>,
    lasting: RefCell<BTreeMap<u64, Lasting>>,
    next: Cell<u64>,
    files: Room,
    /// Apart from the files, which may be what empties a pipe.
    pipes: Room,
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
        let id = self.next.get();
        self.next.set(id + 1);
        let finish = move |rt: &mut Runtime, state: &State, outcome: Outcome| {
            let result = match outcome.downcast::<std::io::Result<T>>() {
                Ok(result) => result.map_err(Failure::System),
                // Only what is put here below is anything else.
                Err(other) => Err(refusal(other)),
            };
            finish(rt, state, result)
        };
        let finish = Box::new(finish);
        let (weight, may_wait) = start
            .as_ref()
            .map_or((0, false), |start| (start.weight, start.may_wait));
        let work = Work {
            done,
            finish,
            weight,
            may_wait,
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
        let room = self.room(may_wait);
        room.delayed.borrow_mut().push_back(Delayed {
            weight,
            start: Box::new(move |rt, pool| task(rt).later(pool, id)),
        });
        self.start_delayed(rt, room);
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

    const fn room(&self, may_wait: bool) -> &Room {
        if may_wait { &self.pipes } else { &self.files }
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
            Taken::Heard(one.tell.clone(), Rc::clone(&one.hear))
        }))
    }

    /// For when work is finished: gives the room for what it held to what waits for it.
    fn release(&self, rt: &Runtime, weight: usize, may_wait: bool) {
        if weight == 0 {
            return;
        }
        let room = self.room(may_wait);
        room.held.set(room.held.get() - weight);
        self.start_delayed(rt, room);
    }

    fn has_delayed(&self) -> bool {
        let any = |room: &Room| !room.delayed.borrow().is_empty();
        any(&self.files) || any(&self.pipes)
    }

    /// A number for [`Self::last`], and what makes it tell the script something, from any
    /// thread.
    pub fn signal(&self) -> (u64, Signal) {
        let id = self.next.get();
        self.next.set(id + 1);
        (id, self.pool.signal(id))
    }

    /// Calls `tell` with what `hear` gives for each signal, until [`Self::end_lasting`]. The
    /// program goes on for it.
    pub fn last(
        &self,
        id: u64,
        tell: Rooted,
        hear: impl Fn(&mut Runtime) -> JsResult<Value> + 'static,
    ) {
        let lasting = Lasting {
            tell,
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
                    self.release(rt, work.weight, work.may_wait);
                }
            }
        }
        let time = until.saturating_duration_since(Instant::now());
        self.pool.end(starts, time);
        // Outside the borrow: values go with it.
        drop((self.files.delayed.take(), self.pipes.delayed.take()));
        drop(self.waiting.take());
        drop(self.lasting.take());
    }
}

/// What [`Works::take`] found.
enum Taken {
    Done(Work, Outcome),
    Heard(Rooted, Hear),
    /// A signal of what ended.
    Nothing,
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
        let (tell, result) = match self.works.take() {
            None | Some(Taken::Nothing) => return Ok(()),
            Some(Taken::Done(work, outcome)) => {
                let result = (work.finish)(rt, self, outcome);
                self.works.release(rt, work.weight, work.may_wait);
                (work.done, result)
            }
            Some(Taken::Heard(tell, hear)) => (tell, hear(rt)),
        };
        let args = match result {
            Ok(value) => vec![Value::Undefined, value],
            Err(Throw::Value(error)) => vec![error],
            Err(stop) => return Err(stop),
        };
        let roots = rt.root_table();
        let _kept: Vec<_> = args.iter().map(|arg| roots.root(arg.clone())).collect();
        rt.call(&tell.value(), &Value::Undefined, &args).map(drop)
    }
}
