// What `setTimeout`, `setInterval` and `setImmediate` return. The host (schedule.rs) makes the
// objects, with `_idleTimeout`, `_onTimeout`, `_timerArgs` and `_repeat` (or `_onImmediate` and
// `_argv`) as in Node, and with the timer's number, which `natives` knows it by.
(function (natives, require) {
  "use strict";
  const { invalidType } = require("internal/errors");
  const kId = Symbol("id"), kHeld = Symbol("refed");

  class Timeout {
    // Starts it over. One that was called already is called again; one that was cleared is not.
    refresh() {
      if (this._idleTimeout !== -1 && !natives.timerRefresh(this[kId])) {
        natives.timerAgain(this, this[kId], this._onTimeout, this._idleTimeout, this._timerArgs, this[kHeld]);
      }
      return this;
    }
    unref() { return hold(this, false); }
    ref() { return hold(this, true); }
    hasRef() { return this[kHeld]; }
    close() {
      clearTimeout(this);
      return this;
    }
    get _destroyed() { return !natives.timerWaits(this[kId]); }
    [Symbol.toPrimitive]() { return this[kId]; }
  }

  class Immediate {
    unref() { return hold(this, false); }
    ref() { return hold(this, true); }
    hasRef() { return this._onImmediate !== null && this[kHeld]; }
    get _destroyed() { return !natives.timerWaits(this[kId]); }
  }

  function hold(timer, held) {
    if (timer[kHeld] !== held) {
      timer[kHeld] = held;
      natives.timerHold(timer[kId], held);
    }
    return timer;
  }

  const { clearTimeout, clearImmediate } = globalThis;
  for (const [Class, clear] of [[Timeout, clearTimeout], [Immediate, clearImmediate]]) {
    Object.defineProperty(Class.prototype, kHeld, { value: true, writable: true });
    Object.defineProperty(Class.prototype, Symbol.dispose, { value: { [Symbol.dispose]() { clear(this); } }[Symbol.dispose], writable: true, configurable: true });
  }

  return {
    timeout: Timeout.prototype,
    immediate: Immediate.prototype,
    id: kId,
    refuse(callback) { throw invalidType("callback", "function", callback); },
  };
})
