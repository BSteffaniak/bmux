// Node's `worker_threads`. Each thread has a runtime of its own (see workers.rs); what they tell
// each other are copies, or moves there.
(function (natives, require, process) {
  "use strict";
  const { lacking, lazily, refusing } = require("internal/stand-ins");
  const { fail, invalidType, invalidValue } = require("internal/errors");
  const EventEmitter = require("events");
  const { defineProperty, entries } = Object;

  const own = natives.isWorker() ? require("internal/worker") : undefined;
  const crossing = () => require("internal/crossing");
  // What threads that start from now on know, too.
  const shared = new Map(own?.environmentData);
  const SHARE_ENV = Symbol.for("nodejs.worker_threads.SHARE_ENV");
  const locks = {};
  for (const name of ["request", "query"]) locks[name] = refusing(`worker_threads.locks.${name}`, true);

  // ---------- Worker ----------

  const PARCEL = 0, OUT = 1, END = 3;
  const joined = (texts) => texts.map((text) => `${text}\0`).join("");
  // The sizes that `resourceLimits` has, in this order.
  const SIZES = ["maxYoungGenerationSizeMb", "maxOldGenerationSizeMb", "codeRangeSizeMb", "stackSizeMb"];

  // What to run of the first argument: `[how, text, address, name in argv]`.
  function program(file, options) {
    if (options.eval) {
      if (typeof file !== "string") throw invalidValue("options.eval", options.eval, "must be false when 'filename' is not a string");
      return [1, file, "", "[worker eval]"];
    }
    if (file instanceof URL) {
      if (file.protocol !== "data:") {
        const path = require("url").fileURLToPath(file);
        return [0, path, "", path];
      }
      const { href } = file;
      const found = /^data:([^,]*?)(;base64)?,([^#]*)/i.exec(href);
      if (!found || !/^(?:text|application)\/javascript(?:;|$)/i.test(found[1])) throw fail(TypeError, "ERR_UNKNOWN_MODULE_FORMAT", `Unknown module format: ${found?.[1] || "none"} for URL ${href}`);
      const text = decodeURIComponent(found[3]);
      return [2, found[2] ? require("buffer").Buffer.from(text, "base64").toString() : text, href, href];
    }
    if (typeof file !== "string") throw invalidType("filename", ["string", "URL"], file);
    const path = require("path");
    if (path.isAbsolute(file) || /^\.\.?[\\/]/.test(file)) {
      const whole = path.resolve(file);
      return [0, whole, "", whole];
    }
    throw fail(TypeError, "ERR_WORKER_PATH", "The worker script or module filename must be an absolute path or a relative path starting with './' or '../'."
      + `${file.startsWith("file://") ? " Wrap file:// URLs with \`new URL\`." : ""} Received "${file}"`);
  }
  // The modules that `--require` and `--import` name, as `[kind, name]...`.
  function preloads(options) {
    const all = [];
    for (let i = 0; i < options.length; i++) {
      const found = /^(?:-r|--(require|import))(?:=(.*))?$/s.exec(options[i]);
      if (found) all.push(found[1] ?? "require", found[2] ?? options[++i]);
    }
    return all;
  }

  // The error that a thread told (`written` in internal/worker.js).
  function told(error) {
    if (typeof error === "string") return { [Symbol.for("nodejs.util.inspect.custom")]: () => error };
    if (!error[0]) return error[1];
    const Class = globalThis[error[1]] ?? Error;
    const made = Class === AggregateError ? new Class([]) : new Class();
    for (const [name, value, enumerable, isError] of error[2]) {
      defineProperty(made, name, { value: isError ? told(value) : value, writable: true, enumerable, configurable: true });
    }
    return made;
  }
  // The error of a report for people, if the thread ended before it could tell one.
  function reported(report) {
    const [, name, message] = /^(?:Uncaught )?(?:\(in promise\) )?(\w*Error): (.*)$/m.exec(report) ?? [];
    const made = new (globalThis[name] ?? Error)(message ?? report);
    if (/^Cannot find module /.test(message)) made.code = "MODULE_NOT_FOUND";
    if (/ in this restricted run\. /.test(message)) made.code = "ERR_ACCESS_DENIED";
    defineProperty(made, "stack", { value: report, writable: true, configurable: true });
    return made;
  }

  class Worker extends EventEmitter {
    #control; #port; #life; #id;
    #threadId = -1;
    #name; #limits;
    #isWaitedFor = true;
    #ends = [];
    #stdin = null;
    // The streams of what it prints, once somebody asks for one: until then that goes to ours.
    #outputs = [undefined, undefined];
    #isPiped;
    constructor(file, options = {}) {
      super();
      const threads = natives.threads();
      threads.check();
      if (options === null || typeof options !== "object") throw invalidType("options", "Object", options);
      for (const name of ["argv", "execArgv"]) if (options[name] && !Array.isArray(options[name])) throw invalidType(`options.${name}`, "Array", options[name]);
      const run = program(file, options);
      const { env } = options;
      if (env !== undefined && env !== null && typeof env !== "object" && env !== SHARE_ENV) {
        throw fail(TypeError, "ERR_INVALID_ARG_TYPE", `The "options.env" property must be of type object or one of undefined, null, or worker_threads.SHARE_ENV. Received ${typeof env === "symbol" ? String(env) : `type ${typeof env} (${natives.inspect(env)})`}`);
      }
      if (options.name !== undefined && typeof options.name !== "string") throw invalidType("options.name", "string", options.name);
      this.#name = options.name ? `${options.name}` : "WorkerThread";

      const megabytes = natives.memoryLimit() / 2 ** 20;
      this.#limits = { maxYoungGenerationSizeMb: 0, maxOldGenerationSizeMb: megabytes, codeRangeSizeMb: 0, stackSizeMb: 4 };
      const given = options.resourceLimits;
      let bound;
      if (given !== null && typeof given === "object") {
        for (const name of SIZES) if (typeof given[name] === "number") this.#limits[name] = given[name];
        if (given.maxOldGenerationSizeMb > 0) bound = given.maxOldGenerationSizeMb + Math.max(0, this.#limits.maxYoungGenerationSizeMb);
      }

      const { kit } = require("internal/messages");
      const [control, theirs] = threads.pair(), [near, far] = threads.pair();
      const start = {
        workerData: options.workerData === undefined ? null : options.workerData,
        environmentData: [...shared], hasInput: Boolean(options.stdin), resourceLimits: this.#limits,
      };
      threads.send(control, ...crossing().pack(start, [...(options.transferList ?? [])], kit));
      let variables;
      if (env === SHARE_ENV) {
        if (!threads.isShared()) {
          threads.share(joined(entries(process.env).flat()));
          process.env = require("internal/shared-variables");
        }
      } else variables = joined(entries(env ?? process.env).flat());
      const execArgv = (options.execArgv ?? process.execArgv).map(String);
      const started = threads.start(theirs, far, run[0], run[1], run[2], this.#name, joined([run[3], ...(options.argv ?? [])]), joined(execArgv), variables,
        options.execArgv ? joined(preloads(execArgv)) : undefined, bound);
      if (typeof started === "string") throw fail(Error, "ERR_WORKER_INIT_FAILED", `Worker initialization failure: ${started}`);
      [this.#threadId, this.#life] = started;

      this.#control = control;
      this.#id = natives.openPort(() => { this.#hear(); });
      threads.hear(control, this.#id);
      this.#port = kit.portOf(near);
      this.#port.on("message", (message) => { this.emit("message", message); });
      this.#port.on("messageerror", (error) => { this.emit("messageerror", error); });
      // The program goes on for the thread, not for its messages.
      this.#port.unref();
      this.#isPiped = [!options.stdout, !options.stderr];
      if (options.stdin) {
        const { Writable } = require("stream");
        this.#stdin = new Writable({
          write: (chunk, encoding, done) => {
            this.#input(chunk);
            done();
          },
          final: (done) => {
            this.#input(null);
            done();
          },
        });
      }
      for (const at of [0, 1]) if (!this.#isPiped[at]) this.#output(at);
      process.nextTick(() => { process.emit("worker", this); });
    }

    #input(chunk) {
      if (this.#id !== undefined) natives.threads().send(this.#control, ...crossing().pack(["stdin", chunk === null ? null : new Uint8Array(chunk)], [], require("internal/messages").kit));
    }
    #output(at) {
      return this.#outputs[at] ??= this.#newOutput(at);
    }
    #newOutput(at) {
      const { Readable } = require("stream");
      const stream = new Readable({ read() {} });
      if (this.#isPiped[at]) stream.on("data", (chunk) => { process[at === 0 ? "stdout" : "stderr"].write(chunk); });
      if (this.#id === undefined) stream.push(null);
      return stream;
    }
    #hear() {
      const letter = natives.threads().receive(this.#control);
      if (!letter || this.#id === undefined) return;
      const [kind] = letter;
      if (kind === PARCEL) {
        const [type, error] = crossing().open(letter, require("internal/messages").kit).data;
        if (type === "online") this.emit("online");
        else this.emit("error", told(error));
      } else if (kind === END) this.#end(letter[1], letter[2], letter[3]);
      else {
        const at = kind - OUT, chunk = require("buffer").Buffer.from(letter[1].buffer);
        if (this.#outputs[at] !== undefined) this.#outputs[at].push(chunk);
        else process[at === 0 ? "stdout" : "stderr"].write(chunk);
      }
    }
    #end(code, why, more) {
      natives.closePort(this.#id);
      this.#id = undefined;
      this.#threadId = -1;
      this.#limits = {};
      natives.threads().close(this.#control);
      this.#port.close();
      for (const stream of this.#outputs) stream?.push(null);
      let error;
      if (why === "error") error = reported(more);
      else if (why === "memory") error = fail(Error, "ERR_WORKER_OUT_OF_MEMORY", "Worker terminated due to reaching memory limit: JS heap out of memory");
      else if (why === "start") error = fail(Error, "ERR_WORKER_INIT_FAILED", `Worker initialization failure: ${more}`);
      try {
        if (error !== undefined) this.emit("error", error);
      } finally {
        for (const resolve of this.#ends) resolve(code);
        this.emit("exit", code);
      }
    }

    postMessage(...args) { this.#port.postMessage(...args); }
    terminate(callback = undefined) {
      if (typeof callback === "function") {
        process.emitWarning("Passing a callback to worker.terminate() is deprecated. It returns a Promise instead.", "DeprecationWarning", "DEP0132");
        this.once("exit", (code) => { callback(null, code); });
      }
      if (this.#id === undefined) return Promise.resolve();
      this.ref();
      const { promise, resolve } = Promise.withResolvers();
      this.#ends.push(resolve);
      natives.threads().stop(this.#life);
      return promise;
    }
    async [Symbol.asyncDispose]() { await this.terminate(); }
    ref() {
      if (this.#id !== undefined) natives.keepPort(this.#id, true);
    }
    unref() {
      if (this.#id !== undefined) natives.keepPort(this.#id, false);
    }
    get threadId() { return this.#threadId; }
    get threadName() { return this.#id === undefined ? null : this.#name; }
    get stdin() { return this.#stdin; }
    get stdout() { return this.#output(0); }
    get stderr() { return this.#output(1); }
    get resourceLimits() { return { ...this.#limits }; }
  }
  lacking(Worker, "worker_threads.Worker", "getHeapSnapshot getHeapStatistics cpuUsage startCpuProfile startHeapProfile", true);

  // ---------- Exports ----------

  const isObject = (value) => Object(value) === value;
  const exports = {
    isInternalThread: false,
    isMainThread: own === undefined,
    parentPort: own?.parentPort ?? null,
    workerData: own === undefined ? null : own.workerData,
    threadId: own?.threadId ?? 0,
    threadName: own?.threadName ?? "",
    resourceLimits: own?.resourceLimits ?? {},
    SHARE_ENV,
    locks,
    getEnvironmentData(key) { return shared.get(key); },
    setEnvironmentData(key, value) {
      if (value === undefined) shared.delete(key);
      else shared.set(key, value);
    },
    markAsUncloneable(value) { if (isObject(value)) crossing().alone.add(value); },
    markAsUntransferable(value) { if (isObject(value)) crossing().fixed.add(value); },
    isMarkedAsUntransferable(value) { return isObject(value) && crossing().fixed.has(value); },
    Worker,
  };
  const messages = (name) => [name, () => require("internal/messages")[name]];
  return lazily(exports, {
    ...Object.fromEntries(["MessageChannel", "MessagePort", "receiveMessageOnPort"].map(messages)),
    BroadcastChannel: () => require("internal/broadcast").BroadcastChannel,
  });
})
