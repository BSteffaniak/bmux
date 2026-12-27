// For the modules that are here so that programs load, though what they are for does not work yet:
// functions that say so, and classes to extend. (Missing functions of a module's own say so
// without this: see mod.rs.)
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");
  const { defineProperty, setPrototypeOf } = Object;

  // (`how` starts with a space.)
  const unavailable = (what, how = "") => fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", `Node's ${what}()${how} is not available in bmux js`);
  const last = (what) => what.slice(what.lastIndexOf(".") + 1);

  // A function that throws, or rejects its promise.
  function refusing(what, promised = false) {
    const name = last(what);
    if (!promised) return { [name]() { throw unavailable(what); } }[name];
    return { [name]() { return Promise.reject(unavailable(what)); } }[name];
  }

  function inherit(Class, Parent) {
    setPrototypeOf(Class.prototype, Parent.prototype);
    setPrototypeOf(Class, Parent);
  }

  // Adds methods that only refuse.
  function lacking(Class, what, names, promised) {
    for (const name of names.split(" ")) {
      defineProperty(Class.prototype, name, { value: refusing(`${what}.${name}`, promised), writable: true, configurable: true });
    }
  }

  // A class that programs extend and compare with, but that makes no objects.
  function closed(what, Parent, names) {
    const name = last(what);
    const Class = { [name]: function () { throw unavailable(what); } }[name];
    if (Parent) inherit(Class, Parent);
    if (names) lacking(Class, what, names);
    return Class;
  }

  // Exports that are made when a program asks for them.
  function lazily(exports, makers) {
    for (const name of Object.keys(makers)) {
      const set = (value) => defineProperty(exports, name, { value, writable: true, enumerable: true, configurable: true });
      defineProperty(exports, name, {
        get() {
          const value = makers[name]();
          set(value);
          return value;
        },
        set, enumerable: true, configurable: true,
      });
    }
    return exports;
  }

  return { unavailable, refusing, inherit, lacking, closed, lazily };
})
