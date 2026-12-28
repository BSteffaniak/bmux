// Node's `assert`. The words of its messages follow Node (lib/assert.js, MIT licensed, © Node.js
// contributors).
(function (natives, require, process) {
  "use strict";
  const { fail: failure, described, invalidType, invalidValue, wantFunction, wantOneOf } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const AssertionError = require("internal/assertion-error");
  let compare; // Read when values are first compared deeply.
  const same = () => (compare ??= require("internal/compare"));
  const { defineProperty } = Object;

  const isRegExp = (value) => natives.typeOf(value) === "RegExp";
  const isError = (value) => natives.typeOf(value) === "Error" || value instanceof Error;
  const kOptions = Symbol("options");
  const NOTHING = {};

  function Assert(options) {
    if (!new.target) throw failure(TypeError, "ERR_CONSTRUCT_CALL_REQUIRED", "Class constructor Assert cannot be invoked without `new`");
    options = Object.assign({ __proto__: null, strict: true, skipPrototype: false }, options);
    if (options.diff !== undefined) wantOneOf(options.diff, "options.diff", ["simple", "full"]);
    this.AssertionError = AssertionError;
    defineProperty(this, kOptions, { value: options });
    if (options.strict) Object.assign(this, strictNames(this));
  }
  const strictNames = (from) => ({ equal: from.strictEqual, deepEqual: from.deepStrictEqual, notEqual: from.notStrictEqual, notDeepEqual: from.notDeepStrictEqual });

  // `self` is what the function was called on: an `Assert`, whose options count, or anything.
  const optionsOf = (self) => self?.[kOptions];
  function refuse(self, stackStartFn, actual, expected, message, operator = stackStartFn.name) {
    if (message instanceof Error) throw message;
    throw new AssertionError({ actual, expected, message, operator, stackStartFn, diff: optionsOf(self)?.diff });
  }

  const { prototype } = Assert;
  // Those that compare two values: the name, the operator in messages if it is another, and the
  // comparison.
  for (const [name, operator, holds] of [
    // eslint-disable-next-line eqeqeq
    ["equal", "==", (a, b) => a == b || (Number.isNaN(a) && Number.isNaN(b))],
    // eslint-disable-next-line eqeqeq
    ["notEqual", "!=", (a, b) => a != b && !(Number.isNaN(a) && Number.isNaN(b))],
    ["deepEqual", undefined, (a, b) => same().loose(a, b)],
    ["notDeepEqual", undefined, (a, b) => !same().loose(a, b)],
    ["deepStrictEqual", undefined, (a, b, options) => same().strict(a, b, options?.skipPrototype)],
    ["notDeepStrictEqual", undefined, (a, b, options) => !same().strict(a, b, options?.skipPrototype)],
    ["strictEqual", undefined, Object.is],
    ["notStrictEqual", undefined, (a, b) => !Object.is(a, b)],
    ["partialDeepStrictEqual", undefined, (a, b) => same().partial(a, b)],
  ]) {
    prototype[name] = { [name](actual, expected, message) {
      if (arguments.length < 2) throw failure(TypeError, "ERR_MISSING_ARGS", 'The "actual" and "expected" arguments must be specified');
      if (!holds(actual, expected, optionsOf(this))) refuse(this, prototype[name], actual, expected, message, operator);
    } }[name];
  }

  // How much of a line is looked at on each side of a call.
  const MAX_BEFORE = 1000, MAX_AFTER = 10000;

  // What the call that led here looks like in its source, if it can be told.
  function callText(start) {
    const place = {};
    const { stackTraceLimit, prepareStackTrace } = Error;
    try {
      Error.stackTraceLimit = 1;
      Error.prepareStackTrace = undefined;
      Error.captureStackTrace(place, start);
    } finally {
      Error.stackTraceLimit = stackTraceLimit;
      Error.prepareStackTrace = prepareStackTrace;
    }
    const [, file, line, column] = /(?:\(|at )([^()\n]*):(\d+):(\d+)\)?$/.exec(place.stack) ?? [];
    const whole = file && natives.sourceLine(file, +line);
    if (typeof whole !== "string") return undefined;
    // Little of a line that may be a whole program.
    const first = Math.max(0, column - 1 - MAX_BEFORE);
    const code = whole.slice(first, column - 1 + MAX_AFTER);
    // From the names before the function's to the parenthesis that closes the call, or the end of
    // the line.
    const at = column - 1 - first;
    // (That of `a["b"]()` is told at its parenthesis.)
    const names = /(?:[\w$]*\s*(?:\?\.|\.|\[[^[\]]*\]\s*(?:\?\.|\.)?)\s*)*$/.exec(code.slice(0, at))[0];
    const start0 = at - names.length;
    let depth = 0;
    let end = code.length;
    const token = /(["'`])(?:\\.|(?!\1).)*\1?|\/\/.*|\/\*.*?\*\/|[();]/g;
    token.lastIndex = at;
    for (let found; (found = token.exec(code)) !== null;) {
      if (found[0] === "(") depth++;
      else if (found[0] === ")" && --depth === 0) {
        end = token.lastIndex;
        break;
      }
    }
    return code.slice(start0, end).replace(/[\0-\x08\x0b\x0c\x0e-\x1f]/g, (c) => (c === "\b" ? "\\b" : c === "\f" ? "\\f" : `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`));
  }

  function check(start, args) {
    let [value, message] = args;
    if (value) return;
    let generated = false;
    if (args.length === 0) {
      generated = true;
      message = "No value argument passed to `assert.ok()`";
    } else if (message == null) {
      generated = true;
      const text = callText(start);
      message = text && `The expression evaluated to a falsy value:\n\n  ${text}\n`;
    } else if (isError(message)) throw message;
    const error = new AssertionError({ actual: value, expected: true, message, operator: "==", stackStartFn: start });
    error.generatedMessage = generated;
    throw error;
  }
  function assert(...args) { check(assert, args); }
  function strict(...args) { check(strict, args); }
  defineProperty(assert, "name", { value: "ok", configurable: true });
  prototype.ok = function ok(...args) { check(ok, args); };

  let warned = false;
  prototype.fail = function fail(actual, expected, message, operator, stackStartFn) {
    const count = arguments.length;
    const plain = actual == null && count <= 1;
    if (plain) message = "Failed";
    else if (count === 1) {
      message = actual;
      actual = undefined;
    } else {
      if (!warned) {
        warned = true;
        process.emitWarning("assert.fail() with more than one argument is deprecated. Please use assert.strictEqual() instead or only pass a message.", "DeprecationWarning", "DEP0094");
      }
      if (count === 2) operator = "!=";
    }
    if (message instanceof Error) throw message;
    const error = new AssertionError({ actual, expected, message, operator: operator === undefined ? "fail" : operator, stackStartFn: stackStartFn || fail, diff: optionsOf(this)?.diff });
    if (plain) error.generatedMessage = true;
    throw error;
  };

  // ---------- Exceptions ----------
  function caught(run) {
    wantFunction(run, "fn");
    try { run(); } catch (error) { return error; }
    return NOTHING;
  }
  const isPromise = (value) => value !== null && typeof value === "object" && (natives.typeOf(value) === "Promise" || (typeof value.then === "function" && typeof value.catch === "function"));
  async function rejected(run) {
    let promise = run;
    if (typeof run === "function") {
      promise = run();
      if (!isPromise(promise)) throw failure(TypeError, "ERR_INVALID_RETURN_VALUE", `Expected instance of Promise to be returned from the "promiseFn" function but got ${described(promise)}.`);
    } else if (!isPromise(run)) throw invalidType("promiseFn", ["Function", "Promise"], run);
    try { await promise; } catch (error) { return error; }
    return NOTHING;
  }

  // The parts of an error or of what it should be like, to show them side by side.
  class Comparison {
    constructor(from, keys, actual) {
      for (const key of keys) {
        if (!(key in from)) continue;
        const matches = actual !== undefined && typeof actual[key] === "string" && isRegExp(from[key]) && from[key].exec(actual[key]) !== null;
        this[key] = matches ? actual[key] : from[key];
      }
    }
  }

  function wantLike(self, start, actual, expected, message) {
    const keys = Object.keys(expected);
    if (expected instanceof Error) keys.push("name", "message");
    else if (keys.length === 0) throw invalidValue("error", expected, "may not be an empty object");
    for (const key of keys) {
      if (typeof actual[key] === "string" && isRegExp(expected[key]) && expected[key].exec(actual[key]) !== null) continue;
      if (key in actual && same().strict(actual[key], expected[key])) continue;
      if (message) refuse(self, start, actual, expected, message);
      const error = new AssertionError({ actual: new Comparison(actual, keys), expected: new Comparison(expected, keys, actual), operator: "deepStrictEqual", stackStartFn: start });
      throw Object.assign(error, { actual, expected, operator: start.name });
    }
  }

  // Throws unless an exception is one of the `expected`.
  function wantMatch(self, start, actual, expected, message) {
    const diff = optionsOf(self)?.diff;
    let generated;
    if (isRegExp(expected)) {
      const text = String(actual);
      if (expected.exec(text) !== null) return;
      generated = `The input did not match the regular expression ${inspect(expected)}. Input:\n\n${inspect(text)}\n`;
    } else if (typeof expected !== "function") {
      if (typeof actual === "object" && actual !== null) {
        wantLike(self, start, actual, expected, message);
        return;
      }
      const error = new AssertionError({ actual, expected, message, operator: "deepStrictEqual", stackStartFn: start, diff });
      error.operator = start.name;
      throw error;
    } else if (expected.prototype !== undefined && actual instanceof expected) return;
    else if (Error.isPrototypeOf(expected)) {
      generated = `The error is expected to be an instance of "${expected.name}". Received `;
      if (isError(actual)) {
        const name = actual.constructor?.name || actual.name;
        generated += expected.name === name ? "an error with identical name but a different prototype." : `"${name}"`;
        if (actual.message) generated += `\n\nError message:\n\n${actual.message}`;
      } else generated += `"${inspect(actual, { depth: -1 })}"`;
    } else {
      const result = Reflect.apply(expected, {}, [actual]);
      if (result === true) return;
      generated = `The ${expected.name ? `"${expected.name}" ` : ""}validation function is expected to return "true". Received ${inspect(result)}`;
      if (isError(actual)) generated += `\n\nCaught error:\n\n${actual}`;
    }
    const error = new AssertionError({ actual, expected, message: message || generated, operator: start.name, stackStartFn: start, diff });
    error.generatedMessage = !message;
    throw error;
  }

  function wantFailure(self, start, kind, actual, args) {
    let [expected, message] = args;
    const wrong = () => invalidType("error", ["Object", "Error", "Function", "RegExp"], expected);
    if (typeof expected === "string") {
      if (args.length === 2) throw wrong();
      const ambiguous = (what) => failure(TypeError, "ERR_AMBIGUOUS_ARGUMENT", `The "error/message" argument is ambiguous. ${what} is identical to the message.`);
      if (typeof actual === "object" && actual !== null) {
        if (actual.message === expected) throw ambiguous(`The error message "${actual.message}"`);
      } else if (actual === expected) throw ambiguous(`The error "${actual}"`);
      message = expected;
      expected = undefined;
    } else if (expected != null && typeof expected !== "object" && typeof expected !== "function") throw wrong();
    if (actual === NOTHING) {
      const details = `${expected?.name ? ` (${expected.name})` : ""}${message ? `: ${message}` : "."}`;
      refuse(self, start, undefined, expected, `Missing expected ${kind}${details}`);
    }
    if (expected) wantMatch(self, start, actual, expected, message);
  }

  function wantNoFailure(self, start, kind, actual, args) {
    if (actual === NOTHING) return;
    let [expected, message] = args;
    if (typeof expected === "string") {
      message = expected;
      expected = undefined;
    }
    const isExpected = () => {
      if (isRegExp(expected)) return expected.exec(String(actual)) !== null;
      if (typeof expected !== "function") throw invalidType("expected", ["Function", "RegExp"], expected);
      if (expected.prototype !== undefined && actual instanceof expected) return true;
      return !Error.isPrototypeOf(expected) && Reflect.apply(expected, {}, [actual]) === true;
    };
    if (expected && !isExpected()) throw actual;
    refuse(self, start, actual, expected, `Got unwanted ${kind}${message ? `: ${message}` : "."}\nActual message: "${actual?.message}"`);
  }

  Object.assign(prototype, {
    throws(run, ...args) { wantFailure(this, prototype.throws, "exception", caught(run), args); },
    async rejects(run, ...args) { wantFailure(this, prototype.rejects, "rejection", await rejected(run), args); },
    doesNotThrow(run, ...args) { wantNoFailure(this, prototype.doesNotThrow, "exception", caught(run), args); },
    async doesNotReject(run, ...args) { wantNoFailure(this, prototype.doesNotReject, "rejection", await rejected(run), args); },
    ifError(error) {
      if (error === null || error === undefined) return;
      let message = "ifError got unwanted exception: ";
      if (typeof error === "object" && typeof error.message === "string") message += error.message.length === 0 && error.constructor ? error.constructor.name : error.message;
      else message += inspect(error);
      const wrapped = new AssertionError({ actual: error, expected: null, operator: "ifError", message, stackStartFn: prototype.ifError, diff: optionsOf(this)?.diff });
      // The calls that led to the error follow those that are not among them.
      const from = typeof error.stack === "string" ? error.stack.indexOf("\n    at") : -1;
      if (from !== -1) {
        const calls = error.stack.slice(from + 1).split("\n");
        const own = wrapped.stack.split("\n");
        const shared = calls.map((call) => own.indexOf(call)).find((at) => at !== -1);
        wrapped.stack = [...own.slice(0, shared), ...calls].join("\n");
      }
      throw wrapped;
    },
  });

  for (const [name, wanted, words] of [["match", true, "did not match"], ["doesNotMatch", false, "was expected to not match"]]) {
    prototype[name] = { [name](string, regexp, message) {
      if (!isRegExp(regexp)) throw invalidType("regexp", "RegExp", regexp);
      if (typeof string === "string" && (regexp.exec(string) !== null) === wanted) return;
      if (message instanceof Error) throw message;
      const generated = typeof string !== "string"
        ? `The "string" argument must be of type string. Received type ${typeof string} (${inspect(string)})`
        : `The input ${words} the regular expression ${inspect(regexp)}. Input:\n\n${inspect(string)}\n`;
      const error = new AssertionError({ actual: string, expected: regexp, message: message || generated, operator: name, stackStartFn: prototype[name], diff: optionsOf(this)?.diff });
      error.generatedMessage = !message;
      throw error;
    } }[name];
  }

  // ---------- CallTracker, which is deprecated ----------
  class CallTracker {
    #contexts = new Map();
    #of(tracked) {
      const context = this.#contexts.get(tracked);
      if (context === undefined) throw invalidValue("tracked", tracked, "is not a tracked function");
      return context;
    }
    reset(tracked) {
      for (const context of tracked === undefined ? this.#contexts.values() : [this.#of(tracked)]) context.calls = [];
    }
    getCalls(tracked) { return Object.freeze([...this.#of(tracked).calls]); }
    calls(run, expected = 1) {
      if (typeof run === "number") {
        expected = run;
        run = undefined;
      }
      run ??= Function.prototype;
      require("internal/errors").wantInteger(expected, "expected", 1, 2 ** 32 - 1);
      const context = { expected, calls: [], name: run.name || "calls", stack: new Error() };
      const tracked = new Proxy(run, {
        apply(target, thisArg, args) {
          context.calls.push(Object.freeze({ thisArg, arguments: Object.freeze([...args]) }));
          return Reflect.apply(target, thisArg, args);
        },
      });
      this.#contexts.set(tracked, context);
      return tracked;
    }
    report() {
      return [...this.#contexts.values()].filter(({ calls, expected }) => calls.length !== expected).map(({ calls, expected, name, stack }) => ({
        message: `Expected the ${name} function to be executed ${expected} time(s) but was executed ${calls.length} time(s).`,
        actual: calls.length, expected, operator: name, stack,
      }));
    }
    verify() {
      const details = this.report();
      if (details.length === 0) return;
      throw new AssertionError({ message: details.length === 1 ? details[0].message : "Functions were not called the expected number of times", details });
    }
  }

  assert.AssertionError = AssertionError;
  assert.CallTracker = require("internal/deprecate")(CallTracker, "assert.CallTracker is deprecated.", "DEP0173");
  assert.ok = assert;
  for (const name of [
    "fail", "equal", "notEqual", "deepEqual", "notDeepEqual", "deepStrictEqual", "notDeepStrictEqual", "strictEqual", "notStrictEqual",
    "partialDeepStrictEqual", "match", "doesNotMatch", "throws", "rejects", "doesNotThrow", "doesNotReject", "ifError",
  ]) assert[name] = prototype[name];
  assert.strict = Object.assign(strict, assert, strictNames(assert));
  strict.Assert = Assert;
  strict.strict = strict;
  assert.Assert = Assert;
  return assert;
})
