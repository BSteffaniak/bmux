// The Streams Standard (https://streams.spec.whatwg.org/) and the text streams of the Encoding
// Standard: `(env)` returns `{ classes, internals }`. Pages and `bmux js` both evaluate this the
// first time a script asks for one of the classes.
//
// What the standards keep in internal slots is in records (`{ __proto__: null, ... }`) that no
// script can reach: each object of a class holds its record in a private field, and a record
// makes its object (`wrapper`) when a script gets to see it. The functions are the abstract
// operations of the standard and keep their names (without the prefix of their class), so they
// can be read next to it. The order of their steps and of promises matters.
//
// `env` has:
//   Promise, then              the constructor and `Promise.prototype.then` as they were at first
//   TextEncoder, TextDecoder
//   newAbortController()
//   isAbortSignal(value)
//   onAbort(signal, listener)  returns the function that takes the listener away
//   clone(value)               a structured clone
//   fromStrings                optional: `ReadableStream.from` takes strings, as Node's does
//   compression                optional, see `compressor`
//   errors                     optional: makers of the errors, see below
//   show                       optional: the symbol of the method that tells an inspector
//                              `[name, properties]`
(function (env) {
  "use strict";
  const { Promise, then: promiseThen, TextEncoder, TextDecoder, newAbortController, isAbortSignal, onAbort, show } = env;
  const { apply, getPrototypeOf } = Reflect;
  const { defineProperty, getOwnPropertyDescriptor } = Object;
  const { isView } = ArrayBuffer;
  const { min: least, max: most } = Math;
  const uncurry = Function.prototype.bind.bind(Function.prototype.call);
  const getter = (prototype, name) => uncurry(getOwnPropertyDescriptor(prototype, name).get);
  const isObject = (value) => (typeof value === "object" && value !== null) || typeof value === "function";

  // ---------- errors ----------
  const errors = env.errors ?? {
    __proto__: null,
    // Something is not in the state for it.
    state: (message, Class = TypeError) => new Class(message),
    // `this` is of another class.
    receiver: (name) => new TypeError(`Illegal invocation: this is not a ${name}`),
    illegal: () => new TypeError("Illegal constructor"),
    type: (name, expected, value) => new TypeError(`${name} must be of type ${expected}`),
    value: (name, value, reason = "is invalid", Class = TypeError) => new Class(`${name} ${reason}`),
    range: (name, expected, value) => new RangeError(`${name} must be ${expected}`),
    missing: (name) => new TypeError(`${name} is required`),
    iterable: (value) => new TypeError("The value is not iterable"),
    choice: (message) => new TypeError(message),
  };

  // ---------- promises ----------
  const nothing = () => {};
  const then = (promise, fulfilled, rejected) => apply(promiseThen, promise, [fulfilled, rejected]);
  // A promise with its functions; `pending` until one of them was used through `resolve` or
  // `reject` below.
  function newPromise() {
    const own = { __proto__: null, promise: undefined, resolve: undefined, reject: undefined, pending: true };
    own.promise = new Promise((resolve, reject) => { own.resolve = resolve; own.reject = reject; });
    return own;
  }
  function resolve(own, value) { own.pending = false; (0, own.resolve)(value); }
  function reject(own, reason) { own.pending = false; (0, own.reject)(reason); }
  const resolvedWith = (value) => new Promise((resolve) => resolve(value));
  const rejectedWith = (reason) => new Promise((resolve, reject) => reject(reason));
  function settled(promise) { return { __proto__: null, promise, resolve: undefined, reject: undefined, pending: false }; }
  // Nobody is told if it is rejected and no script looks at it.
  const setHandled = (promise) => { then(promise, undefined, nothing); };
  const microtask = (callback) => { then(resolvedWith(undefined), callback); };
  // Calls a function of a script that returns a promise.
  function promiseCall(callback, self, args) {
    try { return resolvedWith(apply(callback, self, args)); } catch (error) { return rejectedWith(error); }
  }
  const noAlgorithm = () => resolvedWith(undefined);

  // ---------- what scripts give ----------
  function dictionary(value, name) {
    if (value === undefined || value === null) return undefined;
    if (!isObject(value)) throw errors.type(name, "Object", value);
    return value;
  }
  function member(from, key, name) {
    const value = from[key];
    if (value !== undefined && typeof value !== "function") throw errors.type(name, "function", value);
    return value;
  }
  // `[EnforceRange] unsigned long long`
  function enforceRange(value, name) {
    const number = +value;
    const whole = Math.trunc(number);
    if (!(whole >= 0 && whole <= Number.MAX_SAFE_INTEGER)) throw errors.value(name, value);
    return whole + 0;
  }
  // A queuing strategy, read in the order of its members' names.
  function strategyOf(value, name) {
    const strategy = { __proto__: null, highWaterMark: undefined, size: undefined };
    const given = dictionary(value, name);
    if (given === undefined) return strategy;
    const mark = given.highWaterMark;
    if (mark !== undefined) strategy.highWaterMark = +mark;
    strategy.size = member(given, "size", `${name}.size`);
    return strategy;
  }
  function extractHighWaterMark({ highWaterMark }, byDefault) {
    if (highWaterMark === undefined) return byDefault;
    if (!(highWaterMark >= 0)) throw errors.value("strategy.highWaterMark", highWaterMark, undefined, RangeError);
    return highWaterMark;
  }
  function extractSizeAlgorithm({ size }) {
    return size === undefined ? () => 1 : (chunk) => +size(chunk);
  }

  // ---------- bytes ----------
  const typedArray = getPrototypeOf(Uint8Array.prototype);
  const typedName = getter(typedArray, Symbol.toStringTag);
  const typedBuffer = getter(typedArray, "buffer"), typedOffset = getter(typedArray, "byteOffset"), typedBytes = getter(typedArray, "byteLength"), typedLength = getter(typedArray, "length");
  const setBytes = uncurry(typedArray.set);
  const dataBuffer = getter(DataView.prototype, "buffer"), dataOffset = getter(DataView.prototype, "byteOffset"), dataBytes = getter(DataView.prototype, "byteLength");
  const bufferBytes = getter(ArrayBuffer.prototype, "byteLength"), bufferDetached = getter(ArrayBuffer.prototype, "detached"), bufferResizable = getter(ArrayBuffer.prototype, "resizable");
  const sliceBuffer = uncurry(ArrayBuffer.prototype.slice);
  // Fails for a buffer that cannot be detached.
  const transferBuffer = uncurry(ArrayBuffer.prototype.transfer);
  const views = { __proto__: null };
  for (const Class of [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, BigInt64Array, BigUint64Array, Float32Array, Float64Array, typeof Float16Array === "function" ? Float16Array : Uint8Array]) {
    views[Class.name] = { __proto__: null, Class, size: Class.BYTES_PER_ELEMENT };
  }
  const dataView = { __proto__: null, Class: DataView, size: 1 };

  // What a view is of, or an error: one of shared memory or of a buffer that can change its
  // size is not taken, as Web IDL has it.
  function viewed(view, name) {
    if (!isView(view)) throw errors.type(name, "ArrayBufferView", view);
    const type = typedName(view);
    const typed = type !== undefined;
    let buffer, offset, bytes, length;
    if (typed) {
      buffer = typedBuffer(view); offset = typedOffset(view); bytes = typedBytes(view); length = typedLength(view);
    } else {
      buffer = dataBuffer(view);
      // The getters of a `DataView` throw once its buffer is detached.
      const lost = isLost(buffer);
      offset = lost ? 0 : dataOffset(view);
      length = bytes = lost ? 0 : dataBytes(view);
    }
    let resizable;
    try { resizable = bufferResizable(buffer); } catch { throw errors.value(name, view, "must not be of shared memory"); }
    if (resizable) throw errors.value(name, view, "must not be of a resizable ArrayBuffer");
    return { __proto__: null, typed, kind: typed ? views[type] : dataView, buffer, offset, bytes, length };
  }
  function isLost(buffer) {
    try { return bufferDetached(buffer); } catch { return false; }
  }
  const cloneAsUint8Array = ({ buffer, offset, bytes }) => new Uint8Array(sliceBuffer(buffer, offset, offset + bytes));

  // ---------- queues ----------
  // Lists, so that taking the first is quick however many there are.
  const newQueue = () => ({ __proto__: null, first: undefined, last: undefined, length: 0 });
  function push(queue, item) {
    const link = { __proto__: null, item, next: undefined };
    if (queue.length++ === 0) queue.first = link;
    else queue.last.next = link;
    queue.last = link;
  }
  function shift(queue) {
    const { item, next } = queue.first;
    queue.first = next;
    if (--queue.length === 0) queue.last = undefined;
    return item;
  }
  // Queues with sizes: `queue` and `total` of a controller.
  function resetQueue(controller) {
    controller.queue = newQueue();
    controller.total = 0;
  }
  function enqueueValueWithSize(controller, value, size) {
    if (!(size >= 0 && size !== Infinity)) throw errors.value("size", size, undefined, RangeError);
    push(controller.queue, { __proto__: null, value, size });
    controller.total += size;
  }
  function dequeueValue(controller) {
    const { value, size } = shift(controller.queue);
    controller.total = most(0, controller.total - size); // Rounding can make it negative.
    return value;
  }

  // ---------- classes ----------
  const secret = Symbol(); // Lets this file make objects of classes that scripts cannot make.
  // The record in an object of each class, or `undefined`.
  let readableOf, defaultReaderOf, byobReaderOf, defaultControllerOf, byteControllerOf, byobRequestOf;
  let writableOf, writerOf, writableControllerOf, transformOf, transformControllerOf;
  const own = (record, name) => {
    if (record === undefined) throw errors.receiver(name);
    return record;
  };
  // Lets methods that return promises reject instead of throwing.
  const promised = (body) => { try { return body(); } catch (error) { return rejectedWith(error); } };
  function describe(Class, name, members) {
    for (const key of members) defineProperty(Class.prototype, key, { enumerable: true });
    defineProperty(Class.prototype, Symbol.toStringTag, { value: name, configurable: true });
  }
  const showAs = (Class, properties) => {
    const { name } = Class;
    defineProperty(Class.prototype, show, { value() { return [name, apply(properties, this, [])]; }, writable: true, configurable: true });
  };

  // ---------- ReadableStream ----------
  const newReadable = (wrapper) => ({
    __proto__: null, wrapper, state: "readable", error: undefined, reader: undefined, controller: undefined, disturbed: false, over: undefined,
  });

  class ReadableStream {
    #record = newReadable(this);
    static { readableOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(underlyingSource = undefined, strategy = undefined) {
      const stream = this.#record;
      if (underlyingSource === secret) return;
      if (underlyingSource === undefined) underlyingSource = { __proto__: null };
      else if (!isObject(underlyingSource)) throw errors.type("source", "Object", underlyingSource);
      strategy = strategyOf(strategy, "strategy");
      const size = underlyingSource.autoAllocateChunkSize;
      const source = {
        __proto__: null,
        self: underlyingSource,
        autoAllocateChunkSize: size === undefined ? undefined : enforceRange(size, "source.autoAllocateChunkSize"),
        cancel: member(underlyingSource, "cancel", "source.cancel"),
        pull: member(underlyingSource, "pull", "source.pull"),
        start: member(underlyingSource, "start", "source.start"),
      };
      const { type } = underlyingSource;
      if (type !== undefined && `${type}` !== "bytes") throw errors.value("source.type", type);
      if (type !== undefined) {
        if (strategy.size !== undefined) throw errors.value("strategy.size", strategy.size, undefined, RangeError);
        setUpByteControllerFromSource(stream, source, extractHighWaterMark(strategy, 0));
      } else {
        const sizeAlgorithm = extractSizeAlgorithm(strategy);
        setUpDefaultControllerFromSource(stream, source, extractHighWaterMark(strategy, 1), sizeAlgorithm);
      }
    }
    static from(asyncIterable) { return readableFromIterable(asyncIterable).wrapper; }
    get locked() { return isReadableLocked(own(readableOf(this), "ReadableStream")); }
    cancel(reason = undefined) {
      return promised(() => {
        const stream = own(readableOf(this), "ReadableStream");
        if (isReadableLocked(stream)) throw errors.state("ReadableStream is locked");
        return readableCancel(stream, reason);
      });
    }
    getReader(options = undefined) {
      const stream = own(readableOf(this), "ReadableStream");
      const mode = dictionary(options, "options")?.mode;
      if (mode === undefined) return new ReadableStreamDefaultReader(this);
      if (`${mode}` !== "byob") throw errors.value("options.mode", mode);
      return new ReadableStreamBYOBReader(stream.wrapper);
    }
    pipeThrough(transform, options = undefined) {
      const stream = own(readableOf(this), "ReadableStream");
      const readable = transform?.readable;
      if (readableOf(readable) === undefined) throw errors.type("transform.readable", "ReadableStream", readable);
      const { writable } = transform;
      const target = writableOf(writable);
      if (target === undefined) throw errors.type("transform.writable", "WritableStream", writable);
      const pipe = pipeOptions(options);
      if (isReadableLocked(stream)) throw errors.state("The ReadableStream is locked");
      if (isWritableLocked(target)) throw errors.state("The WritableStream is locked");
      setHandled(readablePipeTo(stream, target, pipe));
      return readable;
    }
    pipeTo(destination, options = undefined) {
      return promised(() => {
        const stream = own(readableOf(this), "ReadableStream");
        const target = writableOf(destination);
        if (target === undefined) throw errors.type("destination", "WritableStream", destination);
        const pipe = pipeOptions(options);
        if (isReadableLocked(stream)) throw errors.state("The ReadableStream is locked");
        if (isWritableLocked(target)) throw errors.state("The WritableStream is locked");
        return readablePipeTo(stream, target, pipe);
      });
    }
    tee() {
      const [first, second] = readableTee(own(readableOf(this), "ReadableStream"), false);
      return [first.wrapper, second.wrapper];
    }
    values(options = undefined) {
      const stream = own(readableOf(this), "ReadableStream");
      const preventCancel = !!dictionary(options, "options")?.preventCancel;
      return newIterator(acquireDefaultReader(stream), preventCancel);
    }
  }
  describe(ReadableStream, "ReadableStream", ["locked", "cancel", "getReader", "pipeThrough", "pipeTo", "tee", "values"]);
  defineProperty(ReadableStream, "from", { enumerable: true });
  defineProperty(ReadableStream.prototype, Symbol.asyncIterator, { value: ReadableStream.prototype.values, writable: true, configurable: true });

  // In the order of the names, as Web IDL reads them.
  function pipeOptions(options) {
    options = dictionary(options, "options");
    const preventAbort = !!options?.preventAbort;
    const preventCancel = !!options?.preventCancel;
    const preventClose = !!options?.preventClose;
    const signal = options?.signal;
    if (signal !== undefined && !isAbortSignal(signal)) throw errors.type("options.signal", "AbortSignal", signal);
    return { __proto__: null, preventAbort, preventCancel, preventClose, signal };
  }

  const isReadableLocked = (stream) => stream.reader !== undefined;

  function createReadable(start, pull, cancel, highWaterMark = 1, size = () => 1) {
    const stream = readableOf(new ReadableStream(secret));
    setUpDefaultController(stream, start, pull, cancel, highWaterMark, size);
    return stream;
  }
  function createReadableByteStream(start, pull, cancel) {
    const stream = readableOf(new ReadableStream(secret));
    setUpByteController(stream, start, pull, cancel, 0, undefined);
    return stream;
  }

  function readableCancel(stream, reason) {
    stream.disturbed = true;
    if (stream.state === "closed") return resolvedWith(undefined);
    if (stream.state === "errored") return rejectedWith(stream.error);
    readableClose(stream);
    const { reader } = stream;
    if (reader !== undefined && reader.byob) {
      const { requests } = reader;
      reader.requests = newQueue();
      while (requests.length > 0) shift(requests).close(undefined);
    }
    const canceled = stream.controller.byte ? byteCancelSteps(stream.controller, reason) : defaultCancelSteps(stream.controller, reason);
    return then(canceled, nothing);
  }
  function readableClose(stream) {
    stream.state = "closed";
    if (stream.over !== undefined) resolve(stream.over, undefined);
    const { reader } = stream;
    if (reader === undefined) return;
    resolve(reader.closed, undefined);
    if (reader.byob) return;
    const { requests } = reader;
    reader.requests = newQueue();
    while (requests.length > 0) shift(requests).close();
  }
  function readableError(stream, error) {
    stream.state = "errored";
    stream.error = error;
    if (stream.over !== undefined) reject(stream.over, error);
    const { reader } = stream;
    if (reader === undefined) return;
    reject(reader.closed, error);
    setHandled(reader.closed.promise);
    errorRequests(reader, error);
  }
  // Of either kind of reader.
  function errorRequests(reader, error) {
    const { requests } = reader;
    reader.requests = newQueue();
    while (requests.length > 0) shift(requests).error(error);
  }
  function fulfillRequest(stream, chunk, done) {
    const request = shift(stream.reader.requests);
    if (done) request.close(chunk);
    else request.chunk(chunk);
  }
  const waitingReads = ({ reader }) => (reader !== undefined && !reader.byob ? reader.requests.length : 0);
  const waitingReadsInto = ({ reader }) => (reader !== undefined && reader.byob ? reader.requests.length : 0);

  // ---------- its iterator ----------
  const asyncIteratorPrototype = getPrototypeOf(getPrototypeOf(async function* () {}).prototype);
  const iterators = new WeakMap();
  const iteratorOf = uncurry(WeakMap.prototype.get);
  const result = (value, done) => ({ value, done });
  const end = Symbol();
  function newIterator(reader, preventCancel) {
    const iterator = { __proto__: iteratorPrototype };
    apply(WeakMap.prototype.set, iterators, [iterator, { __proto__: null, reader, preventCancel, ongoing: undefined, finished: false }]);
    return iterator;
  }
  function iteratorNext(state) {
    if (state.finished) return resolvedWith(result(undefined, true));
    const { reader } = state;
    const next = newPromise();
    defaultReaderRead(reader, {
      __proto__: null,
      chunk(chunk) { resolve(next, chunk); },
      close() { defaultReaderRelease(reader); resolve(next, end); },
      error(error) { defaultReaderRelease(reader); reject(next, error); },
    });
    return then(next.promise, (value) => {
      state.ongoing = undefined;
      if (value !== end) return result(value, false);
      state.finished = true;
      return result(undefined, true);
    }, (error) => {
      state.ongoing = undefined;
      state.finished = true;
      throw error;
    });
  }
  function iteratorReturn(state, value) {
    if (state.finished) return resolvedWith(undefined);
    state.finished = true;
    const { reader } = state;
    let canceled;
    if (!state.preventCancel) canceled = readerCancel(reader, value);
    defaultReaderRelease(reader);
    return canceled ?? resolvedWith(undefined);
  }
  const iteratorPrototype = {
    __proto__: asyncIteratorPrototype,
    next() {
      const state = iteratorOf(iterators, this);
      if (state === undefined) return rejectedWith(errors.receiver("ReadableStreamAsyncIterator"));
      const steps = () => iteratorNext(state);
      state.ongoing = state.ongoing === undefined ? steps() : then(state.ongoing, steps, steps);
      return state.ongoing;
    },
    return(value) {
      const state = iteratorOf(iterators, this);
      if (state === undefined) return rejectedWith(errors.receiver("ReadableStreamAsyncIterator"));
      const steps = () => iteratorReturn(state, value);
      state.ongoing = state.ongoing === undefined ? steps() : then(state.ongoing, steps, steps);
      return then(state.ongoing, () => result(value, true));
    },
  };

  // `ReadableStream.from`
  function methodOf(value, key) {
    const method = value[key];
    if (method === undefined || method === null) return undefined;
    if (typeof method !== "function") throw errors.type(`The value's ${String(key)}`, "function", method);
    return method;
  }
  function readableFromIterable(iterable) {
    if (!isObject(iterable) && !(env.fromStrings && typeof iterable === "string")) throw errors.iterable(iterable);
    let method = methodOf(iterable, Symbol.asyncIterator);
    const sync = method === undefined;
    if (sync) method = methodOf(iterable, Symbol.iterator);
    if (method === undefined) throw errors.iterable(iterable);
    const iterator = apply(method, iterable, []);
    if (!isObject(iterator)) throw errors.state("The iterator method must return an object");
    const { next } = iterator;
    const pull = () => {
      const given = promised(() => {
        const step = apply(next, iterator, []);
        if (sync) return fromSync(iterator, step, true);
        if (!isObject(step)) throw errors.state("The iterator.next() method must return an object");
        return resolvedWith(step);
      });
      return then(given, (step) => {
        if (!isObject(step)) throw errors.state("The promise returned by the iterator.next() method must fulfill with an object");
        if (step.done) defaultControllerClose(stream.controller);
        else defaultControllerEnqueue(stream.controller, step.value);
      });
    };
    const cancel = (reason) => promised(() => {
      const close = methodOf(iterator, "return");
      if (close === undefined) return resolvedWith(undefined);
      const step = apply(close, iterator, [reason]);
      return then(sync ? fromSync(iterator, step, false) : resolvedWith(step), (step) => {
        if (!isObject(step)) throw errors.state("The promise returned by the iterator.return() method must fulfill with an object");
      });
    });
    const stream = createReadable(nothing, pull, cancel, 0);
    return stream;
  }
  // What an iterator that is not asynchronous gave, as ECMAScript's %AsyncFromSyncIterator%
  // has it.
  function fromSync(iterator, step, closes) {
    if (!isObject(step)) throw errors.state("The iterator's method must return an object");
    const done = !!step.done;
    const { value } = step;
    let waiting;
    const close = () => { try { methodOf(iterator, "return")?.call(iterator); } catch {} };
    try { waiting = resolvedWith(value); } catch (error) {
      if (!done && closes) close();
      throw error;
    }
    return then(waiting, (value) => ({ __proto__: null, value, done }), (error) => {
      if (!done && closes) close();
      throw error;
    });
  }

  // ---------- pipeTo ----------
  function readablePipeTo(source, dest, { preventAbort, preventCancel, preventClose, signal }) {
    const reader = acquireDefaultReader(source);
    const writer = acquireWriter(dest);
    source.disturbed = true;
    const done = newPromise();
    let shuttingDown = false;
    let written = resolvedWith(undefined);
    let stopListening;

    // Waits for the writes so far; there can be more by then.
    const finishWrites = () => {
      const before = written;
      return then(written, () => (before === written ? undefined : finishWrites()));
    };
    const finalize = (failed, error) => {
      writerRelease(writer);
      defaultReaderRelease(reader);
      stopListening?.();
      if (failed) reject(done, error);
      else resolve(done, undefined);
    };
    const shutdown = (failed, error, action) => {
      if (shuttingDown) return;
      shuttingDown = true;
      const finish = () => {
        if (action === undefined) finalize(failed, error);
        else then(action(), () => finalize(failed, error), (failure) => finalize(true, failure));
      };
      if (dest.state === "writable" && !closeQueuedOrInFlight(dest)) then(finishWrites(), finish);
      else finish();
    };

    if (signal !== undefined) {
      const abort = () => {
        const error = signal.reason;
        const actions = [];
        if (!preventAbort) push2(actions, () => (dest.state === "writable" ? writableAbort(dest, error) : resolvedWith(undefined)));
        if (!preventCancel) push2(actions, () => (source.state === "readable" ? readableCancel(source, error) : resolvedWith(undefined)));
        shutdown(true, error, () => all(actions));
      };
      if (signal.aborted) {
        abort();
        return done.promise;
      }
      stopListening = onAbort(signal, abort);
    }

    // Errors go forward, and backward; so does closing.
    const onError = (stream, { promise }, action) => {
      if (stream.state === "errored") action(stream.error);
      else then(promise, undefined, action);
    };
    onError(source, reader.closed, (error) => shutdown(true, error, preventAbort ? undefined : () => writableAbort(dest, error)));
    onError(dest, writer.closed, (error) => shutdown(true, error, preventCancel ? undefined : () => readableCancel(source, error)));
    const close = () => shutdown(false, undefined, preventClose ? undefined : () => writerCloseWithErrorPropagation(writer));
    if (source.state === "closed") close();
    else then(reader.closed.promise, close, nothing);
    if (closeQueuedOrInFlight(dest) || dest.state === "closed") {
      const error = errors.state("Destination WritableStream is closed");
      shutdown(true, error, preventCancel ? undefined : () => readableCancel(source, error));
    }

    // One chunk after another, whenever the destination wants one.
    const step = () => {
      if (shuttingDown) return;
      then(writer.ready.promise, () => {
        if (shuttingDown) return;
        defaultReaderRead(reader, request);
      }, nothing);
    };
    const request = {
      __proto__: null,
      chunk(chunk) {
        // Later: whoever enqueues the chunk must not find that it is written already.
        written = then(then(resolvedWith(undefined), () => {
          if (writer.stream === undefined) return undefined;
          const write = writerWrite(writer, chunk);
          step();
          return write;
        }), undefined, nothing);
      },
      close: nothing,
      error: nothing,
    };
    step();
    return done.promise;
  }
  function push2(list, item) { defineProperty(list, list.length, { value: item, writable: true, enumerable: true, configurable: true }); }
  // Runs actions and waits for all, like `Promise.all`.
  function all(actions) {
    const whole = newPromise();
    let left = actions.length;
    if (left === 0) resolve(whole, undefined);
    for (let i = 0; i < actions.length; i++) {
      then(actions[i](), () => { if (--left === 0) resolve(whole, undefined); }, (error) => { reject(whole, error); });
    }
    return whole.promise;
  }

  // ---------- tee ----------
  function readableTee(stream, cloneForSecond) {
    return stream.controller.byte ? byteTee(stream) : defaultTee(stream, cloneForSecond);
  }
  // What the two branches have in common: canceling both cancels the stream.
  function newTee(stream) {
    const tee = { __proto__: null, first: undefined, second: undefined, canceledFirst: false, canceledSecond: false, reasonFirst: undefined, reasonSecond: undefined, done: newPromise() };
    const cancel = () => { resolve(tee.done, readableCancel(stream, [tee.reasonFirst, tee.reasonSecond])); };
    tee.cancelFirst = (reason) => {
      tee.canceledFirst = true;
      tee.reasonFirst = reason;
      if (tee.canceledSecond) cancel();
      return tee.done.promise;
    };
    tee.cancelSecond = (reason) => {
      tee.canceledSecond = true;
      tee.reasonSecond = reason;
      if (tee.canceledFirst) cancel();
      return tee.done.promise;
    };
    // The stream is at its end.
    tee.over = () => { if (!tee.canceledFirst || !tee.canceledSecond) resolve(tee.done, undefined); };
    return tee;
  }
  function defaultTee(stream, cloneForSecond) {
    const reader = acquireDefaultReader(stream);
    const tee = newTee(stream);
    let reading = false, readAgain = false;
    const pull = () => {
      if (reading) {
        readAgain = true;
        return resolvedWith(undefined);
      }
      reading = true;
      defaultReaderRead(reader, {
        __proto__: null,
        chunk(chunk) {
          // Later, so that errors of the stream come first, which are told in a microtask too.
          microtask(() => {
            readAgain = false;
            let second = chunk;
            if (!tee.canceledSecond && cloneForSecond) {
              try { second = env.clone(chunk); } catch (error) {
                defaultControllerError(tee.first.controller, error);
                defaultControllerError(tee.second.controller, error);
                resolve(tee.done, readableCancel(stream, error));
                return;
              }
            }
            if (!tee.canceledFirst) defaultControllerEnqueue(tee.first.controller, chunk);
            if (!tee.canceledSecond) defaultControllerEnqueue(tee.second.controller, second);
            reading = false;
            if (readAgain) pull();
          });
        },
        close() {
          reading = false;
          if (!tee.canceledFirst) defaultControllerClose(tee.first.controller);
          if (!tee.canceledSecond) defaultControllerClose(tee.second.controller);
          tee.over();
        },
        error() { reading = false; },
      });
      return resolvedWith(undefined);
    };
    tee.first = createReadable(nothing, pull, tee.cancelFirst);
    tee.second = createReadable(nothing, pull, tee.cancelSecond);
    then(reader.closed.promise, undefined, (error) => {
      defaultControllerError(tee.first.controller, error);
      defaultControllerError(tee.second.controller, error);
      tee.over();
    });
    return [tee.first, tee.second];
  }
  function byteTee(stream) {
    let reader = acquireDefaultReader(stream);
    const tee = newTee(stream);
    let reading = false, readAgainFirst = false, readAgainSecond = false;
    const forwardError = (from) => {
      then(from.closed.promise, undefined, (error) => {
        if (from !== reader) return;
        byteControllerError(tee.first.controller, error);
        byteControllerError(tee.second.controller, error);
        tee.over();
      });
    };
    // A copy for the other branch, unless there is no memory for it.
    const copied = (chunk) => {
      try { return cloneAsUint8Array(viewed(chunk)); } catch (error) {
        byteControllerError(tee.first.controller, error);
        byteControllerError(tee.second.controller, error);
        resolve(tee.done, readableCancel(stream, error));
        return undefined;
      }
    };
    const goOn = () => {
      reading = false;
      if (readAgainFirst) pullFirst();
      else if (readAgainSecond) pullSecond();
    };
    const pullWithDefaultReader = () => {
      if (reader.byob) {
        byobReaderRelease(reader);
        reader = acquireDefaultReader(stream);
        forwardError(reader);
      }
      defaultReaderRead(reader, {
        __proto__: null,
        chunk(chunk) {
          microtask(() => {
            readAgainFirst = readAgainSecond = false;
            let second = chunk;
            if (!tee.canceledFirst && !tee.canceledSecond) {
              second = copied(chunk);
              if (second === undefined) return;
            }
            if (!tee.canceledFirst) byteControllerEnqueue(tee.first.controller, viewed(chunk));
            if (!tee.canceledSecond) byteControllerEnqueue(tee.second.controller, viewed(second));
            goOn();
          });
        },
        close() {
          reading = false;
          if (!tee.canceledFirst) byteControllerClose(tee.first.controller);
          if (!tee.canceledSecond) byteControllerClose(tee.second.controller);
          if (tee.first.controller.pullIntos.length > 0) byteControllerRespond(tee.first.controller, 0);
          if (tee.second.controller.pullIntos.length > 0) byteControllerRespond(tee.second.controller, 0);
          tee.over();
        },
        error() { reading = false; },
      });
    };
    const pullWithByobReader = (view, forSecond) => {
      if (!reader.byob) {
        defaultReaderRelease(reader);
        reader = acquireByobReader(stream);
        forwardError(reader);
      }
      const branch = forSecond ? tee.second : tee.first;
      const other = forSecond ? tee.first : tee.second;
      const branchCanceled = () => (forSecond ? tee.canceledSecond : tee.canceledFirst);
      const otherCanceled = () => (forSecond ? tee.canceledFirst : tee.canceledSecond);
      byobReaderRead(reader, viewed(view), 1, {
        __proto__: null,
        chunk(chunk) {
          microtask(() => {
            readAgainFirst = readAgainSecond = false;
            const isCanceled = branchCanceled();
            if (!otherCanceled()) {
              const clone = copied(chunk);
              if (clone === undefined) return;
              if (!isCanceled) byteControllerRespondWithNewView(branch.controller, viewed(chunk));
              byteControllerEnqueue(other.controller, viewed(clone));
            } else if (!isCanceled) byteControllerRespondWithNewView(branch.controller, viewed(chunk));
            goOn();
          });
        },
        close(chunk) {
          reading = false;
          const isCanceled = branchCanceled(), isOtherCanceled = otherCanceled();
          if (!isCanceled) byteControllerClose(branch.controller);
          if (!isOtherCanceled) byteControllerClose(other.controller);
          if (chunk !== undefined) {
            if (!isCanceled) byteControllerRespondWithNewView(branch.controller, viewed(chunk));
            if (!isOtherCanceled && other.controller.pullIntos.length > 0) byteControllerRespond(other.controller, 0);
          }
          tee.over();
        },
        error() { reading = false; },
      });
    };
    const pullFrom = (branch, forSecond) => {
      reading = true;
      const request = getByobRequest(branch.controller);
      if (request === null) pullWithDefaultReader();
      else pullWithByobReader(request.view, forSecond);
    };
    const pullFirst = () => {
      if (reading) readAgainFirst = true;
      else pullFrom(tee.first, false);
      return resolvedWith(undefined);
    };
    const pullSecond = () => {
      if (reading) readAgainSecond = true;
      else pullFrom(tee.second, true);
      return resolvedWith(undefined);
    };
    tee.first = createReadableByteStream(nothing, pullFirst, tee.cancelFirst);
    tee.second = createReadableByteStream(nothing, pullSecond, tee.cancelSecond);
    forwardError(reader);
    return [tee.first, tee.second];
  }

  // ---------- readers ----------
  // `requests` are `{ chunk, close, error }`: the steps for each outcome of a read.
  const newReader = (wrapper, byob) => ({ __proto__: null, wrapper, byob, stream: undefined, closed: undefined, requests: newQueue() });

  function readerInitialize(reader, stream) {
    if (isReadableLocked(stream)) throw errors.state("ReadableStream is locked");
    reader.stream = stream;
    stream.reader = reader;
    if (stream.state === "readable") reader.closed = newPromise();
    else if (stream.state === "closed") reader.closed = settled(resolvedWith(undefined));
    else {
      reader.closed = settled(rejectedWith(stream.error));
      setHandled(reader.closed.promise);
    }
  }
  function acquireDefaultReader(stream) {
    const reader = newReader(undefined, false);
    readerInitialize(reader, stream);
    return reader;
  }
  function acquireByobReader(stream) {
    const reader = newReader(undefined, true);
    setUpByobReader(reader, stream);
    return reader;
  }
  function setUpByobReader(reader, stream) {
    if (isReadableLocked(stream)) throw errors.state("ReadableStream is locked");
    if (!stream.controller.byte) throw errors.value("stream", stream.wrapper, "must be a byte stream");
    readerInitialize(reader, stream);
  }
  const readerCancel = (reader, reason) => readableCancel(reader.stream, reason);
  function readerRelease(reader) {
    const { stream } = reader;
    const error = errors.state("Reader released");
    if (stream.state === "readable") reject(reader.closed, error);
    else reader.closed = settled(rejectedWith(error));
    setHandled(reader.closed.promise);
    if (stream.controller.byte) byteReleaseSteps(stream.controller);
    stream.reader = undefined;
    reader.stream = undefined;
    errorRequests(reader, errors.state("Releasing reader"));
  }
  const defaultReaderRelease = readerRelease;
  const byobReaderRelease = readerRelease;
  function defaultReaderRead(reader, request) {
    const { stream } = reader;
    stream.disturbed = true;
    if (stream.state === "closed") request.close();
    else if (stream.state === "errored") request.error(stream.error);
    else if (stream.controller.byte) bytePullSteps(stream.controller, request);
    else defaultPullSteps(stream.controller, request);
  }
  function byobReaderRead(reader, view, min, request) {
    const { stream } = reader;
    stream.disturbed = true;
    if (stream.state === "errored") request.error(stream.error);
    else bytePullInto(stream.controller, view, min, request);
  }
  const unattached = () => errors.state("The reader is not attached to a stream");
  // The request of a script's `read()`.
  function promiseRequest() {
    const read = newPromise();
    return {
      __proto__: null,
      promise: read.promise,
      chunk(chunk) { resolve(read, result(chunk, false)); },
      close(chunk) { resolve(read, result(chunk, true)); },
      error(error) { reject(read, error); },
    };
  }

  class ReadableStreamDefaultReader {
    #record = newReader(this, false);
    static { defaultReaderOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(stream) {
      const record = readableOf(stream);
      if (record === undefined) throw errors.type("stream", "ReadableStream", stream);
      readerInitialize(this.#record, record);
    }
    get closed() { return promised(() => own(defaultReaderOf(this), "ReadableStreamDefaultReader").closed.promise); }
    cancel(reason = undefined) {
      return promised(() => {
        const reader = own(defaultReaderOf(this), "ReadableStreamDefaultReader");
        if (reader.stream === undefined) throw unattached();
        return readerCancel(reader, reason);
      });
    }
    read() {
      return promised(() => {
        const reader = own(defaultReaderOf(this), "ReadableStreamDefaultReader");
        if (reader.stream === undefined) throw unattached();
        const request = promiseRequest();
        defaultReaderRead(reader, request);
        return request.promise;
      });
    }
    releaseLock() {
      const reader = own(defaultReaderOf(this), "ReadableStreamDefaultReader");
      if (reader.stream !== undefined) defaultReaderRelease(reader);
    }
  }
  describe(ReadableStreamDefaultReader, "ReadableStreamDefaultReader", ["closed", "cancel", "read", "releaseLock"]);

  class ReadableStreamBYOBReader {
    #record = newReader(this, true);
    static { byobReaderOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(stream) {
      const record = readableOf(stream);
      if (record === undefined) throw errors.type("stream", "ReadableStream", stream);
      setUpByobReader(this.#record, record);
    }
    get closed() { return promised(() => own(byobReaderOf(this), "ReadableStreamBYOBReader").closed.promise); }
    cancel(reason = undefined) {
      return promised(() => {
        const reader = own(byobReaderOf(this), "ReadableStreamBYOBReader");
        if (reader.stream === undefined) throw unattached();
        return readerCancel(reader, reason);
      });
    }
    read(view, options = undefined) {
      return promised(() => {
        const reader = own(byobReaderOf(this), "ReadableStreamBYOBReader");
        const into = viewed(view, "view");
        const least = dictionary(options, "options")?.min;
        const min = least === undefined ? 1 : enforceRange(least, "options.min");
        if (into.bytes === 0 || bufferBytes(into.buffer) === 0 || isLost(into.buffer)) throw errors.state("View or Viewed ArrayBuffer is zero-length or detached");
        if (min === 0) throw errors.value("options.min", min, "must be greater than 0");
        if (min > into.length) throw errors.range("options.min", into.typed ? "<= view.length" : "<= view.byteLength", min);
        if (reader.stream === undefined) throw unattached();
        const request = promiseRequest();
        byobReaderRead(reader, into, min, request);
        return request.promise;
      });
    }
    releaseLock() {
      const reader = own(byobReaderOf(this), "ReadableStreamBYOBReader");
      if (reader.stream !== undefined) byobReaderRelease(reader);
    }
  }
  describe(ReadableStreamBYOBReader, "ReadableStreamBYOBReader", ["closed", "cancel", "read", "releaseLock"]);

  // ---------- ReadableStreamDefaultController ----------
  class ReadableStreamDefaultController {
    #record;
    static { defaultControllerOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(key = undefined, record = undefined) {
      if (key !== secret) throw errors.illegal();
      this.#record = record;
    }
    get desiredSize() { return readableDesiredSize(own(defaultControllerOf(this), "ReadableStreamDefaultController")); }
    close() {
      const controller = own(defaultControllerOf(this), "ReadableStreamDefaultController");
      if (!canCloseOrEnqueue(controller)) throw errors.state("Controller is already closed");
      defaultControllerClose(controller);
    }
    enqueue(chunk = undefined) {
      const controller = own(defaultControllerOf(this), "ReadableStreamDefaultController");
      if (!canCloseOrEnqueue(controller)) throw errors.state("Controller is already closed");
      defaultControllerEnqueue(controller, chunk);
    }
    error(error = undefined) { defaultControllerError(own(defaultControllerOf(this), "ReadableStreamDefaultController"), error); }
  }
  describe(ReadableStreamDefaultController, "ReadableStreamDefaultController", ["desiredSize", "close", "enqueue", "error"]);

  const newController = (stream, byte, pull, cancel, highWaterMark) => ({
    __proto__: null, wrapper: undefined, byte, stream, queue: newQueue(), total: 0,
    started: false, closeRequested: false, pullAgain: false, pulling: false, highWaterMark, pull, cancel,
  });
  function setUpDefaultController(stream, start, pull, cancel, highWaterMark, size) {
    const controller = newController(stream, false, pull, cancel, highWaterMark);
    controller.size = size;
    stream.controller = controller;
    startReadable(controller, start, defaultControllerError);
  }
  function startReadable(controller, start, fail) {
    then(resolvedWith(start()), () => {
      controller.started = true;
      callPullIfNeeded(controller);
    }, (error) => fail(controller, error));
  }
  // The functions of a script's source, as algorithms.
  function sourceAlgorithms({ self, start, pull, cancel }, controller) {
    return {
      __proto__: null,
      start: start === undefined ? nothing : () => apply(start, self, [controller()]),
      pull: pull === undefined ? noAlgorithm : () => promiseCall(pull, self, [controller()]),
      cancel: cancel === undefined ? noAlgorithm : (reason) => promiseCall(cancel, self, [reason]),
    };
  }
  function setUpDefaultControllerFromSource(stream, source, highWaterMark, size) {
    const wrapper = () => (stream.controller.wrapper ??= new ReadableStreamDefaultController(secret, stream.controller));
    const { start, pull, cancel } = sourceAlgorithms(source, wrapper);
    setUpDefaultController(stream, start, pull, cancel, highWaterMark, size);
  }
  function defaultPullSteps(controller, request) {
    if (controller.queue.length === 0) {
      push(controller.stream.reader.requests, request);
      callPullIfNeeded(controller);
      return;
    }
    const chunk = dequeueValue(controller);
    if (controller.closeRequested && controller.queue.length === 0) {
      clearReadableAlgorithms(controller);
      readableClose(controller.stream);
    } else callPullIfNeeded(controller);
    request.chunk(chunk);
  }
  function defaultCancelSteps(controller, reason) {
    resetQueue(controller);
    const canceled = controller.cancel(reason);
    clearReadableAlgorithms(controller);
    return canceled;
  }
  // Of either kind of controller.
  function callPullIfNeeded(controller) {
    if (!shouldCallPull(controller)) return;
    if (controller.pulling) {
      controller.pullAgain = true;
      return;
    }
    controller.pulling = true;
    then(controller.pull(), () => {
      controller.pulling = false;
      if (!controller.pullAgain) return;
      controller.pullAgain = false;
      callPullIfNeeded(controller);
    }, (error) => { (controller.byte ? byteControllerError : defaultControllerError)(controller, error); });
  }
  function shouldCallPull(controller) {
    const { stream } = controller;
    if (!canCloseOrEnqueue(controller) || !controller.started) return false;
    if (stream.reader !== undefined && stream.reader.requests.length > 0) return true;
    return readableDesiredSize(controller) > 0;
  }
  const canCloseOrEnqueue = (controller) => !controller.closeRequested && controller.stream.state === "readable";
  // Lets go of what the functions hold.
  function clearReadableAlgorithms(controller) { controller.pull = controller.cancel = controller.size = undefined; }
  function readableDesiredSize({ stream, highWaterMark, total }) {
    if (stream.state === "errored") return null;
    return stream.state === "closed" ? 0 : highWaterMark - total;
  }
  function defaultControllerClose(controller) {
    if (!canCloseOrEnqueue(controller)) return;
    controller.closeRequested = true;
    if (controller.queue.length > 0) return;
    clearReadableAlgorithms(controller);
    readableClose(controller.stream);
  }
  function defaultControllerEnqueue(controller, chunk) {
    if (!canCloseOrEnqueue(controller)) return;
    const { stream } = controller;
    if (waitingReads(stream) > 0) fulfillRequest(stream, chunk, false);
    else {
      try {
        const { size } = controller;
        enqueueValueWithSize(controller, chunk, size(chunk));
      } catch (error) {
        defaultControllerError(controller, error);
        throw error;
      }
    }
    callPullIfNeeded(controller);
  }
  function defaultControllerError(controller, error) {
    const { stream } = controller;
    if (stream.state !== "readable") return;
    resetQueue(controller);
    clearReadableAlgorithms(controller);
    readableError(stream, error);
  }

  // ---------- ReadableByteStreamController ----------
  class ReadableByteStreamController {
    #record;
    static { byteControllerOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(key = undefined, record = undefined) {
      if (key !== secret) throw errors.illegal();
      this.#record = record;
    }
    get byobRequest() {
      const request = getByobRequest(own(byteControllerOf(this), "ReadableByteStreamController"));
      return request === null ? null : request.wrapper ??= new ReadableStreamBYOBRequest(secret, request);
    }
    get desiredSize() { return readableDesiredSize(own(byteControllerOf(this), "ReadableByteStreamController")); }
    close() {
      const controller = own(byteControllerOf(this), "ReadableByteStreamController");
      if (controller.closeRequested) throw errors.state("Controller is already closed");
      if (controller.stream.state !== "readable") throw errors.state("ReadableStream is already closed");
      byteControllerClose(controller);
    }
    enqueue(chunk) {
      const controller = own(byteControllerOf(this), "ReadableByteStreamController");
      const view = viewed(chunk, "chunk");
      if (view.bytes === 0 || bufferBytes(view.buffer) === 0) throw errors.state("chunk ArrayBuffer is zero-length or detached");
      if (controller.closeRequested) throw errors.state("Controller is already closed");
      if (controller.stream.state !== "readable") throw errors.state("ReadableStream is already closed");
      byteControllerEnqueue(controller, view);
    }
    error(error = undefined) { byteControllerError(own(byteControllerOf(this), "ReadableByteStreamController"), error); }
  }
  describe(ReadableByteStreamController, "ReadableByteStreamController", ["byobRequest", "desiredSize", "close", "enqueue", "error"]);

  class ReadableStreamBYOBRequest {
    #record;
    static { byobRequestOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(key = undefined, record = undefined) {
      if (key !== secret) throw errors.illegal();
      this.#record = record;
    }
    get view() { return own(byobRequestOf(this), "ReadableStreamBYOBRequest").view; }
    respond(bytesWritten) {
      const request = own(byobRequestOf(this), "ReadableStreamBYOBRequest");
      const count = enforceRange(bytesWritten, "bytesWritten");
      if (request.controller === undefined) throw errors.state("This BYOB request has been invalidated");
      if (isLost(typedBuffer(request.view))) throw errors.state("Viewed ArrayBuffer is detached");
      byteControllerRespond(request.controller, count);
    }
    respondWithNewView(view) {
      const request = own(byobRequestOf(this), "ReadableStreamBYOBRequest");
      const given = viewed(view, "view");
      if (request.controller === undefined) throw errors.state("This BYOB request has been invalidated");
      if (isLost(given.buffer)) throw errors.state("Viewed ArrayBuffer is detached");
      byteControllerRespondWithNewView(request.controller, given);
    }
  }
  describe(ReadableStreamBYOBRequest, "ReadableStreamBYOBRequest", ["view", "respond", "respondWithNewView"]);

  // The queue has `{ buffer, offset, bytes }`; `pullIntos` are the buffers of readers that wait
  // to be filled: `{ buffer, bufferBytes, offset, bytes, filled, least, kind, reader }`, where
  // `filled` and `least` count bytes and `reader` is `default`, `byob` or `none`.
  function setUpByteController(stream, start, pull, cancel, highWaterMark, autoAllocateChunkSize) {
    const controller = newController(stream, true, pull, cancel, highWaterMark);
    controller.autoAllocateChunkSize = autoAllocateChunkSize;
    controller.byobRequest = null;
    controller.pullIntos = newQueue();
    stream.controller = controller;
    startReadable(controller, start, byteControllerError);
  }
  function setUpByteControllerFromSource(stream, source, highWaterMark) {
    const wrapper = () => (stream.controller.wrapper ??= new ReadableByteStreamController(secret, stream.controller));
    const { start, pull, cancel } = sourceAlgorithms(source, wrapper);
    if (source.autoAllocateChunkSize === 0) throw errors.value("source.autoAllocateChunkSize", 0);
    setUpByteController(stream, start, pull, cancel, highWaterMark, source.autoAllocateChunkSize);
  }
  function getByobRequest(controller) {
    if (controller.byobRequest === null && controller.pullIntos.length > 0) {
      const { buffer, offset, bytes, filled } = controller.pullIntos.first.item;
      controller.byobRequest = { __proto__: null, wrapper: undefined, controller, view: new Uint8Array(buffer, offset + filled, bytes - filled) };
    }
    return controller.byobRequest;
  }
  function invalidateByobRequest(controller) {
    if (controller.byobRequest === null) return;
    controller.byobRequest.controller = undefined;
    controller.byobRequest.view = null;
    controller.byobRequest = null;
  }
  function byteCancelSteps(controller, reason) {
    clearPullIntos(controller);
    resetQueue(controller);
    const canceled = controller.cancel(reason);
    clearReadableAlgorithms(controller);
    return canceled;
  }
  function bytePullSteps(controller, request) {
    if (controller.total > 0) {
      fillReadFromQueue(controller, request);
      return;
    }
    const size = controller.autoAllocateChunkSize;
    if (size !== undefined) {
      let buffer;
      try { buffer = new ArrayBuffer(size); } catch (error) {
        request.error(error);
        return;
      }
      push(controller.pullIntos, { __proto__: null, buffer, bufferBytes: size, offset: 0, bytes: size, filled: 0, least: 1, kind: views.Uint8Array, reader: "default" });
    }
    push(controller.stream.reader.requests, request);
    callPullIfNeeded(controller);
  }
  function byteReleaseSteps(controller) {
    if (controller.pullIntos.length === 0) return;
    const first = controller.pullIntos.first.item;
    first.reader = "none";
    controller.pullIntos = newQueue();
    push(controller.pullIntos, first);
  }
  function clearPullIntos(controller) {
    invalidateByobRequest(controller);
    controller.pullIntos = newQueue();
  }
  function shiftPullInto(controller) { return shift(controller.pullIntos); }

  function byteControllerClose(controller) {
    const { stream } = controller;
    if (!canCloseOrEnqueue(controller)) return;
    if (controller.total > 0) {
      controller.closeRequested = true;
      return;
    }
    if (controller.pullIntos.length > 0) {
      const { filled, kind } = controller.pullIntos.first.item;
      if (filled % kind.size !== 0) {
        const error = errors.state("Partial read");
        byteControllerError(controller, error);
        throw error;
      }
    }
    clearReadableAlgorithms(controller);
    readableClose(stream);
  }
  function byteControllerError(controller, error) {
    if (controller.stream.state !== "readable") return;
    clearPullIntos(controller);
    resetQueue(controller);
    clearReadableAlgorithms(controller);
    readableError(controller.stream, error);
  }
  function byteControllerEnqueue(controller, { buffer, offset, bytes }) {
    const { stream } = controller;
    if (!canCloseOrEnqueue(controller)) return;
    if (isLost(buffer)) throw errors.state("chunk ArrayBuffer is zero-length or detached");
    const taken = transferBuffer(buffer);
    if (controller.pullIntos.length > 0) {
      const first = controller.pullIntos.first.item;
      if (isLost(first.buffer)) throw errors.state("Destination ArrayBuffer is detached");
      invalidateByobRequest(controller);
      first.buffer = transferBuffer(first.buffer);
      if (first.reader === "none") enqueueDetachedPullInto(controller, first);
    }
    if (stream.reader !== undefined && !stream.reader.byob) {
      // Reads that wait get what there is first.
      while (stream.reader?.requests.length > 0 && controller.total > 0) fillReadFromQueue(controller, shift(stream.reader.requests));
      if (waitingReads(stream) === 0) enqueueBytes(controller, taken, offset, bytes);
      else {
        if (controller.pullIntos.length > 0) shiftPullInto(controller);
        fulfillRequest(stream, new Uint8Array(taken, offset, bytes), false);
      }
    } else {
      enqueueBytes(controller, taken, offset, bytes);
      if (stream.reader !== undefined) commitAll(controller, fillPullIntos(controller));
    }
    callPullIfNeeded(controller);
  }
  function enqueueBytes(controller, buffer, offset, bytes) {
    push(controller.queue, { __proto__: null, buffer, offset, bytes });
    controller.total += bytes;
  }
  function enqueueClonedBytes(controller, buffer, offset, bytes) {
    let clone;
    try { clone = sliceBuffer(buffer, offset, offset + bytes); } catch (error) {
      byteControllerError(controller, error);
      throw error;
    }
    enqueueBytes(controller, clone, 0, bytes);
  }
  function enqueueDetachedPullInto(controller, { buffer, offset, filled }) {
    if (filled > 0) enqueueClonedBytes(controller, buffer, offset, filled);
    shiftPullInto(controller);
  }
  function fillReadFromQueue(controller, request) {
    const { buffer, offset, bytes } = shift(controller.queue);
    controller.total -= bytes;
    handleQueueDrain(controller);
    request.chunk(new Uint8Array(buffer, offset, bytes));
  }
  function handleQueueDrain(controller) {
    if (controller.total === 0 && controller.closeRequested) {
      clearReadableAlgorithms(controller);
      readableClose(controller.stream);
    } else callPullIfNeeded(controller);
  }

  function bytePullInto(controller, view, min, request) {
    const { stream } = controller;
    const { kind, offset, bytes } = view;
    let buffer;
    try { buffer = transferBuffer(view.buffer); } catch (error) {
      request.error(error);
      return;
    }
    const into = { __proto__: null, buffer, bufferBytes: bufferBytes(buffer), offset, bytes, filled: 0, least: min * kind.size, kind, reader: "byob" };
    if (controller.pullIntos.length > 0) {
      push(controller.pullIntos, into);
      push(stream.reader.requests, request);
      return;
    }
    if (stream.state === "closed") {
      request.close(new kind.Class(buffer, offset, 0));
      return;
    }
    if (controller.total > 0) {
      if (fillFromQueue(controller, into)) {
        const view = filledView(into);
        handleQueueDrain(controller);
        request.chunk(view);
        return;
      }
      if (controller.closeRequested) {
        const error = errors.state("ReadableStream closed");
        byteControllerError(controller, error);
        request.error(error);
        return;
      }
    }
    push(controller.pullIntos, into);
    push(stream.reader.requests, request);
    callPullIfNeeded(controller);
  }
  // Moves bytes from the queue into the buffer of a reader; whether that is enough for it.
  function fillFromQueue(controller, into) {
    let left = least(controller.total, into.bytes - into.filled);
    const end = into.filled + left;
    const aligned = end - (end % into.kind.size);
    const isReady = aligned >= into.least;
    if (isReady) left = aligned - into.filled;
    const { queue } = controller;
    while (left > 0) {
      const head = queue.first.item;
      const count = least(left, head.bytes);
      setBytes(new Uint8Array(into.buffer, into.offset + into.filled, count), new Uint8Array(head.buffer, head.offset, count));
      if (head.bytes === count) shift(queue);
      else {
        head.offset += count;
        head.bytes -= count;
      }
      controller.total -= count;
      into.filled += count;
      left -= count;
    }
    return isReady;
  }
  const filledView = ({ kind, buffer, offset, filled }) => new kind.Class(transferBuffer(buffer), offset, filled / kind.size);
  // The buffers that the queue can fill. Those who wait for them are told by `commitAll`, once
  // nothing is half done: they can run scripts.
  function fillPullIntos(controller) {
    const all = newQueue();
    while (controller.pullIntos.length > 0 && controller.total > 0) {
      const into = controller.pullIntos.first.item;
      if (!fillFromQueue(controller, into)) break;
      shiftPullInto(controller);
      push(all, into);
    }
    return all;
  }
  function commitAll(controller, all) { while (all.length > 0) commitPullInto(controller.stream, shift(all)); }
  function commitPullInto(stream, into) { fulfillRequest(stream, filledView(into), stream.state === "closed"); }

  function byteControllerRespond(controller, count) {
    const first = controller.pullIntos.first.item;
    if (controller.stream.state === "closed") {
      if (count !== 0) throw errors.value("bytesWritten", count);
    } else {
      if (count === 0) throw errors.value("bytesWritten", count);
      if (first.filled + count > first.bytes) throw errors.value("bytesWritten", count, undefined, RangeError);
    }
    first.buffer = transferBuffer(first.buffer);
    respondInternal(controller, count);
  }
  function byteControllerRespondWithNewView(controller, { buffer, offset, bytes }) {
    const first = controller.pullIntos.first.item;
    if (controller.stream.state === "closed") {
      if (bytes !== 0) throw errors.state("View is not zero-length");
    } else if (bytes === 0) throw errors.state("View is zero-length");
    if (first.offset + first.filled !== offset || first.bufferBytes !== bufferBytes(buffer) || first.filled + bytes > first.bytes) {
      throw errors.value("view", undefined, undefined, RangeError);
    }
    first.buffer = transferBuffer(buffer);
    respondInternal(controller, bytes);
  }
  function respondInternal(controller, count) {
    const first = controller.pullIntos.first.item;
    invalidateByobRequest(controller);
    if (controller.stream.state === "closed") respondInClosedState(controller, first);
    else respondInReadableState(controller, count, first);
    callPullIfNeeded(controller);
  }
  function respondInClosedState(controller, first) {
    if (first.reader === "none") shiftPullInto(controller);
    const all = newQueue();
    for (let count = waitingReadsInto(controller.stream); count > 0; count--) push(all, shiftPullInto(controller));
    commitAll(controller, all);
  }
  function respondInReadableState(controller, count, into) {
    into.filled += count;
    if (into.reader === "none") {
      enqueueDetachedPullInto(controller, into);
      commitAll(controller, fillPullIntos(controller));
      return;
    }
    if (into.filled < into.least) return;
    shiftPullInto(controller);
    // What does not fill an element is for the next.
    const rest = into.filled % into.kind.size;
    if (rest > 0) {
      enqueueClonedBytes(controller, into.buffer, into.offset + into.filled - rest, rest);
      into.filled -= rest;
    }
    const all = fillPullIntos(controller);
    commitPullInto(controller.stream, into);
    commitAll(controller, all);
  }

  // ---------- WritableStream ----------
  const newWritable = (wrapper) => ({
    __proto__: null, wrapper, state: "writable", error: undefined, writer: undefined, controller: undefined, backpressure: false,
    // Promises of `write` and `close`, waiting and being done, and of `abort`.
    writes: newQueue(), writeInFlight: undefined, close: undefined, closeInFlight: undefined, pendingAbort: undefined, over: undefined,
  });

  class WritableStream {
    #record = newWritable(this);
    static { writableOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(underlyingSink = undefined, strategy = undefined) {
      const stream = this.#record;
      if (underlyingSink === secret) return;
      if (underlyingSink === undefined) underlyingSink = { __proto__: null };
      else if (!isObject(underlyingSink)) throw errors.type("sink", "Object", underlyingSink);
      strategy = strategyOf(strategy, "strategy");
      const abort = member(underlyingSink, "abort", "sink.abort");
      const close = member(underlyingSink, "close", "sink.close");
      const start = member(underlyingSink, "start", "sink.start");
      const { type } = underlyingSink;
      const write = member(underlyingSink, "write", "sink.write");
      if (type !== undefined) throw errors.value("type", type, undefined, RangeError);
      const size = extractSizeAlgorithm(strategy);
      const highWaterMark = extractHighWaterMark(strategy, 1);
      const controller = () => (stream.controller.wrapper ??= new WritableStreamDefaultController(secret, stream.controller));
      setUpWritableController(
        stream,
        start === undefined ? nothing : () => apply(start, underlyingSink, [controller()]),
        write === undefined ? noAlgorithm : (chunk) => promiseCall(write, underlyingSink, [chunk, controller()]),
        close === undefined ? noAlgorithm : () => promiseCall(close, underlyingSink, []),
        abort === undefined ? noAlgorithm : (reason) => promiseCall(abort, underlyingSink, [reason]),
        highWaterMark, size,
      );
    }
    get locked() { return isWritableLocked(own(writableOf(this), "WritableStream")); }
    abort(reason = undefined) {
      return promised(() => {
        const stream = own(writableOf(this), "WritableStream");
        if (isWritableLocked(stream)) throw errors.state("WritableStream is locked");
        return writableAbort(stream, reason);
      });
    }
    close() {
      return promised(() => {
        const stream = own(writableOf(this), "WritableStream");
        if (isWritableLocked(stream)) throw errors.state("WritableStream is locked");
        if (closeQueuedOrInFlight(stream)) throw errors.state("Failure closing WritableStream");
        return writableClose(stream);
      });
    }
    getWriter() {
      own(writableOf(this), "WritableStream");
      return new WritableStreamDefaultWriter(this);
    }
  }
  describe(WritableStream, "WritableStream", ["locked", "abort", "close", "getWriter"]);

  const isWritableLocked = (stream) => stream.writer !== undefined;

  function createWritable(start, write, close, abort, highWaterMark, size) {
    const stream = writableOf(new WritableStream(secret));
    setUpWritableController(stream, start, write, close, abort, highWaterMark, size);
    return stream;
  }
  function writableAbort(stream, reason) {
    if (stream.state === "closed" || stream.state === "errored") return resolvedWith(undefined);
    signalAbort(stream.controller, reason);
    // Its listeners can have done anything.
    if (stream.state === "closed" || stream.state === "errored") return resolvedWith(undefined);
    if (stream.pendingAbort !== undefined) return stream.pendingAbort.done.promise;
    const wasAlreadyErroring = stream.state === "erroring";
    if (wasAlreadyErroring) reason = undefined;
    const done = newPromise();
    stream.pendingAbort = { __proto__: null, done, reason, wasAlreadyErroring };
    if (!wasAlreadyErroring) startErroring(stream, reason);
    return done.promise;
  }
  function writableClose(stream) {
    if (stream.state === "closed" || stream.state === "errored") return rejectedWith(errors.state("WritableStream is closed"));
    const { writer, controller } = stream;
    const close = stream.close = newPromise();
    if (writer !== undefined && stream.backpressure && stream.state === "writable") resolve(writer.ready, undefined);
    enqueueValueWithSize(controller, closing, 0);
    advanceQueueIfNeeded(controller);
    return close.promise;
  }
  const closeQueuedOrInFlight = (stream) => stream.close !== undefined || stream.closeInFlight !== undefined;
  function dealWithRejection(stream, error) {
    if (stream.state === "writable") startErroring(stream, error);
    else finishErroring(stream);
  }
  function startErroring(stream, reason) {
    const { controller, writer } = stream;
    stream.state = "erroring";
    stream.error = reason;
    if (writer !== undefined) ensureRejected(writer, "ready", reason);
    if (stream.writeInFlight === undefined && stream.closeInFlight === undefined && controller.started) finishErroring(stream);
  }
  function finishErroring(stream) {
    stream.state = "errored";
    resetQueue(stream.controller);
    const { error, writes } = stream;
    stream.writes = newQueue();
    while (writes.length > 0) reject(shift(writes), error);
    const abort = stream.pendingAbort;
    if (abort === undefined) {
      rejectClose(stream);
      return;
    }
    stream.pendingAbort = undefined;
    if (abort.wasAlreadyErroring) {
      reject(abort.done, error);
      rejectClose(stream);
      return;
    }
    const { controller } = stream;
    const aborted = controller.abort(abort.reason);
    clearWritableAlgorithms(controller);
    then(aborted, () => {
      resolve(abort.done, undefined);
      rejectClose(stream);
    }, (error) => {
      reject(abort.done, error);
      rejectClose(stream);
    });
  }
  function finishInFlightClose(stream) {
    resolve(stream.closeInFlight, undefined);
    stream.closeInFlight = undefined;
    if (stream.state === "erroring") {
      // The error came too late to stop it.
      stream.error = undefined;
      if (stream.pendingAbort !== undefined) {
        resolve(stream.pendingAbort.done, undefined);
        stream.pendingAbort = undefined;
      }
    }
    stream.state = "closed";
    if (stream.over !== undefined) resolve(stream.over, undefined);
    if (stream.writer !== undefined) resolve(stream.writer.closed, undefined);
  }
  function finishInFlightCloseWithError(stream, error) {
    reject(stream.closeInFlight, error);
    stream.closeInFlight = undefined;
    if (stream.pendingAbort !== undefined) {
      reject(stream.pendingAbort.done, error);
      stream.pendingAbort = undefined;
    }
    dealWithRejection(stream, error);
  }
  function rejectClose(stream) {
    if (stream.over !== undefined) reject(stream.over, stream.error);
    if (stream.close !== undefined) {
      reject(stream.close, stream.error);
      stream.close = undefined;
    }
    const { writer } = stream;
    if (writer !== undefined) {
      reject(writer.closed, stream.error);
      setHandled(writer.closed.promise);
    }
  }
  function updateBackpressure(stream, backpressure) {
    const { writer } = stream;
    if (writer !== undefined && backpressure !== stream.backpressure) {
      if (backpressure) writer.ready = newPromise();
      else resolve(writer.ready, undefined);
    }
    stream.backpressure = backpressure;
  }

  // ---------- WritableStreamDefaultWriter ----------
  const newWriter = (wrapper) => ({ __proto__: null, wrapper, stream: undefined, ready: undefined, closed: undefined });
  function setUpWriter(writer, stream) {
    if (isWritableLocked(stream)) throw errors.state("WritableStream is locked");
    writer.stream = stream;
    stream.writer = writer;
    if (stream.state === "writable") {
      writer.ready = !closeQueuedOrInFlight(stream) && stream.backpressure ? newPromise() : settled(resolvedWith(undefined));
      writer.closed = newPromise();
    } else if (stream.state === "closed") {
      writer.ready = settled(resolvedWith(undefined));
      writer.closed = settled(resolvedWith(undefined));
    } else {
      writer.ready = settled(rejectedWith(stream.error));
      setHandled(writer.ready.promise);
      if (stream.state === "erroring") writer.closed = newPromise();
      else {
        writer.closed = settled(rejectedWith(stream.error));
        setHandled(writer.closed.promise);
      }
    }
  }
  function acquireWriter(stream) {
    const writer = newWriter(undefined);
    setUpWriter(writer, stream);
    return writer;
  }
  // `which` is `ready` or `closed`.
  function ensureRejected(writer, which, error) {
    if (writer[which].pending) reject(writer[which], error);
    else writer[which] = settled(rejectedWith(error));
    setHandled(writer[which].promise);
  }
  function writerCloseWithErrorPropagation({ stream }) {
    if (closeQueuedOrInFlight(stream) || stream.state === "closed") return resolvedWith(undefined);
    if (stream.state === "errored") return rejectedWith(stream.error);
    return writableClose(stream);
  }
  function writerRelease(writer) {
    const error = errors.state("Writer has been released");
    ensureRejected(writer, "ready", error);
    ensureRejected(writer, "closed", error);
    writer.stream.writer = undefined;
    writer.stream = undefined;
  }
  function writerWrite(writer, chunk) {
    const { stream } = writer;
    const { controller } = stream;
    const size = chunkSize(controller, chunk);
    // `size` can be a script's, which may have released the writer.
    if (stream !== writer.stream) return rejectedWith(errors.state("Mismatched WritableStreams"));
    if (stream.state === "errored") return rejectedWith(stream.error);
    if (closeQueuedOrInFlight(stream) || stream.state === "closed") return rejectedWith(errors.state("WritableStream is closed"));
    if (stream.state === "erroring") return rejectedWith(stream.error);
    const write = newPromise();
    push(stream.writes, write);
    writableControllerWrite(controller, chunk, size);
    return write.promise;
  }
  const unbound = () => errors.state("Writer is not bound to a WritableStream");

  class WritableStreamDefaultWriter {
    #record = newWriter(this);
    static { writerOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(stream) {
      const record = writableOf(stream);
      if (record === undefined) throw errors.type("stream", "WritableStream", stream);
      setUpWriter(this.#record, record);
    }
    get closed() { return promised(() => own(writerOf(this), "WritableStreamDefaultWriter").closed.promise); }
    get desiredSize() {
      const { stream } = own(writerOf(this), "WritableStreamDefaultWriter");
      if (stream === undefined) throw unbound();
      if (stream.state === "errored" || stream.state === "erroring") return null;
      return stream.state === "closed" ? 0 : stream.controller.highWaterMark - stream.controller.total;
    }
    get ready() { return promised(() => own(writerOf(this), "WritableStreamDefaultWriter").ready.promise); }
    abort(reason = undefined) {
      return promised(() => {
        const { stream } = own(writerOf(this), "WritableStreamDefaultWriter");
        if (stream === undefined) throw unbound();
        return writableAbort(stream, reason);
      });
    }
    close() {
      return promised(() => {
        const { stream } = own(writerOf(this), "WritableStreamDefaultWriter");
        if (stream === undefined) throw unbound();
        if (closeQueuedOrInFlight(stream)) throw errors.state("Failure to close WritableStream");
        return writableClose(stream);
      });
    }
    releaseLock() {
      const writer = own(writerOf(this), "WritableStreamDefaultWriter");
      if (writer.stream !== undefined) writerRelease(writer);
    }
    write(chunk = undefined) {
      return promised(() => {
        const writer = own(writerOf(this), "WritableStreamDefaultWriter");
        if (writer.stream === undefined) throw unbound();
        return writerWrite(writer, chunk);
      });
    }
  }
  describe(WritableStreamDefaultWriter, "WritableStreamDefaultWriter", ["closed", "desiredSize", "ready", "abort", "close", "releaseLock", "write"]);

  // ---------- WritableStreamDefaultController ----------
  const closing = Symbol(); // In the queue: the stream is to be closed.
  class WritableStreamDefaultController {
    #record;
    static { writableControllerOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(key = undefined, record = undefined) {
      if (key !== secret) throw errors.illegal();
      this.#record = record;
    }
    get signal() { return abortControllerOf(own(writableControllerOf(this), "WritableStreamDefaultController")).signal; }
    error(error = undefined) {
      const controller = own(writableControllerOf(this), "WritableStreamDefaultController");
      if (controller.stream.state === "writable") writableControllerError(controller, error);
    }
  }
  describe(WritableStreamDefaultController, "WritableStreamDefaultController", ["signal", "error"]);

  // Made when a script asks for the signal, which few do.
  function abortControllerOf(controller) {
    if (controller.abortController === undefined) {
      controller.abortController = newAbortController();
      if (controller.isAborted) controller.abortController.abort(controller.abortReason);
    }
    return controller.abortController;
  }
  function signalAbort(controller, reason) {
    if (controller.isAborted) return;
    controller.isAborted = true;
    controller.abortReason = reason;
    controller.abortController?.abort(reason);
  }
  function setUpWritableController(stream, start, write, close, abort, highWaterMark, size) {
    const controller = stream.controller = {
      __proto__: null, wrapper: undefined, stream, queue: newQueue(), total: 0, started: false, highWaterMark, size, write, close, abort,
      abortController: undefined, isAborted: false, abortReason: undefined,
    };
    updateBackpressure(stream, hasWritableBackpressure(controller));
    then(resolvedWith(start()), () => {
      controller.started = true;
      advanceQueueIfNeeded(controller);
    }, (error) => {
      controller.started = true;
      dealWithRejection(stream, error);
    });
  }
  function clearWritableAlgorithms(controller) { controller.write = controller.close = controller.abort = controller.size = undefined; }
  const hasWritableBackpressure = ({ highWaterMark, total }) => highWaterMark - total <= 0;
  function chunkSize(controller, chunk) {
    const { size } = controller;
    if (size === undefined) return 1;
    try { return size(chunk); } catch (error) {
      writableControllerErrorIfNeeded(controller, error);
      return 1;
    }
  }
  function writableControllerWrite(controller, chunk, size) {
    const { stream } = controller;
    try { enqueueValueWithSize(controller, chunk, size); } catch (error) {
      writableControllerErrorIfNeeded(controller, error);
      return;
    }
    if (!closeQueuedOrInFlight(stream) && stream.state === "writable") updateBackpressure(stream, hasWritableBackpressure(controller));
    advanceQueueIfNeeded(controller);
  }
  function advanceQueueIfNeeded(controller) {
    const { stream } = controller;
    if (!controller.started || stream.writeInFlight !== undefined) return;
    if (stream.state === "erroring") {
      finishErroring(stream);
      return;
    }
    if (controller.queue.length === 0) return;
    const { value } = controller.queue.first.item;
    if (value === closing) processClose(controller);
    else processWrite(controller, value);
  }
  function processClose(controller) {
    const { stream } = controller;
    stream.closeInFlight = stream.close;
    stream.close = undefined;
    dequeueValue(controller);
    const closed = controller.close();
    clearWritableAlgorithms(controller);
    then(closed, () => finishInFlightClose(stream), (error) => finishInFlightCloseWithError(stream, error));
  }
  function processWrite(controller, chunk) {
    const { stream } = controller;
    stream.writeInFlight = shift(stream.writes);
    then(controller.write(chunk), () => {
      resolve(stream.writeInFlight, undefined);
      stream.writeInFlight = undefined;
      dequeueValue(controller);
      if (!closeQueuedOrInFlight(stream) && stream.state === "writable") updateBackpressure(stream, hasWritableBackpressure(controller));
      advanceQueueIfNeeded(controller);
    }, (error) => {
      if (stream.state === "writable") clearWritableAlgorithms(controller);
      reject(stream.writeInFlight, error);
      stream.writeInFlight = undefined;
      dealWithRejection(stream, error);
    });
  }
  function writableControllerErrorIfNeeded(controller, error) {
    if (controller.stream.state === "writable") writableControllerError(controller, error);
  }
  function writableControllerError(controller, error) {
    clearWritableAlgorithms(controller);
    startErroring(controller.stream, error);
  }

  // ---------- TransformStream ----------
  class TransformStream {
    #record = { __proto__: null, wrapper: this, readable: undefined, writable: undefined, controller: undefined, backpressure: undefined, change: undefined };
    static { transformOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(transformer = undefined, writableStrategy = undefined, readableStrategy = undefined) {
      const stream = this.#record;
      if (transformer === secret) return;
      if (transformer === undefined) transformer = { __proto__: null };
      else if (!isObject(transformer)) throw errors.type("transformer", "Object", transformer);
      writableStrategy = strategyOf(writableStrategy, "writableStrategy");
      readableStrategy = strategyOf(readableStrategy, "readableStrategy");
      const cancel = member(transformer, "cancel", "transformer.cancel");
      const flush = member(transformer, "flush", "transformer.flush");
      const { readableType } = transformer;
      const start = member(transformer, "start", "transformer.start");
      const transform = member(transformer, "transform", "transformer.transform");
      const { writableType } = transformer;
      if (readableType !== undefined) throw errors.value("transformer.readableType", readableType, undefined, RangeError);
      if (writableType !== undefined) throw errors.value("transformer.writableType", writableType, undefined, RangeError);
      const readableMark = extractHighWaterMark(readableStrategy, 0);
      const readableSize = extractSizeAlgorithm(readableStrategy);
      const writableMark = extractHighWaterMark(writableStrategy, 1);
      const writableSize = extractSizeAlgorithm(writableStrategy);
      const started = newPromise();
      initializeTransform(stream, started.promise, writableMark, writableSize, readableMark, readableSize);
      const controller = () => (stream.controller.wrapper ??= new TransformStreamDefaultController(secret, stream.controller));
      setUpTransformController(
        stream,
        transform === undefined ? undefined : (chunk) => promiseCall(transform, transformer, [chunk, controller()]),
        flush === undefined ? noAlgorithm : () => promiseCall(flush, transformer, [controller()]),
        cancel === undefined ? noAlgorithm : (reason) => promiseCall(cancel, transformer, [reason]),
      );
      resolve(started, start === undefined ? undefined : apply(start, transformer, [controller()]));
    }
    get readable() { return own(transformOf(this), "TransformStream").readable.wrapper; }
    get writable() { return own(transformOf(this), "TransformStream").writable.wrapper; }
  }
  describe(TransformStream, "TransformStream", ["readable", "writable"]);

  // A transform stream of the platform's own.
  function createTransform(transform, flush, cancel = noAlgorithm) {
    const stream = transformOf(new TransformStream(secret));
    initializeTransform(stream, undefined, 1, () => 1, 0, () => 1);
    const { controller } = setUpTransformController(stream, (chunk) => promised(() => resolvedWith(transform(chunk, controller))), () => promised(() => resolvedWith(flush(controller))), cancel);
    return stream;
  }
  function initializeTransform(stream, started, writableMark, writableSize, readableMark, readableSize) {
    const start = () => started;
    stream.writable = createWritable(start, (chunk) => sinkWrite(stream, chunk), () => sinkClose(stream), (reason) => sinkAbort(stream, reason), writableMark, writableSize);
    const pull = () => {
      setTransformBackpressure(stream, false);
      return stream.change.promise;
    };
    stream.readable = createReadable(start, pull, (reason) => sourceCancel(stream, reason), readableMark, readableSize);
    setTransformBackpressure(stream, true);
  }
  function transformError(stream, error) {
    defaultControllerError(stream.readable.controller, error);
    errorWritableAndUnblockWrite(stream, error);
  }
  function errorWritableAndUnblockWrite(stream, error) {
    clearTransformAlgorithms(stream.controller);
    writableControllerErrorIfNeeded(stream.writable.controller, error);
    unblockWrite(stream);
  }
  function unblockWrite(stream) { if (stream.backpressure) setTransformBackpressure(stream, false); }
  function setTransformBackpressure(stream, backpressure) {
    if (stream.change !== undefined) resolve(stream.change, undefined);
    stream.change = newPromise();
    stream.backpressure = backpressure;
  }
  function sinkWrite(stream, chunk) {
    const { controller } = stream;
    if (!stream.backpressure) return performTransform(controller, chunk);
    return then(stream.change.promise, () => {
      const { writable } = stream;
      if (writable.state === "erroring") throw writable.error;
      return performTransform(controller, chunk);
    });
  }
  // Runs `algorithm` once for whichever comes first of closing, aborting and canceling; `end`
  // is for when it is done, and returns whether the other side had failed.
  function finishOnce(controller, algorithm, end, failed) {
    if (controller.finished !== undefined) return controller.finished.promise;
    const finished = controller.finished = newPromise();
    const done = algorithm();
    clearTransformAlgorithms(controller);
    then(done, () => {
      const other = end();
      if (other === undefined) resolve(finished, undefined);
      else reject(finished, other.error);
    }, (error) => {
      failed(error);
      reject(finished, error);
    });
    return finished.promise;
  }
  function sinkAbort({ controller, readable }, reason) {
    return finishOnce(controller, () => controller.cancel(reason), () => {
      if (readable.state === "errored") return readable;
      defaultControllerError(readable.controller, reason);
      return undefined;
    }, (error) => defaultControllerError(readable.controller, error));
  }
  function sinkClose({ controller, readable }) {
    return finishOnce(controller, () => controller.flush(), () => {
      if (readable.state === "errored") return readable;
      defaultControllerClose(readable.controller);
      return undefined;
    }, (error) => defaultControllerError(readable.controller, error));
  }
  function sourceCancel(stream, reason) {
    const { controller, writable } = stream;
    return finishOnce(controller, () => controller.cancel(reason), () => {
      if (writable.state === "errored") return writable;
      writableControllerErrorIfNeeded(writable.controller, reason);
      unblockWrite(stream);
      return undefined;
    }, (error) => {
      writableControllerErrorIfNeeded(writable.controller, error);
      unblockWrite(stream);
    });
  }

  class TransformStreamDefaultController {
    #record;
    static { transformControllerOf = (value) => (isObject(value) && #record in value ? value.#record : undefined); }
    constructor(key = undefined, record = undefined) {
      if (key !== secret) throw errors.illegal();
      this.#record = record;
    }
    get desiredSize() { return readableDesiredSize(own(transformControllerOf(this), "TransformStreamDefaultController").stream.readable.controller); }
    enqueue(chunk = undefined) { transformEnqueue(own(transformControllerOf(this), "TransformStreamDefaultController"), chunk); }
    error(reason = undefined) { transformError(own(transformControllerOf(this), "TransformStreamDefaultController").stream, reason); }
    terminate() { transformTerminate(own(transformControllerOf(this), "TransformStreamDefaultController")); }
  }
  describe(TransformStreamDefaultController, "TransformStreamDefaultController", ["desiredSize", "enqueue", "error", "terminate"]);

  function setUpTransformController(stream, transform, flush, cancel) {
    const controller = stream.controller = { __proto__: null, wrapper: undefined, stream, transform, flush, cancel, finished: undefined };
    controller.transform ??= (chunk) => promised(() => {
      transformEnqueue(controller, chunk);
      return resolvedWith(undefined);
    });
    return stream;
  }
  function clearTransformAlgorithms(controller) { controller.transform = controller.flush = controller.cancel = undefined; }
  function transformEnqueue({ stream }, chunk) {
    const { readable } = stream;
    if (!canCloseOrEnqueue(readable.controller)) throw errors.state("Unable to enqueue");
    try { defaultControllerEnqueue(readable.controller, chunk); } catch (error) {
      errorWritableAndUnblockWrite(stream, error);
      throw readable.error;
    }
    const backpressure = !shouldCallPull(readable.controller);
    if (backpressure !== stream.backpressure) setTransformBackpressure(stream, true);
  }
  function performTransform(controller, chunk) {
    return then(controller.transform(chunk), undefined, (error) => {
      transformError(controller.stream, error);
      throw error;
    });
  }
  function transformTerminate({ stream }) {
    defaultControllerClose(stream.readable.controller);
    errorWritableAndUnblockWrite(stream, errors.state("TransformStream has been terminated"));
  }

  // ---------- queuing strategies ----------
  function highWaterMarkOf(init) {
    if (init === undefined) throw errors.type("init", "object", init);
    const given = dictionary(init, "init")?.highWaterMark;
    if (given === undefined) throw errors.missing("init.highWaterMark");
    return +given;
  }
  // The functions are the same for all strategies, and no constructors.
  const byteLengthSize = { size(chunk) { return chunk.byteLength; } }.size;
  const countSize = { size() { return 1; } }.size;
  class ByteLengthQueuingStrategy {
    #highWaterMark;
    constructor(init) { this.#highWaterMark = highWaterMarkOf(init); }
    get highWaterMark() {
      if (!(#highWaterMark in this)) throw errors.receiver("ByteLengthQueuingStrategy");
      return this.#highWaterMark;
    }
    get size() {
      if (!(#highWaterMark in this)) throw errors.receiver("ByteLengthQueuingStrategy");
      return byteLengthSize;
    }
  }
  describe(ByteLengthQueuingStrategy, "ByteLengthQueuingStrategy", ["highWaterMark", "size"]);
  class CountQueuingStrategy {
    #highWaterMark;
    constructor(init) { this.#highWaterMark = highWaterMarkOf(init); }
    get highWaterMark() {
      if (!(#highWaterMark in this)) throw errors.receiver("CountQueuingStrategy");
      return this.#highWaterMark;
    }
    get size() {
      if (!(#highWaterMark in this)) throw errors.receiver("CountQueuingStrategy");
      return countSize;
    }
  }
  describe(CountQueuingStrategy, "CountQueuingStrategy", ["highWaterMark", "size"]);

  // ---------- text ----------
  const encodeText = TextEncoder.prototype.encode, decodeText = TextDecoder.prototype.decode;
  const unitAt = uncurry(String.prototype.charCodeAt), part = uncurry(String.prototype.slice);
  const isHighSurrogate = (unit) => unit >= 0xd800 && unit <= 0xdbff;

  class TextEncoderStream {
    #transform;
    constructor() {
      const encoder = new TextEncoder();
      // The first half of a character whose second may come with the next chunk.
      let half = "";
      this.#transform = createTransform((chunk, controller) => {
        let text = half + `${chunk}`;
        half = "";
        if (text !== "" && isHighSurrogate(unitAt(text, text.length - 1))) {
          half = part(text, -1);
          text = part(text, 0, -1);
        }
        if (text !== "") transformEnqueue(controller, apply(encodeText, encoder, [text]));
      }, (controller) => {
        if (half !== "") transformEnqueue(controller, new Uint8Array([0xef, 0xbf, 0xbd]));
      });
    }
    get encoding() { this.#transform; return "utf-8"; }
    get readable() { return this.#transform.readable.wrapper; }
    get writable() { return this.#transform.writable.wrapper; }
  }
  describe(TextEncoderStream, "TextEncoderStream", ["encoding", "readable", "writable"]);

  const streaming = { __proto__: null, stream: true };
  class TextDecoderStream {
    #decoder;
    #transform;
    constructor(label = "utf-8", options = undefined) {
      options = dictionary(options, "options");
      const decoder = this.#decoder = new TextDecoder(label, { __proto__: null, fatal: !!options?.fatal, ignoreBOM: !!options?.ignoreBOM });
      this.#transform = createTransform((chunk, controller) => {
        // `undefined` would be taken for no bytes.
        if (!isObject(chunk)) throw errors.type("chunk", "BufferSource", chunk);
        const text = apply(decodeText, decoder, [chunk, streaming]);
        if (text !== "") transformEnqueue(controller, text);
      }, (controller) => {
        const text = apply(decodeText, decoder, []);
        if (text !== "") transformEnqueue(controller, text);
      });
    }
    get encoding() { return this.#decoder.encoding; }
    get fatal() { return this.#decoder.fatal; }
    get ignoreBOM() { return this.#decoder.ignoreBOM; }
    get readable() { return this.#transform.readable.wrapper; }
    get writable() { return this.#transform.writable.wrapper; }
  }
  describe(TextDecoderStream, "TextDecoderStream", ["encoding", "fatal", "ignoreBOM", "readable", "writable"]);

  // ---------- compression (the Compression Standard) ----------
  // `env.compression`: `open(isCompressing, format)` gives a handle or `undefined` for a format
  // it does not have; `run(handle, bytes, isEnd)` works on bytes (`undefined`: on those it has)
  // and gives `[bytes, whether there may be more]`, a bounded amount at a time, or throws;
  // `close(handle)`.
  const { compression } = env;
  function compressor(isCompressing, format, name) {
    format = `${format}`;
    const handle = compression.open(isCompressing, format);
    if (handle === undefined) throw errors.choice(`Failed to construct '${name}': 1st argument '${format}' is not a valid enum value of type CompressionFormat.`);
    const over = () => compression.close(handle);
    // What a chunk becomes can be a thousand times as much: the rest waits until somebody reads.
    const work = (stream, controller, bytes, isEnd) => {
      while (true) {
        let out, isMore;
        try { [out, isMore] = compression.run(handle, bytes, isEnd); } catch (error) {
          over();
          throw error;
        }
        bytes = undefined;
        if (out.length > 0) {
          if (!canCloseOrEnqueue(stream.readable.controller)) return undefined;
          transformEnqueue(controller, out);
        }
        if (!isMore) return undefined;
        if (stream.backpressure) {
          return then(stream.change.promise, () => (canCloseOrEnqueue(stream.readable.controller) ? work(stream, controller, undefined, isEnd) : undefined));
        }
      }
    };
    const stream = createTransform((chunk, controller) => work(stream, controller, sourceBytes(chunk), false), (controller) => {
      const ended = work(stream, controller, new Uint8Array(0), true);
      if (ended !== undefined) return then(ended, over);
      over();
      return undefined;
    }, () => {
      over();
      return resolvedWith(undefined);
    });
    return stream;
  }
  // The bytes of a `BufferSource`.
  function sourceBytes(chunk) {
    if (isView(chunk)) {
      const { buffer, offset, bytes } = viewed(chunk, "chunk");
      return isLost(buffer) ? new Uint8Array(0) : new Uint8Array(buffer, offset, bytes);
    }
    let lost;
    try { lost = bufferDetached(chunk); } catch { throw errors.type("chunk", "BufferSource", chunk); }
    if (bufferResizable(chunk)) throw errors.value("chunk", chunk, "must not be a resizable ArrayBuffer");
    return lost ? new Uint8Array(0) : new Uint8Array(chunk);
  }
  class CompressionStream {
    #transform;
    constructor(format) { this.#transform = compressor(true, format, "CompressionStream"); }
    get readable() { return this.#transform.readable.wrapper; }
    get writable() { return this.#transform.writable.wrapper; }
  }
  describe(CompressionStream, "CompressionStream", ["readable", "writable"]);
  class DecompressionStream {
    #transform;
    constructor(format) { this.#transform = compressor(false, format, "DecompressionStream"); }
    get readable() { return this.#transform.readable.wrapper; }
    get writable() { return this.#transform.writable.wrapper; }
  }
  describe(DecompressionStream, "DecompressionStream", ["readable", "writable"]);

  // ---------- for inspectors ----------
  if (show !== undefined) {
    showAs(ReadableStream, function () {
      const { state, controller } = readableOf(this);
      return { locked: this.locked, state, supportsBYOB: controller.byte };
    });
    showAs(ReadableStreamDefaultReader, function () {
      const { stream, requests, closed } = defaultReaderOf(this);
      return { stream: stream?.wrapper, readRequests: requests.length, close: closed.promise };
    });
    showAs(ReadableStreamBYOBReader, function () {
      const { stream, requests, closed } = byobReaderOf(this);
      return { stream: stream?.wrapper, readIntoRequests: requests.length, close: closed.promise };
    });
    showAs(ReadableStreamBYOBRequest, function () {
      const { view, controller } = byobRequestOf(this);
      return { view, controller: controller?.wrapper };
    });
    showAs(ReadableStreamDefaultController, () => ({}));
    showAs(ReadableByteStreamController, () => ({}));
    showAs(WritableStream, function () { return { locked: this.locked, state: writableOf(this).state }; });
    showAs(WritableStreamDefaultWriter, function () {
      const { stream, closed, ready } = writerOf(this);
      return { stream: stream?.wrapper, close: closed.promise, ready: ready.promise, desiredSize: stream === undefined ? undefined : this.desiredSize };
    });
    showAs(WritableStreamDefaultController, function () { return { stream: writableControllerOf(this).stream.wrapper }; });
    showAs(TransformStream, function () { return { readable: this.readable, writable: this.writable, backpressure: transformOf(this).backpressure }; });
    showAs(TransformStreamDefaultController, function () { return { stream: transformControllerOf(this).stream.wrapper }; });
    showAs(ByteLengthQueuingStrategy, function () { return { highWaterMark: this.highWaterMark }; });
    showAs(CountQueuingStrategy, function () { return { highWaterMark: this.highWaterMark }; });
    showAs(TextEncoderStream, function () { return { encoding: this.encoding, readable: this.readable, writable: this.writable }; });
    showAs(TextDecoderStream, function () { return { encoding: this.encoding, fatal: this.fatal, ignoreBOM: this.ignoreBOM, readable: this.readable, writable: this.writable }; });
    showAs(CompressionStream, function () { return { readable: this.readable, writable: this.writable }; });
    showAs(DecompressionStream, function () { return { readable: this.readable, writable: this.writable }; });
  }

  // ---------- for the rest of the platform ----------
  const classes = {
    __proto__: null,
    ReadableStream, ReadableStreamDefaultReader, ReadableStreamBYOBReader, ReadableStreamBYOBRequest, ReadableByteStreamController, ReadableStreamDefaultController,
    TransformStream, TransformStreamDefaultController, WritableStream, WritableStreamDefaultWriter, WritableStreamDefaultController,
    ByteLengthQueuingStrategy, CountQueuingStrategy, TextEncoderStream, TextDecoderStream,
  };
  if (compression !== undefined) {
    classes.CompressionStream = CompressionStream;
    classes.DecompressionStream = DecompressionStream;
  }

  // The most bytes of a chunk of `ofBytes`.
  const PIECE = 65536;
  const internals = {
    __proto__: null,
    isReadable: (value) => readableOf(value) !== undefined,
    isWritable: (value) => writableOf(value) !== undefined,
    isTransform: (value) => transformOf(value) !== undefined,
    // Whether it is a stream, which cannot be cloned.
    isStream: (value) => readableOf(value) !== undefined || writableOf(value) !== undefined || transformOf(value) !== undefined,
    // `readable`, `closed` or `errored`; `writable`, `erroring`, `closed` or `errored`.
    stateOf: (value) => (readableOf(value) ?? writableOf(value)).state,
    errorOf: (value) => (readableOf(value) ?? writableOf(value)).error,
    isLocked: (value) => isReadableLocked(readableOf(value)),
    isDisturbed: (value) => readableOf(value).disturbed,
    // A promise that is settled once the stream is closed or broken, whoever uses it.
    whenOver(value) {
      const stream = readableOf(value) ?? writableOf(value);
      if (stream.state === "closed") return resolvedWith(undefined);
      if (stream.state === "errored") return rejectedWith(stream.error);
      stream.over ??= newPromise();
      return stream.over.promise;
    },
    // Breaks it, as its controller can.
    fail(value, error) {
      const stream = readableOf(value);
      if (stream === undefined) writableControllerErrorIfNeeded(writableOf(value).controller, error);
      else (stream.controller.byte ? byteControllerError : defaultControllerError)(stream.controller, error);
    },
    // Two streams, of which the second gets clones of the chunks.
    tee(value) {
      const [first, second] = readableTee(readableOf(value), true);
      return [first.wrapper, second.wrapper];
    },
    // A byte stream of an `Uint8Array`, whose bytes are copied a piece at a time as somebody
    // reads.
    ofBytes(bytes) {
      let at = 0;
      const length = typedLength(bytes), buffer = typedBuffer(bytes), offset = typedOffset(bytes);
      const pull = () => promised(() => {
        const { controller } = stream;
        const count = least(PIECE, length - at);
        if (count > 0) {
          byteControllerEnqueue(controller, { __proto__: null, buffer: sliceBuffer(buffer, offset + at, offset + at + count), offset: 0, bytes: count });
          at += count;
        }
        if (at < length) return resolvedWith(undefined);
        byteControllerClose(controller);
        if (controller.pullIntos.length > 0) byteControllerRespond(controller, 0);
        return resolvedWith(undefined);
      });
      const stream = createReadableByteStream(nothing, pull, noAlgorithm);
      return stream.wrapper;
    },
    // A byte stream of what `read()` promises when somebody reads: `{ bytes }` with a new
    // `Uint8Array` that is not empty, or `undefined` at the end. (An object without a prototype:
    // else promises would ask `Object.prototype.then`.) `cancel(reason)` returns a promise, too.
    ofPieces(read, cancel) {
      const pull = () => then(promised(read), (piece) => {
        // It may have been canceled or broken meanwhile.
        if (stream.state !== "readable") return;
        const { controller } = stream;
        if (piece !== undefined) {
          const { bytes } = piece;
          byteControllerEnqueue(controller, { __proto__: null, buffer: typedBuffer(bytes), offset: typedOffset(bytes), bytes: typedBytes(bytes) });
          return;
        }
        byteControllerClose(controller);
        if (controller.pullIntos.length > 0) byteControllerRespond(controller, 0);
      });
      const stream = createReadableByteStream(nothing, pull, (reason) => promised(() => cancel(reason)));
      return stream.wrapper;
    },
    // Another stream with the chunks of one that is not locked, which is of no use then.
    moved(value) {
      const to = createTransform((chunk, controller) => transformEnqueue(controller, chunk), nothing);
      setHandled(readablePipeTo(readableOf(value), to.writable, { __proto__: null, preventAbort: false, preventCancel: false, preventClose: false, signal: undefined }));
      return to.readable.wrapper;
    },
    // Cancels it, whoever reads it.
    cancel(value, reason) { setHandled(readableCancel(readableOf(value), reason)); },
    // All bytes of a stream that is not locked, in a promise. The stream stays locked.
    // `wrap` makes something of them that promises do not look into.
    readAll(value, wrap = (bytes) => bytes) {
      const reader = acquireDefaultReader(readableOf(value));
      const whole = newPromise();
      const chunks = newQueue();
      let size = 0;
      const next = () => defaultReaderRead(reader, request);
      const request = {
        __proto__: null,
        chunk(chunk) {
          if (!isView(chunk) || typedName(chunk) !== "Uint8Array") {
            const error = errors.type("chunk", "Uint8Array", chunk);
            reject(whole, error);
            setHandled(readerCancel(reader, error));
            return;
          }
          // As it is now: whoever gave it can still change it.
          const { buffer, offset, bytes } = viewed(chunk, "chunk");
          size += bytes;
          push(chunks, cloneAsUint8Array({ buffer, offset, bytes }));
          // Not at once: a stream with many chunks would run out of stack.
          microtask(next);
        },
        close() {
          let all, at = 0;
          try { all = new Uint8Array(size); } catch (error) {
            reject(whole, error);
            return;
          }
          while (chunks.length > 0) {
            const chunk = shift(chunks);
            setBytes(all, chunk, at);
            at += typedBytes(chunk);
          }
          resolve(whole, wrap(all));
        },
        error(error) { reject(whole, error); },
      };
      next();
      return whole.promise;
    },
  };
  return { __proto__: null, classes, internals };
})
