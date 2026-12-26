// What `AsyncLocalStorage` keeps its stores in: a `Map` from storage to store, which the host
// takes along through promises, timers and what else calls back. It is replaced, not
// changed (except by `disable`), so what was started before keeps its own. `undefined` until a
// program uses it.
(function (natives) {
  "use strict";
  const { asyncContext: current, enterAsyncContext: enter } = natives;

  function within(context, run, self, args) {
    if (context === current()) return Reflect.apply(run, self, args);
    const former = enter(context);
    try { return Reflect.apply(run, self, args); } finally { enter(former); }
  }

  // `run`, as it would run here and now.
  function bound(run) {
    const context = current();
    return function (...args) { return within(context, run, this, args); };
  }

  return { current, enter, within, bound };
})
