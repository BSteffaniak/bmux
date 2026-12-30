// `WebSocket` and `CloseEvent`, as Node has them. One message of the server waits here at a time:
// the next is read when the listeners of the last have run.
(function (natives, require, process) {
  "use strict";
  const { fail } = require("internal/errors");
  const { MessageEvent } = require("internal/messages");
  const { Blob, internals: { AGENT, BAD_PORTS, causeOf } } = require("internal/web-fetch");
  const { isAnyArrayBuffer } = require("util/types");
  const { defineProperty } = Object;
  const CONNECTING = 0, OPEN = 1, CLOSING = 2, CLOSED = 3;
  const TEXT = 1, BYTES = 2, CLOSE = 8, PING = 9, PONG = 10;
  // The most bytes of a reason, and how long the server may take to answer a close.
  const MOST_REASON = 123, PATIENCE = 30_000;
  // The headers that a script cannot choose: what the two sides agree on, and a body.
  const OWN = /^(?:sec-(?:websocket-.*|fetch-mode)|content-length|transfer-encoding)$/;
  const NOTHING = new Uint8Array(0);
  const encoder = new TextEncoder();
  let host;
  const sockets = () => (host ??= natives.webSockets());

  function finish(Class, name, members) {
    for (const key of members) defineProperty(Class.prototype, key, { enumerable: true });
    defineProperty(Class.prototype, Symbol.toStringTag, { value: name, configurable: true });
  }
  const wanted = (count, given, where) => { if (given < count) throw new TypeError(`${where}: ${count} argument${count === 1 ? "" : "s"} required, but ${given} found.`); };
  function asText(value) {
    if (typeof value === "symbol") throw new TypeError("Cannot convert a Symbol value to a string");
    return `${value}`.toWellFormed();
  }
  const isObject = (value) => value !== null && (typeof value === "object" || typeof value === "function");

  class CloseEvent extends Event {
    #wasClean; #code; #reason;
    constructor(type, options = undefined) {
      wanted(1, arguments.length, "CloseEvent constructor");
      if (options != null && !isObject(options)) throw new TypeError(`CloseEvent constructor: Expected ${natives.inspect(options)} to be one of: Null, Undefined, Object.`);
      super(type, options);
      const { wasClean = false, code = 0, reason = "" } = options ?? {};
      this.#wasClean = Boolean(wasClean);
      this.#code = Number(code) & 0xffff;
      this.#reason = asText(reason);
    }
    get wasClean() { return this.#wasClean; }
    get code() { return this.#code; }
    get reason() { return this.#reason; }
    [natives.show]() { return ["CloseEvent", super[natives.show]()[1]]; }
  }
  finish(CloseEvent, "CloseEvent", ["wasClean", "code", "reason"]);

  // (It is no global in Node, either.)
  class ErrorEvent extends Event {
    #error;
    constructor(error) {
      super("error");
      this.#error = error;
    }
    get message() { return this.#error.message; }
    get filename() { return ""; }
    get lineno() { return 0; }
    get colno() { return 0; }
    get error() { return this.#error; }
    [natives.show]() { return ["ErrorEvent", super[natives.show]()[1]]; }
  }
  finish(ErrorEvent, "ErrorEvent", ["message", "filename", "lineno", "colno", "error"]);

  function toUrl(given) {
    let url;
    try { url = new URL(given); } catch (error) { throw new DOMException(String(error), "SyntaxError"); }
    if (url.protocol === "http:") url.protocol = "ws:";
    else if (url.protocol === "https:") url.protocol = "wss:";
    if (url.protocol !== "ws:" && url.protocol !== "wss:") throw new DOMException("expected a ws: or wss: url", "SyntaxError");
    if (url.hash !== "" || url.href.endsWith("#")) throw new DOMException("hash", "SyntaxError");
    return url;
  }
  // `[protocols, headers]` of the second argument.
  function toOptions(given) {
    let protocols = given, headers;
    if (isObject(given) && given[Symbol.iterator] === undefined) ({ protocols = [], headers } = given);
    const list = isObject(protocols) ? Array.from(protocols, asText) : [asText(protocols)];
    const isWrong = list.some((name) => !/^[!#$%&'*+\-.^_`|~\w]+$/.test(name));
    if (isWrong || new Set(list.map((name) => name.toLowerCase())).size !== list.length) throw new DOMException("Invalid Sec-WebSocket-Protocol value", "SyntaxError");
    return [list, headers];
  }

  class WebSocket extends EventTarget {
    #url; #handle;
    #state = CONNECTING;
    #protocol = "";
    #binaryType = "blob";
    // What is to be sent: `[kind, bytes or a promise for them, how many of them are counted]`.
    #queue = [];
    #unsent = 0;
    // Until all of that is sent, or cannot be.
    #sending;
    #hasClosed = false;
    #timer;
    #handlers = { __proto__: null };
    constructor(url, protocols = []) {
      wanted(1, arguments.length, "WebSocket constructor");
      super();
      const parsed = toUrl(asText(url));
      const [names, more] = toOptions(protocols);
      this.#url = parsed.href;
      const headers = [...new Headers(more)].filter(([name]) => !OWN.test(name));
      const add = (name, value) => { if (!headers.some(([given]) => given === name)) headers.push([name, value]); };
      add("accept", "*/*");
      add("accept-language", "*");
      headers.push(["sec-fetch-mode", "websocket"]);
      add("user-agent", AGENT);
      add("pragma", "no-cache");
      add("cache-control", "no-cache");
      let error;
      if (BAD_PORTS.has(parsed.port === "" ? -1 : Number(parsed.port))) error = new Error("bad port");
      else {
        try { this.#handle = sockets().line(process.env.NODE_USE_ENV_PROXY === "1"); } catch (thrown) { error = thrown; }
      }
      if (error !== undefined) {
        process.nextTick(() => { this.#fail(error); });
        return;
      }
      sockets().later.open((error, answer) => {
        if (this.#state !== CONNECTING) return;
        if (error || typeof answer !== "string") error ??= this.#cause(answer);
        else if (answer === "" && names.length > 0) error = new Error("The server chose no protocol");
        if (error) {
          this.#fail(error);
          return;
        }
        this.#state = OPEN;
        this.#protocol = answer;
        this.dispatchEvent(new Event("open"));
        this.#hear();
      }, this.#handle, parsed.href, names.map((name) => `${name}\n`).join(""), headers.flat().join("\n"));
    }

    get readyState() { return this.#state; }
    get bufferedAmount() { return this.#unsent; }
    get url() { return this.#url; }
    get extensions() { return (void this.#url, ""); }
    get protocol() { return this.#protocol; }
    get binaryType() { return this.#binaryType; }
    set binaryType(type) { this.#binaryType = type === "blob" || type === "arraybuffer" ? type : "blob"; }

    send(data) {
      const state = this.#state;
      wanted(1, arguments.length, "WebSocket.send");
      let kind = BYTES, bytes, size;
      if (data instanceof Blob) {
        size = data.size;
        bytes = data.arrayBuffer().then((buffer) => new Uint8Array(buffer));
      } else {
        // A copy: what the script does with its own later is not sent.
        if (ArrayBuffer.isView(data)) bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice();
        else if (isAnyArrayBuffer(data)) bytes = new Uint8Array(data).slice();
        else {
          kind = TEXT;
          bytes = encoder.encode(asText(data));
        }
        size = bytes.length;
      }
      if (state === CONNECTING) throw new DOMException("Sent before connected.", "InvalidStateError");
      if (state === OPEN) this.#tell(kind, bytes, size);
    }
    close(code = undefined, reason = undefined) {
      const state = this.#state;
      if (code !== undefined) {
        code = Math.min(Math.max(Number(code) || 0, 0), 65535);
        const low = Math.floor(code), rest = code - low;
        code = rest > 0.5 || (rest === 0.5 && low % 2 === 1) ? low + 1 : low;
      }
      const bytes = reason === undefined ? NOTHING : encoder.encode(asText(reason));
      if (code !== undefined && code !== 1000 && (code < 3000 || code > 4999)) throw new DOMException("invalid code", "InvalidAccessError");
      if (bytes.length > MOST_REASON) throw new DOMException(`Reason must be less than ${MOST_REASON} bytes; received ${bytes.length}`, "SyntaxError");
      if (state === CONNECTING) {
        this.#state = CLOSING;
        this.#leave();
        process.nextTick(() => { this.#fail(new Error("The connection was closed before it was established")); });
      } else if (state === OPEN) {
        this.#state = CLOSING;
        this.#sendClose(code ?? (bytes.length > 0 ? 1000 : undefined), bytes);
        this.#timer = setTimeout(() => { this.#fail(new Error("The server does not answer the close")); }, PATIENCE);
      }
    }

    #sendClose(code, reason = NOTHING) {
      this.#hasClosed = true;
      const bytes = new Uint8Array(code === undefined ? 0 : 2 + reason.length);
      if (code !== undefined) {
        bytes.set([code >> 8, code & 255]);
        bytes.set(reason, 2);
      }
      this.#tell(CLOSE, bytes, 0);
    }
    #tell(kind, bytes, size) {
      this.#unsent += size;
      this.#queue.push([kind, bytes, size]);
      this.#sending ??= this.#sendAll();
    }
    async #sendAll() {
      while (this.#queue.length > 0 && this.#handle !== undefined) {
        const [kind, given, size] = this.#queue.shift();
        const bytes = given instanceof Uint8Array ? given : await given;
        if (this.#handle === undefined) break;
        const trouble = await new Promise((resolve) => {
          try {
            sockets().later.tell((error, trouble) => { resolve(error ?? trouble); }, this.#handle, kind, bytes);
          } catch (error) {
            resolve(error);
          }
        });
        this.#unsent -= size;
        // (What reads hears of it, too, and of a close that the server sent before.)
        if (trouble) break;
      }
      this.#sending = undefined;
    }

    #hear() {
      sockets().later.hear((error, heard) => {
        if (this.#handle === undefined) return;
        if (error || typeof heard === "number") this.#fail(error ?? this.#cause(heard));
        else if (heard === null) this.#fail(new Error("The connection was closed without a close frame"));
        else if (Array.isArray(heard)) this.#hearOther(heard);
        else {
          if (this.#state === OPEN) {
            const data = typeof heard === "string" ? heard : this.#binaryType === "blob" ? new Blob([heard]) : heard.buffer;
            const { origin } = new URL(this.#url);
            this.dispatchEvent(new MessageEvent("message", { data, origin }));
          }
          if (this.#handle !== undefined) this.#hear();
        }
      }, this.#handle);
    }
    #hearOther([kind, first, second]) {
      if (typeof kind === "string") this.#fail(this.#cause([kind, first, second]));
      else if (kind === CLOSE) {
        this.#state = CLOSING;
        const end = () => { this.#end(first ?? 1005, second ?? "", true); };
        if (this.#hasClosed) end();
        else {
          this.#sendClose(first);
          this.#afterSending(end);
        }
      } else if (kind === PING || kind === PONG) {
        if (kind === PING && !this.#hasClosed) {
          // Only the last of those that nobody has answered yet needs an answer.
          const waiting = this.#queue.find(([kind]) => kind === PONG);
          if (waiting === undefined) this.#tell(PONG, first, 0);
          else waiting[1] = first;
        }
        this.#hear();
      } else {
        if (!this.#hasClosed) this.#sendClose(kind);
        this.#state = CLOSING;
        this.#afterSending(() => { this.#fail(new Error(first)); });
      }
    }
    // Calls `end` when all is sent, or cannot be.
    async #afterSending(end) {
      this.#timer ??= setTimeout(() => { this.#leave(); }, PATIENCE);
      await this.#sending;
      if (this.#state !== CLOSED) end();
    }

    #cause(trouble) { return Array.isArray(trouble) ? causeOf(trouble, `http${this.#url.slice(2)}`) : new Error("canceled"); }
    #leave() {
      if (this.#handle === undefined) return;
      sockets().close(this.#handle);
      this.#handle = undefined;
    }
    #fail(error) {
      if (this.#state === CLOSED) return;
      this.#end(1006, "", false, error);
    }
    #end(code, reason, wasClean, error) {
      clearTimeout(this.#timer);
      this.#leave();
      this.#state = CLOSED;
      this.#queue = [];
      this.#unsent = 0;
      if (error !== undefined) this.dispatchEvent(new ErrorEvent(error));
      this.dispatchEvent(new CloseEvent("close", { wasClean, code, reason }));
    }

    get onopen() { return this.#handler("open"); }
    set onopen(callback) { this.#handle1("open", callback); }
    get onerror() { return this.#handler("error"); }
    set onerror(callback) { this.#handle1("error", callback); }
    get onclose() { return this.#handler("close"); }
    set onclose(callback) { this.#handle1("close", callback); }
    get onmessage() { return this.#handler("message"); }
    set onmessage(callback) { this.#handle1("message", callback); }
    #handler(type) { return this.#handlers[type]?.callback ?? null; }
    #handle1(type, callback) {
      const known = this.#handlers[type];
      if (!isObject(callback)) {
        if (known !== undefined) this.removeEventListener(type, known.listener);
        delete this.#handlers[type];
      } else if (known !== undefined) known.callback = callback;
      else {
        const handler = { callback, listener: (event) => { if (typeof handler.callback === "function") Reflect.apply(handler.callback, this, [event]); } };
        this.#handlers[type] = handler;
        this.addEventListener(type, handler.listener);
      }
    }
    [natives.show]() { return ["WebSocket", {}]; }
  }
  finish(WebSocket, "WebSocket", ["close", "send", "readyState", "bufferedAmount", "url", "extensions", "protocol", "onopen", "onerror", "onclose", "onmessage", "binaryType"]);
  for (const [name, value] of Object.entries({ CONNECTING, OPEN, CLOSING, CLOSED })) {
    for (const holder of [WebSocket, WebSocket.prototype]) defineProperty(holder, name, { value, enumerable: true });
  }
  return { CloseEvent, WebSocket };
})
