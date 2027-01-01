// Node's `util`, from its documentation. `parseArgs`, deep equality and the tables of errors are
// files of their own, read when a script first uses them.
(function (natives, require, process) {
  "use strict";
  const { promisedNames, fail, invalidType, outOfRange, wantBoolean, wantFunction, wantInteger, wantObject, wantOneOf, wantString } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const { defineProperty, getOwnPropertyDescriptors, defineProperties, getPrototypeOf, setPrototypeOf } = Object;

  const format = (...args) => natives.format(undefined, ...args);
  defineProperty(format, "length", { value: 0 });
  const { complete } = require("internal/inspect");
  function formatWithOptions(inspectOptions, ...args) {
    if (inspectOptions === null || typeof inspectOptions !== "object") throw invalidType("inspectOptions", "object", inspectOptions);
    return natives.format(complete(inspectOptions), ...args);
  }

  // --- Functions -------------------------------------------------------------------------------

  const kPromisify = Symbol.for("nodejs.util.promisify.custom");
  function promisify(original) {
    wantFunction(original, "original");
    const own = original[kPromisify];
    if (own) {
      if (typeof own !== "function") throw invalidType("util.promisify.custom", "function", own);
      return defineProperty(own, kPromisify, { value: own, enumerable: false, writable: false, configurable: true });
    }
    // The names of a callback's values, for functions of Node's that have more than one.
    const names = original[promisify.names];
    function promised(...args) {
      return new Promise((resolve, reject) => {
        const result = Reflect.apply(original, this, [...args, (error, ...values) => {
          if (error) return reject(error);
          if (names === undefined || values.length < 2) return resolve(values[0]);
          resolve(Object.fromEntries(names.map((name, i) => [name, values[i]])));
        }]);
        if (natives.typeOf(result) === "Promise") {
          process.emitWarning("Calling promisify on a function that returns a Promise is likely a mistake.", "DeprecationWarning", "DEP0174");
        }
      });
    }
    setPrototypeOf(promised, getPrototypeOf(original));
    defineProperty(promised, kPromisify, { value: promised, enumerable: false, writable: false, configurable: true });
    return defineProperties(promised, getOwnPropertyDescriptors(original));
  }
  promisify.custom = kPromisify;
  defineProperty(promisify, "names", { value: promisedNames });

  function callbackify(original) {
    wantFunction(original, "original");
    function called(...args) {
      const callback = args.pop();
      wantFunction(callback, "last argument");
      Reflect.apply(original, this, args).then(
        (value) => process.nextTick(callback, null, value),
        (reason) => {
          if (!reason) {
            const error = fail(Error, "ERR_FALSY_VALUE_REJECTION", "Promise was rejected with falsy value");
            error.reason = reason;
            reason = error;
          }
          process.nextTick(callback, reason);
        },
      );
    }
    const properties = getOwnPropertyDescriptors(original);
    if (typeof properties.length?.value === "number") properties.length.value++;
    if (typeof properties.name?.value === "string") properties.name.value += "Callbackified";
    return defineProperties(called, properties);
  }

  function inherits(ctor, superCtor) {
    wantFunction(ctor, "ctor");
    wantFunction(superCtor, "superCtor");
    if (superCtor.prototype === undefined) throw invalidType("superCtor.prototype", "object", superCtor.prototype);
    defineProperty(ctor, "super_", { value: superCtor, writable: true, configurable: true });
    setPrototypeOf(ctor.prototype, superCtor.prototype);
  }

  const deprecate = require("internal/deprecate");

  let wanted; // Tells whether a section is in NODE_DEBUG.
  function debuglog(section, callback) {
    section = String(section).toUpperCase();
    wanted ??= (() => {
      const names = (process.env.NODE_DEBUG ?? "").split(",").filter(Boolean);
      const patterns = names.map((name) => name.replace(/[|\\{}()[\]^$+?.]/g, "\\$&").replaceAll("*", ".*"));
      const pattern = new RegExp(`^(?:${patterns.join("|")})$`, "i");
      return (name) => names.length > 0 && pattern.test(name);
    })();
    const enabled = wanted(section);
    const write = (...args) => process.stderr.write(`${section} ${process.pid}: ${format(...args)}\n`);
    let first = true;
    const logger = (...args) => {
      if (enabled) write(...args);
      if (first && typeof callback === "function") {
        first = false;
        callback(enabled ? write : logger);
      }
    };
    return defineProperty(logger, "enabled", { get: () => enabled, configurable: true, enumerable: true });
  }

  function aborted(signal, resource) {
    if (signal === undefined || signal === null) throw invalidType("signal", "AbortSignal", signal);
    if (typeof signal !== "object" || !("aborted" in signal)) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", "signal is not of type AbortSignal.");
    if (resource === null || (typeof resource !== "object" && typeof resource !== "function")) throw invalidType("resource", "object", resource);
    if (signal.aborted) return Promise.resolve();
    return new Promise((resolve) => signal.addEventListener("abort", () => resolve(), { once: true }));
  }

  // --- Text ------------------------------------------------------------------------------------

  function toUSVString(string) {
    return `${string}`.toWellFormed();
  }

  // Control sequences: those of operating systems (`ESC ] ... BEL`), and `ESC [ ...` with the
  // single characters that do the same.
  const SEQUENCES = /(?:\u001b\][^\u0007\u001b\u009c]*(?:\u0007|\u001b\\|\u009c))|[\u001b\u009b][[\]()#;?]*(?:\d{1,4}(?:[;:]\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]/g;
  function stripVTControlCharacters(str) {
    wantString(str, "str");
    return str.replace(SEQUENCES, "");
  }

  function styleText(format, text, options) {
    wantString(text, "text");
    const { validateStream = true, stream = process.stdout } = options ?? {};
    let plain = false;
    if (validateStream) {
      if (stream === null || typeof stream !== "object" || (typeof stream.write !== "function" && typeof stream.getReader !== "function" && typeof stream.getWriter !== "function" && typeof stream.pipe !== "function")) {
        throw invalidType("stream", ["ReadableStream", "WritableStream", "Stream"], stream);
      }
      plain = !colorful(stream);
    }
    let before = "";
    let after = "";
    for (const style of Array.isArray(format) ? format : [format]) {
      if (style === "none") continue;
      let codes = typeof style === "string" ? inspect.colors[style] : undefined;
      if (codes === undefined && typeof style === "string" && /^#(?:[\da-f]{3}|[\da-f]{6})$/i.test(style)) {
        const digits = style.length === 4 ? [...style.slice(1)].map((digit) => digit + digit) : style.match(/[\da-f]{2}/gi);
        codes = [`38;2;${digits.map((pair) => parseInt(pair, 16)).join(";")}`, 39];
      }
      if (codes === undefined) wantOneOf(style, "format", Object.getOwnPropertyNames(inspect.colors));
      const open = `\u001b[${codes[0]}m`;
      const close = `\u001b[${codes[1]}m`;
      // Text inside may end this style too: it goes on after that.
      const end = text.endsWith(close) ? text.length - close.length : text.length;
      const both = codes[1] === 22 ? close + open : open;
      if (codes[1] !== 0) text = text.slice(0, end).replaceAll(close, both) + text.slice(end);
      before += open;
      after = close + after;
    }
    return plain ? text : before + text + after;
  }
  function colorful(stream) {
    const { env } = process;
    if (env.FORCE_COLOR !== undefined) return ["", "1", "true", "2", "3"].includes(env.FORCE_COLOR);
    return Boolean(stream?.isTTY) && env.NO_COLOR === undefined && env.NODE_DISABLE_COLORS === undefined && env.TERM !== "dumb";
  }

  // The variables of a `.env` file.
  function parseEnv(content) {
    wantString(content, "content");
    const all = {};
    const line = /^[ \t]*(?:export[ \t]+)?([^\s=#][^=\n]*?)[ \t]*=[ \t]*(?:"([^"]*)"[^\n]*|'([^']*)'[^\n]*|`([^`]*)`[^\n]*|([^\n#]*)[^\n]*)$/gm;
    for (const [, name, double, single, back, plain] of content.replace(/\r\n?/g, "\n").matchAll(line)) {
      all[name] = double !== undefined ? double.replaceAll("\\n", "\n") : single ?? back ?? plain.trim();
    }
    return all;
  }

  // --- Errors of the system ---------------------------------------------------------------------

  const systemErrors = () => require("internal/system").errors;
  function wantError(err) {
    if (typeof err !== "number") throw invalidType("err", "number", err);
    if (err >= 0 || !Number.isSafeInteger(err)) throw outOfRange("err", "a negative integer", err);
  }
  function getSystemErrorName(err) {
    wantError(err);
    return systemErrors().get(err)?.[0] ?? `Unknown system error ${err}`;
  }
  function getSystemErrorMessage(err) {
    wantError(err);
    return systemErrors().get(err)?.[1] ?? `Unknown system error ${err}`;
  }
  const getSystemErrorMap = () => new Map(systemErrors());
  function _errnoException(err, syscall, original) {
    const code = getSystemErrorName(err);
    const error = new Error(original ? `${syscall} ${code} ${original}` : `${syscall} ${code}`);
    return Object.assign(error, { errno: err, code, syscall });
  }
  function _exceptionWithHostPort(err, syscall, address, port, additional) {
    const code = getSystemErrorName(err);
    let details = "";
    if (port > 0) details = ` ${address}:${port}`;
    else if (address) details = ` ${address}`;
    if (additional) details += ` - Local (${additional})`;
    const error = Object.assign(new Error(`${syscall} ${code}${details}`), { errno: err, code, syscall, address });
    if (port) error.port = port;
    return error;
  }
  function convertProcessSignalToExitCode(signalCode) {
    const { signals } = require("internal/system").os;
    wantOneOf(signalCode, "signalCode", Object.keys(signals));
    return 128 + signals[signalCode];
  }

  // The engine does not number scripts: those of one name have one number.
  const scriptIds = new Map();
  function getCallSites(frameCount = 10, options) {
    if (options === undefined && typeof frameCount === "object") [frameCount, options] = [10, frameCount];
    if (options !== undefined) wantObject(options, "options");
    wantInteger(frameCount, "frameCount", 1, 200);
    if (options?.sourceMap !== undefined) wantBoolean(options.sourceMap, "options.sourceMap");
    const findSourceMap = (options?.sourceMap ?? natives.startsWithSourceMaps) ? require("internal/source-maps").findSourceMap : () => undefined;
    const told = natives.callSites(frameCount);
    const sites = [];
    for (let at = 0; at < told.length; at += 4) {
      const scriptName = told[at + 1];
      if (!scriptIds.has(scriptName)) scriptIds.set(scriptName, `${scriptIds.size + 1}`);
      const lineNumber = told[at + 2], column = told[at + 3];
      const from = findSourceMap(scriptName)?.findEntry(lineNumber - 1, column - 1);
      if (from?.originalSource) {
        const column = from.originalColumn + 1;
        sites.push({ __proto__: null, functionName: from.name ?? "", scriptName: from.originalSource, lineNumber: from.originalLine + 1, column, columnNumber: column });
      } else {
        sites.push({ __proto__: null, functionName: told[at], scriptId: scriptIds.get(scriptName), scriptName, lineNumber, columnNumber: column, column });
      }
    }
    return sites;
  }

  // What the timers do for `promisify`.
  require("timers");

  let sameValues;
  return {
    _errnoException,
    _exceptionWithHostPort,
    _extend(target, source) {
      if (source !== null && typeof source === "object") Object.assign(target, source);
      return target;
    },
    callbackify,
    convertProcessSignalToExitCode,
    debug: debuglog,
    debuglog,
    deprecate,
    format,
    styleText,
    formatWithOptions,
    getCallSites,
    getSystemErrorMap,
    getSystemErrorName,
    getSystemErrorMessage,
    inherits,
    inspect,
    isArray: Array.isArray,
    isDeepStrictEqual(a, b) {
      sameValues ??= require("internal/compare").strict;
      return sameValues(a, b);
    },
    promisify,
    stripVTControlCharacters,
    toUSVString,
    aborted,
    types: require("util/types"),
    parseEnv,
    parseArgs: (config) => require("internal/parse-args")(config),
    TextDecoder,
    TextEncoder,
  };
})
