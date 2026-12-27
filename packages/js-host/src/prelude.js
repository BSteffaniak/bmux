// The classes of the web platform a script expects without a document. `(natives, global)` is
// called once, before any script; `natives` are the functions of data.rs. Returns what the host
// keeps: `show`, the symbol whose method tells the inspector how to show an object (`[name, object]`
// or `[name, array of pairs]`), `listenersOf`, for Node's `events`, `later`, for `process`, and
// `extendClones` and `clone`, for classes that are made later.
(function (natives, global) {
  "use strict";
  // Built-ins as they are now: scripts may replace them later.
  const { parseUrl, setUrl, formParse, formSerialize, encode, encodingFor, decode, cloneKind } = natives;
  const uncurry = Function.prototype.bind.bind(Function.prototype.call);
  const { defineProperty, setPrototypeOf, keys: objectKeys } = Object;
  const { from: arrayFrom, isArray } = Array;
  const wellFormed = uncurry(String.prototype.toWellFormed);
  const usv = (value) => wellFormed(`${value}`);
  const iterator = Symbol.iterator;
  const show = Symbol("inspect");

  const define = (name, value) => defineProperty(global, name, { value, writable: true, enumerable: false, configurable: true });
  // Compiled `using` declarations and Node's modules look for these.
  for (const name of ["dispose", "asyncDispose"]) if (!Symbol[name]) defineProperty(Symbol, name, { value: Symbol(`Symbol.${name}`) });
  const tag = (Class, name) => defineProperty(Class.prototype, Symbol.toStringTag, { value: name, configurable: true });
  const enumerable = (Class, names) => { for (const name of names) defineProperty(Class.prototype, name, { enumerable: true }); };

  // ---------- DOMException ----------
  const codes = {
    __proto__: null, IndexSizeError: 1, HierarchyRequestError: 3, WrongDocumentError: 4, InvalidCharacterError: 5,
    NoModificationAllowedError: 7, NotFoundError: 8, NotSupportedError: 9, InUseAttributeError: 10, InvalidStateError: 11,
    SyntaxError: 12, InvalidModificationError: 13, NamespaceError: 14, InvalidAccessError: 15, TypeMismatchError: 17,
    SecurityError: 18, NetworkError: 19, AbortError: 20, URLMismatchError: 21, QuotaExceededError: 22, TimeoutError: 23,
    InvalidNodeTypeError: 24, DataCloneError: 25,
  };
  class DOMException extends Error {
    #name;
    constructor(message = "", options = "Error") {
      super(`${message}`);
      const named = options !== null && typeof options === "object";
      this.#name = `${named ? (options.name ?? "Error") : options}`;
      if (named && "cause" in options) defineProperty(this, "cause", { value: options.cause, writable: true, configurable: true });
    }
    get name() { return this.#name; }
    get code() { return codes[this.#name] ?? 0; }
  }
  tag(DOMException, "DOMException");
  define("DOMException", DOMException);

  // ---------- URL ----------
  const pairs = (flat) => { const out = []; for (let i = 0; i + 1 < flat.length; i += 2) out[out.length] = [flat[i], flat[i + 1]]; return out; };
  const missing = (method, need, got) => new TypeError(`${method}: ${need} argument${need > 1 ? "s" : ""} required, but only ${got} present`);
  let attach; // Links the parameters to the URL they belong to.
  let reset; // Replaces them when that URL changes.
  class URLSearchParams {
    #list = [];
    #changed = null;
    static {
      attach = (params, changed) => { params.#changed = changed; };
      reset = (params, search) => { params.#list = pairs(formParse(search)); };
    }
    constructor(init = undefined) {
      if (init === undefined || init === null) return;
      if (typeof init !== "object" && typeof init !== "function") {
        this.#list = pairs(formParse(usv(init)));
      } else if (init[iterator] !== undefined && init[iterator] !== null) {
        for (const pair of init) {
          const items = pair !== null && typeof pair === "object" ? arrayFrom(pair) : [];
          if (items.length !== 2) throw new TypeError("URLSearchParams: each query pair must be an iterable [name, value] tuple");
          this.#list.push([usv(items[0]), usv(items[1])]);
        }
      } else {
        for (const key of Reflect.ownKeys(init)) {
          if (Object.prototype.propertyIsEnumerable.call(init, key)) this.#list.push([usv(key), usv(init[key])]);
        }
      }
    }
    #update() { if (this.#changed) this.#changed(this.toString()); }
    get size() { return this.#list.length; }
    append(name, value) {
      if (arguments.length < 2) throw missing("URLSearchParams.append", 2, arguments.length);
      this.#list.push([usv(name), usv(value)]);
      this.#update();
    }
    delete(name, value = undefined) {
      if (arguments.length < 1) throw missing("URLSearchParams.delete", 1, 0);
      name = usv(name);
      if (value !== undefined) value = usv(value);
      this.#list = this.#list.filter((e) => e[0] !== name || (value !== undefined && e[1] !== value));
      this.#update();
    }
    get(name) {
      if (arguments.length < 1) throw missing("URLSearchParams.get", 1, 0);
      name = usv(name);
      const entry = this.#list.find((e) => e[0] === name);
      return entry ? entry[1] : null;
    }
    getAll(name) {
      if (arguments.length < 1) throw missing("URLSearchParams.getAll", 1, 0);
      name = usv(name);
      return this.#list.filter((e) => e[0] === name).map((e) => e[1]);
    }
    has(name, value = undefined) {
      if (arguments.length < 1) throw missing("URLSearchParams.has", 1, 0);
      name = usv(name);
      if (value !== undefined) value = usv(value);
      return this.#list.some((e) => e[0] === name && (value === undefined || e[1] === value));
    }
    set(name, value) {
      if (arguments.length < 2) throw missing("URLSearchParams.set", 2, arguments.length);
      name = usv(name); value = usv(value);
      const at = this.#list.findIndex((e) => e[0] === name);
      if (at < 0) this.#list.push([name, value]);
      else {
        this.#list[at][1] = value;
        this.#list = this.#list.filter((e, i) => i <= at || e[0] !== name);
      }
      this.#update();
    }
    sort() {
      // By UTF-16 code units; the sort is stable.
      this.#list.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
      this.#update();
    }
    forEach(callback, thisArg = undefined) {
      if (typeof callback !== "function") throw new TypeError("URLSearchParams.forEach: the callback must be a function");
      for (let i = 0; i < this.#list.length; i++) callback.call(thisArg, this.#list[i][1], this.#list[i][0], this);
    }
    *#each(pick) { for (let i = 0; i < this.#list.length; i++) yield pick(this.#list[i]); }
    keys() { return this.#each((e) => e[0]); }
    values() { return this.#each((e) => e[1]); }
    entries() { return this.#each((e) => [e[0], e[1]]); }
    toString() { return formSerialize(this.#list.flat()); }
    [show]() { return ["URLSearchParams", this.#list.map((e) => [e[0], e[1]])]; }
  }
  defineProperty(URLSearchParams.prototype, iterator, { value: URLSearchParams.prototype.entries, writable: true, configurable: true });
  tag(URLSearchParams, "URLSearchParams");
  enumerable(URLSearchParams, ["size", "append", "delete", "get", "getAll", "has", "set", "sort", "forEach", "keys", "values", "entries", "toString"]);

  // Positions in the array of parts the natives return.
  const HREF = 0, PROTOCOL = 1, USERNAME = 2, PASSWORD = 3, HOST = 4, HOSTNAME = 5, PORT = 6, PATHNAME = 7, SEARCH = 8, HASH = 9, ORIGIN = 10;
  const parse = (url, base) => parseUrl(usv(url), base === undefined ? undefined : usv(base));
  class URL {
    #parts;
    #params = null;
    constructor(url, base = undefined) {
      if (arguments.length < 1) throw missing("URL", 1, 0);
      const parts = parse(url, base);
      if (parts === null) {
        const error = new TypeError("Invalid URL");
        error.code = "ERR_INVALID_URL";
        error.input = usv(url);
        if (base !== undefined) error.base = usv(base);
        throw error;
      }
      this.#parts = parts;
    }
    #set(part, value) {
      const parts = setUrl(this.#parts[HREF], part, usv(value));
      if (parts === null) return false;
      this.#parts = parts;
      if (this.#params) reset(this.#params, parts[SEARCH]);
      return true;
    }
    get href() { return this.#parts[HREF]; }
    set href(value) { if (!this.#set("href", value)) throw new TypeError("Invalid URL"); }
    get origin() { return this.#parts[ORIGIN]; }
    get protocol() { return this.#parts[PROTOCOL]; }
    set protocol(value) { this.#set("protocol", value); }
    get username() { return this.#parts[USERNAME]; }
    set username(value) { this.#set("username", value); }
    get password() { return this.#parts[PASSWORD]; }
    set password(value) { this.#set("password", value); }
    get host() { return this.#parts[HOST]; }
    set host(value) { this.#set("host", value); }
    get hostname() { return this.#parts[HOSTNAME]; }
    set hostname(value) { this.#set("hostname", value); }
    get port() { return this.#parts[PORT]; }
    set port(value) { this.#set("port", value); }
    get pathname() { return this.#parts[PATHNAME]; }
    set pathname(value) { this.#set("pathname", value); }
    get search() { return this.#parts[SEARCH]; }
    set search(value) { this.#set("search", value); }
    get searchParams() {
      if (!this.#params) {
        this.#params = new URLSearchParams(this.#parts[SEARCH]);
        attach(this.#params, (search) => {
          this.#parts = setUrl(this.#parts[HREF], "search", search);
        });
      }
      return this.#params;
    }
    get hash() { return this.#parts[HASH]; }
    set hash(value) { this.#set("hash", value); }
    toString() { return this.#parts[HREF]; }
    toJSON() { return this.#parts[HREF]; }
    static canParse(url, base = undefined) {
      if (arguments.length < 1) throw missing("URL.canParse", 1, 0);
      return parse(url, base) !== null;
    }
    static parse(url, base = undefined) {
      if (arguments.length < 1) throw missing("URL.parse", 1, 0);
      return parse(url, base) === null ? null : new URL(url, base);
    }
    static createObjectURL(blob) { return natives.builtin("internal/web-fetch").createObjectURL(blob); }
    static revokeObjectURL(url) { natives.builtin("internal/web-fetch").revokeObjectURL(url); }
    [show]() {
      const { href, origin, protocol, username, password, host, hostname, port, pathname, search, searchParams, hash } = this;
      return ["URL", { href, origin, protocol, username, password, host, hostname, port, pathname, search, searchParams, hash }];
    }
  }
  tag(URL, "URL");
  enumerable(URL, ["href", "origin", "protocol", "username", "password", "host", "hostname", "port", "pathname", "search", "searchParams", "hash", "toString", "toJSON"]);
  define("URL", URL);
  define("URLSearchParams", URLSearchParams);

  // ---------- text encoding ----------
  const bytesOf = (input) => {
    if (input === undefined) return new Uint8Array(0);
    if (ArrayBuffer.isView(input) || cloneKind(input) === "buffer") return input;
    if (typeof SharedArrayBuffer === "function" && input instanceof SharedArrayBuffer) return new Uint8Array(input);
    throw new TypeError("The input must be an ArrayBuffer or a view of one");
  };
  class TextEncoder {
    get encoding() { return "utf-8"; }
    encode(input = "") { return encode(`${input}`); }
    encodeInto(source, destination) {
      if (cloneKind(destination) !== "view" || Object.prototype.toString.call(destination) !== "[object Uint8Array]") {
        throw new TypeError("TextEncoder.encodeInto: the destination must be a Uint8Array");
      }
      source = `${source}`;
      // The longest prefix that fits, in whole characters: at most a byte short per unit.
      let read = 0, written = 0;
      for (const character of source) {
        const unit = character.codePointAt(0);
        const size = unit < 0x80 ? 1 : unit < 0x800 ? 2 : unit < 0x10000 ? 3 : 4;
        if (written + size > destination.length) break;
        read += character.length;
        written += size;
      }
      destination.set(encode(source.slice(0, read)));
      return { read, written };
    }
  }
  tag(TextEncoder, "TextEncoder");
  enumerable(TextEncoder, ["encoding", "encode", "encodeInto"]);
  define("TextEncoder", TextEncoder);

  class TextDecoder {
    #encoding; #fatal; #ignoreBOM;
    #pending = null; // Bytes of a character the last chunk left unfinished.
    #started = false; // Past where a byte order mark may be.
    constructor(label = "utf-8", options = undefined) {
      this.#encoding = encodingFor(`${label}`);
      if (this.#encoding === null) {
        const error = new RangeError(`The "${label}" encoding is not supported`);
        error.code = "ERR_ENCODING_NOT_SUPPORTED";
        throw error;
      }
      this.#fatal = Boolean(options?.fatal);
      this.#ignoreBOM = Boolean(options?.ignoreBOM);
    }
    get encoding() { return this.#encoding; }
    get fatal() { return this.#fatal; }
    get ignoreBOM() { return this.#ignoreBOM; }
    decode(input = undefined, options = undefined) {
      const stream = Boolean(options?.stream);
      let bytes = bytesOf(input);
      if (this.#pending) {
        const more = ArrayBuffer.isView(bytes) ? new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength) : new Uint8Array(bytes);
        const joined = new Uint8Array(this.#pending.length + more.length);
        joined.set(this.#pending);
        joined.set(more, this.#pending.length);
        bytes = joined;
        this.#pending = null;
      }
      const decoded = decode(bytes, this.#encoding, this.#fatal, !stream);
      if (decoded === null) {
        this.#started = false;
        const error = new TypeError(`The encoded data was not valid for encoding ${this.#encoding}`);
        error.code = "ERR_ENCODING_INVALID_ENCODED_DATA";
        throw error;
      }
      let [text, pending] = decoded;
      if (pending) {
        const all = ArrayBuffer.isView(bytes) ? new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength) : new Uint8Array(bytes);
        this.#pending = all.slice(all.length - pending);
      }
      if (!this.#started && text !== "") {
        if (!this.#ignoreBOM && this.#encoding !== "windows-1252" && text[0] === "\ufeff") text = text.slice(1);
        this.#started = true;
      }
      if (!stream) this.#started = false;
      return text;
    }
  }
  tag(TextDecoder, "TextDecoder");
  enumerable(TextDecoder, ["encoding", "fatal", "ignoreBOM", "decode"]);
  define("TextDecoder", TextDecoder);

  // ---------- structuredClone (HTML's StructuredSerializeWithTransfer and back) ----------
  const getter = (prototype, name) => uncurry(Object.getOwnPropertyDescriptor(prototype, name).get);
  const typedArray = Object.getPrototypeOf(Uint8Array.prototype);
  const viewName = getter(typedArray, Symbol.toStringTag);
  const viewBuffer = getter(typedArray, "buffer"), viewOffset = getter(typedArray, "byteOffset"), viewLength = getter(typedArray, "length");
  const dataBuffer = getter(DataView.prototype, "buffer"), dataOffset = getter(DataView.prototype, "byteOffset"), dataLength = getter(DataView.prototype, "byteLength");
  const time = uncurry(Date.prototype.getTime), sliceBuffer = uncurry(ArrayBuffer.prototype.slice), transfer = uncurry(ArrayBuffer.prototype.transfer);
  const detached = getter(ArrayBuffer.prototype, "detached");
  const source = getter(RegExp.prototype, "source"), flags = getter(RegExp.prototype, "flags");
  const eachOfMap = uncurry(Map.prototype.forEach), eachOfSet = uncurry(Set.prototype.forEach);
  const mapGet = uncurry(Map.prototype.get), mapHas = uncurry(Map.prototype.has), mapSet = uncurry(Map.prototype.set), setAdd = uncurry(Set.prototype.add);
  const valueOf = { boolean: uncurry(Boolean.prototype.valueOf), number: uncurry(Number.prototype.valueOf), string: uncurry(String.prototype.valueOf), bigint: uncurry(BigInt.prototype.valueOf) };
  const functionText = uncurry(Function.prototype.toString), hasOwn = Object.hasOwn;
  const errors = { __proto__: null, Error, EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError };
  const views = { __proto__: null };
  for (const name of ["Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array", "Int32Array", "Uint32Array", "BigInt64Array", "BigUint64Array", "Float16Array", "Float32Array", "Float64Array"]) views[name] = global[name];
  // For classes that are made later. Those of the first list clone an object, throw if that must not
  // be, or return nothing if they do not know it; those of the second return `[new object, function
  // that moves]` for one that can be transferred.
  const cloners = [], movers = [];
  const uncloneable = (what) => new DOMException(`${what} could not be cloned.`, "DataCloneError");

  const clone = (value, seen) => {
    if (typeof value === "symbol") throw uncloneable(String(value));
    if (typeof value === "function") throw uncloneable(functionText(value));
    if (value === null || typeof value !== "object") return value;
    if (mapHas(seen, value)) return mapGet(seen, value);
    const keep = (copy) => { mapSet(seen, value, copy); return copy; };
    switch (cloneKind(value)) {
      case "object": {
        for (let i = 0; i < cloners.length; i++) {
          const made = cloners[i](value);
          if (made !== undefined) return keep(made);
        }
        const copy = keep({});
        for (const key of objectKeys(value)) {
          if (hasOwn(value, key)) defineProperty(copy, key, { value: clone(value[key], seen), writable: true, enumerable: true, configurable: true });
        }
        return copy;
      }
      case "array": {
        const copy = keep([]);
        copy.length = value.length;
        for (const key of objectKeys(value)) {
          if (hasOwn(value, key)) defineProperty(copy, key, { value: clone(value[key], seen), writable: true, enumerable: true, configurable: true });
        }
        return copy;
      }
      case "map": {
        const copy = keep(new Map());
        const entries = [];
        eachOfMap(value, (v, k) => { entries[entries.length] = [k, v]; });
        for (let i = 0; i < entries.length; i++) mapSet(copy, clone(entries[i][0], seen), clone(entries[i][1], seen));
        return copy;
      }
      case "set": {
        const copy = keep(new Set());
        const entries = [];
        eachOfSet(value, (v) => { entries[entries.length] = v; });
        for (let i = 0; i < entries.length; i++) setAdd(copy, clone(entries[i], seen));
        return copy;
      }
      case "date": return keep(new Date(time(value)));
      case "regexp": return keep(new RegExp(source(value), flags(value)));
      case "boxed": {
        for (const type in valueOf) {
          try { return keep(Object(valueOf[type](value))); } catch {}
        }
        throw uncloneable("#<Object>");
      }
      case "error": {
        const name = value.name === undefined ? "Error" : `${value.name}`;
        const message = hasOwn(value, "message") ? `${value.message}` : undefined;
        const copy = keep(new (errors[name] ?? Error)(message));
        const stack = value.stack;
        if (typeof stack === "string") defineProperty(copy, "stack", { value: stack, writable: true, configurable: true });
        if (hasOwn(value, "cause")) defineProperty(copy, "cause", { value: clone(value.cause, seen), writable: true, configurable: true });
        return copy;
      }
      case "buffer":
        if (detached(value)) throw uncloneable("A detached ArrayBuffer");
        return keep(value.resizable ? sliceResizable(value) : sliceBuffer(value, 0));
      case "view": {
        const buffer = clone(viewBuffer(value), seen);
        return keep(new views[viewName(value)](buffer, viewOffset(value), viewLength(value)));
      }
      case "dataview": {
        const buffer = clone(dataBuffer(value), seen);
        return keep(new DataView(buffer, dataOffset(value), dataLength(value)));
      }
      default: throw uncloneable(`#<${value.constructor?.name || "Object"}>`);
    }
  };
  const sliceResizable = (buffer) => {
    const copy = new ArrayBuffer(buffer.byteLength, { maxByteLength: buffer.maxByteLength });
    new Uint8Array(copy).set(new Uint8Array(buffer));
    return copy;
  };
  // A clone of `value`, and what became of those in `list`, which are transferred.
  const cloneWith = (value, list) => {
    const seen = new Map(), buffers = [], moves = [];
    for (const item of list) {
      const isBuffer = cloneKind(item) === "buffer";
      if ((isBuffer && detached(item)) || mapHas(seen, item)) throw new DOMException("An ArrayBuffer is detached or listed twice", "DataCloneError");
      if (isBuffer) {
        buffers[buffers.length] = item;
        mapSet(seen, item, null);
        continue;
      }
      let move;
      for (let i = 0; i < movers.length && move === undefined; i++) move = movers[i](item);
      if (move === undefined) throw new DOMException("Found invalid object in transferList", "DataCloneError");
      mapSet(seen, item, move[0]);
      moves[moves.length] = move[1];
    }
    // Cloned first (as copies), so a failure transfers nothing.
    for (const item of buffers) mapSet(seen, item, sliceBuffer(item, 0));
    const copy = clone(value, seen);
    for (const item of buffers) transfer(item);
    for (const move of moves) move();
    const moved = [];
    for (const item of list) moved[moved.length] = mapGet(seen, item);
    return [copy, moved];
  };
  define("structuredClone", function structuredClone(value, options = undefined) {
    if (arguments.length < 1) throw missing("structuredClone", 1, 0);
    const list = options?.transfer === undefined ? [] : arrayFrom(options.transfer);
    return list.length === 0 ? clone(value, new Map()) : cloneWith(value, list)[0];
  });

  // ---------- base64 ----------
  // Forgiving, as the HTML standard has it: white space and missing padding are fine.
  const fromBase64 = Uint8Array.fromBase64;
  const toBase64 = uncurry(Uint8Array.prototype.toBase64);
  const fromCharCode = String.fromCharCode;
  const charCodeAt = uncurry(String.prototype.charCodeAt);
  define("atob", function atob(data) {
    if (arguments.length < 1) throw missing("atob", 1, 0);
    let bytes;
    try { bytes = fromBase64(`${data}`); } catch { throw new DOMException("The string to be decoded is not correctly encoded.", "InvalidCharacterError"); }
    let text = "";
    for (let i = 0; i < bytes.length; i++) text += fromCharCode(bytes[i]);
    return text;
  });
  define("btoa", function btoa(data) {
    if (arguments.length < 1) throw missing("btoa", 1, 0);
    const text = `${data}`;
    const bytes = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i++) {
      const unit = charCodeAt(text, i);
      if (unit > 255) throw new DOMException("Invalid character", "InvalidCharacterError");
      bytes[i] = unit;
    }
    return toBase64(bytes);
  });

  // ---------- Events and AbortSignal ----------
  const now = natives.now;
  let begin; // Marks an event as dispatched to a target, or as done.
  let stopped;
  class Event {
    #type; #target = null; #now = null; #cancelable; #bubbles; #canceled = false; #stop = false; #time = now();
    static {
      begin = (event, target, current) => { if (target !== null) event.#target = target; event.#now = current; };
      stopped = (event) => event.#stop;
    }
    constructor(type, options = undefined) {
      if (arguments.length < 1) throw missing("Event", 1, 0);
      this.#type = `${type}`;
      this.#cancelable = !!options?.cancelable;
      this.#bubbles = !!options?.bubbles;
    }
    get type() { return this.#type; }
    get target() { return this.#target; }
    get currentTarget() { return this.#now; }
    get srcElement() { return this.#target; }
    get bubbles() { return this.#bubbles; }
    get cancelable() { return this.#cancelable; }
    get composed() { return false; }
    get defaultPrevented() { return this.#canceled; }
    get returnValue() { return !this.#canceled; }
    get eventPhase() { return this.#now === null ? 0 : 2; }
    get timeStamp() { return this.#time; }
    get isTrusted() { return false; }
    composedPath() { return this.#now === null ? [] : [this.#now]; }
    preventDefault() { if (this.#cancelable) this.#canceled = true; }
    stopPropagation() {}
    stopImmediatePropagation() { this.#stop = true; }
    [show]() { return ["Event", { type: this.#type, defaultPrevented: this.#canceled, cancelable: this.#cancelable, timeStamp: this.#time }]; }
  }
  tag(Event, "Event");
  enumerable(Event, ["type", "target", "currentTarget", "bubbles", "cancelable", "defaultPrevented", "timeStamp", "preventDefault", "stopImmediatePropagation"]);
  define("Event", Event);

  const nextTick = natives.nextTick;
  const apply = Reflect.apply;
  let handler; // Sets or reads the listener behind an `on...` property.
  let listenersOf; // The functions that listen to a type of event.
  class EventTarget {
    // By type, in the order they were added.
    #listeners = [];
    static {
      listenersOf = (target, type) => target.#listeners.filter((l) => l.type === type).map((l) => l.callback);
      handler = (target, type, ...value) => {
        const at = target.#listeners.findIndex((l) => l.type === type && l.property);
        if (value.length === 0) return at < 0 ? null : target.#listeners[at].callback;
        const callback = typeof value[0] === "function" ? value[0] : null;
        if (at >= 0) {
          if (callback === null) { target.#listeners[at].removed = true; target.#listeners.splice(at, 1); } else target.#listeners[at].callback = callback;
        } else if (callback !== null) target.#listeners.push({ type, callback, property: true, once: false, capture: false, removed: false });
      };
    }
    addEventListener(type, callback, options = undefined) {
      if (arguments.length < 2) throw missing("addEventListener", 2, arguments.length);
      if (callback === null || callback === undefined) return;
      if (typeof callback !== "function" && typeof callback !== "object") throw new TypeError("The listener must be a function or an object");
      const settings = options !== null && typeof options === "object" ? options : { capture: options };
      const { once, signal } = settings;
      const capture = !!settings.capture;
      type = `${type}`;
      if (signal !== undefined && !(signal instanceof AbortSignal)) throw new TypeError("options.signal must be an AbortSignal");
      if (signal?.aborted) return;
      if (this.#listeners.some((l) => l.type === type && l.callback === callback && l.capture === capture && !l.property)) return;
      this.#listeners.push({ type, callback, property: false, once: !!once, capture, removed: false });
      if (signal !== undefined) signal.addEventListener("abort", () => this.removeEventListener(type, callback, capture), { once: true });
    }
    removeEventListener(type, callback, options = undefined) {
      if (arguments.length < 2) throw missing("removeEventListener", 2, arguments.length);
      const capture = !!(options !== null && typeof options === "object" ? options.capture : options);
      type = `${type}`;
      const at = this.#listeners.findIndex((l) => l.type === type && l.callback === callback && l.capture === capture && !l.property);
      if (at >= 0) this.#listeners.splice(at, 1)[0].removed = true;
    }
    dispatchEvent(event) {
      if (!(event instanceof Event)) throw new TypeError("The argument must be an Event");
      if (event.currentTarget !== null) throw new DOMException("The event is already being dispatched", "InvalidStateError");
      begin(event, this, this);
      for (const listener of this.#listeners.filter((l) => l.type === event.type)) {
        if (listener.removed) continue;
        if (listener.once) { listener.removed = true; this.#listeners.splice(this.#listeners.indexOf(listener), 1); }
        const { callback } = listener;
        // What a listener throws is an uncaught error, but the others still run.
        try {
          if (typeof callback === "function") apply(callback, this, [event]);
          else callback.handleEvent(event);
        } catch (error) { nextTick(() => { throw error; }); }
        if (stopped(event)) break;
      }
      begin(event, null, null);
      return !event.defaultPrevented;
    }
    [show]() { this.#listeners; return ["EventTarget", {}]; }
  }
  tag(EventTarget, "EventTarget");
  enumerable(EventTarget, ["addEventListener", "removeEventListener", "dispatchEvent"]);
  define("EventTarget", EventTarget);

  const secret = Symbol();
  let abort;
  class AbortSignal extends EventTarget {
    #aborted = false;
    #reason = undefined;
    // Signals `AbortSignal.any` made that follow this one.
    #followers = [];
    static {
      abort = (signal, reason) => {
        if (signal.#aborted) return;
        const all = [signal];
        for (let i = 0; i < all.length; i++) {
          const one = all[i];
          if (one.#aborted) continue;
          one.#aborted = true;
          one.#reason = reason;
          all.push(...one.#followers);
          one.#followers = [];
        }
        for (const one of all) one.dispatchEvent(new Event("abort"));
      };
    }
    constructor(key = undefined) {
      if (key !== secret) throw new TypeError("Illegal constructor");
      super();
    }
    get aborted() { return this.#aborted; }
    get reason() { return this.#reason; }
    get onabort() { return handler(this, "abort"); }
    set onabort(callback) { handler(this, "abort", callback); }
    throwIfAborted() { if (this.#aborted) throw this.#reason; }
    static abort(reason = new DOMException("This operation was aborted", "AbortError")) {
      const signal = new AbortSignal(secret);
      signal.#aborted = true;
      signal.#reason = reason;
      return signal;
    }
    static timeout(delay) {
      const signal = new AbortSignal(secret);
      natives.setBackgroundTimer(() => abort(signal, new DOMException("The operation was aborted due to timeout", "TimeoutError")), +delay);
      return signal;
    }
    static any(signals) {
      const all = arrayFrom(signals);
      for (const one of all) if (!(one instanceof AbortSignal)) throw new TypeError("AbortSignal.any takes signals");
      const signal = new AbortSignal(secret);
      const aborted = all.find((one) => one.#aborted);
      if (aborted !== undefined) {
        signal.#aborted = true;
        signal.#reason = aborted.#reason;
      } else for (const one of new Set(all)) one.#followers.push(signal);
      return signal;
    }
    [show]() { return ["AbortSignal", { aborted: this.#aborted }]; }
  }
  tag(AbortSignal, "AbortSignal");
  enumerable(AbortSignal, ["aborted", "reason", "onabort", "throwIfAborted"]);
  define("AbortSignal", AbortSignal);

  class AbortController {
    #signal = new AbortSignal(secret);
    get signal() { return this.#signal; }
    abort(reason = new DOMException("This operation was aborted", "AbortError")) { abort(this.#signal, reason); }
    [show]() { return ["AbortController", { signal: this.#signal }]; }
  }
  tag(AbortController, "AbortController");
  enumerable(AbortController, ["signal", "abort"]);
  define("AbortController", AbortController);

  define("global", global);

  // Gives `object` a prototype that is made when a script first looks for something that is not in
  // the object: `load` puts another in its place.
  const later = (object, load) => {
    const loaded = () => { load(); return object; };
    setPrototypeOf(object, new Proxy({}, {
      get: (_, key) => loaded()[key],
      set: (_, key, value) => { loaded()[key] = value; return true; },
      has: (_, key) => key in loaded(),
      getPrototypeOf: () => Reflect.getPrototypeOf(loaded()),
    }));
  };

  return {
    show, listenersOf, later, clone: cloneWith,
    extendClones(clone, move = undefined) {
      cloners[cloners.length] = clone;
      if (move !== undefined) movers[movers.length] = move;
    },
  };
})
