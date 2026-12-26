//! What was started on other threads, and the functions of the script that hear of its end.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bmux_js::host::Rooted;
use bmux_js::value::Throw;
use bmux_js::{JsResult, Runtime, Value};

use crate::host::State;
use crate::machine::Failure;
use crate::machine::tasks::{Outcome, Pool, Task};

/// What the end of the program waits for work that runs. Node waits without a bound, which a
/// pipe nobody reads makes forever.
const END_TIME: Duration = Duration::from_millis(500);

/// How many bytes unfinished work may hold together, outside of the script's memory. One that
/// needs more is alone.
const HELD: usize = 16 * 1024 * 1024;

/// Makes something with what is in the script's memory then.
type Make<T> = Box<dyn FnOnce(&Runtime) -> T>;

/// A task that is made when there is room for the bytes it holds until it is finished.
pub struct Start<T> {
    weight: usize,
    at_once: bool,
    task: Make<Task<T>>,
}

impl<T: 'static> Start<T> {
    pub fn holding(weight: usize, task: impl FnOnce(&Runtime) -> Task<T> + 'static) -> Self {
        Self {
            weight,
            at_once: false,
            task: Box::new(task),
        }
    }
}

impl<T: Send + 'static> From<Task<T>> for Start<T> {
    fn from(task: Task<T>) -> Self {
        Self {
            weight: 0,
            at_once: task.is_at_once(),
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
}

/// Starts a task in the pool.
type Begin = Box<dyn FnOnce(&Runtime, &Pool)>;

/// Work that waits for room.
struct Delayed {
    weight: usize,
    start: Begin,
}

/// The work that the event loop waits for. The values of the script stay here.
#[derive(Default)]
pub struct Works {
    pool: Pool,
    waiting: RefCell<BTreeMap<u64, Work>>,
    next: Cell<u64>,
    /// The bytes held by what was started and is not finished.
    held: Cell<usize>,
    /// In the order the script asked for it.
    delayed: RefCell<VecDeque<Delayed>>,
}

impl Works {
    /// Does what `start` makes, when there is room for it and for all before it, then calls
    /// `done` from the event loop: with an error, or with nothing and what `finish` makes of the
    /// result. That it is not permitted is told the same way.
    pub fn start<T: Send + 'static>(
        &self,
        rt: &Runtime,
        done: Rooted,
        start: Result<Start<T>, Failure>,
        finish: impl FnOnce(&mut Runtime, &State, Result<T, Failure>) -> JsResult<Value> + 'static,
    ) {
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
        let weight = start.as_ref().map_or(0, |start| start.weight);
        let work = Work {
            done,
            finish,
            weight,
        };
        self.waiting.borrow_mut().insert(id, work);
        let start = match start {
            Ok(start) => start,
            Err(failure) => return self.pool.done(id, Box::new(failure)),
        };
        if start.at_once || (self.delayed.borrow().is_empty() && self.has_room(weight)) {
            self.held.set(self.held.get() + weight);
            (start.task)(rt).later(&self.pool, id);
            return;
        }
        let task = start.task;
        self.delayed.borrow_mut().push_back(Delayed {
            weight,
            start: Box::new(move |rt, pool| task(rt).later(pool, id)),
        });
    }

    const fn has_room(&self, weight: usize) -> bool {
        let held = self.held.get();
        weight == 0 || held == 0 || held.saturating_add(weight) <= HELD
    }

    /// Takes the result that was there first, with its work.
    fn take(&self) -> Option<(Work, Outcome)> {
        let (id, outcome) = self.pool.take()?;
        let work = self.waiting.borrow_mut().remove(&id)?;
        Some((work, outcome))
    }

    /// For when what held `weight` bytes is finished: starts what there is room for now.
    fn release(&self, rt: &Runtime, weight: usize) {
        self.held.set(self.held.get() - weight);
        loop {
            let mut delayed = self.delayed.borrow_mut();
            let first = delayed.front().map(|first| first.weight);
            if !first.is_some_and(|weight| self.has_room(weight)) {
                return;
            }
            let Some(first) = delayed.pop_front() else {
                return;
            };
            drop(delayed);
            self.held.set(self.held.get() + first.weight);
            (first.start)(rt, &self.pool);
        }
    }

    /// How many are not finished.
    pub fn waiting(&self) -> usize {
        self.waiting.borrow().len()
    }

    /// How many can be finished now.
    pub fn count_done(&self) -> usize {
        if self.waiting() == 0 {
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
        while starts && !self.delayed.borrow().is_empty() {
            let time = until.saturating_duration_since(Instant::now());
            if time.is_zero() || !self.pool.wait(time) {
                break;
            }
            while let Some((work, outcome)) = self.take() {
                drop(outcome);
                self.release(rt, work.weight);
            }
        }
        let time = until.saturating_duration_since(Instant::now());
        self.pool.end(starts, time);
        // Outside the borrow: values go with it.
        drop(self.delayed.take());
        drop(self.waiting.take());
    }
}

fn refusal(outcome: Box<dyn Any + Send>) -> Failure {
    let failure = outcome.downcast::<Failure>();
    failure.map_or_else(
        |_| std::io::Error::other("an unknown result").into(),
        |failure| *failure,
    )
}

impl State {
    /// Finishes the work that was done first: calls the script's function.
    pub fn finish_work(&self, rt: &mut Runtime) -> JsResult<()> {
        let Some((work, outcome)) = self.works.take() else {
            return Ok(());
        };
        let result = (work.finish)(rt, self, outcome);
        self.works.release(rt, work.weight);
        let args = match result {
            Ok(value) => vec![Value::Undefined, value],
            Err(Throw::Value(error)) => vec![error],
            Err(stop) => return Err(stop),
        };
        let roots = rt.root_table();
        let _kept: Vec<_> = args.iter().map(|arg| roots.root(arg.clone())).collect();
        rt.call(&work.done.value(), &Value::Undefined, &args)
            .map(drop)
    }
}
