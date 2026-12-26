// Node's `timers`: the global functions, and what `util.promisify` makes of them.
(function (natives, require) {
  "use strict";
  const { setTimeout, clearTimeout, setImmediate, clearImmediate, setInterval, clearInterval } = globalThis;
  for (const start of [setTimeout, setImmediate]) {
    Object.defineProperty(start, Symbol.for("nodejs.util.promisify.custom"), {
      enumerable: true, configurable: true,
      get() { return require("timers/promises")[start.name]; },
    });
  }
  return Object.defineProperty({ setTimeout, clearTimeout, setImmediate, clearImmediate, setInterval, clearInterval }, "promises", {
    enumerable: true, configurable: true,
    get() { return require("timers/promises"); },
  });
})
