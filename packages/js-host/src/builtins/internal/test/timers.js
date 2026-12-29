// `mock.timers` of `node:test`: timers and a clock that go on when a test says so.
(function (natives, require) {
  "use strict";
  const { aborted, fail, invalidType, invalidValue, wantNumber, wantObject, wantSignal } = require("internal/errors");
  const { defineProperty, getOwnPropertyDescriptor } = Object;
  const { AbortController, Date: RealDate, Promise } = globalThis;
  const APIS = ["setTimeout", "setInterval", "setImmediate", "Date", "scheduler.wait", "AbortSignal.timeout"];

  const wrongState = (text) => fail(Error, "ERR_INVALID_STATE", `Invalid state: ${text}`);
  const toDelay = (ms) => {
    ms = Number(ms);
    return ms > 0 ? Math.trunc(ms) : 0;
  };

  class MockTimers {
    #isEnabled = false;
    #now = 0;
    #waiting = [];
    #lastId = 0;
    #restore = [];

    // ---------- The timers ----------

    #start(run, ms, args, repeat, isImmediate = false) {
      if (typeof run !== "function") throw invalidType("callback", "function", run);
      const clock = this;
      let held = true;
      const entry = { id: ++this.#lastId, at: this.#now + ms, ms, run, args, repeat, isImmediate };
      const timer = {
        ref() { held = true; return this; },
        unref() { held = false; return this; },
        hasRef() { return held; },
        refresh() {
          if (entry.timer !== undefined) {
            clock.#stop(entry.timer);
            entry.at = clock.#now + ms;
            entry.id = ++clock.#lastId;
            clock.#add(entry);
          }
          return this;
        },
        close() {
          clock.#stop(this);
          entry.timer = undefined;
          return this;
        },
      };
      for (const [name, value] of [[Symbol.toPrimitive, () => entry.id], [Symbol.dispose, () => { clock.#stop(timer); }]]) defineProperty(timer, name, { value, configurable: true });
      entry.timer = timer;
      this.#add(entry);
      return timer;
    }
    #add(entry) {
      const isAfter = (one) => one.at > entry.at || (one.at === entry.at && entry.isImmediate && !one.isImmediate);
      const place = this.#waiting.findIndex(isAfter);
      this.#waiting.splice(place < 0 ? this.#waiting.length : place, 0, entry);
    }
    #stop(timer) {
      if (timer === undefined || timer === null) return;
      const place = this.#waiting.findIndex((entry) => entry.timer === timer || entry.id === Number(timer));
      if (place >= 0) this.#waiting.splice(place, 1);
    }
    #promise(start, value, { signal, ref } = {}) {
      return new Promise((resolve, reject) => {
        wantSignal(signal, "options.signal");
        if (signal?.aborted) {
          reject(aborted(signal));
          return;
        }
        const onAbort = () => {
          this.#stop(timer);
          reject(aborted(signal));
        };
        const timer = start(() => {
          signal?.removeEventListener("abort", onAbort);
          resolve(value);
        });
        if (ref === false) timer.unref();
        signal?.addEventListener("abort", onAbort, { once: true });
      });
    }
    async* #every(ms, value, { signal } = {}) {
      wantSignal(signal, "options.signal");
      if (signal?.aborted) throw aborted(signal);
      let missed = 0, wake;
      const go = () => { wake?.(); wake = undefined; };
      const timer = this.#start(() => { missed++; go(); }, Math.max(toDelay(ms), 1), [], true);
      signal?.addEventListener("abort", go, { once: true });
      try {
        while (!signal?.aborted) {
          if (missed === 0) await new Promise((resolve) => { wake = resolve; });
          for (; missed > 0; missed--) yield value;
        }
        throw aborted(signal);
      } finally {
        this.#stop(timer);
        signal?.removeEventListener("abort", go);
      }
    }

    // ---------- In the place of the real ones ----------

    #put(object, name, value) {
      const own = getOwnPropertyDescriptor(object, name);
      defineProperty(object, name, { value, writable: true, configurable: true, enumerable: own?.enumerable ?? true });
      this.#restore.push(() => {
        if (own === undefined) delete object[name];
        else defineProperty(object, name, own);
      });
    }
    #putTimer(name, start, stop, promised) {
      const timers = require("timers"), promises = require("timers/promises");
      const run = { [name]: start }[name];
      const clear = `clear${name.slice(3)}`;
      if (promised.isCustom) defineProperty(run, Symbol.for("nodejs.util.promisify.custom"), { value: promised.run, enumerable: true, configurable: true });
      for (const place of [globalThis, timers]) {
        this.#put(place, name, run);
        this.#put(place, clear, stop);
      }
      this.#put(promises, name, promised.run);
    }
    #date() {
      const clock = this;
      function Date(...args) {
        if (new.target === undefined) return new RealDate(clock.#now).toString();
        return Reflect.construct(RealDate, args.length === 0 ? [clock.#now] : args, new.target === MockDate ? RealDate : new.target);
      }
      const MockDate = Date;
      for (const [name, descriptor] of Object.entries(Object.getOwnPropertyDescriptors(RealDate))) defineProperty(MockDate, name, name === "prototype" ? { value: RealDate.prototype } : descriptor);
      defineProperty(MockDate, "now", { value: function now() { return clock.#now; }, writable: true, configurable: true });
      defineProperty(MockDate, "isMock", { value: true, configurable: true });
      return MockDate;
    }

    enable(options = {}) {
      if (this.#isEnabled) throw wrongState("MockTimers is already enabled!");
      if (!Array.isArray(options)) wantObject(options, "options");
      const { apis = APIS } = options;
      let { now = 0 } = options;
      if (natives.typeOf(now) === "Date") now = now.getTime();
      this.#wantTime(now, "initialTime");
      if (!Array.isArray(apis)) throw invalidType("options.apis", "Array", apis);
      for (const api of apis) if (!APIS.includes(api)) throw invalidValue("options.apis", api, `option ${api} is not supported`);
      this.#now = now;
      const stop = (timer) => { this.#stop(timer); };
      for (const api of new Set(apis)) {
        if (api === "setTimeout") {
          this.#putTimer(api, (run, ms, ...args) => this.#start(run, toDelay(ms), args, false), stop, {
            isCustom: true, run: (ms, value, given) => this.#promise((done) => this.#start(done, toDelay(ms), [], false), value, given),
          });
        } else if (api === "setInterval") {
          this.#putTimer(api, (run, ms, ...args) => this.#start(run, Math.max(toDelay(ms), 1), args, true), stop, { run: (ms, value, given) => this.#every(ms, value, given) });
        } else if (api === "setImmediate") {
          this.#putTimer(api, (run, ...args) => this.#start(run, 0, args, false, true), stop, {
            isCustom: true, run: (value, given) => this.#promise((done) => this.#start(done, 0, [], false, true), value, given),
          });
        } else if (api === "Date") {
          this.#put(globalThis, "Date", this.#date());
        } else if (api === "scheduler.wait") {
          this.#put(require("timers/promises").scheduler, "wait", (ms, given) => this.#promise((done) => this.#start(done, toDelay(ms), [], false), undefined, given));
        } else {
          this.#put(globalThis.AbortSignal, "timeout", (ms) => {
            wantNumber(ms, "delay", 0, Number.MAX_SAFE_INTEGER);
            const controller = new AbortController();
            this.#start(() => controller.abort(), ms, [], false);
            return controller.signal;
          });
        }
      }
      this.#isEnabled = true;
    }
    #wantTime(time, name) {
      if (typeof time !== "number") throw invalidType(name, "number", time);
      if (!(time >= 0)) throw invalidValue("time", "positive integer", `${time}`);
    }
    #wantEnabled() {
      if (!this.#isEnabled) throw wrongState("You should enable MockTimers first by calling the .enable function");
    }

    // The clock says the new time already when the timers that are due then are called.
    tick(ms = 1) {
      this.#wantEnabled();
      this.#wantTime(ms, "time");
      this.#now += ms;
      while (this.#waiting.length > 0 && this.#waiting[0].at <= this.#now) {
        const entry = this.#waiting.shift();
        if (entry.repeat) {
          entry.at += entry.ms;
          this.#add(entry);
        }
        Reflect.apply(entry.run, entry.timer, entry.args);
      }
    }
    runAll() {
      this.#wantEnabled();
      const last = this.#waiting.at(-1);
      if (last !== undefined) this.tick(Math.max(last.at - this.#now, 0));
    }
    setTime(time) {
      this.#wantTime(time, "time");
      this.#wantEnabled();
      this.#now = time;
    }
    reset() {
      if (!this.#isEnabled) return;
      for (const restore of this.#restore.reverse()) restore();
      this.#restore = [];
      this.#waiting = [];
      this.#isEnabled = false;
    }
    [Symbol.dispose]() { this.reset(); }
  }
  return { MockTimers };
})
