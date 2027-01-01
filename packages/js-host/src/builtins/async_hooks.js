// Node's `async_hooks`: `AsyncLocalStorage` and `AsyncResource`, and the numbers of what runs.
// Nothing tells of what gets one, so hooks cannot be enabled.
(function (natives, require) {
  "use strict";
  const { fail, wantFunction, wantObject, wantString } = require("internal/errors");
  const { lacking, refusing } = require("internal/stand-ins");
  const { current, enter, within } = require("internal/async-context");

  class AsyncResource {
    #id;
    #trigger;
    #context = current();
    constructor(type, options = {}) {
      wantString(type, "type");
      const [id, runs] = natives.nextAsyncIds();
      const trigger = (typeof options === "number" ? options : options.triggerAsyncId) ?? runs;
      if (!Number.isSafeInteger(trigger) || trigger < -1) throw fail(RangeError, "ERR_INVALID_ASYNC_ID", `Invalid triggerAsyncId value: ${trigger}`);
      this.#id = id;
      this.#trigger = trigger;
    }
    runInAsyncScope(run, self, ...args) {
      const [id, trigger] = natives.asyncIds();
      natives.enterAsyncIds(this.#id, this.#trigger);
      try { return within(this.#context, run, self, args); } finally { natives.enterAsyncIds(id, trigger); }
    }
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
    getStore() {
      const context = current();
      return context?.has(this) ? context.get(this) : this.#initial;
    }
    enterWith(store) { enter(new Map(current()).set(this, store)); }
    run(store, run, ...args) {
      const prior = this.getStore();
      if (Object.is(prior, store)) return Reflect.apply(run, null, args);
      const former = current();
      this.enterWith(store);
      const own = current();
      try { return Reflect.apply(run, null, args); } finally {
        // What another storage's `enterWith` changed meanwhile stays, as in Node.
        if (current() === own) enter(former);
        else this.enterWith(prior);
      }
    }
    exit(run, ...args) { return this.run(undefined, run, ...args); }
    disable() { current()?.delete(this); }
  }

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
    executionAsyncId() { return natives.asyncIds()[0]; },
    triggerAsyncId() { return natives.asyncIds()[1]; },
    executionAsyncResource: refusing("async_hooks.executionAsyncResource"),
  };
})
