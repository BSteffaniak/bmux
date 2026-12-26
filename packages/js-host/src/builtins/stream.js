// Node's `stream`. What programs use most is in `internal/streams.js`; the rest is compiled when
// it is first called.
(function (natives, require, process) {
  "use strict";
  const { Buffer } = require("buffer");
  const streams = require("internal/streams");
  const { Stream, Readable, Writable, Duplex, Transform, PassThrough, finished } = streams;
  const tools = () => require("internal/stream-tools");
  const { defineProperty } = Object;

  Object.assign(Stream, {
    isDestroyed: streams.isDestroyed, isDisturbed: streams.isDisturbed, isErrored: streams.isErrored, isReadable: streams.isReadable, isWritable: streams.isWritable,
    Readable, Writable, Duplex, Transform, PassThrough,
    duplexPair(options) { return tools().duplexPair(options); },
    pipeline(...streams) { return tools().pipeline(...streams); },
    addAbortSignal: streams.addAbortSignal,
    finished,
    destroy: streams.destroyAny,
    compose(...streams) { return tools().compose(...streams); },
    setDefaultHighWaterMark: streams.setDefaultHighWaterMark,
    getDefaultHighWaterMark: streams.getDefaultHighWaterMark,
  });
  defineProperty(Stream, "promises", { configurable: true, enumerable: true, get: () => require("stream/promises") });
  for (const name of ["pipeline", "finished"]) {
    defineProperty(Stream[name], Symbol.for("nodejs.util.promisify.custom"), { enumerable: true, get: () => require("stream/promises")[name] });
  }
  Stream.Stream = Stream;
  Stream._isArrayBufferView = ArrayBuffer.isView;
  Stream._isUint8Array = (value) => value instanceof Uint8Array;
  Stream._uint8ArrayToBuffer = (chunk) => Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
  return Stream;
})
