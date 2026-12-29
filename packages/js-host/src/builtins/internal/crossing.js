// How values get to other threads: written down as `v8.serialize` does, but for ports, which move,
// and for what `structuredClone` knows of the web's objects. `portOf(half)` makes a port of an end
// of a channel, `isPort(value)` tells ports, `isClosed(port)` those without an end, and
// `give(port)` takes a port's end out of it.
(function (natives, require) {
  "use strict";
  const { Serializer, Deserializer, kIsHost } = require("internal/wire");
  const types = require("util/types");
  const { Buffer } = require("buffer");
  const { getPrototypeOf } = Object;
  const { toString } = Object.prototype;

  const PORT = 0, BLOB = 1, ERROR = 2;
  // Objects of ours that are more than their properties, by what they call themselves.
  const UNCLONEABLE = new Set(["Headers", "FormData", "Request", "Response", "ReadableStream", "WritableStream", "TransformStream", "Event", "EventTarget", "AbortSignal", "AbortController", "BroadcastChannel", "MessageChannel", "MessageEvent", "KeyObject", "PublicKeyObject", "PrivateKeyObject", "SecretKeyObject", "CryptoKey"].map((name) => `[object ${name}]`));

  const refused = (message) => new DOMException(message, "DataCloneError");
  // What `worker_threads` was told to keep here.
  const fixed = new WeakSet(), alone = new WeakSet();

  // Fails if one of `list` cannot move, or if it is there twice.
  function checkList(list, kit) {
    const seen = new Set();
    for (const item of list) {
      const isBuffer = types.isArrayBuffer(item);
      if (!isBuffer && !kit.isPort(item)) throw refused("Found invalid value in transferList.");
      if (fixed.has(item) || isBuffer && item.detached) throw refused("Cannot transfer object of unsupported type.");
      if (seen.has(item)) throw refused(isBuffer ? "Transfer list contains duplicate ArrayBuffer" : "Transfer list contains duplicate host object");
      if (!isBuffer && kit.isClosed(item)) throw refused("MessagePort in transfer list is already detached");
      seen.add(item);
    }
  }

  class Packer extends Serializer {
    // The `SharedArrayBuffer`s in it.
    shared = [];
    #ports;
    #kit;
    constructor(ports, kit) {
      super();
      this.#ports = ports;
      this.#kit = kit;
    }
    [kIsHost](value) {
      if (alone.has(value)) throw refused("Cannot clone object of unsupported type.");
      const prototype = getPrototypeOf(value);
      // Most are plain.
      if (prototype === Object.prototype || prototype === null || prototype === Array.prototype) return false;
      if (this.#kit.isPort(value) || value instanceof DOMException) return true;
      const name = toString.call(value);
      if (name === "[object Blob]" || name === "[object File]") return require("internal/web-fetch").internals.isBlob(value);
      if (UNCLONEABLE.has(name)) throw refused("Cannot clone object of unsupported type.");
      return false;
    }
    _getSharedArrayBufferId(buffer) {
      const at = this.shared.indexOf(buffer);
      return at < 0 ? this.shared.push(buffer) - 1 : at;
    }
    _writeHostObject(value) {
      if (this.#kit.isPort(value)) {
        const at = this.#ports.indexOf(value);
        if (at < 0) throw refused("Object that needs transfer was found in message but not listed in transferList");
        this.writeUint32(PORT);
        this.writeUint32(at);
      } else if (value instanceof DOMException) {
        this.writeUint32(ERROR);
        this.writeValue([value.message, value.name, value.stack]);
      } else {
        const [bytes, type] = require("internal/web-fetch").internals.readBlob(value);
        this.writeUint32(BLOB);
        this.writeValue([bytes, type, value.name, value.lastModified]);
      }
    }
  }
  Packer.prototype._getDataCloneError = refused;

  class Opener extends Deserializer {
    #ports;
    #shared;
    constructor(bytes, ports, shared) {
      super(bytes);
      this.#ports = ports;
      this.#shared = shared;
    }
    _getSharedArrayBufferFromId(id) { return this.#shared[id]; }
    _readHostObject() {
      switch (this.readUint32()) {
        case PORT: return this.#ports[this.readUint32()];
        case ERROR: {
          const [message, name, stack] = this.readValue();
          const error = new DOMException(message, name);
          Object.defineProperty(error, "stack", { value: stack, writable: true, configurable: true });
          return error;
        }
        default: {
          const [bytes, type, name, lastModified] = this.readValue();
          return name === undefined ? new Blob([bytes], { type }) : new File([bytes], name, { type, lastModified });
        }
      }
    }
  }

  // What `natives.threads().send` takes: `value`, and what of `list` moves with it. If it fails,
  // nothing moved.
  function pack(value, list, kit) {
    checkList(list, kit);
    const buffers = list.filter((item) => types.isArrayBuffer(item)), ports = list.filter((item) => kit.isPort(item));
    const packer = new Packer(ports, kit);
    packer.writeHeader();
    for (let i = 0; i < buffers.length; i++) packer.transferArrayBuffer(i, buffers[i]);
    packer.writeValue(value);
    return [packer.releaseBuffer().buffer, buffers, ports.map(kit.give), packer.shared];
  }

  // The other way: `{ data, ports }`.
  function open([, bytes, buffers, halves, shared], kit) {
    const ports = halves.map(kit.portOf);
    const opener = new Opener(Buffer.from(bytes.buffer), ports, shared);
    for (let i = 0; i < buffers.length; i++) opener.transferArrayBuffer(i, buffers[i]);
    opener.readHeader();
    return { data: opener.readValue(), ports };
  }

  return { alone, checkList, fixed, open, pack };
})
