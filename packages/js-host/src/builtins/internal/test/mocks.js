// `mock` of `node:test`: functions that note their calls, in the place of others.
(function (natives, require, process) {
  "use strict";
  const { invalidType, invalidValue, wantBoolean, wantFunction, wantInteger, wantObject } = require("internal/errors");
  const { defineProperty, getOwnPropertyDescriptor, getPrototypeOf, hasOwn } = Object;
  const keep = Symbol("keep");
  const { Error, Proxy } = globalThis;

  // What notes how something is used, and gives it another behavior for a while: `next()` is the
  // one for this time.
  class Behaviors {
    constructor(own, mocked, times) {
      this.own = own;
      this.mocked = mocked;
      this.times = times;
      this.once = new Map();
    }
    next(count) {
      const once = this.once.get(count);
      if (once !== undefined) {
        this.once.delete(count);
        return once.value;
      }
      return count >= this.times ? this.own : this.mocked;
    }
  }

  class MockFunctionContext {
    #calls = [];
    #behaviors;
    #restore;
    constructor(behaviors, restore) {
      this.#behaviors = behaviors;
      this.#restore = restore;
    }
    get calls() { return this.#calls.slice(); }
    callCount() { return this.#calls.length; }
    mockImplementation(implementation) {
      wantFunction(implementation, "implementation");
      this.#behaviors.mocked = implementation;
    }
    mockImplementationOnce(implementation, onCall) {
      wantFunction(implementation, "implementation");
      const next = this.#calls.length;
      const call = onCall ?? next;
      wantInteger(call, "onCall", next);
      this.#behaviors.once.set(call, { value: implementation });
    }
    restore() {
      this.#restore?.();
      this.#behaviors.mocked = this.#behaviors.own;
      this.#behaviors.once.clear();
    }
    resetCalls() { this.#calls = []; }

    static next(context) { return context.#behaviors.next(context.#calls.length); }
    static note(context, call) { context.#calls.push(call); }
  }
  const { next, note } = MockFunctionContext;
  delete MockFunctionContext.next;
  delete MockFunctionContext.note;

  class MockPropertyContext {
    #object;
    #name;
    #own;
    #behaviors;
    #accesses = [];
    constructor(object, name, value, isGiven) {
      this.#object = object;
      this.#name = name;
      for (let at = object; at !== null; at = getPrototypeOf(at)) {
        const found = getOwnPropertyDescriptor(at, name);
        if (found === undefined) continue;
        this.#own = at === object ? found : undefined;
        this.#behaviors = new Behaviors(object[name], isGiven ? value : object[name], Infinity);
        const context = this;
        defineProperty(object, name, {
          configurable: true, enumerable: found.enumerable,
          get() { return context.#use("get"); },
          set(to) { context.#use("set", to); },
        });
        return;
      }
      throw invalidValue("propertyName", name, "is not a property of the object");
    }
    #use(type, to) {
      const next = this.#behaviors.next(this.#accesses.length);
      const value = type === "get" ? next : to;
      if (type === "set") this.#behaviors.mocked = to;
      this.#accesses.push({ type, value, stack: new Error() });
      return value;
    }
    get accesses() { return this.#accesses.slice(); }
    accessCount() { return this.#accesses.length; }
    mockImplementation(value) { this.#behaviors.mocked = value; }
    mockImplementationOnce(value, onAccess) {
      const next = this.#accesses.length;
      const access = onAccess ?? next;
      wantInteger(access, "onAccess", next);
      this.#behaviors.once.set(access, { value });
    }
    resetAccesses() { this.#accesses = []; }
    restore() {
      if (this.#own === undefined) delete this.#object[this.#name];
      else defineProperty(this.#object, this.#name, this.#own);
    }
  }

  function toTimes({ times }) {
    if (times === undefined) return Infinity;
    wantInteger(times, "options.times", 1);
    return times;
  }

  class MockModuleContext {
    #mock;
    constructor(mock) { this.#mock = mock; }
    restore() { this.#mock.restore(); }
  }

  // What a module exports instead, from the options of `mock.module()`.
  function toExports(options) {
    wantObject(options, "options");
    const { cache = false } = options;
    wantBoolean(cache, "options.cache");
    if (options.exports !== undefined) {
      wantObject(options.exports, "options.exports");
      for (const old of ["namedExports", "defaultExport"]) if (hasOwn(options, old)) throw invalidValue("options.exports", options.exports, `cannot be used with 'options.${old}'`);
    }
    const given = options.exports ?? options.namedExports ?? {};
    if (options.exports === undefined) wantObject(given, "options.namedExports");
    // Getters stay what they are.
    const named = {};
    for (const name of Object.keys(given)) defineProperty(named, name, getOwnPropertyDescriptor(given, name));
    const of = options.exports === undefined ? options : named, name = options.exports === undefined ? "defaultExport" : "default";
    const hasDefault = hasOwn(of, name), byDefault = of[name];
    if (options.exports !== undefined) delete named.default;
    return { named, hasDefault, byDefault, isCached: cache };
  }

  class MockTracker {
    #contexts = [];
    #timers;
    [keep](context) { this.#contexts.push(context); }

    get timers() {
      const { MockTimers } = require("internal/test/timers");
      return this.#timers ??= new MockTimers();
    }

    #make(own, implementation, times, restore) {
      const context = new MockFunctionContext(new Behaviors(own, implementation, times), restore);
      this.#contexts.push(context);
      return new Proxy(own, {
        __proto__: null,
        apply(target, self, args) {
          const run = next(context);
          let result, error;
          try { return result = Reflect.apply(run, self, args); } catch (thrown) {
            error = thrown;
            throw thrown;
          } finally { note(context, { arguments: args, error, result, stack: new Error(), target: undefined, this: self }); }
        },
        construct(target, args, newTarget) {
          const run = next(context);
          let result, error;
          try { return result = Reflect.construct(run, args, newTarget); } catch (thrown) {
            error = thrown;
            throw thrown;
          } finally { note(context, { arguments: args, error, result, stack: new Error(), target, this: result }); }
        },
        get(target, name, self) { return name === "mock" ? context : Reflect.get(target, name, self); },
      });
    }

    fn(original = function () {}, implementation = original, options = {}) {
      if (original !== null && typeof original === "object") {
        options = original;
        original = function () {};
        implementation = original;
      } else if (implementation !== null && typeof implementation === "object") {
        options = implementation;
        implementation = original;
      }
      wantFunction(original, "original");
      wantFunction(implementation, "implementation");
      wantObject(options, "options");
      return this.#make(original, implementation, toTimes(options));
    }

    method(object, name, implementation, options = {}) {
      if (object === null || (typeof object !== "object" && typeof object !== "function")) throw invalidType("object", "object", object);
      if (typeof name !== "string" && typeof name !== "symbol") throw invalidType("methodName", ["string", "symbol"], name);
      if (implementation !== null && typeof implementation === "object") {
        options = implementation;
        implementation = undefined;
      }
      if (implementation !== undefined) wantFunction(implementation, "implementation");
      wantObject(options, "options");
      const { getter = false, setter = false } = options;
      for (const [value, word] of [[getter, "options.getter"], [setter, "options.setter"]]) if (typeof value !== "boolean") throw invalidType(word, "boolean", value);
      const times = toTimes(options);
      if (getter && setter) throw invalidValue("options.setter", setter, "cannot be used with 'options.getter'");
      // Some of the global ones, such as `fetch`, are made when they are first used.
      if (object === globalThis) Reflect.get(object, name);
      let found;
      for (let at = object; at !== null && found === undefined; at = getPrototypeOf(at)) found = getOwnPropertyDescriptor(at, name);
      const part = getter ? "get" : setter ? "set" : "value";
      const original = found?.[part];
      if (typeof original !== "function") throw invalidValue("methodName", part === "value" ? found?.value : original, "must be a method");
      // What was inherited is the object's own from now on, as in Node.
      const mocked = this.#make(original, implementation ?? original, times, () => { defineProperty(object, name, found); });
      const { configurable, enumerable, writable } = found;
      if (part === "value") defineProperty(object, name, { value: mocked, configurable, enumerable, writable });
      else defineProperty(object, name, { get: found.get, set: found.set, [part]: mocked, configurable, enumerable });
      return mocked;
    }
    getter(object, name, implementation, options) { return this.#accessor("getter", object, name, implementation, options); }
    setter(object, name, implementation, options) { return this.#accessor("setter", object, name, implementation, options); }
    #accessor(kind, object, name, implementation, options = {}) {
      if (implementation !== null && typeof implementation === "object") {
        options = implementation;
        implementation = undefined;
      }
      if (options?.[kind] === false) throw invalidValue(`options.${kind}`, false, "cannot be false");
      return this.method(object, name, implementation, { ...options, [kind]: true });
    }

    property(object, name, value) {
      if (object === null || (typeof object !== "object" && typeof object !== "function")) throw invalidType("object", "object", object);
      if (typeof name !== "string" && typeof name !== "symbol") throw invalidType("propertyName", ["string", "symbol"], name);
      const context = new MockPropertyContext(object, name, value, arguments.length > 2);
      this.#contexts.push(context);
      return new Proxy(object, { __proto__: null, get(target, key, self) { return key === "mock" ? context : Reflect.get(target, key, self); } });
    }

    reset() {
      this.restoreAll();
      this.#timers?.reset();
      this.#contexts = [];
    }
    // The last first: what it stood for may be one, too.
    restoreAll() { for (const context of this.#contexts.toReversed()) context.restore(); }
  }
  if (require("internal/test/options").mocksModules) {
    defineProperty(MockTracker.prototype, "module", {
      value: function module(specifier, options = {}) {
        if (typeof specifier !== "string" && !(specifier instanceof URL)) throw invalidType("specifier", ["string", "URL"], specifier);
        const how = toExports(options);
        const file = require("internal/test/places").placeOf(module)?.file;
        const { pathToFileURL } = require("url");
        const from = file === undefined || file.startsWith("[") ? pathToFileURL(`${process.cwd()}/[eval]`) : URL.canParse(file) && !require("path").isAbsolute(file) ? file : pathToFileURL(file);
        const context = new MockModuleContext(require("internal/module-hooks").mockModule(`${specifier}`, `${from}`, how));
        this[keep](context);
        return context;
      },
      writable: true, configurable: true,
    });
  }
  return { MockTracker };
})
