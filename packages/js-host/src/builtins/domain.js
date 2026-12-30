// Node's `domain`: errors of whatever a function starts go to one emitter. It works only once a
// program loads it: `events` and the end of a program ask it from then on.
(function (natives, require) {
  "use strict";
  // (Whole, since that is what hears of errors nothing caught.)
  const process = require("process");
  const EventEmitter = require("events");
  const { AsyncLocalStorage } = require("async_hooks");
  const { wantFunction } = require("internal/errors");
  const { defineProperty } = Object;

  // An object `{ domain }` of its own for each time one is entered. What is started takes the last
  // one along; the others are known only until the turn ends, as in Node.
  const last = new AsyncLocalStorage();
  let known = [];
  // What there is while no domain is entered: `null` before the first.
  let none = null;

  function entered() {
    const entry = last.getStore();
    if (entry !== known.at(-1)) known = entry === undefined ? [] : [entry];
    return known;
  }
  function keep(entries, left = undefined) {
    known = entries;
    none = entries.length > 0 ? undefined : left;
    last.enterWith(entries.at(-1));
  }
  const active = () => {
    const entry = entered().at(-1);
    return entry === undefined ? none : entry.domain;
  };
  const isObject = (value) => (typeof value === "object" && value !== null) || typeof value === "function";
  const hide = (object, name, value) => defineProperty(object, name, { value, writable: true, configurable: true, enumerable: false });
  function mark(error, domain, thrown) {
    if (!isObject(error) || Object.isFrozen(error)) return;
    hide(error, "domain", domain);
    error.domainThrown = thrown;
  }

  class Domain extends EventEmitter {
    constructor() {
      super();
      this.members = [];
    }
    enter() { keep([...entered(), { domain: this }]); }
    // Leaves all that were entered after it, too.
    exit() {
      const at = entered().findLastIndex(({ domain }) => domain === this);
      if (at >= 0) keep(known.slice(0, at));
    }
    add(emitter) {
      if (emitter.domain === this) return;
      emitter.domain?.remove(emitter);
      // Of two, one is in the other.
      for (let outer = this.domain; outer && emitter instanceof Domain; outer = outer.domain) if (outer === emitter) return;
      hide(emitter, "domain", this);
      this.members.push(emitter);
    }
    remove(emitter) {
      emitter.domain = null;
      const at = this.members.indexOf(emitter);
      if (at >= 0) this.members.splice(at, 1);
    }
    run(fn, ...args) {
      this.enter();
      // One that throws leaves it entered, for who takes the error.
      const result = Reflect.apply(fn, this, args);
      this.exit();
      return result;
    }
    bind(callback) {
      wantFunction(callback, "callback");
      const domain = this;
      function bound(...args) {
        domain.enter();
        const result = Reflect.apply(callback, this, args);
        domain.exit();
        return result;
      }
      return hide(bound, "domain", this);
    }
    intercept(callback) {
      wantFunction(callback, "callback");
      const domain = this;
      function intercepted(error, ...args) {
        if (error instanceof Error) {
          mark(error, domain, false);
          error.domainBound = callback;
          domain.emit("error", error);
          return undefined;
        }
        domain.enter();
        const result = Reflect.apply(callback, this, args);
        domain.exit();
        return result;
      }
      return hide(intercepted, "domain", this);
    }
  }

  // Emitters belong to the domain they are made in: it hears of errors nobody listens for, and what
  // their listeners start is in it.
  const { init } = EventEmitter;
  const { emit } = EventEmitter.prototype;
  EventEmitter.usingDomains = true;
  EventEmitter.init = function (options) {
    hide(this, "domain", this instanceof Domain ? null : active() ?? null);
    return init.call(this, options);
  };
  EventEmitter.prototype.emit = function (type, ...args) {
    const { domain } = this;
    if (domain == null || this === process) return Reflect.apply(emit, this, [type, ...args]);
    if (type === "error" && this.listenerCount("error") === 0 && args.length > 0 && args[0]) {
      const [error] = args;
      mark(error, domain, false);
      if (isObject(error)) error.domainEmitter = this;
      // Its handler is not in it.
      const before = entered();
      keep([], null);
      domain.emit("error", error);
      keep(before);
      return false;
    }
    domain.enter();
    const result = Reflect.apply(emit, this, [type, ...args]);
    domain.exit();
    return result;
  };
  hide(EventEmitter.prototype.emit, "name", "emit");

  // An error that nothing caught: whether a domain took it. Handlers are not in their domain; what
  // one throws goes to the next.
  natives.inDomain = (error, isThrown) => {
    let entries = entered();
    if (!entries.some(({ domain }) => domain.listenerCount("error") > 0)) {
      if (entries.length > 0) keep([]);
      return false;
    }
    for (;;) {
      const { domain } = entries.at(-1);
      entries = entries.slice(0, -1);
      if (domain.listenerCount("error") === 0) continue;
      if (isThrown) mark(error, domain, true);
      keep(entries);
      try {
        domain.emit("error", error);
        return true;
      } catch (next) {
        if (!entries.some((entry) => entry.domain.listenerCount("error") > 0)) throw next;
        [error, isThrown] = [next, true];
      } finally {
        keep([]);
      }
    }
  };

  const createDomain = () => new Domain();
  const shared = { enumerable: true, configurable: true };
  defineProperty(process, "domain", { get: active, set() {}, ...shared });
  return Object.defineProperties({ Domain, createDomain, create: createDomain }, {
    active: { get: active, ...shared },
    _stack: { get: () => entered().map(({ domain }) => domain), ...shared },
  });
})
