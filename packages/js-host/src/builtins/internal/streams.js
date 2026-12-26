// The classes of Node's `stream`: `Readable`, `Writable`, `Duplex`, `Transform` and `PassThrough`,
// and `finished`. The rest of the module is in `stream-tools.js`, for those who ask for it.
//
// The states and the order of events follow lib/internal/streams of Node.js, which many packages
// rely on to the detail:
//
// Copyright Joyent, Inc. and other Node contributors.
// Copyright Node.js contributors. All rights reserved.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
(function (natives, require, process) {
  "use strict";
  const EventEmitter = require("events");
  const { Buffer } = require("buffer");
  const { fail, invalidType, invalidValue, aborted, wantFunction, wantSignal, wantInteger, wantObject } = require("internal/errors");
  const { bound } = require("internal/async-context");
  const { nextTick } = process;
  const { setPrototypeOf, defineProperties } = Object;
  const { isView } = ArrayBuffer;
  const nothing = () => {};
  const tools = () => require("internal/stream-tools");
  const kDestroy = Symbol("kDestroy");
  const kConstruct = Symbol("kConstruct");
  const kDestroyed = Symbol.for("nodejs.stream.destroyed");

  // ---------- Errors ----------
  const errors = {
    destroyed: (name) => fail(Error, "ERR_STREAM_DESTROYED", `Cannot call ${name} after a stream was destroyed`),
    finished: (name) => fail(Error, "ERR_STREAM_ALREADY_FINISHED", `Cannot call ${name} after a stream was finished`),
    nulls: () => fail(TypeError, "ERR_STREAM_NULL_VALUES", "May not write null values to stream"),
    early: () => fail(Error, "ERR_STREAM_PREMATURE_CLOSE", "Premature close"),
    twice: () => fail(Error, "ERR_MULTIPLE_CALLBACK", "Callback called multiple times"),
    missing: (name) => fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", `The ${name} method is not implemented`),
    encoding: (name) => fail(TypeError, "ERR_UNKNOWN_ENCODING", `Unknown encoding: ${name}`),
    chunk: (value) => invalidType("chunk", ["string", "Buffer", "TypedArray", "DataView"], value),
  };
  function both(inner, outer) {
    if (!inner || !outer || inner === outer) return inner || outer;
    if (Array.isArray(outer.errors)) {
      outer.errors.push(inner);
      return outer;
    }
    const error = new AggregateError([outer, inner], outer.message);
    error.code = outer.code;
    return error;
  }

  // ---------- Stream, the oldest class ----------
  function Stream(options) { EventEmitter.call(this, options); }
  setPrototypeOf(Stream.prototype, EventEmitter.prototype);
  setPrototypeOf(Stream, EventEmitter);
  Stream.prototype.pipe = function (dest, options) {
    const source = this;
    const listeners = [];
    const on = (emitter, name, listener) => {
      emitter.on(name, listener);
      listeners.push([emitter, name, listener]);
    };
    const cleanup = () => { for (const [emitter, name, listener] of listeners) emitter.removeListener(name, listener); };
    on(source, "data", (chunk) => { if (dest.writable && dest.write(chunk) === false && source.pause) source.pause(); });
    on(dest, "drain", () => { if (source.readable && source.resume) source.resume(); });
    if (!dest._isStdio && (!options || options.end !== false)) {
      let ended = false;
      on(source, "end", () => {
        if (ended) return;
        ended = true;
        dest.end();
      });
      on(source, "close", () => {
        if (ended) return;
        ended = true;
        if (typeof dest.destroy === "function") dest.destroy();
      });
    }
    for (const emitter of [source, dest]) {
      const onError = function (error) {
        cleanup();
        if (EventEmitter.prototype.listenerCount.call(this, "error") === 0) this.emit("error", error);
      };
      emitter.prependListener("error", onError);
      listeners.push([emitter, "error", onError]);
    }
    on(source, "end", cleanup);
    on(source, "close", cleanup);
    on(dest, "close", cleanup);
    dest.emit("pipe", source);
    return dest;
  };

  // ---------- What kind of stream something is, and its state ----------
  const isObject = (value) => value !== null && value !== undefined && typeof value === "object";
  const isReadableStream = (value, strict = false) => !!(value && typeof value.pipe === "function" && typeof value.on === "function"
    && (!strict || (typeof value.pause === "function" && typeof value.resume === "function"))
    && (!value._writableState || value._readableState?.readable !== false)
    && (!value._writableState || value._readableState));
  const isWritableStream = (value) => !!(value && typeof value.write === "function" && typeof value.on === "function" && (!value._readableState || value._writableState?.writable !== false));
  const isStream = (value) => !!(value && (value._readableState || value._writableState || (typeof value.write === "function" && typeof value.on === "function") || (typeof value.pipe === "function" && typeof value.on === "function")));
  const isDuplexStream = (value) => !!(value && typeof value.pipe === "function" && value._readableState && typeof value.on === "function" && typeof value.write === "function");
  // Streams of the web. As long as nobody has asked for their classes there are none.
  const isWebReadable = (value) => !!natives.web?.isReadable(value);
  const isWebWritable = (value) => !!natives.web?.isWritable(value);
  const isWebTransform = (value) => !!natives.web?.isTransform(value);
  const isWeb = (value) => isWebReadable(value) || isWebWritable(value) || isWebTransform(value);
  const isRequest = (stream) => !!stream.setHeader && typeof stream.abort === "function";

  function isDestroyed(stream) {
    if (!isStream(stream)) return null;
    const state = stream._writableState || stream._readableState;
    return !!(stream.destroyed || stream[kDestroyed] || state?.destroyed);
  }
  function writableErrored(stream) {
    if (!isStream(stream)) return null;
    return stream.writableErrored || (stream._writableState?.errored ?? null);
  }
  function readableErrored(stream) {
    if (!isStream(stream)) return null;
    return stream.readableErrored || (stream._readableState?.errored ?? null);
  }
  function writableEnded(stream) {
    if (!isWritableStream(stream)) return null;
    if (stream.writableEnded === true) return true;
    const state = stream._writableState;
    if (state?.errored) return false;
    return typeof state?.ended === "boolean" ? state.ended : null;
  }
  function writableFinished(stream, strict) {
    if (!isWritableStream(stream)) return null;
    if (stream.writableFinished === true) return true;
    const state = stream._writableState;
    if (state?.errored) return false;
    if (typeof state?.finished !== "boolean") return null;
    return !!(state.finished || (strict === false && state.ended === true && state.length === 0));
  }
  function readableEnded(stream) {
    if (!isReadableStream(stream)) return null;
    if (stream.readableEnded === true) return true;
    const state = stream._readableState;
    if (!state || state.errored) return false;
    return typeof state.ended === "boolean" ? state.ended : null;
  }
  function readableFinished(stream, strict) {
    if (!isReadableStream(stream)) return null;
    const state = stream._readableState;
    if (state?.errored) return false;
    if (typeof state?.endEmitted !== "boolean") return null;
    return !!(state.endEmitted || (strict === false && state.ended === true && state.length === 0));
  }
  function isReadable(stream) {
    if (isWebReadable(stream)) return natives.web.stateOf(stream) === "readable";
    if (typeof stream?.readable !== "boolean") return null;
    if (isDestroyed(stream)) return false;
    return isReadableStream(stream) && stream.readable && !readableFinished(stream);
  }
  function isWritable(stream) {
    if (isWebWritable(stream)) return natives.web.stateOf(stream) === "writable";
    if (typeof stream?.writable !== "boolean") return null;
    if (isDestroyed(stream)) return false;
    return isWritableStream(stream) && stream.writable && !writableEnded(stream);
  }
  function isFinished(stream, options) {
    if (!isStream(stream)) return null;
    if (isDestroyed(stream)) return true;
    if (options?.readable !== false && isReadable(stream)) return false;
    return !(options?.writable !== false && isWritable(stream));
  }
  function isClosed(stream) {
    if (!isStream(stream)) return null;
    if (typeof stream.closed === "boolean") return stream.closed;
    const { _writableState: w, _readableState: r } = stream;
    if (typeof w?.closed === "boolean" || typeof r?.closed === "boolean") return w?.closed || r?.closed;
    return typeof stream._closed === "boolean" ? stream._closed : null;
  }
  function emitsClose(stream) {
    if (!isStream(stream)) return null;
    const state = stream._writableState || stream._readableState;
    return !!(state?.autoDestroy && state.emitClose && state.closed === false);
  }
  const isDisturbed = (stream) => !!(stream && (stream[Symbol.for("nodejs.stream.disturbed")] ?? (stream.readableDidRead || stream.readableAborted)));
  const isErrored = (stream) => !!(stream && (stream[Symbol.for("nodejs.stream.errored")] ?? stream.readableErrored ?? stream.writableErrored ?? stream._readableState?.errorEmitted ?? stream._writableState?.errorEmitted ?? stream._readableState?.errored ?? stream._writableState?.errored));

  // ---------- How streams end ----------
  function markErrored(error, w, r) {
    if (!error) return;
    void error.stack;
    if (w && !w.errored) w.errored = error;
    if (r && !r.errored) r.errored = error;
  }
  function destroy(error, callback) {
    const { _readableState: r, _writableState: w } = this;
    const state = w || r;
    if (w?.destroyed || r?.destroyed) {
      if (typeof callback === "function") callback();
      return this;
    }
    markErrored(error, w, r);
    if (w) w.destroyed = true;
    if (r) r.destroyed = true;
    if (!state.constructed) this.once(kDestroy, function (other) { runDestroy(this, both(other, error), callback); });
    else runDestroy(this, error, callback);
    return this;
  }
  function runDestroy(stream, error, callback) {
    let called = false;
    const done = (failed) => {
      if (called) return;
      called = true;
      const { _readableState: r, _writableState: w } = stream;
      markErrored(failed, w, r);
      if (w) w.closed = true;
      if (r) r.closed = true;
      if (typeof callback === "function") callback(failed);
      if (failed) nextTick(emitErrorAndClose, stream, failed);
      else nextTick(emitClose, stream);
    };
    try { stream._destroy(error || null, done); } catch (thrown) { done(thrown); }
  }
  function emitErrorAndClose(stream, error) {
    emitError(stream, error);
    emitClose(stream);
  }
  function emitClose(stream) {
    const { _readableState: r, _writableState: w } = stream;
    if (w) w.closeEmitted = true;
    if (r) r.closeEmitted = true;
    if (w?.emitClose || r?.emitClose) stream.emit("close");
  }
  function emitError(stream, error) {
    const { _readableState: r, _writableState: w } = stream;
    if (w?.errorEmitted || r?.errorEmitted) return;
    if (w) w.errorEmitted = true;
    if (r) r.errorEmitted = true;
    stream.emit("error", error);
  }
  function undestroy() {
    const { _readableState: r, _writableState: w } = this;
    if (r) {
      const over = r.readable === false;
      Object.assign(r, { constructed: true, closed: false, closeEmitted: false, destroyed: false, errored: null, errorEmitted: false, reading: false, ended: over, endEmitted: over });
    }
    if (w) {
      const over = w.writable === false;
      Object.assign(w, { constructed: true, destroyed: false, closed: false, closeEmitted: false, errored: null, errorEmitted: false, finalCalled: false, prefinished: false, ended: over, ending: over, finished: over });
    }
  }
  function errorOrDestroy(stream, error, later) {
    const { _readableState: r, _writableState: w } = stream;
    if (w?.destroyed || r?.destroyed) return;
    if (r?.autoDestroy || w?.autoDestroy) stream.destroy(error);
    else if (error) {
      markErrored(error, w, r);
      if (later) nextTick(emitError, stream, error);
      else emitError(stream, error);
    }
  }
  function construct(stream, then) {
    if (typeof stream._construct !== "function") return;
    const { _readableState: r, _writableState: w } = stream;
    if (r) r.constructed = false;
    if (w) w.constructed = false;
    stream.once(kConstruct, then);
    if (stream.listenerCount(kConstruct) > 1) return;
    nextTick(runConstruct, stream);
  }
  function runConstruct(stream) {
    let called = false;
    const done = (error) => {
      if (called) {
        errorOrDestroy(stream, error ?? errors.twice());
        return;
      }
      called = true;
      const { _readableState: r, _writableState: w } = stream;
      if (r) r.constructed = true;
      if (w) w.constructed = true;
      if ((w || r).destroyed) stream.emit(kDestroy, error);
      else if (error) errorOrDestroy(stream, error, true);
      else stream.emit(kConstruct);
    };
    try { stream._construct((error) => nextTick(done, error)); } catch (error) { nextTick(done, error); }
  }
  // Ends any stream, with an `AbortError` if it was not finished.
  function destroyAny(stream, error) {
    if (!stream || isDestroyed(stream)) return;
    if (!error && !isFinished(stream)) error = aborted();
    if (isRequest(stream)) stream.abort();
    else if (typeof stream.destroy === "function") stream.destroy(error);
    else if (typeof stream.close === "function") {
      if (error) nextTick(() => { stream.emit("error", error); stream.emit("close"); });
      else nextTick(() => stream.emit("close"));
    }
    if (!stream.destroyed) stream[kDestroyed] = true;
  }

  // ---------- finished ----------
  // `eos` is the name Node's has.
  function eos(stream, options, callback) {
    if (arguments.length === 2) {
      callback = options;
      options = {};
    } else if (options == null) options = {};
    else wantObject(options, "options");
    wantFunction(callback, "callback");
    wantSignal(options.signal, "options.signal");
    if (isWebReadable(stream) || isWebWritable(stream)) return webFinished(stream, options, callback);
    if (!isStream(stream)) throw invalidType("stream", ["ReadableStream", "WritableStream", "Stream"], stream);
    callback = bound(callback);
    let settle = (...args) => {
      settle = nothing;
      callback.apply(stream, args);
    };
    const settled = (...args) => settle(...args);

    const readable = options.readable ?? isReadableStream(stream);
    const writable = options.writable ?? isWritableStream(stream);
    const { _writableState: w, _readableState: r } = stream;
    let willClose = emitsClose(stream) && isReadableStream(stream) === readable && isWritableStream(stream) === writable;
    let written = writableFinished(stream, false);
    let read = readableFinished(stream, false);
    let closed = isClosed(stream);

    const onLegacyFinish = () => { if (!stream.writable) onFinish(); };
    const onFinish = () => {
      written = true;
      // A stream that was destroyed by hand may have closed already.
      if (stream.destroyed) willClose = false;
      if (willClose && (!stream.writable || readable)) return;
      if (!readable || read) settled();
    };
    const onEnd = () => {
      read = true;
      if (stream.destroyed) willClose = false;
      if (willClose && (!stream.readable || writable)) return;
      if (!writable || written) settled();
    };
    const onError = (error) => settled(error);
    const failure = () => {
      const error = writableErrored(stream) || readableErrored(stream);
      return error && typeof error !== "boolean" ? error : undefined;
    };
    const onClose = () => {
      closed = true;
      const error = failure();
      if (error) settled(error);
      else if (readable && !read && isReadableStream(stream, true) && !readableFinished(stream, false)) settled(errors.early());
      else if (writable && !written && !writableFinished(stream, false)) settled(errors.early());
      else settled();
    };
    const onClosed = () => {
      closed = true;
      const error = failure();
      if (error) settled(error);
      else settled();
    };
    const onRequest = () => stream.req.on("finish", onFinish);

    const listeners = [];
    const on = (name, listener) => {
      stream.on(name, listener);
      listeners.push([name, listener]);
    };
    if (isRequest(stream)) {
      on("complete", onFinish);
      if (!willClose) on("abort", onClose);
      if (stream.req) onRequest();
      else on("request", onRequest);
    } else if (writable && !w) {
      on("end", onLegacyFinish);
      on("close", onLegacyFinish);
    }
    if (!willClose && typeof stream.aborted === "boolean") on("aborted", onClose);
    on("end", onEnd);
    on("finish", onFinish);
    if (options.error !== false) on("error", onError);
    on("close", onClose);

    if (closed) nextTick(onClose);
    else if (w?.errorEmitted || r?.errorEmitted) {
      if (!willClose) nextTick(onClosed);
    } else if (!readable && (!willClose || isReadable(stream)) && (written || isWritable(stream) === false) && (w == null || w.pendingcb === undefined || w.pendingcb === 0)) nextTick(onClosed);
    else if (!writable && (!willClose || isWritable(stream)) && (read || isReadable(stream) === false)) nextTick(onClosed);
    else if (r && stream.req && stream.aborted) nextTick(onClosed);

    const cleanup = () => {
      settle = nothing;
      for (const [name, listener] of listeners) stream.removeListener(name, listener);
      if (stream.req) stream.req.removeListener("finish", onFinish);
    };
    const { signal } = options;
    if (signal && !closed) {
      const abort = () => {
        const end = settle;
        cleanup();
        end(aborted(signal));
      };
      if (signal.aborted) nextTick(abort);
      else {
        const listening = EventEmitter.addAbortListener(signal, abort);
        const end = settle;
        settle = (...args) => {
          listening[Symbol.dispose]();
          end(...args);
        };
      }
    }
    return cleanup;
  }

  const finished = eos;
  function webFinished(stream, { signal }, callback) {
    callback = bound(callback);
    let listening, isAborted = false;
    const abort = () => {
      isAborted = true;
      callback.call(stream, aborted(signal));
    };
    if (signal?.aborted) nextTick(abort);
    else if (signal) listening = EventEmitter.addAbortListener(signal, abort);
    const over = (error) => {
      if (isAborted) return;
      nextTick(() => {
        listening?.[Symbol.dispose]();
        callback.call(stream, error);
      });
    };
    natives.web.whenOver(stream).then(over, over);
    return nothing;
  }

  function addAbortSignal(signal, stream) {
    if (signal === null || typeof signal !== "object" || !("aborted" in signal)) throw invalidType("signal", "AbortSignal", signal);
    if (!isStream(stream) && !isWebReadable(stream) && !isWebWritable(stream)) throw invalidType("stream", ["ReadableStream", "WritableStream", "Stream"], stream);
    return listenToSignal(signal, stream);
  }
  function listenToSignal(signal, stream) {
    const isWeb = !isStream(stream);
    const abort = () => {
      const error = aborted(signal);
      if (isWeb) natives.web.fail(stream, error);
      else stream.destroy(error);
    };
    if (signal.aborted) abort();
    else {
      const listening = EventEmitter.addAbortListener(signal, abort);
      finished(stream, () => listening[Symbol.dispose]());
    }
    return stream;
  }

  // ---------- Sizes ----------
  let defaultBytes = 64 * 1024, defaultObjects = 16;
  const getDefaultHighWaterMark = (objectMode) => (objectMode ? defaultObjects : defaultBytes);
  function setDefaultHighWaterMark(objectMode, value) {
    wantInteger(value, "value", 0);
    if (objectMode) defaultObjects = value;
    else defaultBytes = value;
  }
  function sizeFrom(state, options, key, isDuplex) {
    const size = options.highWaterMark ?? (isDuplex ? options[key] : null);
    if (size == null) return getDefaultHighWaterMark(state.objectMode);
    if (!Number.isInteger(size) || size < 0) throw invalidValue(isDuplex ? `options.${key}` : "options.highWaterMark", size);
    return Math.floor(size);
  }
  const viewed = (view) => Buffer.from(view.buffer, view.byteOffset, view.byteLength);

  // ---------- Readable ----------
  class ReadableState {
    constructor(options, stream, isDuplex) {
      this.objectMode = !!(options && (options.objectMode || (isDuplex && options.readableObjectMode)));
      this.highWaterMark = options ? sizeFrom(this, options, "readableHighWaterMark", isDuplex) : getDefaultHighWaterMark(false);
      // What is before `bufferIndex` was read.
      this.buffer = [];
      this.bufferIndex = 0;
      this.length = 0;
      this.pipes = [];
      // `null` until somebody says how to read.
      this.flowing = null;
      this.paused = null;
      this.ended = false;
      this.endEmitted = false;
      this.reading = false;
      this.constructed = true;
      this.sync = true;
      this.needReadable = false;
      this.emittedReadable = false;
      this.readableListening = false;
      this.dataListening = false;
      this.resumeScheduled = false;
      this.errorEmitted = false;
      this.emitClose = !options || options.emitClose !== false;
      this.autoDestroy = !options || options.autoDestroy !== false;
      this.destroyed = false;
      this.errored = null;
      this.closed = false;
      this.closeEmitted = false;
      this.defaultEncoding = "utf8";
      const encoding = options?.defaultEncoding;
      if (encoding != null && encoding !== "utf8" && encoding !== "utf-8") {
        if (!Buffer.isEncoding(encoding)) throw errors.encoding(encoding);
        this.defaultEncoding = encoding;
      }
      this.awaitDrainWriters = null;
      this.multiAwaitDrain = false;
      this.readingMore = false;
      this.dataEmitted = false;
      this.decoder = null;
      this.encoding = null;
      if (options?.encoding) setDecoder(this, options.encoding);
    }
    get pipesCount() { return this.pipes.length; }
  }
  function setDecoder(state, encoding) {
    const { StringDecoder } = require("string_decoder");
    state.decoder = new StringDecoder(encoding);
    state.encoding = state.decoder.encoding;
  }

  function Readable(options) {
    if (!(this instanceof Readable)) return new Readable(options);
    this._events ??= { close: undefined, error: undefined, data: undefined, end: undefined, readable: undefined };
    this._readableState = new ReadableState(options, this, false);
    if (options) readableOptions(this, options);
    Stream.call(this, options);
    if (this._construct != null) construct(this, () => { if (this._readableState.needReadable) maybeReadMore(this, this._readableState); });
  }
  function readableOptions(stream, options) {
    if (typeof options.read === "function") stream._read = options.read;
    sharedOptions(stream, options);
  }
  function sharedOptions(stream, options) {
    if (typeof options.destroy === "function") stream._destroy = options.destroy;
    if (typeof options.construct === "function") stream._construct = options.construct;
    if (options.signal) addAbortSignal(options.signal, stream);
  }
  setPrototypeOf(Readable.prototype, Stream.prototype);
  setPrototypeOf(Readable, Stream);
  Readable.ReadableState = ReadableState;

  Readable.prototype.destroy = destroy;
  Readable.prototype._undestroy = undestroy;
  Readable.prototype._destroy = function (error, callback) { callback(error); };
  Readable.prototype[Symbol.for("nodejs.rejection")] = function (error) { this.destroy(error); };
  const disposer = (isOver) => async function () {
    let error;
    if (!this.destroyed) {
      error = isOver(this) ? null : aborted();
      this.destroy(error);
    }
    await new Promise((resolve, reject) => { finished(this, (failed) => (failed && failed !== error ? reject(failed) : resolve())); });
  };
  Readable.prototype[Symbol.asyncDispose] = disposer((stream) => stream.readableEnded);

  Readable.prototype.push = function (chunk, encoding) {
    const state = this._readableState;
    if (chunk === null) {
      state.reading = false;
      endOfInput(this, state);
      return false;
    }
    if (!state.objectMode) {
      if (typeof chunk === "string") {
        encoding ||= state.defaultEncoding;
        if (state.encoding !== encoding) {
          chunk = Buffer.from(chunk, encoding);
          encoding = "";
        }
      } else if (chunk instanceof Buffer) encoding = "";
      else if (isView(chunk)) {
        chunk = viewed(chunk);
        encoding = "";
      } else if (chunk !== undefined) {
        errorOrDestroy(this, errors.chunk(chunk));
        return false;
      }
      if (!chunk || chunk.length <= 0) {
        state.reading = false;
        maybeReadMore(this, state);
        return wantsMore(state);
      }
    }
    if (state.ended) {
      errorOrDestroy(this, fail(Error, "ERR_STREAM_PUSH_AFTER_EOF", "stream.push() after EOF"));
      return false;
    }
    if (state.destroyed || state.errored) return false;
    state.reading = false;
    if (state.decoder && !encoding) {
      chunk = state.decoder.write(chunk);
      if (!state.objectMode && chunk.length === 0) {
        maybeReadMore(this, state);
        return wantsMore(state);
      }
    }
    addChunk(this, state, chunk, false);
    return wantsMore(state);
  };
  Readable.prototype.unshift = function (chunk, encoding) {
    const state = this._readableState;
    if (chunk === null) {
      state.reading = false;
      endOfInput(this, state);
      return false;
    }
    if (!state.objectMode) {
      if (typeof chunk === "string") {
        encoding ||= state.defaultEncoding;
        if (state.encoding !== encoding) chunk = state.encoding ? Buffer.from(chunk, encoding).toString(state.encoding) : Buffer.from(chunk, encoding);
      } else if (isView(chunk)) {
        if (!(chunk instanceof Buffer)) chunk = viewed(chunk);
      } else if (chunk !== undefined) {
        errorOrDestroy(this, errors.chunk(chunk));
        return false;
      }
      if (!(chunk && chunk.length > 0)) return wantsMore(state);
    }
    if (state.endEmitted) errorOrDestroy(this, fail(Error, "ERR_STREAM_UNSHIFT_AFTER_END_EVENT", "stream.unshift() after end event"));
    else if (state.destroyed || state.errored) return false;
    else addChunk(this, state, chunk, true);
    return wantsMore(state);
  };
  const wantsMore = (state) => !state.ended && (state.length < state.highWaterMark || state.length === 0);

  function addChunk(stream, state, chunk, first) {
    if (state.flowing && state.length === 0 && !state.sync && state.dataListening) {
      if (state.multiAwaitDrain) state.awaitDrainWriters.clear();
      else state.awaitDrainWriters = null;
      state.dataEmitted = true;
      stream.emit("data", chunk);
    } else {
      state.length += state.objectMode ? 1 : chunk.length;
      if (!first) state.buffer.push(chunk);
      else if (state.bufferIndex > 0) state.buffer[--state.bufferIndex] = chunk;
      else state.buffer.unshift(chunk);
      if (state.needReadable) emitReadable(stream);
    }
    maybeReadMore(stream, state);
  }

  Readable.prototype.isPaused = function () {
    const state = this._readableState;
    return state.paused === true || state.flowing === false;
  };
  Readable.prototype.setEncoding = function (encoding) {
    const state = this._readableState;
    setDecoder(state, encoding);
    let content = "";
    for (const chunk of state.buffer.slice(state.bufferIndex)) content += state.decoder.write(chunk);
    state.buffer.length = 0;
    state.bufferIndex = 0;
    if (content !== "") state.buffer.push(content);
    state.length = content.length;
    return this;
  };

  const MAX_SIZE = 0x40000000;
  function grownSize(size) {
    if (size > MAX_SIZE) throw fail(RangeError, "ERR_OUT_OF_RANGE", `The value of "size" is out of range. It must be <= 1GiB. Received ${natives.inspect(size)}`);
    return 2 ** Math.ceil(Math.log2(size));
  }
  function readSize(size, state) {
    if (size <= 0 || (state.length === 0 && state.ended)) return 0;
    if (state.objectMode) return 1;
    if (Number.isNaN(size)) return state.flowing && state.length ? state.buffer[state.bufferIndex].length : state.length;
    if (size <= state.length) return size;
    return state.ended ? state.length : 0;
  }
  Readable.prototype.read = function (size) {
    if (size === undefined) size = NaN;
    else if (!Number.isInteger(size)) size = Number.parseInt(size, 10);
    const state = this._readableState;
    const asked = size;
    if (size > state.highWaterMark) state.highWaterMark = grownSize(size);
    if (size !== 0) state.emittedReadable = false;
    if (size === 0 && state.needReadable && ((state.highWaterMark !== 0 ? state.length >= state.highWaterMark : state.length > 0) || state.ended)) {
      if (state.length === 0 && state.ended) endReadable(this);
      else emitReadable(this);
      return null;
    }
    size = readSize(size, state);
    if (size === 0 && state.ended) {
      if (state.length === 0) endReadable(this);
      return null;
    }
    // Reads ahead even when there is enough for this call.
    const read = state.needReadable || state.length === 0 || state.length - size < state.highWaterMark;
    if (read && !state.ended && !state.reading && !state.destroyed && !state.errored && state.constructed) {
      state.reading = true;
      state.sync = true;
      if (state.length === 0) state.needReadable = true;
      try { this._read(state.highWaterMark); } catch (error) { errorOrDestroy(this, error); }
      state.sync = false;
      if (!state.reading) size = readSize(asked, state);
    }
    const chunk = size > 0 ? take(size, state) : null;
    if (chunk === null) {
      state.needReadable ||= state.length <= state.highWaterMark;
      size = 0;
    } else {
      state.length -= size;
      if (state.multiAwaitDrain) state.awaitDrainWriters.clear();
      else state.awaitDrainWriters = null;
    }
    if (state.length === 0) {
      if (!state.ended) state.needReadable = true;
      if (asked !== size && state.ended) endReadable(this);
    }
    if (chunk !== null && !state.errorEmitted && !state.closeEmitted) {
      state.dataEmitted = true;
      this.emit("data", chunk);
    }
    return chunk;
  };
  // The next `size` bytes, characters or objects.
  function take(size, state) {
    if (state.length === 0) return null;
    const { buffer } = state;
    let index = state.bufferIndex;
    let chunk;
    if (state.objectMode) {
      chunk = buffer[index];
      buffer[index++] = null;
    } else if (!size || size >= state.length) {
      if (state.decoder) {
        // Always text: a buffer given to `unshift` stays one until here.
        chunk = "";
        while (index < buffer.length) chunk += buffer[index++];
      } else if (buffer.length - index === 1) chunk = buffer[index];
      else chunk = Buffer.concat(index === 0 ? buffer : buffer.slice(index), state.length);
      index = buffer.length;
    } else if (size < buffer[index].length) {
      // Both strings and buffers have `slice`.
      chunk = buffer[index].slice(0, size);
      buffer[index] = buffer[index].slice(size);
    } else if (size === buffer[index].length) {
      chunk = buffer[index];
      buffer[index++] = null;
    } else {
      const parts = [];
      let left = size;
      while (left > 0) {
        const part = buffer[index];
        if (left < part.length) {
          parts.push(part.slice(0, left));
          buffer[index] = part.slice(left);
          break;
        }
        parts.push(part);
        buffer[index++] = null;
        left -= part.length;
      }
      chunk = state.decoder ? parts.join("") : Buffer.concat(parts, size);
    }
    if (index === buffer.length) {
      buffer.length = 0;
      state.bufferIndex = 0;
    } else if (index > 1024) {
      buffer.splice(0, index);
      state.bufferIndex = 0;
    } else state.bufferIndex = index;
    return chunk;
  }

  function endOfInput(stream, state) {
    if (state.ended) return;
    if (state.decoder) {
      const chunk = state.decoder.end();
      if (chunk?.length) {
        state.buffer.push(chunk);
        state.length += state.objectMode ? 1 : chunk.length;
      }
    }
    state.ended = true;
    if (state.sync) emitReadable(stream);
    else {
      state.needReadable = false;
      state.emittedReadable = true;
      emitReadableNow(stream);
    }
  }
  function emitReadable(stream) {
    const state = stream._readableState;
    state.needReadable = false;
    if (state.emittedReadable) return;
    state.emittedReadable = true;
    nextTick(emitReadableNow, stream);
  }
  function emitReadableNow(stream) {
    const state = stream._readableState;
    if (!state.destroyed && !state.errored && (state.length || state.ended)) {
      stream.emit("readable");
      state.emittedReadable = false;
    }
    state.needReadable ||= !state.flowing && !state.ended && state.length <= state.highWaterMark;
    flow(stream);
  }
  function maybeReadMore(stream, state) {
    if (state.readingMore || state.reading || !state.constructed) return;
    state.readingMore = true;
    nextTick(readMore, stream, state);
  }
  function readMore(stream, state) {
    while (!state.reading && !state.ended && (state.length < state.highWaterMark || (state.flowing && state.length === 0))) {
      const before = state.length;
      stream.read(0);
      if (before === state.length) break;
    }
    state.readingMore = false;
  }
  Readable.prototype._read = function () { throw errors.missing("_read()"); };

  Readable.prototype.pipe = function (dest, options) {
    const source = this;
    const state = this._readableState;
    if (state.pipes.length === 1 && !state.multiAwaitDrain) {
      state.multiAwaitDrain = true;
      state.awaitDrainWriters = new Set(state.awaitDrainWriters ? [state.awaitDrainWriters] : []);
    }
    state.pipes.push(dest);
    const ends = (!options || options.end !== false) && !dest._isStdio;
    const atEnd = ends ? onEnd : unpipe;
    if (state.endEmitted) nextTick(atEnd);
    else source.once("end", atEnd);
    dest.on("unpipe", onUnpipe);
    let onDrain;
    let clean = false;
    function onUnpipe(readable, info) {
      if (readable !== source || !info || info.hasUnpiped !== false) return;
      info.hasUnpiped = true;
      dest.removeListener("close", onClose);
      dest.removeListener("finish", onFinish);
      if (onDrain) dest.removeListener("drain", onDrain);
      dest.removeListener("error", onError);
      dest.removeListener("unpipe", onUnpipe);
      source.removeListener("end", onEnd);
      source.removeListener("end", unpipe);
      source.removeListener("data", onData);
      clean = true;
      // Others may wait for this one to drain.
      if (onDrain && state.awaitDrainWriters && (!dest._writableState || dest._writableState.needDrain)) onDrain();
    }
    function onEnd() { dest.end(); }
    function pause() {
      if (!clean) {
        if (state.pipes.length === 1 && state.pipes[0] === dest) {
          state.awaitDrainWriters = dest;
          state.multiAwaitDrain = false;
        } else if (state.pipes.length > 1 && state.pipes.includes(dest)) state.awaitDrainWriters.add(dest);
        source.pause();
      }
      if (!onDrain) {
        onDrain = () => {
          if (state.awaitDrainWriters === dest) state.awaitDrainWriters = null;
          else if (state.multiAwaitDrain) state.awaitDrainWriters.delete(dest);
          if ((!state.awaitDrainWriters || state.awaitDrainWriters.size === 0) && state.dataListening) source.resume();
        };
        dest.on("drain", onDrain);
      }
    }
    source.on("data", onData);
    function onData(chunk) { if (dest.write(chunk) === false) pause(); }
    function onError(error) {
      unpipe();
      dest.removeListener("error", onError);
      if (dest.listenerCount("error") !== 0) return;
      const other = dest._writableState || dest._readableState;
      if (other && !other.errorEmitted) errorOrDestroy(dest, error);
      else dest.emit("error", error);
    }
    dest.prependListener("error", onError);
    function onClose() {
      dest.removeListener("finish", onFinish);
      unpipe();
    }
    dest.once("close", onClose);
    function onFinish() {
      dest.removeListener("close", onClose);
      unpipe();
    }
    dest.once("finish", onFinish);
    function unpipe() { source.unpipe(dest); }
    dest.emit("pipe", source);
    if (dest.writableNeedDrain === true) pause();
    else if (!state.flowing) source.resume();
    return dest;
  };
  Readable.prototype.unpipe = function (dest) {
    const state = this._readableState;
    if (state.pipes.length === 0) return this;
    if (!dest) {
      const { pipes } = state;
      state.pipes = [];
      this.pause();
      for (const pipe of pipes) pipe.emit("unpipe", this, { hasUnpiped: false });
      return this;
    }
    const index = state.pipes.indexOf(dest);
    if (index === -1) return this;
    state.pipes.splice(index, 1);
    if (state.pipes.length === 0) this.pause();
    dest.emit("unpipe", this, { hasUnpiped: false });
    return this;
  };

  Readable.prototype.on = function (name, listener) {
    const result = Stream.prototype.on.call(this, name, listener);
    const state = this._readableState;
    if (name === "data") {
      state.dataListening = true;
      state.readableListening ||= this.listenerCount("readable") > 0;
      if (state.flowing !== false) this.resume();
    } else if (name === "readable" && !state.endEmitted && !state.readableListening) {
      state.readableListening = true;
      state.needReadable = true;
      state.flowing = false;
      state.emittedReadable = false;
      if (state.length) emitReadable(this);
      else if (!state.reading) nextTick(readNothing, this);
    }
    return result;
  };
  Readable.prototype.addListener = Readable.prototype.on;
  const readNothing = (stream) => { stream.read(0); };
  Readable.prototype.removeListener = function (name, listener) {
    const result = Stream.prototype.removeListener.call(this, name, listener);
    if (name === "readable") nextTick(updateListening, this);
    else if (name === "data" && this.listenerCount("data") === 0) this._readableState.dataListening = false;
    return result;
  };
  Readable.prototype.off = Readable.prototype.removeListener;
  Readable.prototype.removeAllListeners = function (name) {
    const result = Stream.prototype.removeAllListeners.apply(this, arguments);
    if (name === "readable" || name === undefined) nextTick(updateListening, this);
    return result;
  };
  function updateListening(stream) {
    const state = stream._readableState;
    state.readableListening = stream.listenerCount("readable") > 0;
    if (state.resumeScheduled && state.paused === false) state.flowing = true;
    else if (state.dataListening) stream.resume();
    else if (!state.readableListening) state.flowing = null;
  }
  Readable.prototype.resume = function () {
    const state = this._readableState;
    if (!state.flowing) {
      // Those who listen for `readable` read by themselves.
      state.flowing = !state.readableListening;
      if (!state.resumeScheduled) {
        state.resumeScheduled = true;
        nextTick(resumeNow, this, state);
      }
    }
    state.paused = false;
    return this;
  };
  function resumeNow(stream, state) {
    if (!state.reading) stream.read(0);
    state.resumeScheduled = false;
    stream.emit("resume");
    flow(stream);
    if (state.flowing && !state.reading) stream.read(0);
  }
  Readable.prototype.pause = function () {
    const state = this._readableState;
    if (state.flowing !== false) {
      state.flowing = false;
      this.emit("pause");
    }
    state.paused = true;
    return this;
  };
  function flow(stream) {
    const state = stream._readableState;
    while (state.flowing && stream.read() !== null);
  }

  // Reads from a stream that only has the methods of the oldest class.
  Readable.prototype.wrap = function (stream) {
    let paused = false;
    stream.on("data", (chunk) => {
      if (!this.push(chunk) && stream.pause) {
        paused = true;
        stream.pause();
      }
    });
    stream.on("end", () => { this.push(null); });
    stream.on("error", (error) => { errorOrDestroy(this, error); });
    stream.on("close", () => { this.destroy(); });
    stream.on("destroy", () => { this.destroy(); });
    this._read = () => {
      if (paused && stream.resume) {
        paused = false;
        stream.resume();
      }
    };
    for (const key of Object.keys(stream)) if (this[key] === undefined && typeof stream[key] === "function") this[key] = stream[key].bind(stream);
    return this;
  };

  Readable.prototype[Symbol.asyncIterator] = function () { return iterate(this); };
  Readable.prototype.iterator = function (options) {
    if (options !== undefined) wantObject(options, "options");
    return iterate(this, options);
  };
  function iterate(stream, options) {
    if (typeof stream.read !== "function") stream = Readable.wrap(stream, { objectMode: true });
    const iterator = chunks(stream, options);
    iterator.stream = stream;
    return iterator;
  }
  async function* chunks(stream, options) {
    let wake = nothing;
    // Called as a listener, and by a promise that waits.
    function next(resolve) {
      if (this === stream) {
        wake();
        wake = nothing;
      } else wake = resolve;
    }
    stream.on("readable", next);
    let error;
    const cleanup = finished(stream, { writable: false }, (failed) => {
      error = failed ? both(error, failed) : null;
      wake();
      wake = nothing;
    });
    try {
      while (true) {
        const chunk = stream.destroyed ? null : stream.read();
        if (chunk !== null) yield chunk;
        else if (error) throw error;
        else if (error === null) return;
        else await new Promise(next);
      }
    } catch (thrown) {
      error = both(error, thrown);
      throw error;
    } finally {
      if ((error || options?.destroyOnReturn !== false) && (error === undefined || stream._readableState.autoDestroy)) destroyAny(stream, null);
      else {
        stream.off("readable", next);
        cleanup();
      }
    }
  }

  const get = (read) => ({ enumerable: false, configurable: true, get: read });
  defineProperties(Readable.prototype, {
    readable: {
      get() {
        const state = this._readableState;
        return !!state && state.readable !== false && !state.destroyed && !state.errorEmitted && !state.endEmitted;
      },
      set(value) { if (this._readableState) this._readableState.readable = !!value; },
    },
    readableDidRead: get(function () { return this._readableState.dataEmitted; }),
    readableAborted: get(function () {
      const state = this._readableState;
      return !!(state.readable !== false && (state.destroyed || state.errored) && !state.endEmitted);
    }),
    readableHighWaterMark: get(function () { return this._readableState.highWaterMark; }),
    readableBuffer: get(function () { return this._readableState?.buffer; }),
    readableFlowing: {
      get() { return this._readableState.flowing; },
      set(value) { if (this._readableState) this._readableState.flowing = value; },
    },
    readableLength: get(function () { return this._readableState.length; }),
    readableObjectMode: get(function () { return this._readableState ? this._readableState.objectMode : false; }),
    readableEncoding: get(function () { return this._readableState ? this._readableState.encoding : null; }),
    errored: get(function () { return this._readableState ? this._readableState.errored : null; }),
    closed: get(function () { return this._readableState ? this._readableState.closed : false; }),
    destroyed: {
      get() { return this._readableState ? this._readableState.destroyed : false; },
      set(value) { if (this._readableState) this._readableState.destroyed = value; },
    },
    readableEnded: get(function () { return this._readableState ? this._readableState.endEmitted : false; }),
  });
  Readable._fromList = take;

  function endReadable(stream) {
    const state = stream._readableState;
    if (state.endEmitted) return;
    state.ended = true;
    nextTick(endReadableNow, state, stream);
  }
  function endReadableNow(state, stream) {
    if (state.errored || state.closeEmitted || state.endEmitted || state.length !== 0) return;
    state.endEmitted = true;
    stream.emit("end");
    if (stream.writable && stream.allowHalfOpen === false) {
      nextTick(() => { if (stream.writable && !stream.writableEnded && !stream.destroyed) stream.end(); });
    } else if (state.autoDestroy) {
      const w = stream._writableState;
      if (!w || (w.autoDestroy && (w.finished || w.writable === false))) stream.destroy();
    }
  }

  Readable.from = (iterable, options) => tools().from(Readable, iterable, options);
  Readable.wrap = (source, options) => new Readable({
    objectMode: source.readableObjectMode ?? source.objectMode ?? true,
    ...options,
    destroy(error, callback) {
      destroyAny(source, error);
      callback(error);
    },
  }).wrap(source);
  for (const [name, length] of Object.entries({ drop: 1, filter: 2, flatMap: 2, map: 2, take: 1, compose: 2, every: 1, forEach: 2, reduce: 3, toArray: 1, some: 1, find: 2 })) {
    const method = { [name](...args) { return tools().operators[name].apply(this, args); } }[name];
    Object.defineProperty(method, "length", { value: length, configurable: true });
    Object.defineProperty(Readable.prototype, name, { value: method, enumerable: name === "compose", writable: true, configurable: true });
  }

  // ---------- Writable ----------
  const kOnFinished = Symbol("kOnFinished");
  class WritableState {
    constructor(options, stream, isDuplex) {
      this.objectMode = !!(options && (options.objectMode || (isDuplex && options.writableObjectMode)));
      this.highWaterMark = options ? sizeFrom(this, options, "writableHighWaterMark", isDuplex) : getDefaultHighWaterMark(false);
      this.finalCalled = false;
      this.needDrain = false;
      this.ending = false;
      this.ended = false;
      this.finished = false;
      this.destroyed = false;
      this.decodeStrings = options?.decodeStrings !== false;
      this.defaultEncoding = "utf8";
      const encoding = options?.defaultEncoding;
      if (encoding && encoding !== "utf8" && encoding !== "utf-8") {
        if (!Buffer.isEncoding(encoding)) throw errors.encoding(encoding);
        this.defaultEncoding = encoding;
      }
      this.length = 0;
      this.writing = false;
      this.corked = 0;
      this.sync = true;
      this.bufferProcessing = false;
      this.onwrite = (error) => onWrite(stream, error);
      this.writecb = null;
      this.writelen = 0;
      this.afterWritePending = false;
      this.afterWriteTickInfo = null;
      emptyBuffer(this);
      // Callbacks that have not been called; `finish` waits for them.
      this.pendingcb = 0;
      this.constructed = true;
      this.prefinished = false;
      this.errorEmitted = false;
      this.emitClose = !options || options.emitClose !== false;
      this.autoDestroy = !options || options.autoDestroy !== false;
      this.errored = null;
      this.closed = false;
      this.closeEmitted = false;
      this[kOnFinished] = [];
    }
    getBuffer() { return this.buffered.slice(this.bufferedIndex); }
    get bufferedRequestCount() { return this.buffered.length - this.bufferedIndex; }
  }
  function emptyBuffer(state) {
    state.buffered = [];
    state.bufferedIndex = 0;
    state.allBuffers = true;
    state.allNoop = true;
  }

  const isInstance = Function.prototype[Symbol.hasInstance];
  function Writable(options) {
    if (!(this instanceof Duplex) && !isInstance.call(Writable, this)) return new Writable(options);
    this._events ??= { close: undefined, error: undefined, prefinish: undefined, finish: undefined, drain: undefined };
    this._writableState = new WritableState(options, this, false);
    if (options) {
      writableOptions(this, options);
      sharedOptions(this, options);
    }
    Stream.call(this, options);
    if (this._construct != null) construct(this, () => startWriting(this));
  }
  function startWriting(stream) {
    const state = stream._writableState;
    if (!state.writing) clearBuffer(stream, state);
    finishMaybe(stream, state);
  }
  function writableOptions(stream, options) {
    if (typeof options.write === "function") stream._write = options.write;
    if (typeof options.writev === "function") stream._writev = options.writev;
    if (typeof options.final === "function") stream._final = options.final;
  }
  setPrototypeOf(Writable.prototype, Stream.prototype);
  setPrototypeOf(Writable, Stream);
  Writable.WritableState = WritableState;
  // A `Duplex` is a `Writable` too, though only one class can be the one it extends.
  Object.defineProperty(Writable, Symbol.hasInstance, {
    value(object) {
      if (isInstance.call(this, object)) return true;
      return this === Writable && !!object && object._writableState instanceof WritableState;
    },
  });
  Writable.prototype.pipe = function () { errorOrDestroy(this, fail(Error, "ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable")); };

  // Writes, or returns the error that says why not.
  function write(stream, chunk, encoding, callback) {
    const state = stream._writableState;
    if (typeof callback !== "function") callback = nothing;
    if (chunk === null) throw errors.nulls();
    if (!state.objectMode) {
      if (!encoding) encoding = state.defaultEncoding;
      else if (encoding !== "buffer" && !Buffer.isEncoding(encoding)) throw errors.encoding(encoding);
      if (typeof chunk === "string") {
        if (state.decodeStrings) {
          chunk = Buffer.from(chunk, encoding);
          encoding = "buffer";
        }
      } else if (chunk instanceof Buffer) encoding = "buffer";
      else if (isView(chunk)) {
        chunk = viewed(chunk);
        encoding = "buffer";
      } else throw errors.chunk(chunk);
    }
    const error = state.ending ? fail(Error, "ERR_STREAM_WRITE_AFTER_END", "write after end") : state.destroyed ? errors.destroyed("write") : undefined;
    if (error) {
      nextTick(callback, error);
      errorOrDestroy(stream, error, true);
      return error;
    }
    state.pendingcb++;
    const length = state.objectMode ? 1 : chunk.length;
    state.length += length;
    if (state.writing || state.corked || state.errored || !state.constructed) {
      state.buffered.push({ chunk, encoding, callback });
      if (encoding !== "buffer") state.allBuffers = false;
      if (callback !== nothing) state.allNoop = false;
    } else {
      state.writelen = length;
      state.writecb = callback;
      state.writing = true;
      state.sync = true;
      stream._write(chunk, encoding, state.onwrite);
      state.sync = false;
    }
    const room = state.length < state.highWaterMark || state.length === 0;
    if (!room) state.needDrain = true;
    return room && !state.errored && !state.destroyed;
  }
  Writable.prototype.write = function (chunk, encoding, callback) {
    if (typeof encoding === "function") {
      callback = encoding;
      encoding = null;
    }
    return write(this, chunk, encoding, callback) === true;
  };
  Writable.prototype.cork = function () { this._writableState.corked++; };
  Writable.prototype.uncork = function () {
    const state = this._writableState;
    if (!state.corked) return;
    state.corked--;
    if (!state.writing) clearBuffer(this, state);
  };
  Writable.prototype.setDefaultEncoding = function (encoding) {
    if (typeof encoding === "string") encoding = encoding.toLowerCase();
    if (!Buffer.isEncoding(encoding)) throw errors.encoding(encoding);
    this._writableState.defaultEncoding = encoding;
    return this;
  };

  function onWriteError(stream, state, error, callback) {
    --state.pendingcb;
    callback(error);
    // What waits cannot be written any more.
    errorBuffer(state);
    errorOrDestroy(stream, error);
  }
  function onWrite(stream, error) {
    const state = stream._writableState;
    const { sync, writecb: callback } = state;
    if (typeof callback !== "function") {
      errorOrDestroy(stream, errors.twice());
      return;
    }
    state.writing = false;
    state.writecb = null;
    state.length -= state.writelen;
    state.writelen = 0;
    if (error) {
      markErrored(error, state, stream._readableState);
      if (sync) nextTick(onWriteError, stream, state, error, callback);
      else onWriteError(stream, state, error, callback);
      return;
    }
    if (state.buffered.length > state.bufferedIndex) clearBuffer(stream, state);
    if (!sync) {
      afterWrite(stream, state, 1, callback);
      return;
    }
    // Nobody waits for this one.
    if (callback === nothing) {
      if (!state.afterWritePending && (state.objectMode || (state.needDrain && state.length === 0))) {
        state.afterWritePending = true;
        nextTick(afterWrite, stream, state, 1, callback);
      } else {
        state.pendingcb--;
        if (state.ending) finishMaybe(stream, state, true);
      }
      return;
    }
    // Writes in a row with the same callback share a tick.
    const info = state.afterWriteTickInfo;
    if (info !== null && info.callback === callback) info.count++;
    else {
      state.afterWritePending = true;
      state.afterWriteTickInfo = { count: 1, callback };
      nextTick(afterWriteTick, stream, state, state.afterWriteTickInfo);
    }
  }
  function afterWriteTick(stream, state, info) {
    state.afterWriteTickInfo = null;
    afterWrite(stream, state, info.count, info.callback);
  }
  function afterWrite(stream, state, count, callback) {
    state.afterWritePending = false;
    if (!state.ending && !state.destroyed && state.length === 0 && state.needDrain) {
      state.needDrain = false;
      stream.emit("drain");
    }
    while (count-- > 0) {
      state.pendingcb--;
      callback(null);
    }
    if (state.destroyed) errorBuffer(state);
    if (state.ending) finishMaybe(stream, state, true);
  }
  function errorBuffer(state) {
    if (state.writing) return;
    for (let i = state.bufferedIndex; i < state.buffered.length; i++) {
      const { chunk, callback } = state.buffered[i];
      state.length -= state.objectMode ? 1 : chunk.length;
      callback(state.errored ?? errors.destroyed("write"));
    }
    settleFinish(state, state.errored ?? errors.destroyed("end"));
    emptyBuffer(state);
  }
  function clearBuffer(stream, state) {
    if (state.corked || state.bufferProcessing || state.destroyed || !state.constructed) return;
    const { buffered, objectMode } = state;
    let index = state.bufferedIndex;
    const count = buffered.length - index;
    if (count === 0) return;
    state.bufferProcessing = true;
    const send = (method, length, args, callback) => {
      state.writelen = length;
      state.writecb = callback;
      state.writing = true;
      state.sync = true;
      if (state.destroyed) state.onwrite(errors.destroyed("write"));
      else stream[method](...args, state.onwrite);
      state.sync = false;
    };
    if (count > 1 && stream._writev) {
      state.pendingcb -= count - 1;
      const first = index;
      const callback = state.allNoop ? nothing : (error) => { for (let n = first; n < buffered.length; n++) buffered[n].callback(error); };
      const chunks = state.allNoop && index === 0 ? buffered : buffered.slice(index);
      chunks.allBuffers = state.allBuffers;
      send("_writev", state.length, [chunks], callback);
      emptyBuffer(state);
    } else {
      do {
        const { chunk, encoding, callback } = buffered[index];
        buffered[index++] = null;
        send("_write", objectMode ? 1 : chunk.length, [chunk, encoding], callback);
      } while (index < buffered.length && !state.writing);
      if (index === buffered.length) emptyBuffer(state);
      else if (index > 256) {
        buffered.splice(0, index);
        state.bufferedIndex = 0;
      } else state.bufferedIndex = index;
    }
    state.bufferProcessing = false;
  }
  Writable.prototype._write = function (chunk, encoding, callback) {
    if (!this._writev) throw errors.missing("_write()");
    this._writev([{ chunk, encoding }], callback);
  };
  Writable.prototype._writev = null;

  Writable.prototype.end = function (chunk, encoding, callback) {
    const state = this._writableState;
    if (typeof chunk === "function") {
      callback = chunk;
      chunk = null;
      encoding = null;
    } else if (typeof encoding === "function") {
      callback = encoding;
      encoding = null;
    }
    let error;
    if (chunk !== undefined && chunk !== null) {
      const written = write(this, chunk, encoding);
      if (written instanceof Error) error = written;
    }
    if (state.corked) {
      state.corked = 1;
      this.uncork();
    }
    if (error) {
      // Nothing more to say.
    } else if (!state.errored && !state.ending) {
      state.ending = true;
      finishMaybe(this, state, true);
      state.ended = true;
    } else if (state.finished) error = errors.finished("end");
    else if (state.destroyed) error = errors.destroyed("end");
    if (typeof callback === "function") {
      if (error) nextTick(callback, error);
      else if (state.errored) nextTick(callback, state.errored);
      else if (state.finished) nextTick(callback, null);
      else state[kOnFinished].push(callback);
    }
    return this;
  };
  const canFinish = (state) => state.ending && !state.destroyed && state.constructed && state.length === 0 && !state.errored
    && state.buffered.length === 0 && !state.finished && !state.writing && !state.errorEmitted && !state.closeEmitted;
  function settleFinish(state, error) {
    const callbacks = state[kOnFinished];
    state[kOnFinished] = [];
    for (const callback of callbacks) callback(error);
  }
  function callFinal(stream, state) {
    const done = (error) => {
      if (state.prefinished) {
        errorOrDestroy(stream, error ?? errors.twice());
        return;
      }
      state.pendingcb--;
      if (error) {
        settleFinish(state, error);
        errorOrDestroy(stream, error, state.sync);
      } else if (canFinish(state)) {
        state.prefinished = true;
        stream.emit("prefinish");
        // Whoever reads the rest gets a turn first.
        state.pendingcb++;
        nextTick(finish, stream, state);
      }
    };
    state.sync = true;
    state.pendingcb++;
    try { stream._final(done); } catch (error) { done(error); }
    state.sync = false;
  }
  function finishMaybe(stream, state, later) {
    if (!canFinish(state)) return;
    if (!state.prefinished && !state.finalCalled) {
      if (typeof stream._final === "function" && !state.destroyed) {
        state.finalCalled = true;
        callFinal(stream, state);
      } else {
        state.prefinished = true;
        stream.emit("prefinish");
      }
    }
    if (state.pendingcb !== 0) return;
    if (later) {
      state.pendingcb++;
      nextTick(() => {
        if (canFinish(state)) finish(stream, state);
        else state.pendingcb--;
      });
    } else if (canFinish(state)) {
      state.pendingcb++;
      finish(stream, state);
    }
  }
  function finish(stream, state) {
    state.pendingcb--;
    state.finished = true;
    settleFinish(state, null);
    stream.emit("finish");
    if (!state.autoDestroy) return;
    const r = stream._readableState;
    if (!r || (r.autoDestroy && (r.endEmitted || r.readable === false))) stream.destroy();
  }

  defineProperties(Writable.prototype, {
    closed: get(function () { return this._writableState ? this._writableState.closed : false; }),
    destroyed: {
      get() { return this._writableState ? this._writableState.destroyed : false; },
      set(value) { if (this._writableState) this._writableState.destroyed = value; },
    },
    writable: {
      get() {
        const state = this._writableState;
        return !!state && state.writable !== false && !state.destroyed && !state.errored && !state.ending && !state.ended;
      },
      set(value) { if (this._writableState) this._writableState.writable = !!value; },
    },
    writableFinished: get(function () { return this._writableState ? this._writableState.finished : false; }),
    writableObjectMode: get(function () { return this._writableState ? this._writableState.objectMode : false; }),
    writableBuffer: get(function () { return this._writableState?.getBuffer(); }),
    writableEnded: get(function () { return this._writableState ? this._writableState.ending : false; }),
    writableNeedDrain: get(function () {
      const state = this._writableState;
      return state ? !state.destroyed && !state.ending && state.needDrain : false;
    }),
    writableHighWaterMark: get(function () { return this._writableState?.highWaterMark; }),
    writableCorked: get(function () { return this._writableState ? this._writableState.corked : 0; }),
    writableLength: get(function () { return this._writableState?.length; }),
    errored: get(function () { return this._writableState ? this._writableState.errored : null; }),
    writableAborted: get(function () {
      const state = this._writableState;
      return !!(state.writable !== false && (state.destroyed || state.errored) && !state.finished);
    }),
  });
  Writable.prototype.destroy = function (error, callback) {
    const state = this._writableState;
    if (!state.destroyed && (state.bufferedIndex < state.buffered.length || state[kOnFinished].length > 0)) nextTick(errorBuffer, state);
    destroy.call(this, error, callback);
    return this;
  };
  Writable.prototype._undestroy = undestroy;
  Writable.prototype._destroy = function (error, callback) { callback(error); };
  Writable.prototype[Symbol.for("nodejs.rejection")] = function (error) { this.destroy(error); };
  Writable.prototype[Symbol.asyncDispose] = disposer((stream) => stream.writableFinished);

  // ---------- Duplex ----------
  function Duplex(options) {
    if (!(this instanceof Duplex)) return new Duplex(options);
    this._events ??= { close: undefined, error: undefined, prefinish: undefined, finish: undefined, drain: undefined, data: undefined, end: undefined, readable: undefined };
    this._readableState = new ReadableState(options, this, true);
    this._writableState = new WritableState(options, this, true);
    this.allowHalfOpen = true;
    if (options) {
      this.allowHalfOpen = options.allowHalfOpen !== false;
      if (options.readable === false) Object.assign(this._readableState, { readable: false, ended: true, endEmitted: true });
      if (options.writable === false) Object.assign(this._writableState, { writable: false, ending: true, ended: true, finished: true });
      writableOptions(this, options);
      readableOptions(this, options);
    }
    Stream.call(this, options);
    if (this._construct != null) {
      construct(this, () => {
        if (this._readableState.needReadable) maybeReadMore(this, this._readableState);
        startWriting(this);
      });
    }
  }
  setPrototypeOf(Duplex.prototype, Readable.prototype);
  setPrototypeOf(Duplex, Readable);
  for (const key of ["write", "cork", "uncork", "setDefaultEncoding", "_write", "_writev", "end", "destroy"]) Duplex.prototype[key] = Writable.prototype[key];
  for (const key of ["writable", "writableHighWaterMark", "writableObjectMode", "writableBuffer", "writableLength", "writableFinished", "writableCorked", "writableEnded", "writableNeedDrain"]) {
    Object.defineProperty(Duplex.prototype, key, Object.getOwnPropertyDescriptor(Writable.prototype, key));
  }
  Object.defineProperty(Duplex.prototype, "destroyed", {
    configurable: true,
    get() { return this._readableState !== undefined && this._writableState !== undefined && this._readableState.destroyed && this._writableState.destroyed; },
    set(value) {
      if (!this._readableState || !this._writableState) return;
      this._readableState.destroyed = value;
      this._writableState.destroyed = value;
    },
  });
  Duplex.from = (body) => tools().duplexFrom(body, "body");

  // ---------- Transform ----------
  const kCallback = Symbol("kCallback");
  function Transform(options) {
    if (!(this instanceof Transform)) return new Transform(options);
    // Without room to read there is none to write ahead either.
    if (options && (options.highWaterMark ?? options.readableHighWaterMark) === 0) {
      options = { ...options, highWaterMark: null, readableHighWaterMark: 0, writableHighWaterMark: options.writableHighWaterMark || 0 };
    }
    Duplex.call(this, options);
    // `_read` is called before anything is written, and that is no reason to say `readable`.
    this._readableState.sync = false;
    this[kCallback] = null;
    if (options) {
      if (typeof options.transform === "function") this._transform = options.transform;
      if (typeof options.flush === "function") this._flush = options.flush;
    }
    this.on("prefinish", prefinish);
  }
  setPrototypeOf(Transform.prototype, Duplex.prototype);
  setPrototypeOf(Transform, Duplex);
  function final(callback) {
    if (typeof this._flush !== "function" || this.destroyed) {
      this.push(null);
      if (callback) callback();
      return;
    }
    this._flush((error, data) => {
      if (error) {
        if (callback) callback(error);
        else this.destroy(error);
        return;
      }
      if (data != null) this.push(data);
      this.push(null);
      if (callback) callback();
    });
  }
  // For classes with a `_final` of their own.
  function prefinish() { if (this._final !== final) final.call(this); }
  Transform.prototype._final = final;
  Transform.prototype._transform = function () { throw errors.missing("_transform()"); };
  Transform.prototype._write = function (chunk, encoding, callback) {
    const { _readableState: r, _writableState: w } = this;
    const before = r.length;
    this._transform(chunk, encoding, (error, value) => {
      if (error) {
        callback(error);
        return;
      }
      if (value != null) this.push(value);
      if (r.ended) nextTick(callback);
      else if (w.ended || before === r.length || r.length < r.highWaterMark) callback();
      else this[kCallback] = callback;
    });
  };
  Transform.prototype._read = function () {
    if (!this[kCallback]) return;
    const callback = this[kCallback];
    this[kCallback] = null;
    callback();
  };

  function PassThrough(options) {
    if (!(this instanceof PassThrough)) return new PassThrough(options);
    Transform.call(this, options);
  }
  setPrototypeOf(PassThrough.prototype, Transform.prototype);
  setPrototypeOf(PassThrough, Transform);
  PassThrough.prototype._transform = function (chunk, encoding, callback) { callback(null, chunk); };

  const adapters = () => require("internal/web-adapters");
  Readable.fromWeb = function (readableStream, options) { return adapters().readableFromWeb(readableStream, options); };
  Readable.toWeb = function (streamReadable, options) { return adapters().readableToWeb(streamReadable, options); };
  Writable.fromWeb = function (writableStream, options) { return adapters().writableFromWeb(writableStream, options); };
  Writable.toWeb = function (streamWritable) { return adapters().writableToWeb(streamWritable); };
  Duplex.fromWeb = function (pair, options) { return adapters().duplexFromWeb(pair, options); };
  Duplex.toWeb = function (duplex, options) { return adapters().duplexToWeb(duplex, options); };

  return {
    Stream, Readable, Writable, Duplex, Transform, PassThrough,
    finished, addAbortSignal, listenToSignal, destroyAny, errorOrDestroy, getDefaultHighWaterMark, setDefaultHighWaterMark, iterate, errors, both,
    isObject, isStream, isReadableStream, isWritableStream, isDuplexStream, isDestroyed, isFinished, isReadable, isWritable, isDisturbed, isErrored, readableFinished, writableEnded,
    isWeb, isWebReadable, isWebWritable, isWebTransform,
  };
})
