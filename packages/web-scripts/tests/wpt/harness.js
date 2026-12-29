// The part of testharness.js that the tests here use. `runTests(name, run, report)` calls `run`,
// which defines the tests, and then `report` with a line for each: `PASS`, `FAIL` or `TIMEOUT`,
// the name of the file and of the test, and what is wrong.
(function (self) {
  "use strict";
  const LIMIT = 10000;
  let tests = [], waiting = [];
  const completions = [];
  const { setTimeout, clearTimeout } = self;

  const shown = (value) => {
    if (typeof value === "string") return JSON.stringify(value);
    if (Object.is(value, -0)) return "-0";
    if (Array.isArray(value)) return `[${value.map(shown).join(", ")}]`;
    try { return String(value); } catch { return Object.prototype.toString.call(value); }
  };
  class AssertionError extends Error {}
  const claim = (is, message, what) => { if (!is) throw new AssertionError(message === undefined ? what : `${message}: ${what}`); };
  const same = (a, b) => Object.is(a, b);

  class Test {
    constructor(name) {
      this.name = name;
      this.cleanups = [];
      this.status = undefined;
      this.over = new Promise((resolve) => { this.end = resolve; });
      this.timer = setTimeout(() => this.finish("TIMEOUT"), LIMIT);
      tests.push(this);
    }
    finish(status, error) {
      if (this.status !== undefined) return;
      this.status = status;
      if (status === "FAIL") {
        let text = "";
        try { text = error instanceof AssertionError ? error.message : `${error}`; } catch { text = "an error without text"; }
        this.message = text.split("\n")[0];
      }
      clearTimeout(this.timer);
      for (const cleanup of [...this.cleanups, ...completions.splice(0)]) try { cleanup(); } catch {}
      this.end();
    }
    step(callback, self = this, ...args) {
      if (this.status !== undefined) return undefined;
      try { return callback.apply(self, args); } catch (error) {
        this.finish("FAIL", error);
        return undefined;
      }
    }
    step_func(callback, self = this) { return (...args) => this.step(callback, self, ...args); }
    step_func_done(callback, self = this) {
      return (...args) => {
        if (callback) this.step(callback, self, ...args);
        this.done();
      };
    }
    step_timeout(callback, delay, ...args) { return setTimeout(this.step_func(() => callback.apply(this, args)), delay); }
    unreached_func(message) { return this.step_func(() => self.assert_unreached(message)); }
    add_cleanup(callback) { this.cleanups.push(callback); }
    done() { this.finish("PASS"); }
  }

  // The tests only want its shared memory.
  self.WebAssembly ??= { Memory: class { buffer = new SharedArrayBuffer(65536); } };
  Object.assign(self, {
    test(callback, name = globalThis.document?.title) {
      const test = new Test(name);
      test.step(callback, test, test);
      test.done();
    },
    async_test(callback, name) {
      if (typeof callback === "string") [callback, name] = [undefined, callback];
      const test = new Test(name);
      if (callback) test.step(callback, test, test);
      return test;
    },
    generate_tests(callback, tests) { for (const [name, ...args] of tests) self.test(() => callback(...args), name); },
    // One after another, as testharness.js does.
    promise_test(callback, name) { waiting.push({ callback, name }); },
    step_timeout: setTimeout,
    setup(callback) { if (typeof callback === "function") callback(); },
    format_value: shown,
    // (After the test that calls it: they run one after another.)
    add_completion_callback(callback) { completions.push(callback); },
    garbageCollect: async () => { self.gc?.(); },
    createBuffer: (type, length) => (type === "ArrayBuffer" ? new ArrayBuffer(length) : new SharedArrayBuffer(length)),

    assert_true(value, message) { claim(value === true, message, `expected true, got ${shown(value)}`); },
    assert_false(value, message) { claim(value === false, message, `expected false, got ${shown(value)}`); },
    assert_equals(value, expected, message) { claim(typeof value === typeof expected && same(value, expected), message, `expected ${shown(expected)}, got ${shown(value)}`); },
    assert_not_equals(value, expected, message) { claim(!same(value, expected), message, `got ${shown(value)}`); },
    assert_less_than(value, expected, message) { claim(value < expected, message, `expected less than ${shown(expected)}, got ${shown(value)}`); },
    assert_greater_than(value, expected, message) { claim(value > expected, message, `expected more than ${shown(expected)}, got ${shown(value)}`); },
    assert_less_than_equal(value, expected, message) { claim(value <= expected, message, `expected at most ${shown(expected)}, got ${shown(value)}`); },
    assert_greater_than_equal(value, expected, message) { claim(value >= expected, message, `expected at least ${shown(expected)}, got ${shown(value)}`); },
    assert_class_string(value, expected, message) { claim({}.toString.call(value) === `[object ${expected}]`, message, `expected ${expected}, got ${{}.toString.call(value)}`); },
    assert_array_equals(value, expected, message) {
      claim(typeof value === "object" && value !== null && "length" in value, message, `${shown(value)} is not an array`);
      claim(value.length === expected.length, message, `expected ${shown([...expected])}, got ${shown([...value])}`);
      for (let i = 0; i < value.length; i++) claim(i in value === i in expected && same(value[i], expected[i]), message, `at ${i} expected ${shown(expected[i])}, got ${shown(value[i])}`);
    },
    assert_typed_array_equals(value, expected, message) {
      claim(Object.getPrototypeOf(value) === Object.getPrototypeOf(expected), message, "another class");
      for (const key of ["byteOffset", "byteLength", "length"]) claim(value[key] === expected[key], message, `expected ${key} ${expected[key]}, got ${value[key]}`);
      claim(value.buffer.byteLength === expected.buffer.byteLength, message, "buffers of other sizes");
      for (let i = 0; i < value.length; i++) claim(same(value[i], expected[i]), message, `at ${i} expected ${expected[i]}, got ${value[i]}`);
    },
    assert_object_equals(value, expected, message) {
      claim(typeof value === "object" && value !== null, message, `${shown(value)} is not an object`);
      const seen = [];
      const check = (a, b) => {
        seen.push(a);
        for (const key in a) {
          claim(Object.hasOwn(b, key), message, `unexpected property ${key}`);
          if (typeof a[key] === "object" && a[key] !== null) {
            if (!seen.includes(a[key])) check(a[key], b[key]);
          } else claim(same(a[key], b[key]), message, `${key}: expected ${shown(b[key])}, got ${shown(a[key])}`);
        }
        for (const key in b) claim(Object.hasOwn(a, key), message, `expected property ${key}`);
      };
      check(value, expected);
    },
    assert_in_array(value, list, message) { claim(list.includes(value), message, `${shown(value)} is none of ${shown(list)}`); },
    assert_readonly(object, name, message) {
      const before = object[name];
      try { object[name] = `${before}a`; } catch {}
      claim(same(object[name], before), message, `${name} can be changed`);
    },
    generate_tests(callback, all) { for (const [name, ...args] of all) self.test(() => callback(...args), name); },
    assert_unreached(message) { claim(false, message, "this must not happen"); },
    assert_throws_js(Class, callback, message) { check(thrown(callback, message), Class, message); },
    // (There may be the class of the exception, of a frame, before the callback.)
    assert_throws_dom(name, ...rest) {
      const Class = rest.length > 1 && typeof rest[1] === "function" ? rest.shift() : DOMException;
      const [callback, message] = rest;
      name = LEGACY[name] ?? name;
      const error = thrown(callback, message);
      claim(error instanceof Class && error.name === name, message, `expected ${name}, got ${shown(error)}`);
    },
    assert_throws_exactly(expected, callback, message) {
      const error = thrown(callback, message);
      claim(same(error, expected), message, `expected ${shown(expected)}, got ${shown(error)}`);
    },
    promise_rejects_js(test, Class, promise, message) { return rejected(promise, message).then((error) => check(error, Class, message)); },
    promise_rejects_dom(test, name, promise, message) {
      return rejected(promise, message).then((error) => claim(error?.name === name && error instanceof DOMException, message, `expected ${name}, got ${shown(error)}`));
    },
    promise_rejects_exactly(test, expected, promise, message) {
      return rejected(promise, message).then((error) => claim(same(error, expected), message, `expected ${shown(expected)}, got ${shown(error)}`));
    },
  });
  const LEGACY = {
    INDEX_SIZE_ERR: "IndexSizeError", HIERARCHY_REQUEST_ERR: "HierarchyRequestError", WRONG_DOCUMENT_ERR: "WrongDocumentError",
    INVALID_CHARACTER_ERR: "InvalidCharacterError", NOT_FOUND_ERR: "NotFoundError", NOT_SUPPORTED_ERR: "NotSupportedError",
    INVALID_STATE_ERR: "InvalidStateError", SYNTAX_ERR: "SyntaxError", INVALID_NODE_TYPE_ERR: "InvalidNodeTypeError",
    NO_MODIFICATION_ALLOWED_ERR: "NoModificationAllowedError", NAMESPACE_ERR: "NamespaceError",
  };
  function thrown(callback, message) {
    try { callback(); } catch (error) { return error; }
    throw new AssertionError(`${message ?? ""}: did not throw`);
  }
  const rejected = (promise, message) => promise.then(() => { throw new AssertionError(`${message ?? ""}: should have rejected`); }, (error) => error);
  function check(error, Class, message) {
    claim(typeof error === "object" && error !== null && error.constructor === Class && error.name === Class.name, message, `expected ${Class.name}, got ${shown(error)}`);
  }

  // A rejection nobody handles is a failure of the file.
  let unhandled = [];
  const note = (reason) => { unhandled.push(reason); };
  if (typeof process === "object" && typeof process.on === "function") process.on("unhandledRejection", note);
  else self.addEventListener("unhandledrejection", (event) => { event.preventDefault(); note(event.reason); });

  // The tests of forms ask this file of the tests' server for the body they send.
  const ECHO = "/fetch/api/resources/echo-content.py";
  if (typeof process === "object" && typeof self.fetch === "function") {
    const { fetch } = self;
    // A program has no address that others could be relative to.
    self.Request = new Proxy(Request, {
      construct: (Class, [input, ...rest], target) => Reflect.construct(Class, [input instanceof Class ? input : `${new URL(input, "http://tests.test/")}`, ...rest], target),
    });
    self.fetch = function (input, init) {
      return input === ECHO ? new Request("http://tests.test/", init).bytes().then((bytes) => new Response(bytes)) : fetch(...arguments);
    };
  }

  self.runTests = (file, run, report) => {
    tests = [];
    waiting = [];
    unhandled = [];
    let broken;
    try { run(); } catch (error) { broken = error; }
    return finishTests(file, report, broken);
  };
  // The end of a document, whose scripts have made the tests.
  self.finishTests = async (file, report, broken) => {
    const now = tests;
    for (const { callback, name } of waiting) {
      const test = new Test(name);
      const promise = test.step(callback, test, test);
      if (test.status === undefined) {
        Promise.resolve(promise).then(() => test.done(), (error) => test.finish("FAIL", error));
      }
      await test.over;
    }
    for (const test of now) await test.over;
    await new Promise((resolve) => { setTimeout(resolve, 0); });
    for (const { status, name, message } of tests) report(`${status} ${file}: ${name.replace(/[\r\n]+/g, " ")}${message === undefined ? "" : `: ${message}`}`);
    if (broken !== undefined) report(`FAIL ${file}: (the file): ${broken}`);
    for (const reason of unhandled) report(`FAIL ${file}: (unhandled rejection): ${shown(reason)}`);
  };
})(globalThis);
