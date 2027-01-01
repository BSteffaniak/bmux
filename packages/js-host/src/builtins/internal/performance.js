// `performance` and what it records: marks and measures of the program. Written from the User
// Timing and Performance Timeline specifications and Node's documentation.
(function (natives, require) {
  "use strict";
  const { fail, invalidType, invalidValue, wantFunction, wantObject } = require("internal/errors");
  const { lacking } = require("internal/stand-ins");
  const { now, show } = natives;
  const { defineProperty } = Object;
  const TYPES = Object.freeze(["function", "mark", "measure"]);
  // Marks that Node has itself, whose names programs cannot give to theirs.
  const RESERVED = ["nodeStart", "v8Start", "environment", "loopStart", "loopExit", "bootstrapComplete"];
  // Only this file makes entries and `performance`.
  const secret = {};

  const missing = (what) => fail(TypeError, "ERR_MISSING_ARGS", `The ${what} must be specified`);
  const wanted = (given, name) => {
    if (given === 0) throw missing(`"${name}" argument`);
  };
  const illegal = () => fail(TypeError, "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor");
  const wrongThis = (name) => fail(TypeError, "ERR_INVALID_THIS", `Value of "this" must be of type ${name}`);
  function finish(Class, members) {
    for (const key of members) defineProperty(Class.prototype, key, { enumerable: true });
    defineProperty(Class.prototype, Symbol.toStringTag, { value: Class.name, configurable: true });
  }
  function timestamp(value) {
    if (value < 0) throw fail(TypeError, "ERR_PERFORMANCE_INVALID_TIMESTAMP", `${value} is not a valid timestamp`);
    return value;
  }
  const copyOf = (detail) => (detail == null ? null : structuredClone(detail));

  class PerformanceEntry {
    #name; #entryType; #startTime; #duration;
    constructor(by, name, entryType, startTime, duration) {
      if (by !== secret) throw illegal();
      this.#name = name;
      this.#entryType = entryType;
      this.#startTime = startTime;
      this.#duration = duration;
    }
    static #checked(entry) {
      if (!(#name in Object(entry))) throw wrongThis("PerformanceEntry");
      return entry;
    }
    get name() { return PerformanceEntry.#checked(this).#name; }
    get entryType() { return PerformanceEntry.#checked(this).#entryType; }
    get startTime() { return PerformanceEntry.#checked(this).#startTime; }
    get duration() { return PerformanceEntry.#checked(this).#duration; }
    toJSON() {
      const { name, entryType, startTime, duration } = PerformanceEntry.#checked(this);
      return { name, entryType, startTime, duration };
    }
    [show]() { return [this.constructor.name, this.toJSON()]; }
  }
  finish(PerformanceEntry, ["name", "entryType", "startTime", "duration", "toJSON"]);

  class PerformanceMark extends PerformanceEntry {
    #detail;
    constructor(name, options = undefined) {
      wanted(arguments.length, "name");
      name = `${name}`;
      if (RESERVED.includes(name)) throw invalidValue("name", name);
      if (options != null && typeof options !== "object") throw invalidType("options", "object", options);
      const startTime = options?.startTime ?? now();
      if (typeof startTime !== "number") throw invalidType("startTime", "number", startTime);
      super(secret, name, "mark", timestamp(startTime), 0);
      this.#detail = copyOf(options?.detail);
    }
    get detail() {
      if (!(#detail in Object(this))) throw wrongThis("PerformanceMark");
      return this.#detail;
    }
    toJSON() { return { ...super.toJSON(), detail: this.detail }; }
  }
  finish(PerformanceMark, ["detail"]);

  class PerformanceMeasure extends PerformanceEntry {
    #detail;
    constructor(...given) {
      const [by, name, startTime, duration, detail] = given;
      super(by, name, "measure", startTime, duration);
      this.#detail = detail;
    }
    get detail() {
      if (!(#detail in Object(this))) throw wrongThis("PerformanceMeasure");
      return this.#detail;
    }
    toJSON() { return { ...super.toJSON(), detail: this.detail }; }
  }
  finish(PerformanceMeasure, ["detail"]);

  // A call of a function that `timerify` made.
  class PerformanceNodeEntry extends PerformanceEntry {
    #detail;
    constructor(...given) {
      const [by, name, entryType, startTime, duration, detail] = given;
      super(by, name, entryType, startTime, duration);
      this.#detail = detail;
    }
    get detail() {
      if (!(#detail in Object(this))) throw wrongThis("PerformanceNodeEntry");
      return this.#detail;
    }
    toJSON() { return { ...super.toJSON(), detail: this.detail }; }
  }

  // How the program came to run.
  class PerformanceNodeTiming extends PerformanceEntry {
    constructor(by) {
      super(by, "node", "node", 0, 0);
      const values = { name: "node", entryType: "node", startTime: 0 };
      for (const [name, value] of Object.entries(values)) defineProperty(this, name, { value, enumerable: true, configurable: true });
      // (What comes before the clock starts is not known.)
      const times = {
        duration: now, nodeStart: () => 0, v8Start: () => 0, environment: () => 0, loopStart: () => natives.startTimes()[1],
        loopExit: () => natives.startTimes()[2], bootstrapComplete: () => natives.startTimes()[0], idleTime: () => natives.loopTimes()?.[1] ?? 0,
      };
      for (const [name, get] of Object.entries(times)) defineProperty(this, name, { get, enumerable: true, configurable: true });
    }
    toJSON() {
      const all = {};
      for (const name of ["name", "entryType", "startTime", "duration", "nodeStart", "v8Start", "bootstrapComplete", "environment", "loopStart", "loopExit", "idleTime"]) all[name] = this[name];
      return all;
    }
  }

  // What was recorded, by type, in the order of recording.
  const recorded = { __proto__: null, mark: [], measure: [] };
  const inOrder = (entries) => entries.sort((a, b) => a.startTime - b.startTime);
  const named = (entries, name, type) => entries.filter((entry) => entry.name === name && (type === undefined || entry.entryType === type));

  // The observers that observe, and whether they are told soon.
  const observers = new Set();
  let isDue = false;
  function tellSoon() {
    if (isDue) return;
    isDue = true;
    setImmediate(() => {
      isDue = false;
      for (const observer of [...observers]) PerformanceObserver.tell(observer);
    });
  }
  function record(entry) {
    recorded[entry.entryType]?.push(entry);
    for (const observer of observers) PerformanceObserver.add(observer, entry);
    return entry;
  }

  // When a mark was, or the time that is given itself.
  function timeOf(mark) {
    if (mark === undefined) return undefined;
    if (typeof mark === "number") return timestamp(mark);
    const found = recorded.mark.findLast(({ name }) => name === `${mark}`);
    if (!found) throw new DOMException(`The "${mark}" performance mark has not been set`, "SyntaxError");
    return found.startTime;
  }
  function measured(name, options, endMark) {
    const given = options !== null && typeof options === "object" ? options : { start: typeof options === "string" ? options : undefined };
    const { start, end, duration, detail } = given;
    const invalid = (message) => fail(TypeError, "ERR_PERFORMANCE_MEASURE_INVALID_OPTIONS", message);
    if (given === options && (start ?? end ?? duration ?? detail) !== undefined) {
      if (endMark !== undefined) throw invalid("endMark must not be specified");
      if (start !== undefined && end !== undefined && duration !== undefined) {
        throw invalid("Must not have options.start, options.end, and options.duration specified");
      }
    }
    let to = timeOf(endMark ?? end);
    if (to === undefined) to = start !== undefined && duration !== undefined ? timeOf(start) + timeOf(duration) : now();
    let from = timeOf(start);
    if (from === undefined) from = end !== undefined && duration !== undefined ? to - timeOf(duration) : 0;
    return new PerformanceMeasure(secret, name, from, to - from, copyOf(detail));
  }

  class Performance extends EventTarget {
    #is;
    constructor(by) {
      if (by !== secret) throw illegal();
      super();
      this.#is = true;
    }
    static #check(performance) {
      if (!(#is in Object(performance))) throw wrongThis("Performance");
    }
    get timeOrigin() {
      Performance.#check(this);
      return natives.timeOrigin;
    }
    mark(name, options = undefined) {
      Performance.#check(this);
      wanted(arguments.length, "name");
      return record(new PerformanceMark(name, options));
    }
    measure(name, startOrMeasureOptions = undefined, endMark = undefined) {
      Performance.#check(this);
      wanted(arguments.length, "name");
      return record(measured(`${name}`, startOrMeasureOptions, endMark));
    }
    clearMarks(name = undefined) { this.#clear("mark", name); }
    clearMeasures(name = undefined) { this.#clear("measure", name); }
    #clear(type, name) {
      recorded[type] = name === undefined ? [] : recorded[type].filter((entry) => entry.name !== `${name}`);
    }
    getEntries() {
      Performance.#check(this);
      return inOrder([...recorded.mark, ...recorded.measure]);
    }
    getEntriesByName(name, type = undefined) {
      Performance.#check(this);
      wanted(arguments.length, "name");
      return named(this.getEntries(), `${name}`, type);
    }
    getEntriesByType(type) {
      Performance.#check(this);
      wanted(arguments.length, "type");
      return inOrder([...recorded[`${type}`] ?? []]);
    }
    // Nothing is recorded of what is fetched.
    clearResourceTimings() { Performance.#check(this); }
    setResourceTimingBufferSize() { Performance.#check(this); }
    toJSON() {
      Performance.#check(this);
      return { nodeTiming: this.nodeTiming, timeOrigin: this.timeOrigin, eventLoopUtilization: this.eventLoopUtilization() };
    }
    [show]() { return ["Performance", { timeOrigin: this.timeOrigin }]; }
  }
  lacking(Performance, "performance", "markResourceTiming");
  // A function like `fn`, whose calls observers of the type `function` are told of.
  function timerify(fn, options = {}) {
    wantFunction(fn, "fn");
    wantObject(options, "options");
    const { histogram } = options;
    if (histogram !== undefined && !(histogram instanceof require("internal/histogram").RecordableHistogram)) {
      throw invalidType("options.histogram", "RecordableHistogram", histogram);
    }
    function timerified(...args) {
      const start = now();
      const result = new.target ? Reflect.construct(fn, args, fn) : Reflect.apply(fn, this, args);
      const end = () => {
        const duration = now() - start;
        histogram?.record(Math.max(Math.ceil(duration * 1e6), 1));
        record(new PerformanceNodeEntry(secret, fn.name, "function", start, duration, args));
      };
      if (!new.target && typeof result?.finally === "function") return result.finally(end);
      end();
      return result;
    }
    Object.defineProperties(timerified, {
      length: { value: fn.length, enumerable: true, configurable: false },
      name: { value: `timerified ${fn.name}`, enumerable: true, configurable: false },
    });
    return timerified;
  }
  defineProperty(Performance.prototype, "timerify", { value: timerify, writable: true, configurable: true });
  let nodeTiming;
  defineProperty(Performance.prototype, "nodeTiming", { get() { return (nodeTiming ??= new PerformanceNodeTiming(secret)); }, set: undefined, enumerable: false, configurable: true });
  // How long the event loop worked and waited since it began, or between two such answers.
  function eventLoopUtilization(util1, util2) {
    const none = { idle: 0, active: 0, utilization: 0 };
    const times = natives.loopTimes();
    if (times === undefined) return none;
    const [start, idle, now] = times;
    const told = (idle, active) => ({ idle, active, utilization: active / (idle + active) });
    if (util2) return told(util1.idle - util2.idle, util1.active - util2.active);
    const active = now - start - idle;
    return util1 ? told(idle - util1.idle, active - util1.active) : told(idle, active);
  }
  defineProperty(Performance.prototype, "eventLoopUtilization", { value: eventLoopUtilization, writable: true, configurable: true });
  const clock = { value: now, writable: true, configurable: true };
  defineProperty(Performance.prototype, "now", clock);
  finish(Performance, [
    "clearMarks", "clearMeasures", "clearResourceTimings", "getEntries", "getEntriesByName", "getEntriesByType", "mark", "measure", "now",
    "setResourceTimingBufferSize", "timeOrigin", "toJSON",
  ]);

  class PerformanceObserverEntryList {
    #entries;
    constructor(by, entries) {
      if (by !== secret) throw illegal();
      this.#entries = inOrder(entries);
    }
    getEntries() { return [...this.#entries]; }
    getEntriesByType(type) {
      wanted(arguments.length, "type");
      return this.#entries.filter((entry) => entry.entryType === `${type}`);
    }
    getEntriesByName(name, type = undefined) {
      wanted(arguments.length, "name");
      return named(this.#entries, `${name}`, type);
    }
    [show]() { return ["PerformanceObserverEntryList", this.#entries]; }
  }
  finish(PerformanceObserverEntryList, ["getEntries", "getEntriesByType", "getEntriesByName"]);

  class PerformanceObserver {
    #callback;
    #types = new Set();
    #entries = [];
    // Which of the two ways to observe it uses.
    #way;
    constructor(callback) {
      if (typeof callback !== "function") throw invalidType("callback", "function", callback);
      this.#callback = callback;
    }
    static get supportedEntryTypes() { return TYPES; }
    static add(observer, entry) {
      if (!observer.#types.has(entry.entryType)) return;
      observer.#entries.push(entry);
      tellSoon();
    }
    static tell(observer) {
      const entries = observer.takeRecords();
      if (entries.length === 0) return;
      const list = new PerformanceObserverEntryList(secret, entries);
      observer.#callback.call(observer, list, observer);
    }
    observe(options = {}) {
      if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
      const { entryTypes, type, buffered } = options;
      if (entryTypes === undefined && type === undefined) throw missing('"options.entryTypes" and "options.type" arguments');
      if (entryTypes != null && type != null) {
        throw fail(TypeError, "ERR_INVALID_ARG_VALUE", "The property 'options.entryTypes' options.entryTypes can not set with options.type together. Received " + natives.inspect(entryTypes));
      }
      const way = entryTypes == null ? "one" : "many";
      if (this.#way !== undefined && this.#way !== way) {
        throw new DOMException(way === "many" ? "PerformanceObserver can not change to multiple observations" : "PerformanceObserver can not change to single observation", "InvalidModificationError");
      }
      this.#way = way;
      if (way === "many") {
        if (!Array.isArray(entryTypes)) throw invalidType("options.entryTypes", "string[]", entryTypes);
        this.#types = new Set(entryTypes.map(String).filter((one) => TYPES.includes(one)));
      } else if (TYPES.includes(type)) {
        this.#types.add(type);
        if (buffered) {
          this.#entries.push(...recorded[type] ?? []);
          tellSoon();
        }
      }
      if (this.#types.size > 0) observers.add(this);
      else this.disconnect();
    }
    disconnect() {
      observers.delete(this);
      this.#types = new Set();
      this.#entries = [];
      this.#way = undefined;
    }
    takeRecords() {
      const entries = this.#entries;
      this.#entries = [];
      return entries;
    }
  }
  finish(PerformanceObserver, ["observe", "disconnect", "takeRecords"]);

  const performance = new Performance(secret);
  // Where the engine finds it fastest: programs call it in loops.
  defineProperty(performance, "now", clock);

  return {
    Performance, PerformanceEntry, PerformanceMark, PerformanceMeasure, PerformanceObserver, PerformanceObserverEntryList,
    performance,
  };
})
