// Node's `timers/promises`.
(function (natives, require) {
  "use strict";
  const { aborted, fail, wantBoolean, wantNumber, wantObject, wantSignal } = require("internal/errors");
  const { setTimeout: startTimeout, clearTimeout, setImmediate: startImmediate, clearImmediate, setInterval: startInterval, clearInterval } = require("timers");

  function wantOptions(options) {
    wantObject(options, "options");
    const { signal, ref = true } = options;
    wantSignal(signal, "options.signal");
    wantBoolean(ref, "options.ref");
    if (signal?.aborted) throw aborted(signal);
    return { signal, ref };
  }

  // What `start` calls back for, unless the signal stops it.
  function wait(start, stop, value, options) {
    const { signal, ref } = wantOptions(options);
    return new Promise((resolve, reject) => {
      const onAbort = () => {
        stop(timer);
        reject(aborted(signal));
      };
      const timer = start(() => {
        signal?.removeEventListener("abort", onAbort);
        resolve(value);
      });
      if (!ref) timer.unref();
      signal?.addEventListener("abort", onAbort, { once: true });
    });
  }

  const orRejected = (start) => {
    try { return start(); } catch (error) { return Promise.reject(error); }
  };

  const functions = {
    setTimeout(delay, value, options = {}) {
      return orRejected(() => {
        if (delay !== undefined) wantNumber(delay, "delay");
        return wait((done) => startTimeout(done, delay), clearTimeout, value, options);
      });
    },
    setImmediate(value, options = {}) {
      return orRejected(() => wait(startImmediate, clearImmediate, value, options));
    },
    async* setInterval(delay, value, options = {}) {
      if (delay !== undefined) wantNumber(delay, "delay");
      const { signal, ref } = wantOptions(options);
      let missed = 0;
      let wake = null;
      const go = () => {
        wake?.();
        wake = null;
      };
      const timer = startInterval(() => { missed++; go(); }, delay);
      if (!ref) timer.unref();
      const onAbort = () => { clearInterval(timer); go(); };
      signal?.addEventListener("abort", onAbort, { once: true });
      try {
        while (!signal?.aborted) {
          if (missed === 0) await new Promise((resolve) => { wake = resolve; });
          for (; missed > 0; missed--) yield value;
        }
        throw aborted(signal);
      } finally {
        clearInterval(timer);
        signal?.removeEventListener("abort", onAbort);
      }
    },
  };

  const kScheduler = Symbol("kScheduler");
  class Scheduler {
    constructor() { throw fail(TypeError, "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor"); }
    yield() {
      if (!this[kScheduler]) throw fail(TypeError, "ERR_INVALID_THIS", 'Value of "this" must be of type Scheduler');
      return functions.setImmediate();
    }
    wait(delay, options) {
      if (!this[kScheduler]) throw fail(TypeError, "ERR_INVALID_THIS", 'Value of "this" must be of type Scheduler');
      return functions.setTimeout(delay, undefined, options);
    }
  }
  const scheduler = Object.create(Scheduler.prototype, { [kScheduler]: { value: true, enumerable: true } });
  return { ...functions, scheduler };
})
