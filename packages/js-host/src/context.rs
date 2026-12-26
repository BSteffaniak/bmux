//! The async context of what a program starts: Node's `AsyncLocalStorage` keeps its stores in
//! it. The engine takes it along through promises, and this through the event loop.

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
