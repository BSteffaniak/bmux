// `util.deprecate`.
(function (natives, require, process) {
  "use strict";
  const { wantString } = require("internal/errors");
  const { defineProperty, setPrototypeOf } = Object;

  const warned = new Set();
  function deprecate(fn, message, code) {
    if (code !== undefined) wantString(code, "code");
    let done = false;
    function deprecated(...args) {
      if (!done) {
        done = true;
        if (code === undefined || !warned.has(code)) {
          if (code !== undefined) warned.add(code);
          if (!process.noDeprecation) process.emitWarning(message, "DeprecationWarning", code, deprecated);
        }
      }
      return new.target ? Reflect.construct(fn, args, new.target) : Reflect.apply(fn, this, args);
    }
    setPrototypeOf(deprecated, fn);
    if (fn.prototype) deprecated.prototype = fn.prototype;
    defineProperty(deprecated, "length", { ...Object.getOwnPropertyDescriptor(fn, "length") });
    return deprecated;
  }
  return deprecate;
})
