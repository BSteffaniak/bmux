// What Node's `stream` has besides its classes: `pipeline`, `compose`, streams made from other
// things, and the methods of `Readable` that work on every chunk.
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
  const { fail, described, invalidType, invalidValue, outOfRange, aborted, wantFunction, wantSignal, wantInteger, wantObject } = require("internal/errors");
  const streams = require("internal/streams");
  const { Readable, Writable, Duplex, PassThrough, finished, destroyAny, errors, both, isStream, isReadableStream, isWritableStream, isDuplexStream, isReadable, isWritable, isDestroyed, readableFinished, isWeb, isWebReadable, isWebWritable, isWebTransform } = streams;
  const { nextTick } = process;

  const isIterable = (value, onlyAsync) => {
    if (value == null) return false;
    if (typeof value[Symbol.asyncIterator] === "function") return true;
    return onlyAsync !== true && typeof value[Symbol.iterator] === "function";
  };
  const badReturn = (expected, name, value) => fail(TypeError, "ERR_INVALID_RETURN_VALUE", `Expected ${expected} to be returned from the "${name}" function but got ${described(value)}.`);

  // ---------- Readable.from ----------
  function from(Class, iterable, options) {
    if (typeof iterable === "string" || iterable instanceof Buffer) {
      return new Class({
        objectMode: true,
        ...options,
        read() {
          this.push(iterable);
          this.push(null);
        },
      });
    }
    const isAsync = !!iterable?.[Symbol.asyncIterator];
    if (!isIterable(iterable)) throw invalidType("iterable", ["Iterable"], iterable);
    const iterator = isAsync ? iterable[Symbol.asyncIterator]() : iterable[Symbol.iterator]();
    const readable = new Class({ objectMode: true, highWaterMark: 1, ...options });
    let reading = false;
    readable._read = function () {
      if (reading) return;
      reading = true;
      next();
    };
    readable._destroy = function (error, callback) {
      close(error).then(() => nextTick(callback, error), (failed) => nextTick(callback, failed || error));
    };
    async function close(error) {
      if (error !== undefined && error !== null && typeof iterator.throw === "function") {
        const { value, done } = await iterator.throw(error);
        await value;
        if (done) return;
      }
      if (typeof iterator.return === "function") {
        const { value } = await iterator.return();
        await value;
      }
    }
    async function next() {
      while (true) {
        try {
          const { value, done } = isAsync ? await iterator.next() : iterator.next();
          if (done) readable.push(null);
          else {
            const chunk = value && typeof value.then === "function" ? await value : value;
            if (chunk === null) {
              reading = false;
              throw errors.nulls();
            }
            if (readable.push(chunk)) continue;
            reading = false;
          }
        } catch (error) { readable.destroy(error); }
        break;
      }
    }
    return readable;
  }

  // ---------- pipeline ----------
  // Where to read what a transform stream of the web makes.
  const readSide = (stream) => (isWebTransform(stream) ? stream.readable : stream);
  // Streams of the web as Node's.
  function asNodes(stream) {
    if (isWebReadable(stream)) return Readable.fromWeb(stream, { objectMode: true });
    if (isWebWritable(stream)) return Writable.fromWeb(stream, { objectMode: true });
    return isWebTransform(stream) ? Duplex.fromWeb(stream, { objectMode: true }) : stream;
  }
  function destroyer(stream, readable, writable) {
    let over = false;
    stream.on("close", () => { over = true; });
    const cleanup = finished(stream, { readable, writable }, (error) => { over = !error; });
    return {
      cleanup,
      destroy(error) {
        if (over) return;
        over = true;
        destroyAny(stream, error || errors.destroyed("pipe"));
      },
    };
  }
  function pipeline(...list) {
    const callback = list.pop();
    wantFunction(callback, "streams[stream.length - 1]");
    let called = false;
    return run(list, (...args) => {
      if (called) return;
      called = true;
      Reflect.apply(callback, undefined, args);
    });
  }
  function run(list, callback, options) {
    if (list.length === 1 && Array.isArray(list[0])) [list] = list;
    if (list.length < 2) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "streams" argument must be specified');
    const controller = new AbortController();
    const { signal } = controller;
    const outer = options?.signal;
    // Listeners for errors stay on the last stream only while the pipeline runs.
    const atEnd = [];
    wantSignal(outer, "options.signal");
    const abort = () => settle(aborted(outer), false);
    const listening = outer ? EventEmitter.addAbortListener(outer, abort) : undefined;
    let error, value;
    const destroys = [];
    let running = 0;
    const finish = (failed) => settle(failed, --running === 0);
    const failOnly = (failed) => settle(failed, false);
    function settle(failed, last) {
      if (failed && (!error || error.code === "ERR_STREAM_PREMATURE_CLOSE" || error.name === "AbortError")) error = failed;
      if (!error && !last) return;
      while (destroys.length > 0) destroys.shift()(error);
      listening?.[Symbol.dispose]();
      controller.abort();
      if (!last) return;
      if (!error) for (const cleanup of atEnd) cleanup();
      nextTick(callback, error, value);
    }

    let result;
    for (let i = 0; i < list.length; i++) {
      const stream = list[i];
      const reading = i < list.length - 1;
      const writing = i > 0;
      const end = reading || options?.end !== false;
      const last = !reading;
      if (isStream(stream)) {
        if (end) destroys.push(destroyer(stream, reading, writing).destroy);
        // One that is not listened to would end the program.
        const onError = (failed) => {
          if (failed && failed.name !== "AbortError" && failed.code !== "ERR_STREAM_PREMATURE_CLOSE") failOnly(failed);
        };
        stream.on("error", onError);
        if (isReadable(stream) && last) atEnd.push(() => stream.removeListener("error", onError));
      }
      if (i === 0) {
        if (typeof stream === "function") {
          result = stream({ signal });
          if (!isIterable(result)) throw badReturn("Iterable, AsyncIterable or Stream", "source", result);
        } else if (isIterable(stream) || isReadableStream(stream) || isWebTransform(stream)) result = stream;
        else result = Duplex.from(stream);
      } else if (typeof stream === "function") {
        result = readSide(result);
        result = stream(isIterable(result) ? result : streams.iterate(result), { signal });
        if (reading) {
          if (!isIterable(result, true)) throw badReturn("AsyncIterable", `transform[${i - 1}]`, result);
          continue;
        }
        // What the last function gives can still be read from the stream that is returned.
        const through = new PassThrough({ objectMode: true });
        const then = result?.then;
        if (typeof then === "function") {
          running++;
          then.call(result, (given) => {
            value = given;
            if (given != null) through.write(given);
            if (end) through.end();
            nextTick(finish);
          }, (failed) => {
            through.destroy(failed);
            nextTick(finish, failed);
          });
        } else if (isIterable(readSide(result), true)) {
          running++;
          result = readSide(result);
          pump(result, through, finish, end);
        } else throw badReturn("AsyncIterable or Promise", "destination", result);
        result = through;
        const { destroy, cleanup } = destroyer(result, false, true);
        destroys.push(destroy);
        if (last) atEnd.push(cleanup);
      } else if (isStream(stream)) {
        result = readSide(result);
        if (isReadableStream(result)) {
          running += 2;
          const cleanup = pipe(result, stream, finish, failOnly, end);
          if (isReadable(stream) && last) atEnd.push(cleanup);
        } else if (isIterable(result)) {
          running++;
          pump(result, stream, finish, end);
        } else throw invalidType("val", ["Readable", "Iterable", "AsyncIterable", "ReadableStream", "TransformStream"], result);
        result = stream;
      } else if (isWeb(stream)) {
        result = readSide(result);
        if (!isReadableStream(result) && !isIterable(result)) throw invalidType("val", ["Readable", "Iterable", "AsyncIterable", "ReadableStream", "TransformStream"], result);
        running++;
        pumpToWeb(isIterable(result) ? result : streams.iterate(result), isWebTransform(stream) ? stream.writable : stream, finish, end);
        result = stream;
      } else result = Duplex.from(stream);
    }
    if (outer?.aborted) nextTick(abort);
    return result;
  }
  async function pump(iterable, writable, finish, end) {
    let error;
    let wake = null;
    const resume = (failed) => {
      if (failed) error = failed;
      if (!wake) return;
      const call = wake;
      wake = null;
      call();
    };
    const wait = () => new Promise((resolve, reject) => {
      if (error) reject(error);
      else wake = () => { if (error) reject(error); else resolve(); };
    });
    writable.on("drain", resume);
    const cleanup = finished(writable, { readable: false }, resume);
    try {
      if (writable.writableNeedDrain) await wait();
      for await (const chunk of iterable) if (!writable.write(chunk)) await wait();
      if (end) {
        writable.end();
        await wait();
      }
      finish();
    } catch (failed) { finish(error !== failed ? both(error, failed) : failed); } finally {
      cleanup();
      writable.off("drain", resume);
    }
  }
  async function pumpToWeb(iterable, writable, finish, end) {
    const writer = writable.getWriter();
    try {
      for await (const chunk of iterable) {
        await writer.ready;
        writer.write(chunk).catch(() => {});
      }
      await writer.ready;
      if (end) await writer.close();
      finish();
    } catch (error) {
      try {
        await writer.abort(error);
        finish(error);
      } catch (failed) { finish(failed); }
    }
  }
  function pipe(source, dest, finish, failOnly, end) {
    let ended = false;
    dest.on("close", () => { if (!ended) failOnly(errors.early()); });
    source.pipe(dest, { end: false });
    if (end) {
      const endDest = () => {
        ended = true;
        dest.end();
      };
      if (readableFinished(source)) nextTick(endDest);
      else source.once("end", endDest);
    } else finish();
    finished(source, { readable: true, writable: false }, (error) => {
      const state = source._readableState;
      // Closed early, but everything that came can still be read.
      if (error?.code === "ERR_STREAM_PREMATURE_CLOSE" && state?.ended && !state.errored && !state.errorEmitted) source.once("end", finish).once("error", finish);
      else finish(error);
    });
    return finished(dest, { readable: false, writable: true }, finish);
  }

  // ---------- compose ----------
  function compose(...list) {
    if (list.length === 0) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "streams" argument must be specified');
    if (list.length === 1) return Duplex.from(list[0]);
    const given = [...list];
    list = list.map(asNodes);
    if (typeof list[0] === "function") list[0] = Duplex.from(list[0]);
    if (typeof list.at(-1) === "function") list[list.length - 1] = Duplex.from(list.at(-1));
    for (let n = 0; n < list.length; ++n) {
      if (!isStream(list[n])) continue;
      if (n < list.length - 1 && !isReadable(list[n])) throw invalidValue(`streams[${n}]`, given[n], "must be readable");
      if (n > 0 && !isWritable(list[n])) throw invalidValue(`streams[${n}]`, given[n], "must be writable");
    }
    let onDrain, onFinish, onClose;
    const head = list[0];
    const tail = run(list, (error) => {
      const call = onClose;
      onClose = null;
      if (call) call(error);
      else if (error) duplex.destroy(error);
      else if (!readable && !writable) duplex.destroy();
    });
    const writable = !!isWritable(head);
    const readable = !!isReadable(tail);
    const duplex = new Duplex({
      writableObjectMode: !isWeb(given[0]) && !!head?.writableObjectMode,
      readableObjectMode: !isWeb(given.at(-1)) && !!tail?.readableObjectMode,
      writable,
      readable,
    });
    if (writable) {
      duplex._write = (chunk, encoding, callback) => {
        if (head.write(chunk, encoding)) callback();
        else onDrain = callback;
      };
      duplex._final = (callback) => {
        head.end();
        onFinish = callback;
      };
      head.on("drain", () => {
        const callback = onDrain;
        onDrain = null;
        callback?.();
      });
      finished(tail, () => {
        const callback = onFinish;
        onFinish = null;
        callback?.();
      });
    }
    if (readable) {
      duplex._read = () => { tail.resume(); };
      tail.on("data", (chunk) => { if (!duplex.push(chunk)) tail.pause(); });
      tail.on("end", () => { duplex.push(null); });
    }
    duplex._destroy = (error, callback) => {
      if (!error && onClose !== null) error = aborted();
      onDrain = null;
      onFinish = null;
      if (isStream(tail)) destroyAny(tail, error);
      if (onClose === null) callback(error);
      else onClose = callback;
    };
    return duplex;
  }

  // ---------- Duplex.from ----------
  function duplexFrom(body, name) {
    if (isDuplexStream(body)) return body;
    if (isWebReadable(body)) return joined({ readable: Readable.fromWeb(body) });
    if (isWebWritable(body)) return joined({ writable: Writable.fromWeb(body) });
    if (isReadableStream(body)) return joined({ readable: body });
    if (isWritableStream(body)) return joined({ writable: body });
    if (isStream(body)) return joined({ writable: false, readable: false });
    if (typeof body === "function") return fromFunction(body, name);
    if (isIterable(body)) return from(Duplex, body, { objectMode: true, writable: false });
    if (isWebReadable(body?.readable) && isWebWritable(body.writable)) return Duplex.fromWeb(body);
    if (typeof body?.writable === "object" || typeof body?.readable === "object") {
      const side = (half, isSide) => (half ? (isSide(half) ? half : duplexFrom(half, name)) : undefined);
      return joined({ readable: side(body.readable, isReadableStream), writable: side(body.writable, isWritableStream) });
    }
    if (typeof body?.then === "function") {
      let duplex;
      body.then((value) => {
        if (value != null) duplex.push(value);
        duplex.push(null);
      }, (error) => { destroyAny(duplex, error); });
      duplex = new Duplex({ objectMode: true, writable: false, read() {} });
      return duplex;
    }
    throw invalidType(name, ["Blob", "ReadableStream", "WritableStream", "Stream", "Iterable", "AsyncIterable", "Function", "{ readable, writable } pair", "Promise"], body);
  }
  function fromFunction(body, name) {
    // What is written is what the function iterates over.
    let { promise, resolve } = Promise.withResolvers();
    const controller = new AbortController();
    const { signal } = controller;
    const value = body((async function* () {
      while (true) {
        const waiting = promise;
        promise = null;
        const { chunk, done, callback } = await waiting;
        nextTick(callback);
        if (done) return;
        if (signal.aborted) throw aborted(signal);
        ({ promise, resolve } = Promise.withResolvers());
        yield chunk;
      }
    })(), { signal });
    // It made one that is written to itself.
    if (isDuplexStream(value)) return value;
    const write = (chunk, encoding, callback) => {
      const give = resolve;
      resolve = null;
      give({ chunk, done: false, callback });
    };
    const destroy = (error, callback) => {
      const give = resolve;
      resolve = null;
      controller.abort();
      // A generator that waits for more is told there is none.
      if (give) give({ done: true, callback: () => {} });
      callback(error);
    };
    const final = (callback) => {
      const give = resolve;
      resolve = null;
      give({ done: true, callback });
    };
    if (isIterable(value)) {
      const duplex = from(Duplex, value, { objectMode: true, write, final });
      const close = duplex._destroy;
      duplex._destroy = (error, callback) => {
        destroy(error, () => {});
        close.call(duplex, error, callback);
      };
      return duplex;
    }
    if (typeof value?.then === "function") {
      let duplex;
      const ended = Promise.resolve(value).then((given) => { if (given != null) throw badReturn("nully", "body", given); }, (error) => { destroyAny(duplex, error); });
      duplex = new Duplex({
        objectMode: true,
        readable: false,
        write,
        final(callback) {
          final(async () => {
            try {
              await ended;
              nextTick(callback, null);
            } catch (error) { nextTick(callback, error); }
          });
        },
        destroy,
      });
      return duplex;
    }
    throw badReturn("Iterable, AsyncIterable or AsyncFunction", name, value);
  }
  // One stream that writes to one and reads from another.
  function joined({ readable: source, writable: dest }) {
    const r = source && typeof source.read !== "function" ? Readable.wrap(source) : source;
    const w = dest;
    let readable = !!isReadable(r);
    let writable = !!isWritable(w);
    let onDrain, onFinish, onReadable, onClose;
    const over = (error) => {
      const call = onClose;
      onClose = null;
      if (call) call(error);
      else if (error) duplex.destroy(error);
    };
    const duplex = new Duplex({ readableObjectMode: !!r?.readableObjectMode, writableObjectMode: !!w?.writableObjectMode, readable, writable });
    if (writable) {
      finished(w, (error) => {
        writable = false;
        if (error) destroyAny(r, error);
        over(error);
      });
      duplex._write = (chunk, encoding, callback) => {
        if (w.write(chunk, encoding)) callback();
        else onDrain = callback;
      };
      duplex._final = (callback) => {
        w.end();
        onFinish = callback;
      };
      const call = (get, clear) => () => {
        const callback = get();
        clear();
        if (callback) callback();
      };
      w.on("drain", call(() => onDrain, () => { onDrain = null; }));
      w.on("finish", call(() => onFinish, () => { onFinish = null; }));
    }
    if (readable) {
      finished(r, (error) => {
        readable = false;
        if (error) destroyAny(w, error);
        over(error);
      });
      r.on("readable", () => {
        const callback = onReadable;
        onReadable = null;
        if (callback) callback();
      });
      r.on("end", () => { duplex.push(null); });
      duplex._read = () => {
        while (true) {
          const chunk = r.read();
          if (chunk === null) {
            onReadable = duplex._read;
            return;
          }
          if (!duplex.push(chunk)) return;
        }
      };
    }
    duplex._destroy = (error, callback) => {
      if (!error && onClose !== null) error = aborted();
      onReadable = null;
      onDrain = null;
      onFinish = null;
      if (onClose === null) callback(error);
      else {
        onClose = callback;
        destroyAny(w, error);
        destroyAny(r, error);
      }
    };
    return duplex;
  }

  function duplexPair(options) {
    const other = Symbol("other");
    const kWaiting = Symbol("waiting");
    class Side extends Duplex {
      constructor() {
        super(options);
        this[kWaiting] = null;
      }
      _read() {
        const callback = this[kWaiting];
        this[kWaiting] = null;
        if (callback) callback();
      }
      _write(chunk, encoding, callback) {
        if (chunk.length === 0) nextTick(callback);
        else {
          this[other].push(chunk);
          this[other][kWaiting] = callback;
        }
      }
      _final(callback) {
        this[other].on("end", callback);
        this[other].push(null);
      }
    }
    const pair = [new Side(), new Side()];
    [pair[0][other], pair[1][other]] = [pair[1], pair[0]];
    return pair;
  }

  // ---------- The methods that work on every chunk ----------
  function checkOptions(options) {
    if (options != null) wantObject(options, "options");
    if (options?.signal != null) wantSignal(options.signal, "options.signal");
  }
  const checkFunction = (value, name = "fn") => wantFunction(value, name);

  function mapped(stream, transform, options) {
    checkFunction(transform);
    checkOptions(options);
    let concurrency = 1;
    if (options?.concurrency != null) concurrency = Math.floor(options.concurrency);
    let ahead = concurrency - 1;
    if (options?.highWaterMark != null) ahead = Math.floor(options.highWaterMark);
    wantInteger(concurrency, "options.concurrency", 1);
    wantInteger(ahead, "options.highWaterMark", 0);
    ahead += concurrency;
    return (async function* () {
      const signal = AbortSignal.any([options?.signal].filter(Boolean));
      const queue = [];
      let next = null, resume = null;
      let done = false;
      let count = 0;
      const onCatch = () => {
        done = true;
        afterItem();
      };
      const afterItem = () => {
        count--;
        maybeResume();
      };
      const maybeResume = () => {
        if (!resume || done || count >= concurrency || queue.length >= ahead) return;
        resume();
        resume = null;
      };
      const wake = () => {
        if (!next) return;
        next();
        next = null;
      };
      (async () => {
        try {
          for await (let value of stream) {
            if (done) return;
            if (signal.aborted) throw aborted();
            try {
              value = transform(value, { signal });
              if (value === EMPTY) continue;
              value = Promise.resolve(value);
            } catch (error) { value = Promise.reject(error); }
            count++;
            value.then(afterItem, onCatch);
            queue.push(value);
            wake();
            if (!done && (queue.length >= ahead || count >= concurrency)) await new Promise((resolve) => { resume = resolve; });
          }
          queue.push(EOF);
        } catch (error) {
          const value = Promise.reject(error);
          value.then(afterItem, onCatch);
          queue.push(value);
        } finally {
          done = true;
          wake();
        }
      })();
      try {
        while (true) {
          while (queue.length > 0) {
            const value = await queue[0];
            if (value === EOF) return;
            if (signal.aborted) throw aborted();
            if (value !== EMPTY) yield value;
            queue.shift();
            maybeResume();
          }
          await new Promise((resolve) => { next = resolve; });
        }
      } finally {
        done = true;
        if (resume) {
          resume();
          resume = null;
        }
      }
    })();
  }
  const EMPTY = Symbol("kEmpty"), EOF = Symbol("kEof");

  function count(value) {
    value = Number(value);
    if (Number.isNaN(value)) return 0;
    if (value < 0) throw outOfRange("number", ">= 0", value);
    return value;
  }
  function filtered(stream, test, options) {
    checkFunction(test);
    return mapped(stream, async (value, given) => ((await test(value, given)) ? value : EMPTY), options);
  }
  async function some(test, options) {
    for await (const _ of filtered(this, test, options)) return true;
    return false;
  }
  const NONE = Symbol("none");
  const operators = {
    map(transform, options) { return Readable.from(mapped(this, transform, options)); },
    filter(test, options) { return Readable.from(filtered(this, test, options)); },
    flatMap(transform, options) {
      const values = mapped(this, transform, options);
      return Readable.from((async function* () { for await (const value of values) yield* value; })());
    },
    drop(number, options) {
      checkOptions(options);
      number = count(number);
      const stream = this;
      return Readable.from((async function* () {
        if (options?.signal?.aborted) throw aborted();
        for await (const value of stream) {
          if (options?.signal?.aborted) throw aborted();
          if (number-- <= 0) yield value;
        }
      })());
    },
    take(number, options) {
      checkOptions(options);
      number = count(number);
      const stream = this;
      return Readable.from((async function* () {
        if (options?.signal?.aborted) throw aborted();
        for await (const value of stream) {
          if (options?.signal?.aborted) throw aborted();
          if (number-- > 0) yield value;
          // Not one more than was asked for.
          if (number <= 0) return;
        }
      })());
    },
    compose(stream, options) {
      checkOptions(options);
      if (isStream(stream) && !isWritable(stream)) throw invalidValue("stream", stream, "must be writable");
      const composed = compose(this, stream);
      if (options?.signal) streams.listenToSignal(options.signal, composed);
      return composed;
    },
    async forEach(run, options) {
      checkFunction(run);
      for await (const _ of mapped(this, async (value, given) => {
        await run(value, given);
        return EMPTY;
      }, options));
    },
    async toArray(options) {
      checkOptions(options);
      const values = [];
      for await (const value of this) {
        if (options?.signal?.aborted) throw aborted(options.signal);
        values.push(value);
      }
      return values;
    },
    some,
    async every(test, options) {
      checkFunction(test);
      return !(await some.call(this, async (...args) => !(await test(...args)), options));
    },
    async find(test, options) {
      for await (const value of filtered(this, test, options)) return value;
      return undefined;
    },
    async reduce(reducer, initial = NONE, options = undefined) {
      checkFunction(reducer, "reducer");
      checkOptions(options);
      let first = arguments.length > 1;
      let result = initial;
      if (options?.signal?.aborted) {
        const error = aborted(options.signal);
        this.once("error", () => {});
        await new Promise((resolve) => { finished(this.destroy(error), () => resolve()); });
        throw error;
      }
      const controller = new AbortController();
      const { signal } = controller;
      if (options?.signal) options.signal.addEventListener("abort", () => controller.abort(), { once: true });
      let any = false;
      try {
        for await (const value of this) {
          any = true;
          if (options?.signal?.aborted) throw aborted();
          if (first) result = await reducer(result, value, { signal });
          else {
            result = value;
            first = true;
          }
        }
        if (!any && !first) throw fail(TypeError, "ERR_MISSING_ARGS", "Reduce of an empty stream requires an initial value");
      } finally { controller.abort(); }
      return result;
    },
  };

  return { from, pipeline, run, compose, duplexFrom, duplexPair, operators, isIterable };
})
