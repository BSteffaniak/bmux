// What the global `process` has beyond what every script gets (process.rs): it is added when a
// script first looks for something that is not there. Returns `process`.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange, wantBoolean, wantFunction, wantInteger, wantNumber, wantObject, wantString } = require("internal/errors");
  const EventEmitter = require("events");
  const { defineProperty, hasOwn } = Object;
  const system = () => require("internal/system").os;
  const failed = (number, call) => require("util")._errnoException(number, call);

  // The version of Node whose documented behavior these modules follow.
  const NODE = "24.18.0";

  const prototype = Object.create(EventEmitter.prototype, {
    constructor: { value: { process: function () {} }.process, writable: true, configurable: true },
  });
  Object.setPrototypeOf(process, prototype);
  EventEmitter.call(process);

  const add = (name, value) => {
    if (!hasOwn(process, name)) process[name] = value;
  };

  add("version", `v${NODE}`);
  add("versions", Object.freeze({ node: NODE, bmux: natives.version, modules: "137", unicode: natives.unicode }));
  add("release", { name: "node", lts: "Krypton" });
  add("features", {
    inspector: false, debug: false, uv: false, ipv6: true, tls_alpn: false, tls_sni: false, tls_ocsp: false, tls: false, openssl_is_boringssl: false, cached_builtins: true,
    require_module: true, quic: false, typescript: "transform",
  });
  add("config", Object.freeze({ target_defaults: Object.freeze({}), variables: Object.freeze({}) }));
  add("title", "bmux js");
  // Its path is looked for when somebody reads it.
  const addLater = (name, read) => {
    if (hasOwn(process, name)) return;
    const put = (value) => { defineProperty(process, name, { value, writable: true, enumerable: true, configurable: true }); };
    defineProperty(process, name, { get() { put(read()); return process[name]; }, set: put, enumerable: true, configurable: true });
  };
  addLater("execPath", natives.execPath);
  add("execArgv", []);
  const code = natives.evaluatedCode();
  if (code != null) add("_eval", code);
  addLater("argv0", natives.execPath);
  add("ppid", natives.id("getppid"));
  add("debugPort", 9229);
  add("moduleLoadList", []);
  add("allowedNodeEnvironmentFlags", new Set());
  defineProperty(process, "sourceMapsEnabled", { get() { return natives.sourceMapsSupport()[0]; }, enumerable: true, configurable: true });
  add("domain", null);
  add("_exiting", false);

  // --- Time and memory --------------------------------------------------------------------------

  function hrtime(time) {
    const [seconds, nanoseconds] = natives.elapsed();
    if (time === undefined) return [seconds, nanoseconds];
    if (!Array.isArray(time)) throw invalidType("time", "Array", time);
    if (time.length !== 2) throw outOfRange("time", 2, time.length);
    const left = nanoseconds - time[1];
    return left < 0 ? [seconds - time[0] - 1, left + 1e9] : [seconds - time[0], left];
  }
  hrtime.bigint = function bigint() {
    const [seconds, nanoseconds] = natives.elapsed();
    return BigInt(seconds) * 1_000_000_000n + BigInt(nanoseconds);
  };
  add("hrtime", hrtime);
  add("uptime", function uptime() {
    const [seconds, nanoseconds] = natives.elapsed();
    return seconds + nanoseconds / 1e9;
  });
  function memoryUsage() {
    const [rss, heapTotal, heapUsed] = natives.memoryUsage();
    return { rss, heapTotal, heapUsed, external: 0, arrayBuffers: 0 };
  }
  memoryUsage.rss = function rss() { return natives.memoryUsage()[0]; };
  add("memoryUsage", memoryUsage);
  add("availableMemory", function availableMemory() { return natives.machineMemory()[1]; });
  add("constrainedMemory", function constrainedMemory() { return 0; });
  const cpuUsage = (name, times) => ({
    [name](previous) {
      const [user, system] = times();
      if (previous) {
        wantObject(previous, "prevValue");
        for (const part of ["user", "system"]) {
          wantNumber(previous[part], `prevValue.${part}`);
          if (previous[part] < 0) throw invalidValue(`prevValue.${part}`, previous[part], "is invalid", RangeError);
        }
        return { user: user - previous.user, system: system - previous.system };
      }
      return { user, system };
    },
  })[name];
  add("cpuUsage", cpuUsage("cpuUsage", natives.usage));
  add("threadCpuUsage", cpuUsage("threadCpuUsage", natives.threadTimes));
  add("resourceUsage", function resourceUsage() {
    const [userCPUTime, systemCPUTime, maxRSS, minorPageFault, majorPageFault, swappedOut, fsRead, fsWrite, ipcSent, ipcReceived, signalsCount,
      voluntaryContextSwitches, involuntaryContextSwitches] = natives.usage();
    return {
      userCPUTime, systemCPUTime, maxRSS, sharedMemorySize: 0, unsharedDataSize: 0, unsharedStackSize: 0, minorPageFault, majorPageFault,
      swappedOut, fsRead, fsWrite, ipcSent, ipcReceived, signalsCount, voluntaryContextSwitches, involuntaryContextSwitches,
    };
  });
  addLater("report", () => require("internal/report"));

  // --- The system ------------------------------------------------------------------------------

  if (process.platform !== "win32") {
    for (const name of ["getuid", "geteuid", "getgid", "getegid"]) add(name, { [name]() { return natives.id(name); } }[name]);
    add("getgroups", function getgroups() { return natives.groups(); });
  }
  add("umask", function umask(mask) {
    if (mask === undefined) return natives.umask();
    if (typeof mask === "string") {
      if (!/^[0-7]+$/.test(mask)) throw invalidValue("mask", mask, "must be a 32-bit unsigned integer or an octal string");
      mask = parseInt(mask, 8);
    }
    wantInteger(mask, "mask", 0, 2 ** 32 - 1);
    return natives.umask(mask);
  });
  add("chdir", function chdir(directory) {
    wantString(directory, "directory");
    if (natives.chdir(require("path").resolve(directory))) return;
    const error = failed([...require("internal/system").errors].find(([, [name]]) => name === "ENOENT")[0], "chdir");
    error.message = `ENOENT: no such file or directory, chdir '${process.cwd()}' -> '${directory}'`;
    error.path = process.cwd();
    error.dest = directory;
    throw error;
  });
  add("kill", function kill(pid, signal) {
    // eslint-disable-next-line eqeqeq
    if (pid != (pid | 0)) throw invalidType("pid", "number", pid);
    let number = signal;
    if (typeof signal !== "number") {
      const { signals } = system();
      number = signals[signal || "SIGTERM"];
      if (number === undefined) throw fail(TypeError, "ERR_UNKNOWN_SIGNAL", `Unknown signal: ${signal}`);
    }
    const result = natives.kill(pid | 0, number);
    if (result < 0) throw failed(result, "kill");
    return true;
  });
  add("abort", function abort() {
    // (Windows has no signal for it, and this is the code that Node ends with.)
    if (process.platform === "win32") process.reallyExit(134);
    process.kill(process.pid, "SIGABRT");
  });
  add("reallyExit", function reallyExit(code) {
    process._exiting = true;
    process.exit(code);
  });
  add("loadEnvFile", function loadEnvFile(path = ".env") {
    const all = require("util").parseEnv(natives.readText(require("path").resolve(`${path}`)));
    for (const [name, value] of Object.entries(all)) process.env[name] ??= value;
  });

  // It is made when a script asks for it, and reads when one listens.
  if (!hasOwn(process, "stdin")) {
    let stdin;
    defineProperty(process, "stdin", { get() { return stdin ??= require("internal/standard").input(); }, enumerable: true, configurable: true });
  }
  add("openStdin", function openStdin() { return process.stdin.resume(); });

  // Only a restricted run has it.
  if (!natives.permits()) {
    const permission = {
      has(scope, reference) {
        wantString(scope, "scope");
        if (reference == null) return natives.permits(scope);
        wantString(reference, "reference");
        return reference !== "" && natives.permits(scope, require("path").resolve(reference));
      },
    };
    defineProperty(process, "permission", { value: permission, enumerable: true });
  }

  // --- Modules, and what others of Node's functions ask -------------------------------------------

  add("getBuiltinModule", function getBuiltinModule(id) {
    wantString(id, "id");
    return natives.builtinModule(id);
  });
  // What Node's own modules are made of. Old programs reach for some of it.
  const BINDINGS = {
    __proto__: null,
    constants: () => require("internal/stand-ins").lazily({ os: require("os").constants, fs: require("fs").constants }, {
      crypto: () => require("crypto").constants,
      zlib: () => require("zlib").constants,
    }),
    tty_wrap: () => ({ isTTY: require("tty").isatty, TTY: require("internal/terminal").TTY }),
  };
  // The others that Node gives.
  const NO_BINDINGS = "buffer cares_wrap config contextify fs fs_event_wrap icu inspector js_stream natives os pipe_wrap process_wrap spawn_sync stream_wrap tcp_wrap tls_wrap udp_wrap util uv zlib".split(" ");
  const bindings = new Map();
  add("binding", function binding(name) {
    name = `${name}`;
    if (NO_BINDINGS.includes(name)) throw require("internal/stand-ins").unavailable("process.binding", ` of "${name}"`);
    if (!BINDINGS[name]) throw new Error(`No such module: ${name}`);
    if (!bindings.has(name)) bindings.set(name, BINDINGS[name]());
    return bindings.get(name);
  });
  add("ref", function ref(value) { (value?.[Symbol.for("nodejs.ref")] ?? value?.ref)?.call(value); });
  add("unref", function unref(value) { (value?.[Symbol.for("nodejs.unref")] ?? value?.unref)?.call(value); });
  add("getActiveResourcesInfo", function getActiveResourcesInfo() { return []; });
  add("_getActiveHandles", function _getActiveHandles() { return []; });
  add("_getActiveRequests", function _getActiveRequests() { return []; });
  add("setSourceMapsEnabled", function setSourceMapsEnabled(enabled) {
    wantBoolean(enabled, "enabled");
    natives.supportSourceMaps(enabled, enabled, enabled);
  });
  add("_tickCallback", function _tickCallback() {});

  // --- Signals ----------------------------------------------------------------------------------

  // Listeners for a signal make it come here instead of ending the program: `{ id, names }` by
  // number, since some have two names.
  const caught = new Map();
  const signalOf = (name) => (typeof name === "string" && name.startsWith("SIG") ? system().signals[name] : undefined);
  process.on("newListener", (name) => {
    const number = signalOf(name);
    // Signals come to the main thread.
    if (number === undefined || natives.isWorker()) return;
    const known = caught.get(number);
    if (known) {
      known.names.add(name);
      return;
    }
    const names = new Set([name]);
    const id = natives.listen(number, () => { for (const one of [...names]) process.emit(one, one, number); });
    if (id < 0) throw failed(id, "uv_signal_start");
    caught.set(number, { id, names });
  });
  process.on("removeListener", (name) => {
    const number = signalOf(name);
    const known = caught.get(number);
    if (!known || process.listenerCount(name) > 0) return;
    known.names.delete(name);
    if (known.names.size > 0) return;
    caught.delete(number);
    natives.unlisten(number, known.id);
  });

  if (natives.isForked()) require("internal/channel").join(process);

  // --- Warnings --------------------------------------------------------------------------------

  add("emitWarning", function emitWarning(warning, type, code, ctor) {
    let detail;
    if (type !== null && typeof type === "object" && !Array.isArray(type)) {
      ({ ctor, code, detail, type } = type);
      if (typeof detail !== "string") detail = undefined;
    } else if (typeof type === "function") [ctor, code, type] = [type, undefined, undefined];
    if (type !== undefined) wantString(type, "type");
    if (typeof code === "function") [ctor, code] = [code, undefined];
    else if (code !== undefined) wantString(code, "code");
    if (typeof warning === "string") {
      const error = new Error(warning);
      error.name = String(type || "Warning");
      if (code !== undefined) error.code = code;
      if (detail !== undefined) error.detail = detail;
      Error.captureStackTrace?.(error, ctor ?? process.emitWarning);
      warning = error;
    } else if (!(warning instanceof Error)) throw invalidType("warning", ["string", "Error"], warning);
    if (warning.name === "DeprecationWarning") {
      if (process.noDeprecation) return;
      if (process.throwDeprecation) {
        process.nextTick(() => { throw warning; });
        return;
      }
    }
    process.nextTick(() => process.emit("warning", warning));
  });
  if (process.env.NODE_NO_WARNINGS !== "1" && !process.noProcessWarnings) {
    let isHintShown = false;
    process.on("warning", (warning) => {
      if (!(warning instanceof Error)) return;
      const deprecation = warning.name === "DeprecationWarning";
      if (deprecation && process.noDeprecation) return;
      const traced = process.traceProcessWarnings || (deprecation && process.traceDeprecation);
      const text = traced && warning.stack ? warning.stack : `${warning.name}: ${warning.message}`;
      const code = warning.code ? `[${warning.code}] ` : "";
      const detail = typeof warning.detail === "string" ? `\n${warning.detail}` : "";
      let hint = "";
      // `bmux js` itself does not have these options.
      if (natives.isNode && !traced && !isHintShown) {
        const option = deprecation ? "--trace-deprecation" : "--trace-warnings";
        hint = `\n(Use \`node ${option} ...\` to show where the warning was created)`;
        isHintShown = true;
      }
      // Programs look for Node's name here.
      process.stderr.write(`(node:${process.pid}) ${code}${text}${detail}${hint}\n`);
    });
  }

  // --- The end of the program ------------------------------------------------------------------

  let capture = null;
  add("setUncaughtExceptionCaptureCallback", function setUncaughtExceptionCaptureCallback(fn) {
    if (fn !== null) {
      wantFunction(fn, "fn");
      if (capture !== null) throw fail(Error, "ERR_UNCAUGHT_EXCEPTION_CAPTURE_ALREADY_SET", "`process.setupUncaughtExceptionCapture()` was called while a capture callback was already active");
    }
    capture = fn;
  });
  add("hasUncaughtExceptionCaptureCallback", function hasUncaughtExceptionCaptureCallback() { return capture !== null; });

  // Whether the script took an error that nothing caught.
  function uncaught(error, origin) {
    // (`domain` is there once a program uses it.)
    if (natives.inDomain?.(error, origin === "uncaughtException")) return true;
    if (capture !== null) {
      capture(error);
      return true;
    }
    process.emit("uncaughtExceptionMonitor", error, origin);
    if (process.emit("uncaughtException", error, origin)) return true;
    // (Set by internal/report.js.)
    natives.reportUncaught?.(error);
    if (natives.isWorker()) {
      // As in Node, whoever listens for the end hears of it first.
      if (!process._exiting) {
        process._exiting = true;
        process.exitCode = 1;
        try {
          process.emit("exit", 1);
        } catch {
          // The first error is told.
        }
      }
      require("internal/worker").failed(error);
    }
    return false;
  }

  natives.hooks({
    beforeExit() { process.emit("beforeExit", process.exitCode || 0); },
    // The code the program ends with.
    exit(code) {
      if (!process._exiting) {
        process._exiting = true;
        if (code !== undefined) process.exitCode = code;
        process.emit("exit", process.exitCode || 0);
      } else if (code !== undefined) process.exitCode = code;
      return process.exitCode;
    },
    uncaught: (error) => uncaught(error, "uncaughtException"),
    unhandled(reason, promise) {
      if (process.emit("unhandledRejection", reason, promise)) return true;
      if (natives.inDomain?.(reason, false)) return true;
      if (!natives.isWorker() && process.listenerCount("uncaughtException") === 0 && process.listenerCount("uncaughtExceptionMonitor") === 0 && capture === null && natives.reportUncaught === undefined) return false;
      let error = reason;
      if (!(reason instanceof Error)) {
        const message = 'This error originated either by throwing inside of an async function without a catch block, or by rejecting a promise which was not handled with .catch(). '
          + `The promise rejected with the reason "${natives.inspect(reason)}".`;
        error = Object.assign(new Error(message), { name: "UnhandledPromiseRejection", code: "ERR_UNHANDLED_REJECTION" });
      }
      return uncaught(error, "unhandledRejection");
    },
  });

  // Accessors: a copy of `process` has the same streams, not copies of them.
  for (const name of ["stdout", "stderr"]) {
    const stream = process[name];
    defineProperty(process, name, { get: () => stream, set: undefined, enumerable: true, configurable: true });
  }

  return process;
})
