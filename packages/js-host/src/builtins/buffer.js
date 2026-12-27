// Node's `buffer`: `Buffer` is a `Uint8Array` with more methods. Those that go over bytes are the
// host's (buffer.rs), which gets the names below as numbers.
(function (natives, require) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange, wantInteger, wantNumber, wantString } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const { isArray } = Array;
  const { defineProperty } = Object;

  const UTF8 = 0, UCS2 = 1, LATIN1 = 2, ASCII = 3, BASE64 = 4, BASE64URL = 5, HEX = 6;
  const ENCODINGS = {
    __proto__: null, "utf8": UTF8, "utf-8": UTF8, "ucs2": UCS2, "ucs-2": UCS2, "utf16le": UCS2, "utf-16le": UCS2, "latin1": LATIN1, "binary": LATIN1,
    "ascii": ASCII, "base64": BASE64, "base64url": BASE64URL, "hex": HEX,
  };
  // The engine's bound for the bytes of one buffer.
  const kMaxLength = 2 ** 31;
  const kStringMaxLength = 536870888;

  class FastBuffer extends Uint8Array {
    // Its own, since `super(...args)` would iterate.
    constructor(value, offset, length) { super(value, offset, length); }
  }
  const prototype = FastBuffer.prototype;
  const bytes = natives.buffers(prototype);

  // The number of an encoding; undefined for what is none.
  function encodingOf(name) {
    return ENCODINGS[name] ?? ENCODINGS[`${name}`.toLowerCase()];
  }
  function wantEncoding(name) {
    const encoding = encodingOf(name);
    if (encoding === undefined) throw fail(TypeError, "ERR_UNKNOWN_ENCODING", `Unknown encoding: ${name}`);
    return encoding;
  }

  const isBytes = (value) => value instanceof Uint8Array || natives.typeOf(value) === "Uint8Array";
  const isRaw = (value) => { const type = natives.typeOf(value); return type === "ArrayBuffer" || type === "SharedArrayBuffer"; };
  function wantBytes(value, name) {
    if (!isBytes(value)) throw invalidType(name, ["Buffer", "Uint8Array"], value);
  }
  const wantPlace = (value, name, max) => wantInteger(value, name, 0, max);

  const outside = (name) => fail(RangeError, "ERR_BUFFER_OUT_OF_BOUNDS", name === undefined ? "Attempt to access memory outside buffer bounds" : `"${name}" is outside of buffer bounds`);
  // Why a number cannot be at `value`, whose last place is `last`.
  function badPlace(value, last, name) {
    if (Math.floor(value) !== value) {
      wantNumber(value, name ?? "offset");
      return outOfRange(name ?? "offset", "an integer", value);
    }
    if (last < 0) return outside();
    return outOfRange(name ?? "offset", `>= ${name === undefined ? 0 : 1} and <= ${last}`, value);
  }

  // ---------- Making buffers ----------
  function Buffer(value, encodingOrOffset, length) {
    if (typeof value === "number") {
      if (typeof encodingOrOffset === "string") throw invalidType("string", "string", value);
      return Buffer.alloc(value);
    }
    return Buffer.from(value, encodingOrOffset, length);
  }
  Object.setPrototypeOf(Buffer, Uint8Array);
  Buffer.prototype = prototype;
  defineProperty(prototype, "constructor", { value: Buffer, writable: true, enumerable: false, configurable: true });
  defineProperty(Buffer, "prototype", { writable: false, enumerable: false });
  defineProperty(Buffer, Symbol.species, { configurable: true, enumerable: true, get() { return FastBuffer; } });
  Buffer.poolSize = 65536;

  function fromText(text, encoding) {
    if (typeof encoding !== "string" || encoding.length === 0) return bytes.from(text, UTF8);
    return bytes.from(text, wantEncoding(encoding));
  }

  function fromList(list) {
    if (!(list.length > 0)) return new FastBuffer();
    if (list.length > kMaxLength) throw fail(RangeError, "ERR_INVALID_ARG_VALUE", "Array buffer allocation failed");
    const buffer = new FastBuffer(list.length);
    buffer.set(list, 0);
    return buffer;
  }

  function fromRaw(raw, offset, length) {
    offset = offset === undefined ? 0 : +offset || 0;
    const room = raw.byteLength - offset;
    if (room < 0) throw outside("offset");
    if (length === undefined) length = room;
    else {
      length = +length;
      if (!(length > 0)) length = 0;
      else if (length > room) throw outside("length");
    }
    return new FastBuffer(raw, offset, length);
  }

  Buffer.from = function from(value, encodingOrOffset, length) {
    if (typeof value === "string") return fromText(value, encodingOrOffset);
    if (typeof value === "object" && value !== null) {
      if (isRaw(value)) return fromRaw(value, encodingOrOffset, length);
      const plain = value.valueOf && value.valueOf();
      if (plain != null && plain !== value && (typeof plain === "string" || typeof plain === "object")) return Buffer.from(plain, encodingOrOffset, length);
      if (value.length !== undefined || isRaw(value.buffer)) return typeof value.length === "number" ? fromList(value) : new FastBuffer();
      if (value.type === "Buffer" && isArray(value.data)) return fromList(value.data);
      if (typeof value[Symbol.toPrimitive] === "function") {
        const text = value[Symbol.toPrimitive]("string");
        if (typeof text === "string") return fromText(text, encodingOrOffset);
      }
    }
    throw invalidType("first argument", ["string", "Buffer", "ArrayBuffer", "Array", "Array-like Object"], value);
  };

  Buffer.copyBytesFrom = function copyBytesFrom(view, offset, length) {
    if (!ArrayBuffer.isView(view) || natives.typeOf(view) === "DataView") throw invalidType("view", ["TypedArray"], view);
    if (view.length === 0) return new FastBuffer();
    if (offset === undefined) offset = 0;
    else {
      wantPlace(offset, "offset");
      if (offset >= view.length) return new FastBuffer();
    }
    let end = view.length;
    if (length !== undefined) {
      wantPlace(length, "length");
      end = offset + length;
    }
    const part = Reflect.apply(Object.getPrototypeOf(Uint8Array.prototype).slice, view, [offset, end]);
    return fromList(new Uint8Array(part.buffer, part.byteOffset, part.byteLength));
  };

  Buffer.of = function of(...items) { return fromList(items); };

  const wantSize = (size) => wantNumber(size, "size", 0, kMaxLength);
  Buffer.alloc = function alloc(size, fill, encoding) {
    wantSize(size);
    const buffer = new FastBuffer(size);
    return fill !== undefined && fill !== 0 && size > 0 ? fillWith(buffer, fill, 0, buffer.length, encoding) : buffer;
  };
  // There is no pool, and nothing old is left in new buffers.
  Buffer.allocUnsafe = function allocUnsafe(size) { wantSize(size); return new FastBuffer(size); };
  Buffer.allocUnsafeSlow = function allocUnsafeSlow(size) { wantSize(size); return new FastBuffer(size); };
  function SlowBuffer(size) { return Buffer.allocUnsafeSlow(size); }
  Object.setPrototypeOf(SlowBuffer.prototype, Uint8Array.prototype);
  Object.setPrototypeOf(SlowBuffer, Uint8Array);

  Buffer.isBuffer = function isBuffer(value) { return value instanceof Buffer; };
  Buffer.isEncoding = function isEncoding(encoding) {
    return typeof encoding === "string" && encoding.length !== 0 && encodingOf(encoding) !== undefined;
  };

  Buffer.compare = function compare(one, other) {
    wantBytes(one, "buf1");
    wantBytes(other, "buf2");
    return bytes.compare(one, other, 0, one.length, 0, other.length);
  };

  Buffer.concat = function concat(list, length) {
    if (!isArray(list)) throw invalidType("list", "Array", list);
    if (list.length === 0) return new FastBuffer();
    if (length === undefined) {
      length = 0;
      for (let i = 0; i < list.length; i++) if (list[i].length) length += list[i].length;
    } else wantPlace(length, "length");
    const all = Buffer.allocUnsafe(length);
    let at = 0;
    for (let i = 0; i < list.length; i++) {
      wantBytes(list[i], `list[${i}]`);
      at += bytes.copy(list[i], all, at, 0, list[i].length);
    }
    return all;
  };

  Buffer.byteLength = function byteLength(value, encoding) {
    if (typeof value !== "string") {
      if (ArrayBuffer.isView(value) || isRaw(value)) return value.byteLength;
      throw invalidType("string", ["string", "Buffer", "ArrayBuffer"], value);
    }
    return bytes.lengthOf(value, (encoding && encodingOf(encoding)) || UTF8);
  };

  // ---------- Numbers ----------
  const place = (buffer, offset, size) => {
    if (!isBytes(buffer)) return invalidType("this", ["Buffer", "Uint8Array"], buffer);
    wantNumber(offset, "offset");
    return badPlace(offset, buffer.length - size);
  };
  function rangeOf(min, max, size) {
    const n = typeof min === "bigint" ? "n" : "";
    if (size <= 4) return `>= ${min}${n} and <= ${max}${n}`;
    const bits = size * 8;
    if (min == 0) return `>= 0${n} and < 2${n} ** ${bits}${n}`;
    return `>= -(2${n} ** ${bits - 1}${n}) and < 2${n} ** ${bits - 1}${n}`;
  }
  const wantCount = (count) => {
    if (!(typeof count === "number" && count % 1 === 0 && count > 0 && count <= 6)) throw badPlace(count, 6, "byteLength");
  };
  // The host has the methods. These say why one could not do what it was asked for: `size` bytes,
  // which the caller has `chosen` or are those of its name.
  bytes.numbers(
    prototype,
    function (offset, size, chosen) {
      if (chosen) {
        if (offset === undefined) throw invalidType("offset", "number", offset);
        wantCount(size);
      }
      throw place(this, offset === undefined ? 0 : offset, size);
    },
    function (value, offset, size, chosen, min, max) {
      if (chosen) wantCount(size);
      else if (offset === undefined) offset = 0;
      if (size === 1) wantNumber(offset, "offset");
      if (value > max || value < min) throw outOfRange("value", rangeOf(min, max, size), value);
      throw place(this, offset, size);
    },
  );
  const define = (names, method) => {
    defineProperty(method, "name", { value: names[0], configurable: true });
    for (const name of names) prototype[name] = method;
  };
  for (const [names, signed] of [[["BigUInt64", "BigUint64"], false], [["BigInt64"], true]]) {
    const min = signed ? -(2n ** 63n) : 0n, max = signed ? 2n ** 63n - 1n : 2n ** 64n - 1n;
    for (const end of ["LE", "BE"]) {
      const [low, high] = end === "LE" ? [0, 4] : [4, 0];
      const read = prototype[`readUInt32${end}`], write = prototype[`writeUInt32${end}`];
      define(names.map((n) => `read${n}${end}`), function (offset = 0) {
        wantNumber(offset, "offset");
        if (!(offset >= 0 && offset + 8 <= this.length) || offset % 1 !== 0) throw place(this, offset, 8);
        const value = BigInt(Reflect.apply(read, this, [offset + high])) << 32n | BigInt(Reflect.apply(read, this, [offset + low]));
        return signed ? BigInt.asIntN(64, value) : value;
      });
      define(names.map((n) => `write${n}${end}`), function (value, offset = 0) {
        if (value > max || value < min) throw outOfRange("value", rangeOf(min, max, 8), value);
        wantNumber(offset, "offset");
        if (!(offset >= 0 && offset + 8 <= this.length) || offset % 1 !== 0) throw place(this, offset, 8);
        Reflect.apply(write, this, [Number(value & 0xffffffffn), offset + low]);
        Reflect.apply(write, this, [Number(value >> 32n & 0xffffffffn), offset + high]);
        return offset + 8;
      });
    }
  }

  // ---------- Text ----------
  const wantText = (value) => {
    if (typeof value !== "string") throw fail(TypeError, "ERR_INVALID_ARG_TYPE", "argument must be a string");
  };
  for (const [name, encoding] of [["ascii", ASCII], ["base64", BASE64], ["base64url", BASE64URL], ["latin1", LATIN1], ["hex", HEX], ["ucs2", UCS2], ["utf8", UTF8]]) {
    define([`${name}Slice`], function (start = 0, end = this.length) {
      if (start < 0 || end < 0 || end > this.length) throw fail(RangeError, "ERR_OUT_OF_RANGE", "Index out of range");
      return start < end ? bytes.text(this, encoding, Math.trunc(start), Math.trunc(end)) : "";
    });
    define([`${name}Write`], function (text, offset = 0, length = this.length - offset) {
      wantText(text);
      if (offset < 0 || offset > this.length) throw outside("offset");
      if (length < 0 || length > this.length - offset) throw outside("length");
      return bytes.write(this, text, encoding, Math.trunc(offset), Math.trunc(length));
    });
  }

  Object.assign(prototype, {
    copy(target, targetStart, sourceStart, sourceEnd) {
      wantBytes(this, "source");
      wantBytes(target, "target");
      const whole = (value) => { value = +value; return Math.abs(value) <= Number.MAX_SAFE_INTEGER ? Math.floor(value) : 0; };
      if (targetStart === undefined) targetStart = 0;
      else {
        targetStart = whole(targetStart);
        if (targetStart < 0) throw outOfRange("targetStart", ">= 0", targetStart);
      }
      if (sourceStart === undefined) sourceStart = 0;
      else {
        sourceStart = whole(sourceStart);
        if (sourceStart < 0 || sourceStart > this.length) throw outOfRange("sourceStart", `>= 0 && <= ${this.length}`, sourceStart);
      }
      if (sourceEnd === undefined) sourceEnd = this.length;
      else {
        sourceEnd = whole(sourceEnd);
        if (sourceEnd < 0) throw outOfRange("sourceEnd", ">= 0", sourceEnd);
      }
      if (targetStart >= target.length || sourceStart >= sourceEnd) return 0;
      return bytes.copy(this, target, targetStart, sourceStart, sourceEnd);
    },
    toString(encoding, start, end) {
      const { length } = this;
      if (arguments.length === 0) return bytes.text(this, UTF8, 0, length);
      if (start <= 0) start = 0;
      else if (start >= length) return "";
      else start = Math.trunc(start) || 0;
      if (end === undefined || end >= length) end = length;
      else end = Math.trunc(end) || 0;
      if (end <= start) return "";
      return bytes.text(this, encoding === undefined ? UTF8 : wantEncoding(encoding), start, end);
    },
    equals(other) {
      wantBytes(other, "otherBuffer");
      return this === other || (this.length === other.length && bytes.compare(this, other, 0, this.length, 0, other.length) === 0);
    },
    inspect(depth, options) {
      const remaining = this.length - maxShown;
      let text = bytes.text(this, HEX, 0, Math.min(maxShown, this.length)).replace(/(.{2})/g, "$1 ").trim();
      if (remaining > 0) text += ` ... ${remaining} more byte${remaining > 1 ? "s" : ""}`;
      if (options) {
        const extras = { __proto__: null };
        if (bytes.extras(this, options.showHidden === true, extras)) {
          if (this.length !== 0) text += ", ";
          text += inspect(extras, { ...options, breakLength: Infinity, compact: true }).slice(27, -2);
        }
      }
      return `<${this.constructor?.name ?? "Buffer"} ${text}>`;
    },
    compare(target, targetStart, targetEnd, sourceStart, sourceEnd) {
      wantBytes(target, "target");
      if (targetStart === undefined) targetStart = 0;
      else wantPlace(targetStart, "targetStart");
      if (targetEnd === undefined) targetEnd = target.length;
      else wantPlace(targetEnd, "targetEnd", target.length);
      if (sourceStart === undefined) sourceStart = 0;
      else wantPlace(sourceStart, "sourceStart");
      if (sourceEnd === undefined) sourceEnd = this.length;
      else wantPlace(sourceEnd, "sourceEnd", this.length);
      if (sourceStart >= sourceEnd) return targetStart >= targetEnd ? 0 : -1;
      if (targetStart >= targetEnd) return 1;
      return bytes.compare(this, target, sourceStart, sourceEnd, targetStart, targetEnd);
    },
    indexOf(value, offset, encoding) { return find(this, value, offset, encoding, true); },
    lastIndexOf(value, offset, encoding) { return find(this, value, offset, encoding, false); },
    includes(value, offset, encoding) { return find(this, value, offset, encoding, true) !== -1; },
    fill(value, offset, end, encoding) { return fillWith(this, value, offset, end, encoding); },
    write(text, offset, length, encoding) {
      if (offset === undefined) { offset = 0; length = this.length; encoding = undefined; wantText(text); }
      else if (length === undefined && typeof offset === "string") { encoding = offset; offset = 0; length = this.length; }
      else {
        wantPlace(offset, "offset", this.length);
        const room = this.length - offset;
        if (length === undefined) length = room;
        else if (typeof length === "string") { encoding = length; length = room; }
        else {
          wantPlace(length, "length", this.length);
          if (length > room) length = room;
        }
      }
      const as = encoding ? wantEncoding(encoding) : UTF8;
      wantText(text);
      return bytes.write(this, text, as, offset, length);
    },
    toJSON() {
      const data = new Array(this.length);
      for (let i = 0; i < data.length; i++) data[i] = this[i];
      return { type: "Buffer", data };
    },
    subarray(start, end) {
      const { length } = this;
      const at = (value) => {
        value = Math.trunc(value);
        if (value === 0 || Number.isNaN(value)) return 0;
        return value < 0 ? Math.max(value + length, 0) : Math.min(value, length);
      };
      start = at(start);
      end = end === undefined ? length : at(end);
      return new FastBuffer(this.buffer, this.byteOffset + start, end > start ? end - start : 0);
    },
    slice(start, end) { return this.subarray(start, end); },
  });
  for (const size of [2, 4, 8]) {
    define([`swap${size * 8}`], function () {
      if (this.length % size !== 0) throw fail(RangeError, "ERR_INVALID_BUFFER_SIZE", `Buffer size must be a multiple of ${size * 8}-bits`);
      bytes.swap(this, size);
      return this;
    });
  }
  prototype.toLocaleString = prototype.toString;
  defineProperty(prototype, Symbol.for("nodejs.util.inspect.custom"), { value: prototype.inspect, writable: true, enumerable: false, configurable: true });
  defineProperty(prototype, "parent", { enumerable: true, get() { return this instanceof Buffer ? this.buffer : undefined; } });
  defineProperty(prototype, "offset", { enumerable: true, get() { return this instanceof Buffer ? this.byteOffset : undefined; } });

  function find(buffer, value, offset, encoding, forward) {
    wantBytes(buffer, "buffer");
    if (typeof offset === "string") {
      encoding = offset;
      offset = undefined;
    } else if (offset > 0x7fffffff) offset = 0x7fffffff;
    else if (offset < -0x80000000) offset = -0x80000000;
    offset = +offset;
    if (Number.isNaN(offset)) offset = forward ? 0 : buffer.length;
    if (typeof value === "number") return bytes.find(buffer, value, offset, UTF8, forward);
    const as = encoding === undefined ? UTF8 : encodingOf(encoding);
    if (typeof value === "string") {
      if (as === undefined) wantEncoding(encoding);
      return bytes.find(buffer, value, offset, as, forward);
    }
    if (isBytes(value)) return bytes.find(buffer, value, offset, as ?? UTF8, forward);
    throw invalidType("value", ["number", "string", "Buffer", "Uint8Array"], value);
  }

  function fillWith(buffer, value, offset, end, encoding) {
    let as = UTF8;
    if (typeof value === "string") {
      if (offset === undefined || typeof offset === "string") {
        encoding = offset;
        offset = 0;
        end = buffer.length;
      } else if (typeof end === "string") {
        encoding = end;
        end = buffer.length;
      }
      if (encoding != null && encoding !== "") {
        wantString(encoding, "encoding");
        as = wantEncoding(encoding);
      }
      if (value.length === 0) value = 0;
    }
    if (offset === undefined) {
      offset = 0;
      end = buffer.length;
    } else {
      wantPlace(offset, "offset");
      if (end === undefined) end = buffer.length;
      else wantPlace(end, "end", buffer.length);
      if (offset >= end) return buffer;
    }
    if (typeof value === "string" || isBytes(value)) {
      if (!bytes.fill(buffer, value, as, offset, end)) throw invalidValue("value", value);
    } else Reflect.apply(Uint8Array.prototype.fill, buffer, [typeof value === "number" ? value : value & 255, offset, end]);
    return buffer;
  }

  // ---------- The rest of the module ----------
  function transcode(source, from, to) {
    wantBytes(source, "source");
    if (source.length === 0) return Buffer.alloc(0);
    const known = (name) => { const encoding = encodingOf(name); return encoding <= ASCII ? encoding : undefined; };
    const [before, after] = [known(from), known(to)];
    const refused = (code, errno) => Object.assign(fail(Error, code, `Unable to transcode Buffer [${code}]`), { errno });
    if (before === undefined || after === undefined) throw refused("U_ILLEGAL_ARGUMENT_ERROR", 1);
    let text = bytes.text(source, before === ASCII ? LATIN1 : before, 0, source.length);
    if (before === ASCII && after !== UCS2) text = text.replace(/[^\0-\x7f]/g, "\ufffd");
    if (before === UTF8 ? after === UCS2 && !bytes.isUtf8(source) : after === UTF8 && (text === "" || !text.isWellFormed())) throw refused("U_INVALID_CHAR_FOUND", 10);
    if (before === UCS2 && after === UCS2) text = text.toWellFormed() + (source.length % 2 && !/[\ud800-\udbff]$/.test(text) ? "\ufffd" : "");
    // What the narrower encodings lack becomes a question mark, or nothing if it is not seen.
    if (after === LATIN1 || after === ASCII) text = text.replace(/\p{Default_Ignorable_Code_Point}/gu, (c) => (c <= "\xff" && after === LATIN1 ? c : ""));
    if (after === LATIN1) text = text.replace(/[^\0-\xff]/gu, "?");
    else if (after === ASCII) text = text.replace(/[^\0-\x7f]/gu, "?");
    return bytes.from(text, after);
  }

  const checker = (name) => function (input) {
    if (!isRaw(input) && !ArrayBuffer.isView(input)) throw invalidType("input", ["ArrayBuffer", "Buffer", "TypedArray"], input);
    return bytes[name](input);
  };

  let maxShown = 50;
  const isUtf8 = checker("isUtf8"), isAscii = checker("isAscii");
  const constants = {};
  defineProperty(constants, "MAX_LENGTH", { value: kMaxLength, enumerable: true });
  defineProperty(constants, "MAX_STRING_LENGTH", { value: kStringMaxLength, enumerable: true });
  const exports = { Buffer, SlowBuffer, transcode, isUtf8, isAscii, kMaxLength, kStringMaxLength, btoa, atob };
  defineProperty(exports, "constants", { value: constants, enumerable: true, configurable: false });
  defineProperty(exports, "INSPECT_MAX_BYTES", {
    enumerable: true, configurable: true,
    get() { return maxShown; },
    set(value) { wantNumber(value, "INSPECT_MAX_BYTES", 0); maxShown = value; },
  });
  for (const name of ["Blob", "File", "resolveObjectURL"]) {
    const place = (value) => { defineProperty(exports, name, { value, writable: true, enumerable: true, configurable: true }); return value; };
    defineProperty(exports, name, { get: () => place(require("internal/web-fetch")[name]), set: place, enumerable: true, configurable: true });
  }
  // For `string_decoder`.
  defineProperty(exports, "internals", { value: { bytes, encodingOf }, configurable: true, enumerable: false });
  return exports;
})
