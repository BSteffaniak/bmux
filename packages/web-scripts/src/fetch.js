// The interfaces of the Fetch Standard (https://fetch.spec.whatwg.org/), with the `Blob` and
// `File` of the File API and the `FormData` of the XMLHttpRequest Standard: `(env)` returns
// `{ classes, fetch, internals }`. What asks servers is the host's: `env.send`.
//
// As in `streams.js`, what the standards keep in internal slots is in records that no script can
// reach. Bytes are in "contents", `{ chunks, size }`: `Uint8Array`s that nobody changes, so that
// blobs, their slices and bodies share them. A body becomes a stream only when a script looks at
// `body`.
//
// `env` has:
//   Promise, then              the constructor and `Promise.prototype.then` as they were at first
//   URL, URLSearchParams, DOMException
//   encode(text)               the bytes of the text in UTF-8
//   decode(bytes, keepsMark)   the text of UTF-8, without a byte order mark unless it is kept
//   units(bytes)               a string with one character for each byte, itself if it is ASCII
//   streams()                  what `STREAMS` made; `isStream(value)`: whether it is a
//                              `ReadableStream`, without making them
//   signals                    `is(value)`, `abortedBy(signal)`: `[reason]` or `undefined`,
//                              `listen(signal, listener)`, which returns the function that ends
//                              it, and `follow(signals)`: a new one that is aborted with them
//   base()                     optional: the address relative ones start from
//   boundary()                 random text for `multipart/form-data`
//   takesIterables             optional: async iterables are bodies, as in Node
//   ignores(guard, name, value) optional: whether a header may not be set by a script (guard is
//                              `request`, `request-no-cors` or `response`)
//   send(request)              see `fetch`
//   show                       optional: the symbol of the method that tells an inspector
//                              `[name, properties]`
(function (env) {
  "use strict";
  const { Promise, then: promiseThen, URL, URLSearchParams, DOMException, encode, decode, signals, show } = env;
  const { apply, getPrototypeOf, setPrototypeOf, ownKeys } = Reflect;
  const { defineProperty, getOwnPropertyDescriptor } = Object;
  const { isView } = ArrayBuffer;
  const { min: least, max: most, trunc, floor } = Math;
  const { parse: parseJson, stringify } = JSON;
  const { now } = Date;
  const { iterator, asyncIterator, toStringTag } = Symbol;
  const uncurry = Function.prototype.bind.bind(Function.prototype.call);
  const getter = (prototype, name) => uncurry(getOwnPropertyDescriptor(prototype, name).get);
  const isObject = (value) => (typeof value === "object" && value !== null) || typeof value === "function";
  const bytesClass = getPrototypeOf(Uint8Array.prototype);
  const typedName = getter(bytesClass, toStringTag), typedBuffer = getter(bytesClass, "buffer");
  const typedOffset = getter(bytesClass, "byteOffset"), typedBytes = getter(bytesClass, "byteLength");
  const dataBuffer = getter(DataView.prototype, "buffer"), dataOffset = getter(DataView.prototype, "byteOffset"), dataBytes = getter(DataView.prototype, "byteLength");
  const bufferBytes = getter(ArrayBuffer.prototype, "byteLength");
  const part = uncurry(bytesClass.subarray), copyOf = uncurry(bytesClass.slice), setBytes = uncurry(bytesClass.set);
  const exec = uncurry(RegExp.prototype.exec);
  const matches = (pattern, text) => exec(pattern, text) !== null;
  const replace = uncurry(String.prototype.replace), lower = uncurry(String.prototype.toLowerCase), upper = uncurry(String.prototype.toUpperCase);
  const textPart = uncurry(String.prototype.slice), indexOf = uncurry(String.prototype.indexOf), unitAt = uncurry(String.prototype.charCodeAt);
  const usv = (value) => wellFormed(`${value}`);
  const wellFormed = uncurry(String.prototype.toWellFormed);
  const searchText = uncurry(URLSearchParams.prototype.toString), eachParam = uncurry(URLSearchParams.prototype.forEach);
  const hrefOf = getter(URL.prototype, "href"), userOf = getter(URL.prototype, "username"), passwordOf = getter(URL.prototype, "password");
  const mapGet = uncurry(Map.prototype.get), mapSet = uncurry(Map.prototype.set), mapDelete = uncurry(Map.prototype.delete);
  const mapHas = uncurry(Map.prototype.has), eachOfMap = uncurry(Map.prototype.forEach);
  const sort = uncurry(Array.prototype.sort);
  const add = (list, value) => { defineProperty(list, list.length, { __proto__: null, value, writable: true, enumerable: true, configurable: true }); };

  // ---------- promises ----------
  const nothing = () => {};
  const then = (promise, fulfilled, rejected) => apply(promiseThen, promise, [fulfilled, rejected]);
  const resolvedWith = (value) => new Promise((resolve) => resolve(value));
  const rejectedWith = (reason) => new Promise((resolve, reject) => reject(reason));
  function newPromise() {
    const own = { __proto__: null, promise: undefined, resolve: undefined, reject: undefined };
    own.promise = new Promise((resolve, reject) => { own.resolve = resolve; own.reject = reject; });
    return own;
  }

  // ---------- classes ----------
  const secret = {};
  function wantArguments(what, count, given) {
    if (given < count) throw new TypeError(`${what}: ${count} argument${count > 1 ? "s" : ""} required, but only ${given} found.`);
  }
  const illegal = (name) => new TypeError(`Illegal invocation: this is not a ${name}`);
  // What scripts see of a class: which members `for (key in object)` finds, and its name.
  function finish(Class, name, members, statics = []) {
    for (const key of members) defineProperty(Class.prototype, key, { __proto__: null, enumerable: true });
    for (const key of statics) defineProperty(Class, key, { __proto__: null, enumerable: true });
    defineProperty(Class.prototype, toStringTag, { __proto__: null, value: name, configurable: true });
    return Class;
  }

  // The iterators of a class over `pairsOf(record)`, which may change on the way.
  const IteratorPrototype = getPrototypeOf(getPrototypeOf([][iterator]()));
  function iterable(Class, name, recordOf, pairsOf) {
    class PairIterator {
      #record; #kind; #at = 0;
      constructor(record, kind) { this.#record = record; this.#kind = kind; }
      next() {
        if (!isObject(this) || !(#at in this)) throw illegal(`${name} Iterator`);
        const pairs = pairsOf(this.#record);
        if (this.#at >= pairs.length) return { value: undefined, done: true };
        const pair = pairs[this.#at++];
        return { value: this.#kind === 2 ? [pair[0], pair[1]] : pair[this.#kind], done: false };
      }
    }
    delete PairIterator.prototype.constructor;
    setPrototypeOf(PairIterator.prototype, IteratorPrototype);
    finish(PairIterator, `${name} Iterator`, ["next"]);
    const methods = {
      keys() { return new PairIterator(recordOf(this), 0); },
      values() { return new PairIterator(recordOf(this), 1); },
      entries() { return new PairIterator(recordOf(this), 2); },
      forEach(callback, thisArg = undefined) {
        const record = recordOf(this);
        wantArguments(`${name}.forEach`, 1, arguments.length);
        if (typeof callback !== "function") throw new TypeError(`${name}.forEach: parameter 1 is not of type 'Function'.`);
        for (let i = 0; i < pairsOf(record).length; i++) {
          const pair = pairsOf(record)[i];
          apply(callback, thisArg, [pair[1], pair[0], this]);
        }
      },
    };
    for (const key of ["keys", "values", "entries", "forEach"]) defineProperty(Class.prototype, key, { __proto__: null, value: methods[key], writable: true, enumerable: true, configurable: true });
    defineProperty(Class.prototype, iterator, { __proto__: null, value: methods.entries, writable: true, configurable: true });
  }

  // ---------- what scripts give ----------
  function dictionary(value, name) {
    if (value === undefined || value === null) return { __proto__: null };
    if (!isObject(value)) throw new TypeError(`${name}: Expected ${typeof value === "string" ? `"${value}"` : String(value)} to be one of: Null, Undefined, Object.`);
    return value;
  }
  function oneOf(value, name, allowed) {
    if (value === undefined) return undefined;
    const text = `${value}`;
    for (let i = 0; i < allowed.length; i++) if (allowed[i] === text) return text;
    throw new TypeError(`${name}: ${text} is not an accepted type. Expected one of ${allowed.join(", ")}.`);
  }
  const WIDE = /[^\0-\xff]/;
  function byteString(value) {
    const text = `${value}`;
    const found = exec(WIDE, text);
    if (found !== null) {
      throw new TypeError(`Cannot convert argument to a ByteString because the character at index ${found.index} has a value of ${unitAt(text, found.index)} which is greater than 255.`);
    }
    return text;
  }
  // The bytes of a buffer or view, or `undefined` for what is neither. They are the script's.
  function givenBytes(value) {
    if (!isObject(value)) return undefined;
    if (isView(value)) {
      const [buffer, offset, size] = typedName(value) === undefined
        ? [dataBuffer(value), dataOffset(value), dataBytes(value)]
        : [typedBuffer(value), typedOffset(value), typedBytes(value)];
      return size === 0 ? new Uint8Array(0) : new Uint8Array(buffer, offset, size);
    }
    let size;
    try { size = bufferBytes(value); } catch { return undefined; }
    // (One that was taken away has no bytes.)
    return size === 0 ? new Uint8Array(0) : new Uint8Array(value);
  }

  // ---------- contents ----------
  const EMPTY = { __proto__: null, chunks: [], size: 0 };
  const contentsOf = (bytes) => ({ __proto__: null, chunks: [bytes], size: typedBytes(bytes) });
  // What promises hand on inside: they look for `then` in what has a prototype.
  const pieceOf = (bytes) => ({ __proto__: null, bytes });
  function joined({ chunks, size }) {
    const all = new Uint8Array(size);
    for (let i = 0, at = 0; i < chunks.length; i++) {
      setBytes(all, chunks[i], at);
      at += typedBytes(chunks[i]);
    }
    return all;
  }
  // The bytes, which nobody may change.
  const lent = (contents) => (contents.chunks.length === 1 ? contents.chunks[0] : joined(contents));
  // Many small chunks as one.
  const compact = (contents) => (contents.chunks.length > 1 && contents.size < contents.chunks.length * 4096 ? contentsOf(joined(contents)) : contents);
  function sliceContents({ chunks }, start, end) {
    const slice = { __proto__: null, chunks: [], size: end - start };
    for (let i = 0, at = 0; i < chunks.length && at < end; i++) {
      const size = typedBytes(chunks[i]);
      const from = most(start - at, 0), to = least(end - at, size);
      if (from < to) add(slice.chunks, part(chunks[i], from, to));
      at += size;
    }
    return slice;
  }
  const PIECE = 65536;
  function streamOf({ chunks }) {
    const { internals } = env.streams();
    if (chunks.length === 1) return internals.ofBytes(chunks[0]);
    let index = 0, at = 0;
    return internals.ofPieces(() => {
      while (index < chunks.length && at === typedBytes(chunks[index])) { index++; at = 0; }
      if (index === chunks.length) return resolvedWith(undefined);
      const piece = copyOf(chunks[index], at, at + PIECE);
      at += typedBytes(piece);
      return resolvedWith(pieceOf(piece));
    }, () => resolvedWith(undefined));
  }

  // ---------- MIME types ----------
  const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/, QUOTABLE = /^[\t\x20-\x7e\x80-\xff]*$/;
  const trimmed = (text) => replace(text, /^[\t\n\r ]+|[\t\n\r ]+$/g, "");
  // The text in quotes that starts at `at`, and where it ends.
  function quoted(text, at) {
    let value = "";
    for (at++; at < text.length && text[at] !== '"'; at++) {
      if (text[at] === "\\" && at + 1 < text.length) at++;
      value += text[at];
    }
    return [value, at + 1];
  }
  function parseMime(text) {
    text = trimmed(text);
    const start = exec(/^([^/;]+)\/([^;]*)/, text);
    if (start === null) return undefined;
    const type = start[1], subtype = trimmed(start[2]);
    if (!matches(TOKEN, type) || !matches(TOKEN, subtype)) return undefined;
    const mime = { __proto__: null, essence: lower(`${type}/${subtype}`), params: new Map() };
    let at = start[0].length;
    while (at < text.length) {
      for (at++; at < text.length && matches(/[\t\n\r ]/, text[at]);) at++;
      const begin = at;
      while (at < text.length && text[at] !== ";" && text[at] !== "=") at++;
      const name = lower(textPart(text, begin, at));
      if (at >= text.length) break;
      if (text[at] === ";") continue;
      let value;
      if (text[++at] === '"') {
        [value, at] = quoted(text, at);
        while (at < text.length && text[at] !== ";") at++;
      } else {
        const from = at;
        while (at < text.length && text[at] !== ";") at++;
        value = trimmed(textPart(text, from, at));
        if (value === "") continue;
      }
      if (matches(TOKEN, name) && matches(QUOTABLE, value) && !mapHas(mime.params, name)) mapSet(mime.params, name, value);
    }
    return mime;
  }
  function mimeText({ essence, params }) {
    let text = essence;
    eachOfMap(params, (value, name) => {
      text += `;${name}=${matches(TOKEN, value) ? value : `"${replace(value, /["\\]/g, "\\$&")}"`}`;
    });
    return text;
  }
  // "Extract a MIME type" from the headers.
  function mimeOf(headers) {
    const all = headerValue(headers, "content-type");
    if (all === null) return undefined;
    let found, charset;
    for (let at = 0; at <= all.length;) {
      const begin = at;
      while (at < all.length && all[at] !== ",") at = all[at] === '"' ? quoted(all, at)[1] : at + 1;
      const mime = parseMime(textPart(all, begin, at));
      at++;
      if (mime === undefined || mime.essence === "*/*") continue;
      const own = mapGet(mime.params, "charset");
      if (found === undefined || found.essence !== mime.essence) charset = own;
      else if (own !== undefined) charset = own;
      else if (charset !== undefined) mapSet(mime.params, "charset", charset);
      found = mime;
    }
    return found;
  }

  // ---------- Headers ----------
  // A record: `map` has `{ name, value, all }` by the name in lower case, `all` being the values
  // of `Set-Cookie`; `pairs` is what iterators see, made anew after a change.
  const newHeaders = (guard) => ({ __proto__: null, map: new Map(), guard, pairs: undefined, wrapper: undefined });
  const BAD_VALUE = /[\0\n\r]/;
  function headerName(name, method) {
    const text = byteString(name);
    if (!matches(TOKEN, text)) throw new TypeError(`${method}: "${text}" is an invalid header name.`);
    return text;
  }
  // Whether the script may change that header; throws if it may change none.
  function mayChange(headers, name, value) {
    if (headers.guard === "immutable") throw new TypeError("immutable");
    return headers.guard === "none" || env.ignores === undefined || !env.ignores(headers.guard, lower(name), value);
  }
  function putHeader(headers, name, value, appends) {
    const key = lower(name);
    headers.pairs = undefined;
    const known = appends ? mapGet(headers.map, key) : undefined;
    if (known === undefined) mapSet(headers.map, key, { __proto__: null, name, value, all: key === "set-cookie" ? [value] : undefined });
    else {
      known.value += `${key === "cookie" ? "; " : ", "}${value}`;
      if (known.all !== undefined) add(known.all, value);
    }
  }
  function changeHeader(headers, method, name, value, appends) {
    name = byteString(name);
    value = trimmed(byteString(value));
    if (!matches(TOKEN, name)) throw new TypeError(`${method}: "${name}" is an invalid header name.`);
    if (matches(BAD_VALUE, value)) throw new TypeError(`${method}: "${value}" is an invalid header value.`);
    if (mayChange(headers, name, value)) putHeader(headers, name, value, appends);
  }
  const headerValue = (headers, key) => mapGet(headers.map, key)?.value ?? null;
  function sortedHeaders(headers) {
    if (headers.pairs !== undefined) return headers.pairs;
    const pairs = headerList(headers, true);
    sort(pairs, (a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
    headers.pairs = pairs;
    return pairs;
  }
  // `[name, value]` for each, in the order they were set.
  function headerList(headers, isLower = false) {
    const pairs = [];
    eachOfMap(headers.map, ({ name, value, all }, key) => {
      if (isLower) name = key;
      if (all === undefined) add(pairs, [name, value]);
      else for (let i = 0; i < all.length; i++) add(pairs, [name, all[i]]);
    });
    return pairs;
  }
  function copyHeaders(from, to) {
    eachOfMap(from.map, ({ name, value, all }, key) => {
      mapSet(to.map, key, { __proto__: null, name, value, all: all === undefined ? undefined : copyList(all) });
    });
    to.pairs = undefined;
  }
  function copyList(list) {
    const copy = [];
    for (let i = 0; i < list.length; i++) add(copy, list[i]);
    return copy;
  }
  const NOT_HEADERS = "Headers constructor: Argument 1 could not be converted to one of: sequence<sequence<ByteString>>, record<ByteString, ByteString>.";
  function fillHeaders(headers, init) {
    if (!isObject(init)) throw new TypeError(NOT_HEADERS);
    const known = headersOf(init);
    // (One that a script gave another iterator is read with that.)
    if (known !== undefined && init[iterator] === Headers.prototype[iterator]) {
      const pairs = headerList(known);
      for (let i = 0; i < pairs.length; i++) if (mayChange(headers, pairs[i][0], pairs[i][1])) putHeader(headers, pairs[i][0], pairs[i][1], true);
      return;
    }
    const method = init[iterator];
    if (method !== undefined && method !== null) {
      if (typeof method !== "function") throw new TypeError(NOT_HEADERS);
      const pairs = [];
      for (const pair of { [iterator]: () => apply(method, init, []) }) {
        if (!isObject(pair) || typeof pair[iterator] !== "function") throw new TypeError(NOT_HEADERS);
        const items = [];
        for (const item of pair) add(items, byteString(item));
        add(pairs, items);
      }
      for (let i = 0; i < pairs.length; i++) {
        if (pairs[i].length !== 2) throw new TypeError(`Headers constructor: expected name/value pair to be length 2, found ${pairs[i].length}.`);
        changeHeader(headers, "Headers.append", pairs[i][0], pairs[i][1], true);
      }
      return;
    }
    const keys = ownKeys(init), pairs = [];
    for (let i = 0; i < keys.length; i++) {
      if (getOwnPropertyDescriptor(init, keys[i])?.enumerable) add(pairs, [byteString(keys[i]), byteString(init[keys[i]])]);
    }
    for (let i = 0; i < pairs.length; i++) changeHeader(headers, "Headers.append", pairs[i][0], pairs[i][1], true);
  }

  let headersOf;
  class Headers {
    #own;
    static { headersOf = (value) => (isObject(value) && #own in value ? value.#own : undefined); }
    constructor(init = undefined, own = undefined) {
      if (init === secret) {
        this.#own = own;
        return;
      }
      this.#own = newHeaders("none");
      if (init !== undefined) fillHeaders(this.#own, init);
    }
    append(name, value) {
      const own = theHeaders(this);
      wantArguments("Headers.append", 2, arguments.length);
      changeHeader(own, "Headers.append", name, value, true);
    }
    delete(name) {
      const own = theHeaders(this);
      wantArguments("Headers.delete", 1, arguments.length);
      name = headerName(name, "Headers.delete");
      if (mayChange(own, name, "") && mapDelete(own.map, lower(name))) own.pairs = undefined;
    }
    get(name) {
      const own = theHeaders(this);
      wantArguments("Headers.get", 1, arguments.length);
      return headerValue(own, lower(headerName(name, "Headers.get")));
    }
    has(name) {
      const own = theHeaders(this);
      wantArguments("Headers.has", 1, arguments.length);
      return mapHas(own.map, lower(headerName(name, "Headers.has")));
    }
    set(name, value) {
      const own = theHeaders(this);
      wantArguments("Headers.set", 2, arguments.length);
      changeHeader(own, "Headers.set", name, value, false);
    }
    getSetCookie() { return copyList(mapGet(theHeaders(this).map, "set-cookie")?.all ?? []); }
  }
  function theHeaders(value) {
    const own = headersOf(value);
    if (own === undefined) throw illegal("Headers");
    return own;
  }
  const headersObject = (own) => (own.wrapper ??= new Headers(secret, own));
  iterable(Headers, "Headers", theHeaders, sortedHeaders);
  finish(Headers, "Headers", ["append", "delete", "get", "has", "set", "getSetCookie"]);

  // ---------- Blob and File ----------
  const newBlob = (contents, type) => ({ __proto__: null, contents, type, name: undefined, modified: 0 });
  const blobType = (type) => (matches(/^[ -~]*$/, type) ? lower(type) : "");
  const NATIVE_LINES = env.lineEnd ?? "\n";
  function blobContents(parts, isNative) {
    const iterate = isObject(parts) ? parts[iterator] : undefined;
    if (typeof iterate !== "function") throw typeError("Value cannot be converted to sequence.");
    const contents = { __proto__: null, chunks: [], size: 0 };
    for (const given of { __proto__: null, [iterator]: () => apply(iterate, parts, []) }) {
      const blob = blobOf(given);
      if (blob !== undefined) {
        const { chunks, size } = blob.contents;
        for (let i = 0; i < chunks.length; i++) add(contents.chunks, chunks[i]);
        contents.size += size;
        continue;
      }
      let bytes = givenBytes(given);
      if (bytes !== undefined) bytes = copyOf(bytes);
      else {
        let text = usv(given);
        if (isNative) text = replace(text, /\r\n?|\n/g, NATIVE_LINES);
        bytes = encode(text);
      }
      if (typedBytes(bytes) === 0) continue;
      add(contents.chunks, bytes);
      contents.size += typedBytes(bytes);
    }
    return compact(contents);
  }
  function typeError(message) {
    const error = new TypeError(message);
    error.code = "ERR_INVALID_ARG_TYPE";
    return error;
  }

  // `[Clamp] long long`: a number in the middle of two becomes the even one.
  function clamped(value) {
    const below = floor(value), rest = value - below;
    return (rest > 0.5 || (rest === 0.5 && below % 2 !== 0) ? below + 1 : below) || 0;
  }

  let blobOf;
  class Blob {
    #own;
    static { blobOf = (value) => (isObject(value) && #own in value ? value.#own : undefined); }
    constructor(blobParts = undefined, options = undefined) {
      if (blobParts === secret) {
        this.#own = options;
        return;
      }
      const parts = blobParts;
      if (options !== undefined && options !== null && !isObject(options)) throw typeError(`${new.target.name} constructor: The options must be an object.`);
      // (The parts are read first.)
      const contents = parts === undefined ? EMPTY : blobContents(parts, isNativeEnd(options));
      const type = options?.type;
      this.#own = newBlob(contents, type === undefined ? "" : blobType(`${type}`));
    }
    get size() { return theBlob(this).contents.size; }
    get type() { return theBlob(this).type; }
    slice(start = 0, end = undefined, contentType = "") {
      const { contents } = theBlob(this);
      const { size } = contents;
      const at = (value, otherwise) => {
        if (value === undefined) return otherwise;
        value = clamped(+value);
        return value < 0 ? most(size + value, 0) : least(value, size);
      };
      const from = at(start, 0), to = at(end, size);
      return new Blob(secret, newBlob(sliceContents(contents, from, most(from, to)), blobType(`${contentType}`)));
    }
    stream() { return streamOf(theBlob(this).contents); }
    arrayBuffer() { return later(() => typedBuffer(joined(theBlob(this).contents))); }
    bytes() { return later(() => joined(theBlob(this).contents)); }
    text() { return later(() => decode(lent(theBlob(this).contents), false)); }
  }
  function isNativeEnd(options) {
    const endings = options?.endings;
    if (endings === undefined) return false;
    const text = `${endings}`;
    if (text !== "transparent" && text !== "native") {
      const error = new TypeError(`The property 'options.endings' is invalid. Received '${text}'`);
      error.code = "ERR_INVALID_ARG_VALUE";
      throw error;
    }
    return text === "native";
  }
  // The result of `make`, or what it throws, in a promise.
  function later(make) { try { return resolvedWith(make()); } catch (error) { return rejectedWith(error); } }
  function theBlob(value) {
    const own = blobOf(value);
    if (own === undefined) throw illegal("Blob");
    return own;
  }
  finish(Blob, "Blob", ["size", "type", "slice", "stream", "arrayBuffer", "bytes", "text"]);

  class File extends Blob {
    constructor(fileBits, fileName, options = undefined) {
      if (fileBits === secret) {
        super(secret, fileName);
        return;
      }
      if (arguments.length < 2) {
        const error = new TypeError('The "fileBits" and "fileName" arguments must be specified');
        error.code = "ERR_MISSING_ARGS";
        throw error;
      }
      super(fileBits, options);
      const own = blobOf(this);
      own.name = usv(fileName);
      const modified = options?.lastModified;
      own.modified = modified === undefined ? now() : trunc(+modified) || 0;
    }
    get name() { return theFile(this).name; }
    get lastModified() { return theFile(this).modified; }
  }
  const isFile = (value) => blobOf(value)?.name !== undefined;
  function theFile(value) {
    if (!isFile(value)) throw illegal("File");
    return blobOf(value);
  }
  finish(File, "File", ["name", "lastModified"]);
  const blobObject = (own) => (own.name === undefined ? new Blob(secret, own) : new File(secret, own));
  function newFile(blob, name, modified) {
    const own = newBlob(blob.contents, blob.type);
    own.name = name;
    own.modified = modified;
    return blobObject(own);
  }

  // ---------- FormData ----------
  let formOf;
  class FormData {
    // `[name, value]`, where values are text or files.
    #own = { __proto__: null, pairs: [] };
    static { formOf = (value) => (isObject(value) && #own in value ? value.#own : undefined); }
    constructor(form = undefined) {
      if (form !== undefined) throw new TypeError("FormData constructor: Argument 1 could not be converted to: undefined.");
    }
    append(name, value, filename = undefined) {
      const own = theForm(this);
      wantArguments("FormData.append", 2, arguments.length);
      add(own.pairs, entryOf("FormData.append", name, value, filename, arguments.length));
    }
    delete(name) {
      const own = theForm(this);
      wantArguments("FormData.delete", 1, arguments.length);
      own.pairs = without(own.pairs, usv(name));
    }
    get(name) {
      const { pairs } = theForm(this);
      wantArguments("FormData.get", 1, arguments.length);
      const at = findName(pairs, usv(name));
      return at < 0 ? null : pairs[at][1];
    }
    getAll(name) {
      const { pairs } = theForm(this);
      wantArguments("FormData.getAll", 1, arguments.length);
      name = usv(name);
      const all = [];
      for (let i = 0; i < pairs.length; i++) if (pairs[i][0] === name) add(all, pairs[i][1]);
      return all;
    }
    has(name) {
      const { pairs } = theForm(this);
      wantArguments("FormData.has", 1, arguments.length);
      return findName(pairs, usv(name)) >= 0;
    }
    set(name, value, filename = undefined) {
      const own = theForm(this);
      wantArguments("FormData.set", 2, arguments.length);
      const entry = entryOf("FormData.set", name, value, filename, arguments.length);
      const at = findName(own.pairs, entry[0]);
      if (at < 0) add(own.pairs, entry);
      else own.pairs = without(own.pairs, entry[0], at, entry);
    }
  }
  function findName(pairs, name) {
    for (let i = 0; i < pairs.length; i++) if (pairs[i][0] === name) return i;
    return -1;
  }
  // The pairs that have another name; and `entry` at `at`.
  function without(pairs, name, at = -1, entry = undefined) {
    const others = [];
    for (let i = 0; i < pairs.length; i++) {
      if (i === at) add(others, entry);
      else if (pairs[i][0] !== name) add(others, pairs[i]);
    }
    return others;
  }
  function entryOf(method, name, value, filename, count) {
    name = usv(name);
    const blob = blobOf(value);
    if (blob === undefined) {
      if (count > 2) throw new TypeError(`${method}: Expected value ("${typeof value === "symbol" ? "symbol" : value}") to be an instance of Blob.`);
      return [name, usv(value)];
    }
    if (filename !== undefined) filename = usv(filename);
    else if (blob.name !== undefined) return [name, value];
    return [name, newFile(blob, filename ?? "blob", blob.name === undefined ? now() : blob.modified)];
  }
  function theForm(value) {
    const own = formOf(value);
    if (own === undefined) throw illegal("FormData");
    return own;
  }
  iterable(FormData, "FormData", theForm, (own) => own.pairs);
  finish(FormData, "FormData", ["append", "delete", "get", "getAll", "has", "set"]);

  const lines = (text) => replace(text, /\r\n?|\n/g, "\r\n");
  const escapedName = (text) => replace(text, /[\n\r"]/g, (c) => (c === "\n" ? "%0A" : c === "\r" ? "%0D" : "%22"));
  function multipart(pairs) {
    const boundary = `----formdata-${env.boundary()}`;
    const contents = { __proto__: null, chunks: [], size: 0 };
    let text = "";
    const flush = () => {
      const bytes = encode(text);
      add(contents.chunks, bytes);
      contents.size += typedBytes(bytes);
      text = "";
    };
    for (let i = 0; i < pairs.length; i++) {
      const [name, value] = pairs[i];
      text += `--${boundary}\r\nContent-Disposition: form-data; name="${escapedName(lines(name))}"`;
      if (typeof value === "string") {
        text += `\r\n\r\n${lines(value)}\r\n`;
        continue;
      }
      const { name: filename, type, contents: { chunks, size } } = blobOf(value);
      text += `; filename="${escapedName(filename)}"\r\nContent-Type: ${type || "application/octet-stream"}\r\n\r\n`;
      flush();
      for (let j = 0; j < chunks.length; j++) add(contents.chunks, chunks[j]);
      contents.size += size;
      text += "\r\n";
    }
    text += `--${boundary}--\r\n`;
    flush();
    return [compact(contents), `multipart/form-data; boundary=${boundary}`];
  }

  const unescaped = (text) => replace(replace(replace(text, /%0A/gi, "\n"), /%0D/gi, "\r"), /%22/g, '"');
  // The pairs in `multipart/form-data`; `undefined` if it is broken.
  function parseMultipart(bytes, boundary) {
    // Positions in the text are positions in the bytes.
    const text = env.units(bytes);
    const line = `--${boundary}`;
    const utf8 = (from, to) => decode(part(bytes, from, to), true);
    const isEnd = (at) => text[at] === "\r" && text[at + 1] === "\n";
    const pairs = [];
    let at = indexOf(text, line);
    if (at < 0) return undefined;
    // Before the first there may only be line ends.
    if (matches(/[^\r\n]/, textPart(text, 0, at))) return undefined;
    for (;;) {
      at += line.length;
      if (text[at] === "-" && text[at + 1] === "-") return pairs;
      if (!isEnd(at)) return undefined;
      at += 2;
      let name, filename, type;
      while (!isEnd(at)) {
        const end = indexOf(text, "\r\n", at);
        if (end < 0) return undefined;
        const header = exec(/^([^:\r\n]+):[\t ]*(.*)$/s, textPart(text, at, end));
        if (header === null || !matches(TOKEN, header[1])) return undefined;
        const from = end - header[2].length, key = lower(header[1]);
        if (key === "content-disposition") {
          const value = utf8(from, end);
          if (!matches(/^form-data[\t ]*;/i, value)) return undefined;
          const found = exec(/;[\t ]*name="([^"]*)"/i, value);
          if (found === null) return undefined;
          name = unescaped(found[1]);
          const file = exec(/;[\t ]*filename="([^"]*)"/i, value);
          if (file !== null) filename = unescaped(file[1]);
        } else if (key === "content-type") type = trimmed(textPart(text, from, end));
        at = end + 2;
      }
      at += 2;
      if (name === undefined) return undefined;
      // (The line end before the next line is not a part of the value.)
      const next = indexOf(text, `\r\n${line}`, at);
      if (next < 0) return undefined;
      if (filename === undefined) add(pairs, [wellFormed(name), utf8(at, next)]);
      else {
        const own = newBlob(next > at ? contentsOf(copyOf(bytes, at, next)) : EMPTY, blobType(type ?? "text/plain"));
        own.name = wellFormed(filename);
        own.modified = now();
        add(pairs, [wellFormed(name), blobObject(own)]);
      }
      at = next + 2;
    }
  }
  function formObject(pairs) {
    const form = new FormData();
    formOf(form).pairs = pairs;
    return form;
  }

  // ---------- bodies ----------
  // A record: the bytes are in `contents`, come from `remote`, or are in `stream`, which is made
  // of one of the others when a script wants it. `null` is no body.
  const newBody = (contents, remote = undefined, stream = undefined) => ({ __proto__: null, contents, remote, stream, isUsed: false });

  // "Extract a body": the body, and the type it has.
  function extractBody(value, keepalive = false) {
    if (typeof value === "string") return [newBody(contentsOf(encode(value))), "text/plain;charset=UTF-8"];
    if (isObject(value)) {
      if (env.isStream(value)) {
        const { internals } = env.streams();
        if (keepalive) throw new TypeError("keepalive");
        if (internals.isDisturbed(value) || internals.isLocked(value)) throw new TypeError("Response body object should not be disturbed or locked");
        return [newBody(undefined, undefined, value), null];
      }
      const blob = blobOf(value);
      if (blob !== undefined) return [newBody(blob.contents), blob.type || null];
      const form = formOf(value);
      if (form !== undefined) {
        const [contents, type] = multipart(form.pairs);
        return [newBody(contents), type];
      }
      const bytes = givenBytes(value);
      if (bytes !== undefined) return [newBody(contentsOf(copyOf(bytes))), null];
      let search;
      try { search = searchText(value); } catch {}
      if (search !== undefined) return [newBody(contentsOf(encode(search))), "application/x-www-form-urlencoded;charset=UTF-8"];
      if (env.takesIterables && typeof value[asyncIterator] === "function") {
        if (keepalive) throw new TypeError("keepalive");
        return [newBody(undefined, undefined, streamOfIterable(value)), null];
      }
    }
    return [newBody(contentsOf(encode(usv(value)))), "text/plain;charset=UTF-8"];
  }
  function streamOfIterable(iterable) {
    let iterator;
    const read = () => then(resolvedWith(undefined), () => {
      iterator ??= iterable[asyncIterator]();
      return then(resolvedWith(iterator.next()), (result) => {
        if (result.done) return undefined;
        const bytes = givenBytes(result.value);
        const chunk = bytes === undefined ? encode(usv(result.value)) : copyOf(bytes);
        return typedBytes(chunk) === 0 ? read() : pieceOf(chunk);
      });
    });
    return env.streams().internals.ofPieces(read, (reason) => then(resolvedWith(undefined), () => iterator?.return?.(reason)));
  }

  // The stream of a body.
  function openBody(body) {
    if (body.stream !== undefined) return body.stream;
    const { internals } = env.streams();
    if (body.isUsed) {
      // It was read without one.
      body.stream = internals.ofBytes(new Uint8Array(0));
      then(internals.readAll(body.stream), nothing, nothing);
    } else if (body.contents !== undefined) body.stream = streamOf(body.contents);
    else {
      const { remote } = body;
      body.stream = internals.ofPieces(remote.read, remote.cancel);
      remote.stream = body.stream;
      if (remote.failure !== undefined) internals.fail(body.stream, remote.failure[0]);
    }
    body.contents = undefined;
    return body.stream;
  }
  function isBodyUsed(body) {
    if (body === null) return false;
    return body.isUsed || (body.stream !== undefined && env.streams().internals.isDisturbed(body.stream));
  }
  const isUnusable = (body) => body !== null && (isBodyUsed(body) || (body.stream !== undefined && env.streams().internals.isLocked(body.stream)));

  // All that is in a body, which nobody can read again.
  function readBody(body) {
    if (body === null) return resolvedWith(EMPTY);
    if (isUnusable(body)) return rejectedWith(new TypeError("Body is unusable: Body has already been read"));
    const { contents, remote, stream } = body;
    if (stream !== undefined) return env.streams().internals.readAll(stream, contentsOf);
    body.isUsed = true;
    body.contents = undefined;
    if (contents !== undefined) return resolvedWith(contents);
    const all = { __proto__: null, chunks: [], size: 0 };
    const next = () => then(remote.read(), (piece) => {
      if (piece === undefined) return compact(all);
      add(all.chunks, piece.bytes);
      all.size += typedBytes(piece.bytes);
      return undefined;
    });
    // One promise for all pieces: a chain of promises would grow with the body.
    const whole = newPromise();
    const step = () => { then(next(), (over) => (over === undefined ? step() : whole.resolve(over)), whole.reject); };
    step();
    return whole.promise;
  }
  // Another body with the same bytes to come.
  function cloneBody(body) {
    if (body === null) return null;
    if (body.stream === undefined && body.contents !== undefined) return newBody(body.contents);
    const [first, second] = env.streams().internals.tee(openBody(body));
    body.stream = first;
    return newBody(undefined, undefined, second);
  }

  // What comes from a server: `read()` promises a new piece (see `pieceOf`) or `undefined` at the end,
  // `cancel(reason)` ends it. `whenOver` is called once nothing more comes.
  function newRemote({ read, cancel }, whenOver) {
    let isOver = false, reading;
    const over = () => {
      if (isOver) return;
      isOver = true;
      whenOver();
    };
    const remote = {
      __proto__: null,
      stream: undefined,
      failure: undefined,
      read() {
        if (remote.failure !== undefined) return rejectedWith(remote.failure[0]);
        const own = reading = newPromise();
        then(read(), (piece) => {
          if (piece === undefined) over();
          own.resolve(piece);
        }, (error) => {
          over();
          own.reject(error);
        });
        return own.promise;
      },
      cancel(reason) {
        over();
        cancel(reason);
        return resolvedWith(undefined);
      },
      // Ends it with an error for whoever reads.
      fail(reason) {
        if (isOver) return;
        remote.failure = [reason];
        over();
        reading?.reject(reason);
        if (remote.stream !== undefined) env.streams().internals.fail(remote.stream, reason);
        cancel(reason);
      },
    };
    return remote;
  }

  const bodyMembers = ["body", "bodyUsed", "blob", "arrayBuffer", "text", "json", "formData", "bytes"];
  // Gives `Request` or `Response` what both have.
  function withBody(Class, theOne) {
    const consume = (value, make) => {
      let own;
      try { own = theOne(value); } catch (error) { return rejectedWith(error); }
      return then(readBody(own.body), (contents) => make(contents, own));
    };
    const members = {
      get body() {
        const { body } = theOne(this);
        return body === null ? null : openBody(body);
      },
      get bodyUsed() { return isBodyUsed(theOne(this).body); },
      blob() {
        return consume(this, (contents, { headers }) => {
          const mime = mimeOf(headers);
          return blobObject(newBlob(contents, mime === undefined ? "" : mimeText(mime)));
        });
      },
      arrayBuffer() { return consume(this, (contents) => typedBuffer(joined(contents))); },
      text() { return consume(this, (contents) => decode(lent(contents), false)); },
      json() { return consume(this, (contents) => parseJson(decode(lent(contents), false))); },
      formData() {
        return consume(this, (contents, { headers }) => {
          const mime = mimeOf(headers);
          if (mime?.essence === "multipart/form-data") {
            const boundary = mapGet(mime.params, "boundary");
            const pairs = boundary === undefined ? undefined : parseMultipart(lent(contents), boundary);
            if (pairs === undefined) throw new TypeError("Failed to parse body as FormData.");
            return formObject(pairs);
          }
          if (mime?.essence === "application/x-www-form-urlencoded") {
            const pairs = [];
            eachParam(new URLSearchParams(decode(lent(contents), true)), (value, name) => { add(pairs, [name, value]); });
            return formObject(pairs);
          }
          throw new TypeError('Content-Type was not one of "multipart/form-data" or "application/x-www-form-urlencoded".');
        });
      },
      bytes() { return consume(this, (contents) => joined(contents)); },
    };
    for (const key of bodyMembers) defineProperty(Class.prototype, key, { __proto__: null, ...getOwnPropertyDescriptor(members, key), enumerable: true });
  }

  // ---------- Request ----------
  const METHODS = ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"];
  function normalMethod(method) {
    if (!matches(TOKEN, method)) throw new TypeError(`'${method}' is not a valid HTTP method.`);
    const name = upper(method);
    if (name === "CONNECT" || name === "TRACE" || name === "TRACK") throw new TypeError(`'${method}' HTTP method is unsupported.`);
    for (let i = 0; i < METHODS.length; i++) if (METHODS[i] === name) return name;
    return method;
  }
  function parseUrl(value) {
    const text = `${value}`;
    try {
      const base = env.base?.();
      return base === undefined ? new URL(text) : new URL(text, base);
    } catch (cause) { throw new TypeError(`Failed to parse URL from ${text}`, { cause }); }
  }
  const POLICIES = ["", "no-referrer", "no-referrer-when-downgrade", "same-origin", "origin", "strict-origin", "origin-when-cross-origin", "strict-origin-when-cross-origin", "unsafe-url"];
  // The members of `RequestInit`, each read once, in the order of their names.
  function requestInit(init) {
    const name = "RequestInit";
    const from = dictionary(init, "Request constructor");
    const is = { __proto__: null };
    is.body = from.body;
    is.cache = oneOf(from.cache, name, ["default", "no-store", "reload", "no-cache", "force-cache", "only-if-cached"]);
    is.credentials = oneOf(from.credentials, name, ["omit", "same-origin", "include"]);
    is.duplex = oneOf(from.duplex, name, ["half"]);
    is.headers = from.headers;
    is.integrity = from.integrity;
    if (is.integrity !== undefined) is.integrity = usv(is.integrity);
    is.keepalive = from.keepalive;
    is.method = from.method;
    if (is.method !== undefined) is.method = byteString(is.method);
    is.mode = oneOf(from.mode, name, ["navigate", "same-origin", "no-cors", "cors"]);
    is.priority = oneOf(from.priority, name, ["high", "low", "auto"]);
    is.redirect = oneOf(from.redirect, name, ["follow", "error", "manual"]);
    is.referrer = from.referrer;
    if (is.referrer !== undefined) is.referrer = usv(is.referrer);
    is.referrerPolicy = oneOf(from.referrerPolicy, name, POLICIES);
    is.signal = from.signal;
    is.window = from.window;
    return is;
  }

  // The record of a new request.
  function newRequest(input, init) {
    const from = requestOf(input);
    let url;
    if (from === undefined) {
      const parsed = parseUrl(input);
      if (userOf(parsed) !== "" || passwordOf(parsed) !== "") throw new TypeError(`Request cannot be constructed from a URL that includes credentials: ${input}`);
      url = hrefOf(parsed);
    }
    const is = requestInit(init);
    const own = {
      __proto__: null,
      url: from?.url ?? url,
      method: from?.method ?? "GET",
      headers: newHeaders("request"),
      body: null,
      cache: is.cache ?? from?.cache ?? "default",
      credentials: is.credentials ?? from?.credentials ?? "same-origin",
      integrity: is.integrity ?? from?.integrity ?? "",
      keepalive: is.keepalive === undefined ? (from?.keepalive ?? false) : !!is.keepalive,
      mode: from?.mode ?? "cors",
      priority: is.priority ?? from?.priority ?? "auto",
      redirect: is.redirect ?? from?.redirect ?? "follow",
      referrer: from?.referrer ?? "about:client",
      referrerPolicy: is.referrerPolicy ?? from?.referrerPolicy ?? "",
      // Those it is aborted with; its own follows them, once a script wants that.
      follows: from?.follows ?? [],
      signal: undefined,
    };
    if (is.window !== undefined && is.window !== null) throw new TypeError(`'window' option '${String(is.window)}' must be null`);
    if (is.referrer === "") own.referrer = "no-referrer";
    else if (is.referrer !== undefined) {
      let parsed;
      try { parsed = new URL(is.referrer, env.base?.()); } catch (cause) { throw new TypeError(`Referrer "${is.referrer}" is not a valid URL.`, { cause }); }
      const { href, origin } = parsed;
      const base = env.base?.();
      own.referrer = base === undefined || href === "about:client" || new URL(base).origin !== origin ? "about:client" : href;
    }
    if (is.mode === "navigate") throw new TypeError("Request constructor: invalid request mode navigate.");
    if (is.mode !== undefined) own.mode = is.mode;
    if (own.cache === "only-if-cached" && own.mode !== "same-origin") throw new TypeError("'only-if-cached' can be set only with 'same-origin' mode");
    if (is.method !== undefined) own.method = normalMethod(is.method);
    if (is.signal !== undefined) {
      if (is.signal === null) own.follows = [];
      else if (signals.is(is.signal)) own.follows = [is.signal];
      else throw new TypeError("RequestInit: Expected signal to be an instance of AbortSignal.");
    }
    if (own.mode === "no-cors") {
      if (own.method !== "GET" && own.method !== "HEAD" && own.method !== "POST") throw new TypeError(`'${own.method} is unsupported in no-cors mode.`);
      own.headers.guard = "request-no-cors";
    }
    if (is.headers !== undefined) fillHeaders(own.headers, is.headers);
    else if (from !== undefined) copyHeaders(from.headers, own.headers);
    const { headers } = own;
    const given = is.body === undefined || is.body === null ? null : is.body;
    if ((given !== null || (from !== undefined && from.body !== null)) && (own.method === "GET" || own.method === "HEAD")) throw new TypeError("Request with GET/HEAD method cannot have body.");
    if (given !== null) {
      const [body, type] = extractBody(given, own.keepalive);
      own.body = body;
      if (type !== null && !mapHas(headers.map, "content-type")) putHeader(headers, "content-type", type, true);
      if (body.stream !== undefined && is.duplex === undefined) throw new TypeError("RequestInit: duplex option is required when sending a body.");
    } else if (from !== undefined && from.body !== null) {
      if (isUnusable(from.body)) throw new TypeError("Cannot construct a Request with a Request object that has already been used.");
      own.body = movedBody(from.body);
    }
    return own;
  }
  // The body for another request, after which this one is used.
  function movedBody(body) {
    if (body.stream === undefined) {
      const moved = newBody(body.contents, body.remote);
      body.isUsed = true;
      body.contents = undefined;
      return moved;
    }
    return newBody(undefined, undefined, env.streams().internals.moved(body.stream));
  }

  let requestOf;
  class Request {
    #own;
    static { requestOf = (value) => (isObject(value) && #own in value ? value.#own : undefined); }
    constructor(input, init = undefined) {
      if (input === secret) {
        this.#own = init;
        return;
      }
      wantArguments("Request constructor", 1, arguments.length);
      this.#own = newRequest(input, init);
    }
    get method() { return theRequest(this).method; }
    get url() { return theRequest(this).url; }
    get headers() { return headersObject(theRequest(this).headers); }
    get destination() { theRequest(this); return ""; }
    get referrer() {
      const { referrer } = theRequest(this);
      return referrer === "no-referrer" ? "" : referrer;
    }
    get referrerPolicy() { return theRequest(this).referrerPolicy; }
    get mode() { return theRequest(this).mode; }
    get credentials() { return theRequest(this).credentials; }
    get cache() { return theRequest(this).cache; }
    get redirect() { return theRequest(this).redirect; }
    get integrity() { return theRequest(this).integrity; }
    get keepalive() { return theRequest(this).keepalive; }
    get isReloadNavigation() { theRequest(this); return false; }
    get isHistoryNavigation() { theRequest(this); return false; }
    get signal() {
      const own = theRequest(this);
      return (own.signal ??= signals.follow(own.follows));
    }
    get duplex() { theRequest(this); return "half"; }
    clone() {
      const own = theRequest(this);
      if (isUnusable(own.body)) throw new TypeError("unusable");
      const copy = { __proto__: null, ...own, headers: newHeaders(own.headers.guard), body: cloneBody(own.body), signal: undefined };
      copyHeaders(own.headers, copy.headers);
      return new Request(secret, copy);
    }
  }
  function theRequest(value) {
    const own = requestOf(value);
    if (own === undefined) throw illegal("Request");
    return own;
  }
  const requestMembers = ["method", "url", "headers", "destination", "referrer", "referrerPolicy", "mode", "credentials", "cache", "redirect", "integrity", "keepalive", "isReloadNavigation", "isHistoryNavigation", "signal"];
  withBody(Request, theRequest);
  finish(Request, "Request", [...requestMembers, "duplex", "clone"]);

  // ---------- Response ----------
  const newResponse = (guard) => ({ __proto__: null, type: "default", url: "", redirected: false, status: 200, statusText: "", headers: newHeaders(guard), body: null });
  const isNullStatus = (status) => status === 101 || status === 103 || status === 204 || status === 205 || status === 304;
  const asShort = (value) => {
    const number = trunc(+value);
    return number > -Infinity && number < Infinity ? ((number % 65536) + 65536) % 65536 : 0;
  };
  function fillResponse(own, init, extracted) {
    const from = dictionary(init, "Response constructor");
    const { headers } = from;
    let { status, statusText } = from;
    status = status === undefined ? 200 : asShort(status);
    statusText = statusText === undefined ? "" : byteString(statusText);
    if (status < 200 || status > 599) throw new RangeError('init["status"] must be in the range of 200 to 599, inclusive.');
    if (!matches(QUOTABLE, statusText)) throw new TypeError("Invalid statusText");
    own.status = status;
    own.statusText = statusText;
    if (headers !== undefined) fillHeaders(own.headers, headers);
    if (extracted === null) return;
    if (isNullStatus(status)) throw new TypeError(`Response constructor: Invalid response status code ${status}`);
    own.body = extracted[0];
    if (extracted[1] !== null && !mapHas(own.headers.map, "content-type")) putHeader(own.headers, "content-type", extracted[1], true);
  }

  let responseOf;
  class Response {
    #own;
    static { responseOf = (value) => (isObject(value) && #own in value ? value.#own : undefined); }
    constructor(body = null, init = undefined) {
      if (body === secret) {
        this.#own = init;
        return;
      }
      const own = newResponse("response");
      fillResponse(own, init, body === null ? null : extractBody(body));
      this.#own = own;
    }
    static error() {
      const own = newResponse("immutable");
      own.type = "error";
      own.status = 0;
      return new Response(secret, own);
    }
    static json(data, init = undefined) {
      wantArguments("Response.json", 1, arguments.length);
      const text = stringify(data);
      if (text === undefined) throw new TypeError("Value is not JSON serializable");
      const own = newResponse("response");
      fillResponse(own, init, [newBody(contentsOf(encode(usv(text)))), "application/json"]);
      return new Response(secret, own);
    }
    static redirect(url, status = 302) {
      wantArguments("Response.redirect", 1, arguments.length);
      const parsed = parseUrl(usv(url));
      status = asShort(status);
      if (status !== 301 && status !== 302 && status !== 303 && status !== 307 && status !== 308) throw new RangeError(`Invalid status code ${status}`);
      const own = newResponse("immutable");
      own.status = status;
      putHeader(own.headers, "location", hrefOf(parsed), true);
      return new Response(secret, own);
    }
    get type() { return theResponse(this).type; }
    get url() { return theResponse(this).url; }
    get redirected() { return theResponse(this).redirected; }
    get status() { return theResponse(this).status; }
    get ok() {
      const { status } = theResponse(this);
      return status >= 200 && status <= 299;
    }
    get statusText() { return theResponse(this).statusText; }
    get headers() { return headersObject(theResponse(this).headers); }
    clone() {
      const own = theResponse(this);
      if (isUnusable(own.body)) throw new TypeError("Response.clone: Body has already been consumed.");
      const copy = { __proto__: null, ...own, headers: newHeaders(own.headers.guard), body: cloneBody(own.body) };
      copyHeaders(own.headers, copy.headers);
      return new Response(secret, copy);
    }
  }
  function theResponse(value) {
    const own = responseOf(value);
    if (own === undefined) throw illegal("Response");
    return own;
  }
  const responseMembers = ["type", "url", "redirected", "status", "ok", "statusText", "headers"];
  withBody(Response, theResponse);
  finish(Response, "Response", [...responseMembers, "clone"], ["error", "json", "redirect"]);

  // ---------- fetch ----------
  // `env.send` gets `{ method, url, headers, body, isStream, ... }`: the headers as `[name, value]`
  // and the body as an `Uint8Array` or `null`; `isStream` says that it came from a stream, and so
  // cannot be sent again. It returns `{ promise, cancel(reason) }`. The promise is rejected with
  // the error for the script, or gives the response as soon as its headers are there:
  // `{ type, url, redirected, status, statusText, headers, body }`, where the body is `null`,
  // an `Uint8Array`, or `{ read, cancel }` as `newRemote` takes it.
  function fetch(input, init = undefined) {
    const answer = newPromise();
    let request;
    try { request = requestOf(new Request(input, init)); } catch (error) {
      answer.reject(error);
      return answer.promise;
    }
    const { follows, body } = request;
    let isOver = false, sent, remote;
    const listening = [];
    const end = () => {
      isOver = true;
      for (let i = 0; i < listening.length; i++) (0, listening[i])();
      listening.length = 0;
    };
    const abort = (reason) => {
      if (isOver) return;
      end();
      answer.reject(reason);
      if (body !== null && body.stream !== undefined) env.streams().internals.cancel(body.stream, reason);
      if (remote === undefined) sent?.cancel(reason);
      else remote.fail(reason);
    };
    for (let i = 0; i < follows.length; i++) {
      const aborted = signals.abortedBy(follows[i]);
      if (aborted !== undefined) {
        abort(aborted[0]);
        return answer.promise;
      }
    }
    for (let i = 0; i < follows.length; i++) add(listening, signals.listen(follows[i], () => abort(signals.abortedBy(follows[i])?.[0])));

    const send = (contents) => {
      if (isOver) return;
      const { method, url, headers, redirect, mode, credentials, cache, referrer, referrerPolicy, integrity, keepalive } = request;
      sent = env.send({
        __proto__: null, method, url, redirect, mode, credentials, cache, referrer, referrerPolicy, integrity, keepalive,
        headers: headerList(headers),
        body: contents === null ? null : lent(contents),
        isStream: body !== null && body.stream !== undefined,
      });
      then(sent.promise, (given) => {
        if (isOver) return;
        const own = newResponse("immutable");
        own.type = given.type;
        own.url = given.url;
        own.redirected = given.redirected;
        own.status = given.status;
        own.statusText = given.statusText;
        for (let i = 0; i < given.headers.length; i++) putHeader(own.headers, given.headers[i][0], given.headers[i][1], true);
        if (given.body === null) end();
        else if (typeof given.body.read === "function") {
          remote = newRemote(given.body, end);
          own.body = newBody(undefined, remote);
        } else {
          end();
          own.body = newBody(contentsOf(given.body));
        }
        answer.resolve(new Response(secret, own));
      }, failed);
    };
    const failed = (error) => {
      if (isOver) return;
      end();
      answer.reject(error);
    };
    if (body === null) send(null);
    else if (body.stream === undefined) {
      const { contents } = body;
      body.isUsed = true;
      send(contents);
    } else then(readBody(body), send, failed);
    return answer.promise;
  }

  // ---------- for inspectors ----------
  if (show !== undefined) {
    const showAs = (Class, shown) => defineProperty(Class.prototype, show, { __proto__: null, value() { return shown(this); }, configurable: true });
    const listed = (value, names) => {
      const object = {};
      for (const name of names) object[name] = value[name];
      return object;
    };
    // A property for each name, a list if there are more values.
    const grouped = (pairs) => {
      const object = { __proto__: null };
      for (const [name, value] of pairs) {
        if (!(name in object)) object[name] = [];
        add(object[name], value);
      }
      const shown = {};
      for (const name in object) defineProperty(shown, name, { __proto__: null, value: object[name].length > 1 ? object[name] : object[name][0], enumerable: true });
      return shown;
    };
    showAs(Headers, (value) => ["Headers", grouped(headerList(theHeaders(value)))]);
    showAs(FormData, (value) => ["FormData", grouped(theForm(value).pairs)]);
    showAs(Blob, (value) => (isFile(value) ? ["File", listed(value, ["size", "type", "name", "lastModified"])] : ["Blob", listed(value, ["size", "type"])]));
    showAs(Request, (value) => ["Request", listed(value, requestMembers)]);
    showAs(Response, (value) => ["Response", listed(value, ["status", "statusText", "headers", "body", "bodyUsed", "ok", "redirected", "type", "url"])]);
  }

  const classes = { __proto__: null, Blob, File, FormData, Headers, Request, Response };
  const internals = {
    __proto__: null,
    isBlob: (value) => blobOf(value) !== undefined,
    // The bytes of a blob, which nobody may change, and its type.
    readBlob(value) {
      const { contents, type } = blobOf(value);
      return [lent(contents), type];
    },
    // A clone of a blob or file; `undefined` for anything else, except what may not be cloned.
    clone(value) {
      const blob = blobOf(value);
      if (blob !== undefined) return blobObject({ __proto__: null, ...blob });
      if (headersOf(value) !== undefined || formOf(value) !== undefined || requestOf(value) !== undefined || responseOf(value) !== undefined) {
        throw new DOMException("Cannot clone object of unsupported type.", "DataCloneError");
      }
      return undefined;
    },
    parseMime,
    mimeText,
  };
  return { __proto__: null, classes, fetch, internals };
})
