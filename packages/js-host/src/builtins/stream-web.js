// Node's `stream/web`: the names of its classes.
(function (natives, require) {
  "use strict";
  const { closed } = require("internal/stand-ins");
  const exports = {};
  for (const [name, methods] of Object.entries({
    ReadableStream: "cancel getReader pipeThrough pipeTo tee values",
    ReadableStreamDefaultReader: "read releaseLock cancel",
    ReadableStreamBYOBReader: "read releaseLock cancel",
    ReadableStreamBYOBRequest: "respond respondWithNewView",
    ReadableByteStreamController: "close enqueue error",
    ReadableStreamDefaultController: "close enqueue error",
    TransformStream: "",
    TransformStreamDefaultController: "enqueue error terminate",
    WritableStream: "abort close getWriter",
    WritableStreamDefaultWriter: "abort close releaseLock write",
    WritableStreamDefaultController: "error",
    ByteLengthQueuingStrategy: "",
    CountQueuingStrategy: "",
    TextEncoderStream: "",
    TextDecoderStream: "",
    CompressionStream: "",
    DecompressionStream: "",
  })) exports[name] = closed(`stream/web.${name}`, undefined, methods);
  return exports;
})
