// Node's `console`: the global one, with what Node has only for its debugger, and the class for
// others. Written from Node's documentation.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange } = require("internal/errors");
  const { defineProperty } = Object;
  const { console } = globalThis;
  const hidden = (object, name, value) => defineProperty(object, name, { value, writable: true, configurable: true });

  // What each console was made with, its counts, and the spaces of its groups.
  const kept = new WeakMap();
  const ignore = () => {};

  function Console(options) {
    if (!new.target) return Reflect.construct(Console, arguments);
    if (!options || typeof options.write === "function") options = { stdout: options, stderr: arguments[1], ignoreErrors: arguments[2] };
    const { stdout, stderr = stdout, ignoreErrors = true, colorMode = "auto", inspectOptions, groupIndentation = 2 } = options;
    for (const [name, stream] of [["stdout", stdout], ["stderr", stderr]]) {
      if (typeof stream?.write !== "function") throw fail(TypeError, "ERR_CONSOLE_WRITABLE_STREAM", `Console expects a writable stream instance for ${name}`);
    }
    if (typeof colorMode !== "boolean" && colorMode !== "auto") throw invalidValue("colorMode", colorMode, "must be one of: 'auto', true, false");
    if (typeof groupIndentation !== "number") throw invalidType("groupIndentation", "number", groupIndentation);
    if (!Number.isInteger(groupIndentation)) throw outOfRange("groupIndentation", "an integer", groupIndentation);
    if (groupIndentation < 0 || groupIndentation > 1000) throw outOfRange("groupIndentation", ">= 0 && <= 1000", groupIndentation);
    if (inspectOptions !== undefined) {
      if (inspectOptions === null || typeof inspectOptions !== "object") throw invalidType("options.inspectOptions", "object", inspectOptions);
      if (inspectOptions.colors !== undefined && options.colorMode !== undefined) {
        throw fail(TypeError, "ERR_INCOMPATIBLE_OPTION_PAIR", 'Option "options.inspectOptions.color" cannot be used in combination with option "colorMode"');
      }
    }
    // Its methods can be taken from it, also those of a class made from this one.
    for (const name of Object.keys(Console.prototype)) {
      const method = this[name].bind(this);
      defineProperty(method, "name", { value: name });
      this[name] = method;
    }
    hidden(this, "_stdout", stdout);
    hidden(this, "_stderr", stderr);
    hidden(this, "_ignoreErrors", ignoreErrors);
    hidden(this, "_times", new Map());
    kept.set(this, { colorMode, inspectOptions, counts: new Map(), step: groupIndentation, spaces: "" });
    defineProperty(this, Symbol.toStringTag, { value: "console", configurable: true });
  }
  defineProperty(Console, Symbol.hasInstance, { value: (object) => object === console || kept.has(object) });

  // How values are shown on `stream`.
  function shownOn(of, stream) {
    const { colorMode, inspectOptions } = kept.get(of);
    const colors = colorMode === "auto" ? hasColors(stream) : colorMode;
    return { colors, ...inspectOptions };
  }
  function hasColors(stream) {
    if (process.env.FORCE_COLOR !== undefined) return require("tty").WriteStream.prototype.getColorDepth() > 2;
    return Boolean(stream?.isTTY && (typeof stream.getColorDepth !== "function" || stream.getColorDepth() > 2));
  }

  function print(of, stream, text) {
    const { spaces } = kept.get(of);
    if (spaces !== "") text = spaces + text.replaceAll("\n", `\n${spaces}`);
    text += "\n";
    if (of._ignoreErrors === false) {
      stream.write(text);
      return;
    }
    // An error of the stream is nobody's: neither one of now nor one that comes later.
    const isHeard = () => (stream.listenerCount?.("error") ?? 1) > 0;
    const isAlone = !isHeard();
    if (isAlone) stream.once("error", ignore);
    try {
      stream.write(text, (error) => {
        if (error && !stream._writableState?.errorEmitted && !isHeard()) stream.once("error", ignore);
      });
    } catch (error) {
      // But a program that has no stack left hears of it.
      if (error instanceof RangeError && error.message.includes("call stack")) throw error;
    } finally {
      if (isAlone) stream.removeListener("error", ignore);
    }
  }
  const formatted = (of, stream, values) => require("util").formatWithOptions(shownOn(of, stream), ...values);
  const out = (of, values) => print(of, of._stdout, formatted(of, of._stdout, values));
  const err = (of, values) => print(of, of._stderr, formatted(of, of._stderr, values));

  function logTime(of, label, method, rest) {
    const start = of._times.get(label);
    if (start === undefined) {
      process.emitWarning(`No such label '${label}' for console.${method}()`);
      return false;
    }
    of.log("%s: %s", label, natives.took(natives.now() - start), ...rest);
    return true;
  }

  const methods = {
    log(...values) { out(this, values); },
    info(...values) { out(this, values); },
    debug(...values) { out(this, values); },
    warn(...values) { err(this, values); },
    error(...values) { err(this, values); },
    dir(object, options) {
      print(this, this._stdout, require("util").inspect(object, { customInspect: false, ...shownOn(this, this._stdout), ...options }));
    },
    time(label = "default") {
      label = `${label}`;
      if (this._times.has(label)) process.emitWarning(`Label '${label}' already exists for console.time()`);
      else this._times.set(label, natives.now());
    },
    timeEnd(label = "default") {
      label = `${label}`;
      if (logTime(this, label, "timeEnd", [])) this._times.delete(label);
    },
    timeLog(label = "default", ...rest) { logTime(this, `${label}`, "timeLog", rest); },
    trace: function trace(...values) {
      const at = { name: "Trace", message: formatted(this, this._stderr, values) };
      Error.captureStackTrace(at, trace);
      this.error(at.stack);
    },
    assert(is, ...values) {
      if (is) return;
      if (typeof values[0] === "string") values[0] = `Assertion failed: ${values[0]}`;
      else values.unshift("Assertion failed");
      this.warn(...values);
    },
    clear() {
      if (this._stdout.isTTY && process.env.TERM !== "dumb") {
        this._stdout.write("\x1b[1;1H");
        this._stdout.write("\x1b[0J");
      }
    },
    count(label = "default") {
      label = `${label}`;
      const { counts } = kept.get(this);
      const count = (counts.get(label) ?? 0) + 1;
      counts.set(label, count);
      this.log(`${label}: ${count}`);
    },
    countReset(label = "default") {
      if (!kept.get(this).counts.delete(`${label}`)) process.emitWarning(`Count for '${label}' does not exist`);
    },
    group(...values) {
      if (values.length > 0) this.log(...values);
      const own = kept.get(this);
      own.spaces += " ".repeat(own.step);
    },
    groupEnd() {
      const own = kept.get(this);
      own.spaces = own.spaces.slice(own.step);
    },
    table(data, columns) {
      if (data === null || typeof data !== "object") return this.log(data);
      if (columns !== undefined && !Array.isArray(columns)) throw invalidType("properties", "Array", columns);
      this.log(natives.table(data, columns));
    },
    dirxml(...values) { out(this, values); },
    groupCollapsed(...values) { this.group(...values); },
  };
  for (const name of Object.keys(methods)) Console.prototype[name] = methods[name];

  const none = {
    Console,
    profile() {},
    profileEnd() {},
    timeStamp() {},
    createTask() { return { run(task) { return task(); } }; },
  };
  for (const name of Object.keys(none)) if (!(name in console)) console[name] = none[name];
  return console;
})
