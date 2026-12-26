// Node's `tty`.
(function (natives, require, process) {
  "use strict";
  const { isInteger } = Number;
  const exports = {
    isatty(fd) { return isInteger(fd) && fd >= 0 && fd <= 2147483647 && natives.isTerminal(fd); },
  };
  // Many programs only ask that: the streams are compiled when one uses them.
  for (const name of ["ReadStream", "WriteStream"]) {
    Object.defineProperty(exports, name, {
      get: () => require("internal/terminal")[name],
      set(value) { Object.defineProperty(exports, name, { value, writable: true }); },
      enumerable: true, configurable: true,
    });
  }
  return exports;
})
