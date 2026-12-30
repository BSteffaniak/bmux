// Errors on their way to another thread.
(function (natives, require) {
  "use strict";
  const types = require("util/types");
  const { defineProperty, getOwnPropertyDescriptor, getOwnPropertyNames, getPrototypeOf } = Object;
  const CLASSES = new Set(["Error", "EvalError", "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError", "AggregateError"].map((name) => globalThis[name]));

  return {
    // `[true, name of the class, [name, value, whether it is enumerable]...]` of an error, `[false,
    // value]` of what can be written down (`packs`), or a text that shows the rest.
    written: function written(error, packs) {
      if (types.isNativeError(error)) {
        let Class = getPrototypeOf(error)?.constructor;
        while (typeof Class === "function" && !CLASSES.has(Class)) Class = getPrototypeOf(Class);
        const properties = [];
        for (const name of new Set(["stack", ...getOwnPropertyNames(error)])) {
          let value;
          try {
            value = error[name];
          } catch {
            continue;
          }
          const enumerable = !!getOwnPropertyDescriptor(error, name)?.enumerable;
          if (types.isNativeError(value)) properties.push([name, written(value, packs), enumerable, true]);
          else if (packs(value)) properties.push([name, value, enumerable, false]);
        }
        return [true, Class?.name ?? "Error", properties];
      }
      return packs(error) ? [false, error] : natives.inspect(error);
    },
    // The error that this was.
    told: function told(error) {
      if (typeof error === "string") return { [Symbol.for("nodejs.util.inspect.custom")]: () => error };
      if (!error[0]) return error[1];
      const Class = globalThis[error[1]] ?? Error;
      const made = Class === AggregateError ? new Class([]) : new Class();
      for (const [name, value, enumerable, isError] of error[2]) {
        defineProperty(made, name, { value: isError ? told(value) : value, writable: true, enumerable, configurable: true });
      }
      return made;
    },
  };
})
