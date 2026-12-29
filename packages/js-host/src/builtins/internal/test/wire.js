// How a file of tests tells the program that runs it what happens: among what it prints, as JSON
// between two sequences that terminals skip.
(function (natives, require) {
  "use strict";
  const { inspect } = require("internal/inspect");
  const { isError } = require("internal/test/failure");
  const { Buffer } = require("buffer");
  const { StringDecoder } = require("string_decoder");
  const { defineProperty, getOwnPropertyDescriptor } = Object;

  const START = "\x1b_bmux-test:", END = "\x1b\\";
  const startBytes = Buffer.from(START), endBytes = Buffer.from(END);

  // ---------- Values ----------

  // What a test threw, in a form that JSON can hold: a letter for what it is, and the rest.
  function pack(value, seen = []) {
    switch (typeof value) {
      case "undefined": return ["u"];
      case "symbol": return ["y", value.description];
      case "function": return ["v", inspect(value)];
      case "boolean": case "string": return ["v", value];
      case "object": break;
      default: return packWhole(value);
    }
    if (value === null) return ["v", null];
    if (seen.includes(value)) return ["v", "[Circular]"];
    if (!isError(value)) return packWhole(value);
    seen = [...seen, value];
    const properties = {};
    for (const name of new Set([...Object.keys(value), "name", "message", "stack", "cause", "errors"])) {
      const own = getOwnPropertyDescriptor(value, name);
      if (own === undefined && name !== "name" && name !== "stack") continue;
      let one;
      try { one = value[name]; } catch { continue; }
      if (own === undefined && one === "Error") continue;
      const packed = name === "errors" && Array.isArray(one) ? ["a", one.map((each) => pack(each, seen))] : pack(one, seen);
      properties[name] = [own?.enumerable === true, packed];
    }
    return ["e", properties];
  }
  function packWhole(value) {
    try { return ["s", require("v8").serialize(value).toString("base64")]; } catch { return ["v", inspect(value)]; }
  }
  function unpack([kind, value]) {
    switch (kind) {
      case "u": return undefined;
      case "y": return Symbol(value);
      case "s": return require("v8").deserialize(Buffer.from(value, "base64"));
      case "a": return value.map(unpack);
      case "e": {
        const error = new Error();
        delete error.stack;
        for (const [name, [enumerable, one]] of Object.entries(value)) {
          // One of JavaScript's own errors has its name from its class.
          const type = name === "name" && !enumerable ? globalThis[one[1]] : undefined;
          if (typeof type === "function" && type.prototype instanceof Error) Object.setPrototypeOf(error, type.prototype);
          else defineProperty(error, name, { value: unpack(one), enumerable, writable: true, configurable: true });
        }
        return error;
      }
      default: return value;
    }
  }

  function toParent(type, data) {
    if (data.details?.error !== undefined) data = { ...data, details: { ...data.details, error: pack(data.details.error) } };
    // Not by `process.stdout`, which tests may change.
    natives.print(1, `${START}${JSON.stringify([type, data])}${END}`);
  }

  // ---------- Reading ----------

  const bare = (value) => (value !== null && typeof value === "object" && !Array.isArray(value) ? Object.assign({ __proto__: null }, value) : value);

  // Takes apart what a file prints: `tell(type, data)` for what it tells, `print(text)` for the
  // rest.
  class Reader {
    #left = Buffer.alloc(0);
    #text = new StringDecoder("utf8");
    #tell;
    #print;
    constructor(tell, print) {
      this.#tell = tell;
      this.#print = print;
    }
    #show(bytes) {
      const text = this.#text.write(bytes);
      if (text !== "") this.#print(text);
    }
    take(bytes) {
      bytes = this.#left.length === 0 ? bytes : Buffer.concat([this.#left, bytes]);
      let from = 0;
      for (;;) {
        const start = bytes.indexOf(startBytes, from);
        if (start < 0) break;
        if (start > from) this.#show(bytes.subarray(from, start));
        const end = bytes.indexOf(endBytes, start);
        if (end < 0) {
          this.#left = bytes.subarray(start);
          return;
        }
        const [type, data] = JSON.parse(bytes.toString("utf8", start + startBytes.length, end));
        if (data.details !== undefined) {
          data.details = bare(data.details);
          if (data.details.error !== undefined) data.details.error = unpack(data.details.error);
        }
        this.#tell(type, bare(data));
        from = end + endBytes.length;
      }
      // The rest may end with the start of a sequence.
      let keep = Math.min(startBytes.length - 1, bytes.length - from);
      while (keep > 0 && !bytes.subarray(bytes.length - keep).equals(startBytes.subarray(0, keep))) keep--;
      if (bytes.length - keep > from) this.#show(bytes.subarray(from, bytes.length - keep));
      this.#left = bytes.subarray(bytes.length - keep);
    }
    end() {
      if (this.#left.length > 0) this.#show(this.#left);
      this.#left = Buffer.alloc(0);
      const rest = this.#text.end();
      if (rest !== "") this.#print(rest);
    }
  }
  return { Reader, toParent };
})
