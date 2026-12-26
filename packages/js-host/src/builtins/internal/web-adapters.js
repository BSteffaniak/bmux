// Node's streams as streams of the web and back: `toWeb` and `fromWeb`. What comes in which order
// follows Node's lib/internal/webstreams/adapters.js:
//
// Copyright Node.js contributors. All rights reserved. MIT licensed: see `licenses/NODE_LICENSE`.
(function (natives, require, process) {
  "use strict";
  const { invalidType, invalidValue, wantBoolean, wantObject, wantOneOf } = require("internal/errors");
  const { Buffer } = require("buffer");
  const streams = require("internal/streams");
  const { Readable, Writable, Duplex, destroyAny, finished, errors, isDestroyed, isReadable, isWritable, writableEnded } = streams;
  const { classes: { ReadableStream, WritableStream, ByteLengthQueuingStrategy, CountQueuingStrategy }, internals } = require("internal/web-streams");
  const { nextTick } = process;
  const { then: promiseThen } = Promise.prototype;
  const then = (promise, fulfilled, rejected) => Reflect.apply(promiseThen, promise, [fulfilled, rejected]);
  const nothing = () => {};

  const aborted = (cause) => {
    const error = new Error("The operation was aborted", cause === undefined ? undefined : { cause });
    error.name = "AbortError";
    error.code = "ABORT_ERR";
    return error;
  };
  // Errors of a stream of Node's as those who use the web's expect them.
  function translated(error) {
    const code = error?.code;
    if (code === "ERR_STREAM_PREMATURE_CLOSE") return aborted(error);
    if (typeof code === "string" && (/^Z_(NEED_DICT|.*ERR)/.test(code) || code.startsWith("ERR__ERROR_"))) {
      const made = new TypeError(undefined, { cause: error });
      made.code = code;
      return made;
    }
    return error;
  }

  // ---------- to the web ----------
  function writableToWeb(writable) {
    if (typeof writable?.write !== "function" || typeof writable.on !== "function") throw invalidType("streamWritable", "stream.Writable", writable);
    if (isDestroyed(writable) || !isWritable(writable)) return closedWritable();
    const { writableHighWaterMark: highWaterMark } = writable;
    let controller, drained, closed;
    const cleanup = finished(writable, (error) => {
      error = translated(error);
      cleanup();
      // Old streams can fail again.
      writable.on("error", nothing);
      if (error != null) {
        drained?.reject(error);
        closed?.reject(error);
        closed = undefined;
        controller.error(error);
      } else if (closed !== undefined) {
        closed.resolve();
        closed = undefined;
      } else controller.error(aborted());
    });
    writable.on("drain", () => drained?.resolve());
    return new WritableStream({
      start(given) { controller = given; },
      write(chunk) {
        const type = natives.typeOf(chunk);
        if (!writable.writableObjectMode && (type === "ArrayBuffer" || type === "SharedArrayBuffer")) chunk = new Uint8Array(chunk);
        if (!writable.writableNeedDrain && writable.write(chunk)) return undefined;
        drained = Promise.withResolvers();
        if (!writable.writableNeedDrain) drained.resolve();
        const over = () => { drained = undefined; };
        return then(drained.promise, over, (error) => {
          over();
          throw error;
        });
      },
      abort(reason) { destroyAny(writable, reason); },
      close() {
        if (closed !== undefined || writableEnded(writable)) return undefined;
        closed = Promise.withResolvers();
        writable.end();
        return closed.promise;
      },
    }, writable.writableObjectMode ? new CountQueuingStrategy({ highWaterMark }) : { highWaterMark });
  }
  function closedWritable() {
    const stream = new WritableStream();
    stream.close();
    return stream;
  }

  function readableToWeb(readable, options = {}) {
    if (typeof readable?._readableState !== "object") throw invalidType("streamReadable", "stream.Readable", readable);
    wantObject(options, "options");
    const { type } = options;
    if (type !== undefined) wantOneOf(type, "options.type", ["bytes", undefined]);
    if (isDestroyed(readable) || !isReadable(readable)) return closedReadable(type);
    const { readableObjectMode: objectMode, readableHighWaterMark: highWaterMark } = readable;
    const strategy = type === "bytes" ? { highWaterMark } : options.strategy || new (objectMode ? CountQueuingStrategy : ByteLengthQueuingStrategy)({ highWaterMark });
    let controller, isOver = false;
    readable.pause();
    const cleanup = finished(readable, (error) => {
      error = translated(error);
      cleanup();
      readable.on("error", nothing);
      if (error) controller.error(error);
      else if (!isOver) controller.close();
    });
    readable.on("data", (chunk) => {
      // Its bytes for itself: a queue may take the whole buffer.
      if (Buffer.isBuffer(chunk) && !objectMode) chunk = new Uint8Array(chunk);
      controller.enqueue(chunk);
      if (controller.desiredSize <= 0) readable.pause();
    });
    return new ReadableStream({
      type,
      start(given) {
        controller = given;
        if (type !== "bytes") return;
        readable.once("end", () => {
          controller.close();
          controller.byobRequest?.respond(0);
          isOver = true;
        });
      },
      pull() { readable.resume(); },
      cancel(reason) {
        isOver = true;
        destroyAny(readable, reason);
      },
    }, strategy);
  }
  function closedReadable(type) {
    const stream = new ReadableStream({ type });
    stream.cancel();
    return stream;
  }

  function duplexToWeb(duplex, options = {}) {
    if (typeof duplex?._writableState !== "object" || typeof duplex._readableState !== "object") throw invalidType("duplex", "stream.Duplex", duplex);
    wantObject(options, "options");
    const type = options.readableType ?? options.type;
    if (isDestroyed(duplex)) {
      const writable = closedWritable();
      return { readable: closedReadable(type), writable };
    }
    const writable = writableToWeb(duplex);
    return { writable, readable: readableToWeb(duplex, { type }) };
  }

  // ---------- from the web ----------
  // Calls the callback of a stream out of a promise: what it throws ends the stream or the
  // program, and is no rejection.
  const safely = (callback, failed) => (error) => { try { callback(error); } catch (thrown) { failed(thrown); } };
  const uncaught = (error) => nextTick(() => { throw error; });

  // What a stream does to write to `writer`. `side.isOver`: it is closed or broken.
  function writing(writer, side, stream) {
    const later = (error) => nextTick(() => destroyAny(stream(), error));
    return {
      writev(chunks, callback) {
        const done = safely(callback, later);
        then(writer.ready, () => {
          then(Promise.all(chunks.map(({ chunk }) => writer.write(chunk))), () => done(), done);
        }, done);
      },
      write(chunk, encoding, callback) {
        const { decodeStrings, objectMode } = side;
        if (typeof chunk === "string" && decodeStrings && !objectMode) {
          const bytes = Buffer.from(chunk, encoding);
          chunk = new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
        }
        const done = safely(callback, (error) => destroyAny(stream(), error));
        then(writer.ready, () => { then(writer.write(chunk), () => done(), done); }, done);
      },
      final(callback) {
        const done = safely(callback, later);
        if (!side.isOver) then(writer.close(), () => done(), done);
      },
    };
  }
  // And to read from `reader`.
  const reading = (reader, stream) => ({
    read() {
      then(reader.read(), ({ value, done }) => { stream().push(done ? null : value); }, (error) => destroyAny(stream(), error));
    },
  });
  // The stream was closed or broke from the other end.
  function watchWriter(writer, side, stream, failed) {
    then(writer.closed, () => {
      side.isOver = true;
      if (!writableEnded(stream)) destroyAny(stream, errors.early());
    }, failed);
  }

  function writableFromWeb(writableStream, options = {}) {
    if (!internals.isWritable(writableStream)) throw invalidType("writableStream", "WritableStream", writableStream);
    wantObject(options, "options");
    const { highWaterMark, decodeStrings = true, objectMode = false, signal } = options;
    wantBoolean(objectMode, "options.objectMode");
    wantBoolean(decodeStrings, "options.decodeStrings");
    const writer = writableStream.getWriter();
    const side = { isOver: false, decodeStrings, objectMode };
    const writable = new Writable({
      highWaterMark, objectMode, decodeStrings, signal,
      ...writing(writer, side, () => writable),
      destroy(error, callback) {
        const done = safely(() => callback(error), uncaught);
        if (side.isOver) done();
        else then(error != null ? writer.abort(error) : writer.close(), done, done);
      },
    });
    watchWriter(writer, side, writable, (error) => {
      side.isOver = true;
      destroyAny(writable, error);
    });
    return writable;
  }

  const wantEncoding = (encoding) => { if (encoding !== undefined && !Buffer.isEncoding(encoding)) throw invalidValue("options.encoding", encoding); };

  function readableFromWeb(readableStream, options = {}) {
    if (!internals.isReadable(readableStream)) throw invalidType("readableStream", "ReadableStream", readableStream);
    wantObject(options, "options");
    const { highWaterMark, encoding, objectMode = false, signal } = options;
    wantEncoding(encoding);
    wantBoolean(objectMode, "options.objectMode");
    const reader = readableStream.getReader();
    let isOver = false;
    const readable = new Readable({
      objectMode, highWaterMark, encoding, signal,
      ...reading(reader, () => readable),
      destroy(error, callback) {
        const done = safely(() => callback(error), uncaught);
        if (isOver) done();
        else then(reader.cancel(error), done, done);
      },
    });
    then(reader.closed, () => { isOver = true; }, (error) => {
      isOver = true;
      destroyAny(readable, error);
    });
    return readable;
  }

  function duplexFromWeb(pair = {}, options = {}) {
    wantObject(pair, "pair");
    const { readable: readableStream, writable: writableStream } = pair;
    if (!internals.isReadable(readableStream)) throw invalidType("pair.readable", "ReadableStream", readableStream);
    if (!internals.isWritable(writableStream)) throw invalidType("pair.writable", "WritableStream", writableStream);
    wantObject(options, "options");
    const { allowHalfOpen = false, objectMode = false, encoding, decodeStrings = true, highWaterMark, signal } = options;
    wantBoolean(objectMode, "options.objectMode");
    wantEncoding(encoding);
    const writer = writableStream.getWriter();
    const reader = readableStream.getReader();
    const side = { isOver: false, decodeStrings, objectMode };
    let isRead = false;
    const duplex = new Duplex({
      allowHalfOpen, highWaterMark, objectMode, encoding, decodeStrings, signal,
      ...writing(writer, side, () => duplex),
      ...reading(reader, () => duplex),
      destroy(error, callback) {
        const done = safely(() => callback(error), uncaught);
        if (side.isOver && isRead) {
          done();
          return;
        }
        const both = [side.isOver ? undefined : writer.abort(error), isRead ? undefined : reader.cancel(error)];
        then(Promise.all(both), done, done);
      },
    });
    const failed = (error) => {
      side.isOver = isRead = true;
      destroyAny(duplex, error);
    };
    watchWriter(writer, side, duplex, failed);
    then(reader.closed, () => { isRead = true; }, failed);
    return duplex;
  }

  return { writableToWeb, writableFromWeb, readableToWeb, readableFromWeb, duplexToWeb, duplexFromWeb };
})
