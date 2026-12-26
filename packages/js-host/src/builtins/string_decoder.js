// Node's `string_decoder`: text from bytes that come in parts, in whole characters.
(function (natives, require) {
  "use strict";
  const { Buffer, internals: { bytes, encodingOf } } = require("buffer");
  const { fail, invalidType } = require("internal/errors");
  const NAMES = ["utf8", "utf16le", "latin1", "ascii", "base64", "base64url", "hex"];

  const kAs = Symbol("encoding"), kWaiting = Symbol("waiting"), kWhole = Symbol("whole");

  function StringDecoder(encoding) {
    const as = encoding == null || encoding === "" ? 0 : typeof encoding === "string" ? encodingOf(encoding) : undefined;
    if (as === undefined) throw fail(TypeError, "ERR_UNKNOWN_ENCODING", `Unknown encoding: ${String(encoding)}`);
    this.encoding = NAMES[as];
    for (const [key, value] of [[kAs, as], [kWaiting, null], [kWhole, 0]]) Object.defineProperty(this, key, { value, writable: true });
  }

  StringDecoder.prototype.write = function write(chunk) {
    if (typeof chunk === "string") return chunk;
    if (!ArrayBuffer.isView(chunk)) throw invalidType("buf", ["Buffer", "TypedArray", "DataView"], chunk);
    if (this[kAs] === undefined) throw fail(TypeError, "ERR_INVALID_THIS", "Value of \"this\" must be of type StringDecoder");
    let part = chunk instanceof Buffer ? chunk : Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
    if (part.length === 0) return "";
    let first = "";
    if (this[kWaiting] !== null) {
      part = Buffer.concat([this[kWaiting], part]);
      if (this.encoding === "utf16le") {
        if (part.length < this[kWhole]) {
          this[kWaiting] = part;
          return "";
        }
        // What was waited for is done, even if it is half a character again.
        first = bytes.text(part, this[kAs], 0, this[kWhole]);
        part = part.subarray(this[kWhole]);
      }
      this[kWaiting] = null;
    }
    const rest = bytes.unfinished(part, this[kAs]);
    const end = part.length - (rest >> 3);
    if (rest !== 0) {
      // A copy: the chunk may be used again.
      this[kWaiting] = Buffer.concat([part.subarray(end)]);
      this[kWhole] = rest & 7;
    }
    return first + bytes.text(part, this[kAs], 0, end);
  };

  StringDecoder.prototype.end = function end(chunk) {
    const text = chunk === undefined ? "" : this.write(chunk);
    const waiting = this[kWaiting];
    this[kWaiting] = null;
    return waiting === null ? text : text + bytes.text(waiting, this[kAs], 0, waiting.length);
  };

  StringDecoder.prototype.text = function text(chunk, offset) {
    this[kWaiting] = null;
    return this.write(chunk.slice(offset));
  };

  Object.defineProperties(StringDecoder.prototype, {
    lastChar: {
      configurable: true, enumerable: true,
      get() {
        const place = Buffer.alloc(4);
        this[kWaiting]?.copy(place);
        return place;
      },
    },
    lastNeed: { configurable: true, enumerable: true, get() { return this[kWaiting] === null ? 0 : this[kWhole] - this[kWaiting].length; } },
    lastTotal: { configurable: true, enumerable: true, get() { return this[kWaiting] === null ? 0 : this[kWhole]; } },
  });

  return { StringDecoder };
})
