// Node's `events`.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, aborted, wantFunction, wantNumber, wantObject, wantBoolean, wantSignal, wantInteger } = require("internal/errors");
  const { inspect, listenersOf } = natives;
  const { apply } = Reflect;
  const { isArray } = Array;

  const kCapture = Symbol("kCapture");
  const kShapeMode = Symbol("shapeMode");
  const kErrorMonitor = Symbol("events.errorMonitor");
  const kRejection = Symbol.for("nodejs.rejection");
  // Emitters a warning about too many listeners was given for, with the events.
  const warned = new WeakMap();
  // The bounds of event targets, which have none of their own.
  const targetBounds = new WeakMap();
  let defaultMaxListeners = 10;

  function EventEmitter(options) {
    EventEmitter.init.call(this, options);
  }
  EventEmitter.prototype._events = undefined;
  EventEmitter.prototype._eventsCount = 0;
  EventEmitter.prototype._maxListeners = undefined;

  EventEmitter.init = function (options) {
    if (this._events === undefined || this._events === Object.getPrototypeOf(this)._events) {
      this._events = { __proto__: null };
      this._eventsCount = 0;
      this[kShapeMode] = false;
    } else {
      // Streams start with the names of their events, and those stay.
      this[kShapeMode] = true;
    }
    this._maxListeners ||= undefined;
    if (options?.captureRejections) {
      wantBoolean(options.captureRejections, "options.captureRejections");
      this[kCapture] = true;
    } else {
      this[kCapture] = EventEmitter.prototype[kCapture];
    }
  };

  const boundOf = (emitter) => (emitter._maxListeners === undefined ? defaultMaxListeners : emitter._maxListeners);
  const wantBound = (n, name) => wantNumber(n, name, 0);

  EventEmitter.prototype.setMaxListeners = function setMaxListeners(n) {
    wantBound(n, "setMaxListeners");
    this._maxListeners = n;
    return this;
  };
  EventEmitter.prototype.getMaxListeners = function getMaxListeners() {
    return boundOf(this);
  };

  // What a listener's promise that fails becomes, with `captureRejections`.
  function watch(emitter, result, type, args) {
    let then;
    try {
      then = result.then;
      if (typeof then !== "function") return;
      apply(then, result, [undefined, (error) => process.nextTick(rejected, emitter, error, type, args)]);
    } catch (error) {
      emitter.emit("error", error);
    }
  }
  function rejected(emitter, error, type, args) {
    if (typeof emitter[kRejection] === "function") {
      emitter[kRejection](error, type, ...args);
      return;
    }
    // An error handler that fails too must not come back here.
    const before = emitter[kCapture];
    try {
      emitter[kCapture] = false;
      emitter.emit("error", error);
    } finally {
      emitter[kCapture] = before;
    }
  }

  EventEmitter.prototype.emit = function emit(type, ...args) {
    const events = this._events;
    if (type === "error") {
      if (events !== undefined && events[kErrorMonitor] !== undefined) this.emit(kErrorMonitor, ...args);
      if (events === undefined || events.error === undefined) {
        const error = args[0];
        if (error instanceof Error) throw error;
        let shown;
        try { shown = inspect(error); } catch { shown = error; }
        const unhandled = fail(Error, "ERR_UNHANDLED_ERROR", `Unhandled error. (${typeof error === "string" ? `'${error}'` : shown})`);
        unhandled.context = error;
        throw unhandled;
      }
    } else if (events === undefined) return false;
    const listeners = events[type];
    if (listeners === undefined) return false;
    if (typeof listeners === "function") {
      const result = apply(listeners, this, args);
      if (result != null && this[kCapture]) watch(this, result, type, args);
      return true;
    }
    // Those there are now, whatever they change.
    const now = listeners.slice();
    for (let i = 0; i < now.length; i++) {
      const result = apply(now[i], this, args);
      if (result != null && this[kCapture]) watch(this, result, type, args);
    }
    return true;
  };

  function add(emitter, type, listener, first) {
    wantFunction(listener, "listener");
    let events = emitter._events;
    if (events === undefined) {
      events = emitter._events = { __proto__: null };
      emitter._eventsCount = 0;
    } else if (events.newListener !== undefined) {
      emitter.emit("newListener", type, listener.listener ?? listener);
      events = emitter._events;
    }
    const present = events[type];
    if (present === undefined) {
      events[type] = listener;
      emitter._eventsCount++;
      return emitter;
    }
    if (typeof present === "function") events[type] = first ? [listener, present] : [present, listener];
    else if (first) present.unshift(listener);
    else present.push(listener);
    const bound = boundOf(emitter);
    const count = events[type].length;
    if (bound > 0 && count > bound) {
      if (!warned.has(emitter)) warned.set(emitter, new Set());
      const about = warned.get(emitter);
      if (!about.has(type)) {
        about.add(type);
        const name = String(emitter?.constructor?.name ?? "EventEmitter");
        const warning = new Error(`Possible EventEmitter memory leak detected. ${count} ${String(type)} listeners added to [${name}]. MaxListeners is ${bound}. Use emitter.setMaxListeners() to increase limit`);
        warning.name = "MaxListenersExceededWarning";
        Object.assign(warning, { emitter, type, count });
        process.emitWarning(warning);
      }
    }
    return emitter;
  }
  EventEmitter.prototype.addListener = function addListener(type, listener) { return add(this, type, listener, false); };
  EventEmitter.prototype.on = EventEmitter.prototype.addListener;
  EventEmitter.prototype.prependListener = function prependListener(type, listener) { return add(this, type, listener, true); };

  function onlyOnce(emitter, type, listener) {
    wantFunction(listener, "listener");
    let fired = false;
    function bound(...args) {
      if (fired) return undefined;
      emitter.removeListener(type, bound);
      fired = true;
      return apply(listener, emitter, args);
    }
    bound.listener = listener;
    return bound;
  }
  EventEmitter.prototype.once = function once(type, listener) { return this.on(type, onlyOnce(this, type, listener)); };
  EventEmitter.prototype.prependOnceListener = function prependOnceListener(type, listener) {
    return this.prependListener(type, onlyOnce(this, type, listener));
  };

  EventEmitter.prototype.removeListener = function removeListener(type, listener) {
    wantFunction(listener, "listener");
    const events = this._events;
    const present = events?.[type];
    if (present === undefined) return this;
    if (present === listener || present.listener === listener) {
      this._eventsCount--;
      if (this[kShapeMode]) events[type] = undefined;
      else if (this._eventsCount === 0) this._events = { __proto__: null };
      else delete events[type];
      if (events.removeListener !== undefined) this.emit("removeListener", type, present.listener ?? listener);
      return this;
    }
    if (typeof present === "function") return this;
    const at = present.findLastIndex((other) => other === listener || other.listener === listener);
    if (at < 0) return this;
    present.splice(at, 1);
    if (present.length === 1) events[type] = present[0];
    if (events.removeListener !== undefined) this.emit("removeListener", type, listener);
    return this;
  };
  EventEmitter.prototype.off = EventEmitter.prototype.removeListener;

  EventEmitter.prototype.removeAllListeners = function removeAllListeners(type) {
    const events = this._events;
    if (events === undefined) return this;
    if (events.removeListener === undefined) {
      if (arguments.length === 0) {
        this._events = { __proto__: null };
        this._eventsCount = 0;
      } else if (events[type] !== undefined) {
        this._eventsCount--;
        if (this._eventsCount === 0) this._events = { __proto__: null };
        else delete events[type];
      }
      return this;
    }
    if (arguments.length === 0) {
      for (const key of Reflect.ownKeys(events)) if (key !== "removeListener") this.removeAllListeners(key);
      this.removeAllListeners("removeListener");
      this._events = { __proto__: null };
      this._eventsCount = 0;
      return this;
    }
    const present = events[type];
    if (typeof present === "function") this.removeListener(type, present);
    else if (present !== undefined) for (let i = present.length - 1; i >= 0; i--) this.removeListener(type, present[i]);
    return this;
  };

  function listeners(emitter, type, unwrap) {
    const present = emitter._events?.[type];
    if (present === undefined) return [];
    const list = typeof present === "function" ? [present] : present.slice();
    return unwrap ? list.map((listener) => listener.listener ?? listener) : list;
  }
  EventEmitter.prototype.listeners = function (type) { return listeners(this, type, true); };
  EventEmitter.prototype.rawListeners = function (type) { return listeners(this, type, false); };
  function listenerCount(type, listener) {
    const present = this._events?.[type];
    if (present === undefined) return 0;
    const list = typeof present === "function" ? [present] : present;
    return listener == null ? list.length : list.filter((one) => one === listener || one.listener === listener).length;
  }
  EventEmitter.prototype.listenerCount = listenerCount;
  EventEmitter.prototype.eventNames = function eventNames() {
    return this._eventsCount > 0 ? Reflect.ownKeys(this._events).filter((type) => this._events[type] !== undefined) : [];
  };

  // ---------- functions of the module ----------
  const isTarget = (target) => target instanceof EventTarget;
  const refuse = (value, name = "emitter") => invalidType(name, ["EventEmitter", "EventTarget"], value);

  function addAbortListener(signal, listener) {
    if (signal === undefined) throw invalidType("signal", "AbortSignal", signal);
    wantSignal(signal, "signal");
    wantFunction(listener, "listener");
    let remove;
    if (signal.aborted) queueMicrotask(() => listener());
    else {
      signal.addEventListener("abort", listener, { once: true });
      remove = () => signal.removeEventListener("abort", listener);
    }
    return { __proto__: null, [Symbol.dispose]() { remove?.(); } };
  }

  // Listens on an emitter or an event target; returns the function that stops it.
  function listen(emitter, name, listener, options) {
    if (typeof emitter?.on === "function") {
      if (options?.once) emitter.once(name, listener);
      else emitter.on(name, listener);
      return () => emitter.removeListener?.(name, listener);
    }
    if (typeof emitter?.addEventListener === "function") {
      emitter.addEventListener(name, listener, options);
      return () => emitter.removeEventListener(name, listener);
    }
    throw invalidType("emitter", "EventEmitter", emitter);
  }

  async function once(emitter, name, options = {}) {
    wantObject(options, "options");
    const { signal } = options;
    wantSignal(signal, "options.signal");
    if (signal?.aborted) throw aborted(signal);
    return new Promise((resolve, reject) => {
      const stop = [];
      const end = (settle) => (value) => { for (const one of stop) one(); settle(value); };
      stop.push(listen(emitter, name, (...args) => end(resolve)(args), { once: true }));
      if (name !== "error" && typeof emitter.once === "function") stop.push(listen(emitter, "error", end(reject), { once: true }));
      if (signal !== undefined) {
        const { [Symbol.dispose]: remove } = addAbortListener(signal, () => end(reject)(aborted(signal)));
        stop.push(remove);
      }
    });
  }

  function on(emitter, event, options = {}) {
    wantObject(options, "options");
    const { signal } = options;
    wantSignal(signal, "options.signal");
    if (signal?.aborted) throw aborted(signal);
    const high = options.highWaterMark ?? options.highWatermark ?? Number.MAX_SAFE_INTEGER;
    const low = options.lowWaterMark ?? options.lowWatermark ?? 1;
    wantInteger(high, "options.highWaterMark", 1);
    wantInteger(low, "options.lowWaterMark", 1);
    const values = [];
    const waiting = [];
    const stop = [];
    let error = null;
    let finished = false;
    let paused = false;

    function close() {
      for (const one of stop) one();
      stop.length = 0;
      finished = true;
      while (waiting.length > 0) waiting.shift().resolve({ value: undefined, done: true });
      return Promise.resolve({ value: undefined, done: true });
    }
    function failed(reason) {
      if (waiting.length > 0) waiting.shift().reject(reason);
      else error = reason;
      close();
    }
    const iterator = {
      next() {
        if (values.length > 0) {
          const value = values.shift();
          if (paused && values.length < low) {
            emitter.resume();
            paused = false;
          }
          return Promise.resolve({ value, done: false });
        }
        if (error !== null) {
          const reason = Promise.reject(error);
          error = null;
          return reason;
        }
        if (finished) return close();
        return new Promise((resolve, reject) => waiting.push({ resolve, reject }));
      },
      return: close,
      throw(reason) {
        if (!(reason instanceof Error)) throw invalidType("EventEmitter.AsyncIterator", "Error", reason);
        failed(reason);
      },
      [Symbol.asyncIterator]() { return this; },
      [Symbol.asyncDispose]() { return close(); },
    };
    stop.push(listen(emitter, event, options[Symbol.for("nodejs.unwrapArgs")] ? receive : (...args) => receive(args)));
    function receive(value) {
      if (waiting.length > 0) waiting.shift().resolve({ value, done: false });
      else {
        values.push(value);
        if (!paused && values.length > high && typeof emitter.pause === "function") {
          paused = true;
          emitter.pause();
        }
      }
    }
    if (event !== "error" && typeof emitter.on === "function") stop.push(listen(emitter, "error", failed));
    for (const name of options.close ?? []) stop.push(listen(emitter, name, close));
    if (signal !== undefined) stop.push(addAbortListener(signal, () => failed(aborted(signal)))[Symbol.dispose]);
    return Object.setPrototypeOf(iterator, Object.getPrototypeOf(Object.getPrototypeOf(async function* () {}).prototype));
  }

  function getEventListeners(emitter, type) {
    if (typeof emitter?.listeners === "function") return emitter.listeners(type);
    if (isTarget(emitter)) return listenersOf(emitter, `${type}`);
    throw refuse(emitter);
  }

  Object.assign(EventEmitter, {
    addAbortListener, once, on, getEventListeners,
    getMaxListeners(target) {
      if (typeof target?.getMaxListeners === "function") return boundOf(target);
      if (isTarget(target)) return targetBounds.get(target) ?? defaultMaxListeners;
      throw refuse(target);
    },
    EventEmitter,
    usingDomains: false,
    captureRejectionSymbol: kRejection,
    errorMonitor: kErrorMonitor,
    setMaxListeners(n = defaultMaxListeners, ...targets) {
      wantBound(n, "setMaxListeners");
      if (targets.length === 0) defaultMaxListeners = n;
      for (const target of targets) {
        if (isTarget(target)) targetBounds.set(target, n);
        else if (typeof target?.setMaxListeners === "function") target.setMaxListeners(n);
        else throw refuse(target, "eventTargets");
      }
    },
    listenerCount(emitter, type) {
      if (typeof emitter?.listenerCount === "function") return emitter.listenerCount(type);
      if (isTarget(emitter)) return listenersOf(emitter, `${type}`).length;
      return listenerCount.call(emitter, type);
    },
  });
  Object.defineProperties(EventEmitter, {
    captureRejections: {
      get() { return EventEmitter.prototype[kCapture]; },
      set(value) {
        wantBoolean(value, "EventEmitter.captureRejections");
        EventEmitter.prototype[kCapture] = value;
      },
      enumerable: true, configurable: false,
    },
    defaultMaxListeners: {
      get() { return defaultMaxListeners; },
      set(value) {
        wantBound(value, "defaultMaxListeners");
        defaultMaxListeners = value;
      },
      enumerable: true, configurable: false,
    },
  });
  Object.defineProperty(EventEmitter.prototype, kCapture, { value: false, writable: true, enumerable: false });
  let emitterResource;
  Object.defineProperty(EventEmitter, "EventEmitterAsyncResource", {
    get() { return emitterResource ??= require("internal/emitter-resource"); },
    enumerable: true, configurable: true,
  });
  return EventEmitter;
})
