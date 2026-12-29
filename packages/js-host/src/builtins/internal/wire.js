// The format in which V8 writes values down, for `v8.serialize`, and for programs that `fork`
// starts with the serialization 'advanced'. The host writes and reads it (copies.rs); here are the
// classes that scripts may extend.
(function (natives, require) {
  "use strict";
  const { fail } = require("internal/errors");
  const { Buffer } = require("buffer");
  const types = require("util/types");
  const { toString } = Object.prototype;

  const isView = ArrayBuffer.isView;
  const damaged = () => new Error("Unable to deserialize cloned data.");
  const wrongVersion = () => new Error("Unable to deserialize cloned data due to invalid or unsupported version.");
  const nameOfView = (view) => types.isTypedArray(view) ? view[Symbol.toStringTag] : "DataView";

  // What the host asks an object of one of the classes, by its number there.
  const asked = [
    (me, object) => {
      if (typeof me._writeHostObject !== "function") throw me._getDataCloneError(`${toString.call(object)} could not be cloned.`);
      me._writeHostObject(object);
    },
    (me, buffer) => {
      if (typeof me._getSharedArrayBufferId !== "function") throw me._getDataCloneError("#<SharedArrayBuffer> could not be cloned.");
      return me._getSharedArrayBufferId(buffer);
    },
    (me, value) => me._getDataCloneError(`${natives.told(value)} could not be cloned.`),
    (me, text) => me._getDataCloneError(text),
    (me) => {
      if (typeof me._readHostObject !== "function") throw damaged();
      const object = me._readHostObject();
      if (object === null || typeof object !== "object" && typeof object !== "function") throw new TypeError("readHostObject must return an object");
      return object;
    },
    (me, id) => (typeof me._getSharedArrayBufferFromId === "function" ? me._getSharedArrayBufferFromId(id) : undefined),
  ];
  // What fails here says so as `v8.serialize` does.
  const plain = { _getDataCloneError: Error };
  const wire = natives.wire(Buffer.prototype, (me, what, value) => asked[what](me, value), plain);

  class Serializer {
    #writer = wire.writer();
    writeHeader() { wire.writeHeader(this.#writer); }
    writeValue(value) { return wire.writeValue(this.#writer, this, value); }
    releaseBuffer() { return wire.release(this.#writer); }
    transferArrayBuffer(id, buffer) { wire.writeAs(this.#writer, id, buffer); }
    writeUint32(number) { wire.writeUint32(this.#writer, number); }
    writeUint64(high, low) { wire.writeUint64(this.#writer, high, low); }
    writeDouble(number) { wire.writeDouble(this.#writer, number); }
    writeRawBytes(source) {
      if (!isView(source)) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", "source must be a TypedArray or a DataView");
      wire.writeRawBytes(this.#writer, source);
    }
    _setTreatArrayBufferViewsAsHostObjects(yes) { wire.leaveViews(this.#writer, Boolean(yes)); }
  }

  // A class made from this one may have an error of its own.
  Serializer.prototype._getDataCloneError = Error;

  const checked = (name, value) => {
    if (value === undefined) throw new Error(`${name}() failed`);
    return value;
  };

  class Deserializer {
    #reader; #bytes;
    constructor(buffer) {
      if (!isView(buffer)) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", "buffer must be a TypedArray or a DataView");
      this.buffer = buffer;
      this.#bytes = buffer;
      this.#reader = wire.reader(buffer);
    }
    readHeader() {
      if (!wire.readHeader(this.#reader)) throw wrongVersion();
      return true;
    }
    readValue() { return wire.readValue(this.#reader, this); }
    getWireFormatVersion() { return wire.version(this.#reader); }
    transferArrayBuffer(id, buffer) {
      if (!types.isAnyArrayBuffer(buffer)) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", "arrayBuffer must be an ArrayBuffer or SharedArrayBuffer");
      wire.readAs(this.#reader, id, buffer);
    }
    readUint32() { return checked("ReadUint32", wire.readUint32(this.#reader)); }
    readUint64() { return checked("ReadUint64", wire.readUint64(this.#reader)); }
    readDouble() { return checked("ReadDouble", wire.readDouble(this.#reader)); }
    _readRawBytes(length) { return checked("ReadRawBytes", wire.skip(this.#reader, length)); }
    readRawBytes(length) {
      const at = this._readRawBytes(length);
      const { buffer, byteOffset } = this.#bytes;
      return Buffer.from(buffer, byteOffset + at, length);
    }
  }

  // The numbers of the kinds of views, as Node counts them.
  const KINDS = ["Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array", "Int32Array", "Uint32Array", "Float32Array", "Float64Array", "DataView", undefined, "BigInt64Array", "BigUint64Array", "Float16Array"];
  const BUFFER = 10;

  class DefaultSerializer extends Serializer {
    constructor() {
      super();
      this._setTreatArrayBufferViewsAsHostObjects(true);
    }
    _writeHostObject(view) {
      this.writeUint32(Buffer.isBuffer(view) ? BUFFER : KINDS.indexOf(nameOfView(view)));
      this.writeUint32(view.byteLength);
      this.writeRawBytes(view);
    }
  }
  class DefaultDeserializer extends Deserializer {
    _readHostObject() {
      const kind = this.readUint32();
      const bytes = this.readRawBytes(this.readUint32());
      // As in Node, it shows the memory of what is read, if it can.
      if (kind === BUFFER) return bytes;
      const View = globalThis[KINDS[kind]];
      const each = View?.BYTES_PER_ELEMENT ?? 1;
      if (!View) throw damaged();
      const { buffer, byteOffset } = bytes;
      const length = Math.floor(bytes.length / each);
      return byteOffset % each === 0 ? new View(buffer, byteOffset, length) : new View(buffer.slice(byteOffset, byteOffset + length * each));
    }
  }

  return {
    Serializer, Deserializer, DefaultSerializer, DefaultDeserializer,
    serialize(value) { return wire.serialize(value); },
    deserialize(buffer) {
      if (!isView(buffer)) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", "buffer must be a TypedArray or a DataView");
      const read = wire.deserialize(buffer);
      if (read === undefined) throw wrongVersion();
      return read[0];
    },
  };
})
