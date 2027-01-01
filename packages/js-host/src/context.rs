//! The async context of what a program starts: Node's `AsyncLocalStorage` keeps its stores in
//! it. The engine takes it along through promises, and this through the event loop.

use std::cell::Cell;

use bmux_js::host::Rooted;
use bmux_js::{Runtime, Value};

/// The context something was started in, to be the current one again in what follows from it.
/// It holds nothing in a program that uses none.
#[derive(Debug, Clone, Default)]
pub struct Context(Option<Rooted>);

impl Context {
    /// The current one.
    pub fn now(rt: &Runtime) -> Self {
        Self::of(rt, rt.async_context())
    }

    pub fn of(rt: &Runtime, value: Value) -> Self {
        Self(matches!(value, Value::Object(_)).then(|| rt.root_table().root(value)))
    }

    pub fn value(&self) -> Value {
        self.0.as_ref().map_or(Value::Undefined, Rooted::value)
    }

    /// Makes this the current context, until the turn ends.
    pub fn enter(&self, rt: &mut Runtime) {
        rt.set_async_context(&self.value());
    }

    /// Runs `run` in this context, then goes back to the one that is current now.
    pub fn run<T>(&self, rt: &mut Runtime, run: impl FnOnce(&mut Runtime) -> T) -> T {
        let former = Self::now(rt);
        rt.set_async_context(&self.value());
        let result = run(rt);
        rt.set_async_context(&former.value());
        result
    }
}

/// What `async_hooks.executionAsyncId` and `triggerAsyncId` say while something runs: its number,
/// and that of what ran when it was set. What no number is for has zeros, as microtasks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Numbers {
    pub own: u64,
    pub trigger: u64,
}

/// Those of the main program.
pub const MAIN: Numbers = Numbers { own: 1, trigger: 0 };

/// Gives out [`Numbers`].
#[derive(Debug)]
pub struct AsyncIds {
    last: Cell<u64>,
    now: Cell<Numbers>,
}

impl Default for AsyncIds {
    fn default() -> Self {
        Self {
            last: Cell::new(MAIN.own),
            now: Cell::default(),
        }
    }
}

impl AsyncIds {
    /// For what is set now.
    pub fn next(&self) -> Numbers {
        let own = self.last.get() + 1;
        self.last.set(own);
        Numbers {
            own,
            trigger: self.now.get().own,
        }
    }

    pub const fn now(&self) -> Numbers {
        self.now.get()
    }

    /// What has these begins to run.
    pub fn enter(&self, numbers: Numbers) {
        self.now.set(numbers);
    }

    /// Nothing runs any more.
    pub fn leave(&self) {
        self.now.set(Numbers::default());
    }
}
