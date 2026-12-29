// What tests, suites and hooks get as their argument.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, wantFunction, wantInteger, wantNumber, wantObject, wantString } = require("internal/errors");
  const { failure } = require("internal/test/failure");
  const { setTimeout, clearTimeout, Promise } = globalThis;

  // What a program added with `assert.register`.
  const registered = new Map();
  let names;
  const assert = () => require("assert");
  function assertions() {
    return names ??= Object.keys(assert()).filter((name) => typeof assert()[name] === "function" && !["AssertionError", "Assert", "CallTracker", "ok", "strict"].includes(name)).sort();
  }

  // The error that says how `error` is not what was expected; nothing if it is.
  function mismatch(error, expected) {
    try { assert().throws(() => { throw error; }, expected); } catch (wrong) { return wrong; }
    return undefined;
  }

  // How many assertions and subtests there have to be.
  class Plan {
    #expected;
    #wait;
    #actual = 0;
    #reached;
    constructor(expected, wait) {
      this.#expected = expected;
      this.#wait = wait;
    }
    count() {
      this.#actual++;
      if (this.#actual === this.#expected) this.#reached?.();
    }
    async check(stopped) {
      const wait = this.#wait;
      if (this.#actual < this.#expected && wait !== false) {
        let timer;
        const waiting = [stopped, new Promise((resolve) => { this.#reached = resolve; })];
        if (typeof wait === "number") {
          waiting.push(new Promise((resolve, reject) => {
            timer = setTimeout(() => reject(failure(`plan timed out after ${wait}ms with ${this.#actual} assertions when expecting ${this.#expected}`, "testTimeoutFailure")), wait);
          }));
        }
        try { await Promise.race(waiting); } finally { clearTimeout(timer); }
      }
      if (this.#actual !== this.#expected) throw failure(`plan expected ${this.#expected} assertions but received ${this.#actual}`, "testCodeFailure");
    }
  }

  class TestContext {
    #test;
    #assert;
    #mock;
    constructor(test) {
      this.#test = test;
      // At the end of the test.
      Object.defineProperty(this, "release", { value: () => { this.#mock?.reset(); } });
    }
    get signal() { return this.#test.signal; }
    get name() { return this.#test.name; }
    get filePath() { return this.#test.place.file; }
    get fullName() { return this.#test.names().join(" > "); }
    get error() { return this.#test.error; }
    get passed() { return this.#test.passed; }
    get attempt() { return 0; }
    get workerId() { return Number(process.env.NODE_TEST_WORKER_ID) || undefined; }
    diagnostic(message) { this.#test.diagnostic(message); }
    plan(count, options = {}) {
      const test = this.#test;
      if (test.plan !== undefined) throw fail(Error, "ERR_TEST_FAILURE", "cannot set plan more than once");
      wantNumber(count, "count");
      wantObject(options, "options");
      const { wait = false } = options;
      if (typeof wait !== "boolean" && typeof wait !== "number") throw invalidType("options.wait", ["boolean", "number"], wait);
      test.plan = new Plan(count, wait);
    }
    get assert() {
      if (this.#assert === undefined) {
        const test = this.#test, own = this.#assert = {};
        const define = (name, run) => {
          own[name] = { [name](...args) {
            test.plan?.count();
            return run(args);
          } }[name];
        };
        for (const name of assertions()) define(name, (args) => assert()[name](...args));
        define("snapshot", (args) => require("internal/test/snapshots").check(test, ...args));
        define("fileSnapshot", (args) => require("internal/test/snapshots").checkFile(...args));
        define("ok", (args) => assert().ok(...args));
        for (const [name, run] of registered) define(name, (args) => Reflect.apply(run, this, args));
      }
      return this.#assert;
    }
    get mock() {
      if (this.#mock === undefined) {
        const { MockTracker } = require("internal/test/mocks");
        this.#mock = new MockTracker();
      }
      return this.#mock;
    }
    runOnly(value) {
      this.#test.runsOnly = Boolean(value);
      if (value) this.#test.harness.runsOnly();
    }
    skip(message) {
      this.#test.isSkipped = true;
      if (message !== undefined) this.#test.reason = `${message}`;
    }
    todo(message) {
      this.#test.isTodo = true;
      if (message !== undefined) this.#test.reason = `${message}`;
    }
    test(...args) {
      const runner = require("internal/test/runner");
      const [name, options, fn] = runner.toArguments(...args);
      return runner.addTo(this.#test, "test", name, options, fn, runner.placeOf(this.test));
    }
    before(fn, options = {}) { this.#test.addHook("before", fn, options, this.before); }
    after(fn, options = {}) { this.#test.addHook("after", fn, options, this.after); }
    beforeEach(fn, options = {}) { this.#test.addHook("beforeEach", fn, options, this.beforeEach); }
    afterEach(fn, options = {}) { this.#test.addHook("afterEach", fn, options, this.afterEach); }
    async waitFor(condition, options = {}) {
      wantFunction(condition, "condition");
      wantObject(options, "options");
      const { interval = 50, timeout = 1000 } = options;
      wantNumber(interval, "options.interval", 0, 2 ** 31 - 1);
      wantNumber(timeout, "options.timeout", 0, 2 ** 31 - 1);
      const { signal } = this;
      return new Promise((resolve, reject) => {
        let cause, next;
        const end = (settle, value) => {
          clearTimeout(limit);
          clearTimeout(next);
          settle(value);
        };
        const limit = setTimeout(() => {
          const error = new Error("waitFor() timed out");
          if (cause !== undefined) error.cause = cause;
          end(reject, error);
        }, timeout);
        signal.addEventListener("abort", () => end(reject, signal.reason), { once: true });
        const look = async () => {
          try { end(resolve, await condition()); } catch (error) {
            cause = error;
            next = setTimeout(look, interval);
          }
        };
        look();
      });
    }
  }

  class SuiteContext {
    #test;
    constructor(test) { this.#test = test; }
    get signal() { return this.#test.signal; }
    get name() { return this.#test.name; }
    get filePath() { return this.#test.place.file; }
    get fullName() { return this.#test.names().join(" > "); }
    get passed() { return this.#test.passed; }
    get attempt() { return 0; }
    diagnostic(message) { this.#test.diagnostic(message); }
  }
  return { SuiteContext, TestContext, registered, mismatch };
})
