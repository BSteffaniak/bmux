// `assert.AssertionError`, as Node's.
(function (natives, require) {
  "use strict";
  const { wantObject } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const { defineProperty } = Object;

  // Only errors need them.
  const messages = () => require("internal/assertion-message");
  const isDiffed = (operator) => operator === "deepStrictEqual" || operator === "strictEqual" || operator === "partialDeepStrictEqual";
  const isObject = (value) => typeof value === "object" && value !== null;

  // An error without its stack, which would only be in the way.
  function plain(error) {
    const copy = Object.assign({ __proto__: Object.getPrototypeOf(error) }, error);
    defineProperty(copy, "message", { value: error.message });
    if (Object.hasOwn(error, "cause")) {
      const { cause } = error;
      defineProperty(copy, "cause", { value: natives.typeOf(cause) === "Error" || cause instanceof Error ? plain(cause) : cause });
    }
    return copy;
  }

  // Long strings are not repeated in full.
  function shortened(text) {
    const lines = text.split("\n", 11);
    if (lines.length > 10) return `${lines.slice(0, 10).join("\n")}\n...`;
    return text.length > 512 ? `${text.slice(512)}...` : text;
  }

  class AssertionError extends Error {
    constructor(options) {
      wantObject(options, "options");
      const { message, operator, stackStartFn, stackStartFunction, details, diff = "simple" } = options;
      let { actual, expected } = options;
      if (message == null && isObject(actual) && isObject(expected) && actual instanceof Error && expected instanceof Error && "stack" in actual && "stack" in expected) {
        actual = plain(actual);
        expected = plain(expected);
      }
      if (isDiffed(operator)) super(messages().compared(actual, expected, operator, message, diff));
      else super(message != null ? String(message) : messages().described(actual, expected, operator, diff));

      this.generatedMessage = !message;
      defineProperty(this, "name", { value: "AssertionError [ERR_ASSERTION]", enumerable: false, writable: true, configurable: true });
      this.code = "ERR_ASSERTION";
      this.actual = details ? undefined : actual;
      this.expected = details ? undefined : expected;
      this.operator = details ? undefined : operator;
      for (let i = 0; i < (details?.length ?? 0); i++) {
        for (const [name, key] of [["message", "message"], ["actual", "actual"], ["expected", "expected"], ["operator", "operator"], ["stack trace", "stack"]]) {
          this[`${name} ${i}`] = details[i][key];
        }
      }
      Error.captureStackTrace(this, stackStartFn || stackStartFunction);
      // The stack begins with the name it has when it is first looked at.
      void this.stack;
      this.name = "AssertionError";
      this.diff = diff;
    }

    toString() { return `${this.name} [${this.code}]: ${this.message}`; }

    [inspect.custom](depth, options) {
      const { actual, expected } = this;
      if (typeof actual === "string") this.actual = shortened(actual);
      if (typeof expected === "string") this.expected = shortened(expected);
      try {
        // The message shows the values already.
        return inspect(this, { ...options, customInspect: false, depth: 0 });
      } finally {
        this.actual = actual;
        this.expected = expected;
      }
    }
  }
  return AssertionError;
})
