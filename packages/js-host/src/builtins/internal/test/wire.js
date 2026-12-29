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
  // The type of the message that ends a file. It is told to nobody.
  const LAST = "last";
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

  let sent = 0;
  // The text of a message: the length of the JSON is before it, as others may print in between.
  function toMessage(type, data) {
    if (data.details?.error !== undefined) data = { ...data, details: { ...data.details, error: pack(data.details.error) } };
    const text = JSON.stringify([type, data]);
    return `${START}${Buffer.byteLength(text)}:${text}${END}`;
  }
  function toParent(type, data) {
    sent++;
    // Not by `process.stdout`, which tests may change.
    natives.print(1, toMessage(type, data));
  }
  // The last message, by which the other side knows whether it got them all.
  function close() { natives.print(1, toMessage(LAST, { sent })); }

  // ---------- Reading ----------

  const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
  const isCount = (value) => Number.isSafeInteger(value) && value >= 0;
  const isNamed = (data) => typeof data.name === "string" && isCount(data.nesting);
  const isEnded = (data) => isNamed(data) && isObject(data.details);
  // What can come, and what it needs so that it can be told of.
  const TYPES = {
    __proto__: null,
    "test:enqueue": isNamed, "test:dequeue": isNamed, "test:start": isNamed,
    "test:complete": isEnded, "test:pass": isEnded, "test:fail": isEnded,
    "test:plan": (data) => isCount(data.nesting) && isCount(data.count),
    "test:diagnostic": (data) => isCount(data.nesting),
    "test:summary": (data) => isObject(data.counts) && isCount(data.counts.tests) && isCount(data.counts.suites),
    [LAST]: (data) => isCount(data.sent),
  };
  const bare = (value) => Object.assign({ __proto__: null }, value);

  // The type and the data of a message, or nothing if it is none.
  function toParts(bytes) {
    try {
      const text = bytes.toString("utf8");
      const colon = text.indexOf(":");
      const json = text.slice(colon + 1);
      if (text.slice(0, colon) !== `${Buffer.byteLength(json)}`) return undefined;
      const parts = JSON.parse(json);
      if (!Array.isArray(parts) || parts.length !== 2) return undefined;
      const [type, data] = parts;
      if (typeof type !== "string" || !isObject(data) || TYPES[type]?.(data) !== true) return undefined;
      if (data.details !== undefined) {
        data.details = bare(data.details);
        if (data.details.error !== undefined) data.details.error = unpack(data.details.error);
      }
      return [type, bare(data)];
    } catch { return undefined; }
  }

  const ESCAPE = 0x1b, NOTHING = Buffer.alloc(0);

  // Takes apart what a file prints: `tell(type, data)` for what it tells, `print(text)` for the
  // rest. That includes messages that others printed into. No message holds an escape character,
  // so the next one ends it: with it begins the end, or something else.
  class Reader {
    // The start of a sequence, which may go on in the next bytes.
    #left = NOTHING;
    // The parts of the message that has begun.
    #message;
    #text = new StringDecoder("utf8");
    #tell;
    #print;
    #received = 0;
    #results = 0;
    #isBroken = false;
    #sent;
    #summary;
    constructor(tell, print) {
      this.#tell = tell;
      this.#print = print;
    }
    // Whether all came that the file told. One that ends without its last message, as its tests
    // took the listener for that away, tells how many tests there were.
    get isWhole() {
      if (this.#sent !== undefined) return this.#sent === this.#received;
      if (this.#summary !== undefined) return this.#results >= this.#summary.tests + this.#summary.suites;
      return this.#received === 0 && !this.#isBroken;
    }

    #show(bytes) {
      const text = this.#text.write(bytes);
      if (text !== "") this.#print(text);
    }
    #give(bytes) {
      const parts = toParts(bytes);
      if (parts === undefined) {
        this.#break(bytes, endBytes);
        return;
      }
      const [type, data] = parts;
      if (type === LAST) {
        this.#sent = data.sent;
        return;
      }
      this.#received++;
      if (type === "test:pass" || type === "test:fail") this.#results++;
      else if (type === "test:summary") this.#summary = data.counts;
      this.#tell(type, data);
    }
    // It is no message.
    #break(...parts) {
      this.#isBroken = true;
      this.#show(Buffer.concat([startBytes, ...parts]));
    }

    take(bytes) {
      if (this.#left.length > 0) bytes = Buffer.concat([this.#left, bytes]);
      this.#left = NOTHING;
      let from = 0;
      while (from < bytes.length) {
        if (this.#message === undefined) {
          const start = bytes.indexOf(startBytes, from);
          if (start < 0) {
            // The rest may end with the start of the sequence.
            let keep = Math.min(startBytes.length - 1, bytes.length - from);
            while (keep > 0 && !bytes.subarray(bytes.length - keep).equals(startBytes.subarray(0, keep))) keep--;
            const end = bytes.length - keep;
            if (end > from) this.#show(bytes.subarray(from, end));
            this.#left = bytes.subarray(end);
            return;
          }
          if (start > from) this.#show(bytes.subarray(from, start));
          this.#message = [];
          from = start + startBytes.length;
          continue;
        }
        const at = bytes.indexOf(ESCAPE, from);
        this.#message.push(bytes.subarray(from, at < 0 ? bytes.length : at));
        if (at < 0) return;
        if (at + 1 === bytes.length) {
          this.#left = bytes.subarray(at);
          return;
        }
        const message = this.#message;
        this.#message = undefined;
        if (bytes[at + 1] === endBytes[1]) {
          this.#give(Buffer.concat(message));
          from = at + endBytes.length;
        } else {
          // It was cut off. Another one may begin here.
          this.#break(...message);
          from = at;
        }
      }
    }
    end() {
      if (this.#message !== undefined) this.#break(...this.#message);
      this.#message = undefined;
      if (this.#left.length > 0) this.#show(this.#left);
      this.#left = NOTHING;
      const rest = this.#text.end();
      if (rest !== "") this.#print(rest);
    }
  }
  return { Reader, close, toMessage, toParent };
})
