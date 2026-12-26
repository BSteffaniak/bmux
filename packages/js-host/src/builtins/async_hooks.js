// Node's `async_hooks`. Nothing follows a program through its promises and callbacks yet, so what
// would set a store refuses to; what needs none works.
(function (natives, require) {
  "use strict";
  const { fail, wantFunction, wantObject, wantString } = require("internal/errors");
  const { lacking, refusing } = require("internal/stand-ins");

  let lastId = 0;
  class AsyncResource {
    #id = ++lastId;
    #trigger;
    constructor(type, options = {}) {
      wantString(type, "type");
      this.#trigger = (typeof options === "number" ? options : options?.triggerAsyncId) ?? 0;
    }
    runInAsyncScope(run, self, ...args) { return Reflect.apply(run, self, args); }
    emitDestroy() { return this; }
    asyncId() { return this.#id; }
    triggerAsyncId() { return this.#trigger; }
    bind(run, self) {
      wantFunction(run, "fn");
      const resource = this;
      const bound = self === undefined
        ? function (...args) { return resource.runInAsyncScope(run, this, ...args); }
        : (...args) => resource.runInAsyncScope(run, self, ...args);
      return Object.defineProperty(bound, "length", { value: run.length });
    }
    static bind(run, type, self) { return new AsyncResource(type || run.name || "bound-anonymous-fn").bind(run, self); }
  }

  class AsyncLocalStorage {
    #initial;
    #name = "";
    constructor(options = {}) {
      wantObject(options, "options");
      if (options.name !== undefined) this.#name = `${options.name}`;
      this.#initial = options.defaultValue;
    }
    static bind(run) { return AsyncResource.bind(run); }
    static snapshot() { return AsyncLocalStorage.bind((run, ...args) => run(...args)); }
    get name() { return this.#name; }
    getStore() { return this.#initial; }
    exit(run, ...args) { return Reflect.apply(run, null, args); }
    disable() {}
  }
  lacking(AsyncLocalStorage, "async_hooks.AsyncLocalStorage", "run enterWith");

  class AsyncHook { disable() { return this; } }
  lacking(AsyncHook, "async_hooks.AsyncHook", "enable");

  return {
    AsyncLocalStorage, AsyncResource,
    createHook({ init, before, after, destroy, promiseResolve }) {
      for (const [name, callback] of Object.entries({ init, before, after, destroy, promiseResolve })) {
        if (callback !== undefined && typeof callback !== "function") throw fail(TypeError, "ERR_ASYNC_CALLBACK", `hook.${name} must be a function`);
      }
      return new AsyncHook();
    },
    executionAsyncResource: refusing("async_hooks.executionAsyncResource"),
  };
})
