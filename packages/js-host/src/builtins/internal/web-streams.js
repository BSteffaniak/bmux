// The streams of the web, which pages have too: the script for both, with what it needs of
// this host. The codes and messages of errors follow Node's lib/internal/webstreams (MIT licensed,
// © Node.js contributors), since packages look at them.
(function (natives, require) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange } = require("internal/errors");
  const VIEWS = ["Buffer", "TypedArray", "DataView"];
  const expectations = { __proto__: null, ArrayBufferView: VIEWS, BufferSource: ["ArrayBuffer", ...VIEWS] };
  const errors = {
    __proto__: null,
    state: (message, Class = TypeError) => fail(Class, "ERR_INVALID_STATE", `Invalid state: ${message}`),
    receiver: (name) => fail(TypeError, "ERR_INVALID_THIS", `Value of "this" must be of type ${name}`),
    illegal: () => fail(TypeError, "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor"),
    type: (name, expected, value) => invalidType(name, expectations[expected] ?? expected, value),
    value: invalidValue,
    range: outOfRange,
    missing: (name) => fail(TypeError, "ERR_MISSING_OPTION", `${name} is required`),
    iterable: (value) => fail(TypeError, "ERR_ARG_NOT_ITERABLE", `${natives.inspect(value)} must be iterable`),
    choice: (message) => fail(TypeError, "ERR_INVALID_ARG_VALUE", message),
  };

  // ---------- compression ----------
  // The modes of `zlib`: to compress and to decompress.
  const MODES = { __proto__: null, deflate: [1, 2], gzip: [3, 4], "deflate-raw": [5, 6], brotli: [9, 8] };
  const MOST = 65536;
  const NONE = new Uint8Array(0);
  const TRAILING = "Trailing junk found after the end of the compressed stream";
  let host;
  const broken = (code, message) => fail(TypeError, code, message);
  const compression = {
    __proto__: null,
    open(isCompressing, format) {
      const modes = MODES[format];
      if (modes === undefined) return undefined;
      host ??= natives.zlib();
      const isBrotli = format === "brotli";
      const mode = modes[isCompressing ? 0 : 1];
      const id = isBrotli ? host.open(mode, 0, 0, 0, 0, NONE, NONE) : host.open(mode, 15, -1, 8, 0, NONE, NONE);
      return { __proto__: null, id, rest: NONE, isFollowed: false, finish: isBrotli ? 2 : 4 };
    },
    run(handle, bytes = handle.rest, isEnd = false) {
      if (handle.isFollowed) throw broken("ERR_TRAILING_JUNK_AFTER_STREAM_END", TRAILING);
      const [out, left, isFull, number, message = "The data is broken"] = host.run(handle.id, bytes, isEnd ? handle.finish : 0, MOST);
      if (number !== undefined) throw broken(require("zlib").codes[number] ?? "Z_DATA_ERROR", message);
      if (!isFull && left > 0) {
        // What came before is given first.
        handle.isFollowed = true;
        return out.length > 0 ? [out, true] : compression.run(handle);
      }
      // A copy: the script can change the bytes before somebody reads on.
      handle.rest = left > 0 ? bytes.slice(bytes.length - left) : NONE;
      return [out, isFull];
    },
    close({ id }) { host.close(id); },
  };

  const made = natives.webStreams()({
    Promise,
    then: Promise.prototype.then,
    TextEncoder,
    TextDecoder,
    newAbortController: () => new AbortController(),
    isAbortSignal: (value) => typeof value === "object" && value !== null && "aborted" in value && typeof value.addEventListener === "function",
    onAbort(signal, listener) {
      signal.addEventListener("abort", listener, { once: true });
      return () => signal.removeEventListener("abort", listener);
    },
    clone: structuredClone,
    fromStrings: true,
    compression,
    errors,
    show: natives.show,
  });
  const { classes, internals } = made;
  // For the functions that take both kinds of streams.
  natives.web = internals;
  natives.extendClones((value) => {
    if (!internals.isStream(value)) return undefined;
    throw new DOMException("Object that needs transfer was found in message but not listed in transferList", "DataCloneError");
  });
  // What Node's functions and packages like `undici` ask streams of both kinds.
  const ask = (Class, name, answer) => Object.defineProperty(Class.prototype, Symbol.for(`nodejs.stream.${name}`), { get() { return answer(this); }, configurable: true });
  for (const Class of [classes.ReadableStream, classes.WritableStream]) ask(Class, "errored", (stream) => internals.stateOf(stream) === "errored");
  ask(classes.ReadableStream, "disturbed", internals.isDisturbed);
  ask(classes.ReadableStream, "readable", (stream) => internals.stateOf(stream) === "readable");
  ask(classes.WritableStream, "writable", (stream) => internals.stateOf(stream) === "writable");
  return made;
})
