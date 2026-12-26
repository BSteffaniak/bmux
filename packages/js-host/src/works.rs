//! What was started on other threads, and the functions of the script that hear of its end.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::Duration;

use bmux_js::host::Rooted;
use bmux_js::value::Throw;
use bmux_js::{JsResult, Runtime, Value};

use crate::host::State;
use crate::machine::Failure;
use crate::machine::tasks::{Outcome, Pool, Task};

/// What the end of the program waits for work that runs. Node waits without a bound, which a
/// pipe nobody reads makes forever.
const END_TIME: Duration = Duration::from_millis(500);

/// Makes a value of what a task found.
type Finish = Box<dyn FnOnce(&mut Runtime, &State, Outcome) -> JsResult<Value>>;

struct Work {
    /// `(error, value)`
    done: Rooted,
    finish: Finish,
}

/// The work that the event loop waits for. The values of the script stay here.
#[derive(Default)]
pub struct Works {
    pool: Pool,
    waiting: RefCell<BTreeMap<u64, Work>>,
    next: Cell<u64>,
}

impl Works {
    /// Does `task`, then calls `done` from the event loop: with an error, or with nothing and
    /// what `finish` makes of the result. That it is not permitted is told the same way.
    pub fn start<T: Send + 'static>(
        &self,
        done: Rooted,
        task: Result<Task<T>, Failure>,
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
        self.waiting.borrow_mut().insert(id, Work { done, finish });
        match task {
            Ok(task) => task.later(&self.pool, id),
            Err(failure) => self.pool.done(id, Box::new(failure)),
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
    pub fn end(&self, state: &State, starts: bool) {
        if self.next.get() == 0 {
            return;
        }
        state.machine.end_waiting();
        self.pool.end(starts, END_TIME);
        // Outside the borrow: values go with it.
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
        let Some((id, outcome)) = self.works.pool.take() else {
            return Ok(());
        };
        let Some(work) = self.works.waiting.borrow_mut().remove(&id) else {
            return Ok(());
        };
        let args = match (work.finish)(rt, self, outcome) {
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
