// `WebSocket` (WebSockets standard) and `CloseEvent`: compiled by prelude.js on first use.
(function (H, env) {
  "use strict";
  const { EventTarget, Event, MessageEvent, DOMException, URL, Blob, BYTES, TOKEN, fire, baseHref, later, viewBytes, makeBlob, network } = env;
  const CONNECTING = 0, OPEN = 1, CLOSING = 2, CLOSED = 3;
  // The bytes a close frame has for its reason.
  const MAX_REASON = 123;

  class CloseEvent extends Event {
    constructor(type, init) {
      super(type, init);
      init = init || {};
      this.wasClean = Boolean(init.wasClean);
      this.code = init.code === undefined ? 0 : Number(init.code) & 0xffff;
      this.reason = init.reason === undefined ? "" : String(init.reason).toWellFormed();
    }
  }
  Object.defineProperty(CloseEvent.prototype, Symbol.toStringTag, { value: "CloseEvent", configurable: true });

  const problem = (what, message, name) => new DOMException("Failed to " + what + " 'WebSocket': " + message, name);
  // The URL of a socket for `given`, as the standard's "get a URL record".
  function socketUrl(given) {
    const fail = (message) => problem("construct", message, "SyntaxError");
    let url;
    try { url = new URL(given, baseHref()).href; } catch (e) { throw fail("The URL '" + given + "' is invalid."); }
    if (/^https?:/.test(url)) url = "ws" + url.slice(4);
    if (!/^wss?:/.test(url)) throw fail("The URL's scheme must be either 'http', 'https', 'ws', or 'wss'. '" + url.slice(0, url.indexOf(":")) + "' is not allowed.");
    if (url.includes("#")) throw fail("The URL contains a fragment identifier ('" + url.slice(url.indexOf("#") + 1) + "'). Fragment identifiers are not allowed in WebSocket URLs.");
    return url;
  }
  function protocolList(protocols) {
    let list;
    if (protocols === undefined) return [];
    if (protocols !== null && (typeof protocols === "object" || typeof protocols === "function") && protocols[Symbol.iterator] != null) list = Array.from(protocols, String);
    else list = [String(protocols)];
    for (const one of list) if (!TOKEN.test(one)) throw problem("construct", "The subprotocol '" + one + "' is invalid.", "SyntaxError");
    if (new Set(list).size !== list.length) throw problem("construct", "The subprotocols have duplicates.", "SyntaxError");
    return list;
  }

  class WebSocket extends EventTarget {
    #url; #origin; #state = CONNECTING; #id = 0; #protocol = ""; #binaryType = "blob";
    // The bytes that were given and will never be sent.
    #lost = 0;
    constructor(url, protocols) {
      if (arguments.length === 0) throw new TypeError("Failed to construct 'WebSocket': 1 argument required, but only 0 present.");
      super();
      this.#url = socketUrl(String(url));
      const list = protocolList(protocols);
      this.#origin = new URL(this.#url).origin;
      this.onopen = null; this.onmessage = null; this.onerror = null; this.onclose = null;
      const [id, reason] = H.socketOpen(this.#url, list);
      if (id === "") later(() => { if (this.#state === CONNECTING) this.#fail(reason); }, 0);
      else {
        this.#id = Number(id);
        this.#listen();
      }
    }
    get url() { return this.#url; }
    get readyState() { return this.#state; }
    get protocol() { return this.#protocol; }
    get extensions() { return ""; }
    get bufferedAmount() { return this.#lost + (this.#id ? H.socketUnsent(this.#id) : 0); }
    get binaryType() { return this.#binaryType; }
    set binaryType(type) {
      type = String(type);
      if (type === "blob" || type === "arraybuffer") this.#binaryType = type;
    }
    send(data) {
      if (arguments.length === 0) throw new TypeError("Failed to execute 'send' on 'WebSocket': 1 argument required, but only 0 present.");
      const state = this.#state;
      let text = null, bytes = null;
      if (data instanceof Blob) bytes = data[BYTES];
      else if (data instanceof ArrayBuffer) bytes = new Uint8Array(data);
      else if (ArrayBuffer.isView(data)) bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
      else text = String(data).toWellFormed();
      if (state === CONNECTING) throw problem("execute 'send' on", "Still in CONNECTING state.", "InvalidStateError");
      if (state === OPEN) H.socketSend(this.#id, text, bytes);
      else this.#lost += (bytes || H.utf8Encode(text)).length;
    }
    close(code, reason) {
      if (code !== undefined) {
        // (`[Clamp] unsigned short`)
        code = Math.min(Math.max(Number(code) || 0, 0), 65535);
        const low = Math.floor(code), rest = code - low;
        code = rest > 0.5 || (rest === 0.5 && low % 2 === 1) ? low + 1 : low;
        if (code !== 1000 && (code < 3000 || code > 4999)) throw problem("execute 'close' on", "The close code must be either 1000, or between 3000 and 4999. " + code + " is neither.", "InvalidAccessError");
      }
      reason = reason === undefined ? "" : String(reason).toWellFormed();
      if (reason !== "" && H.utf8Encode(reason).length > MAX_REASON) throw problem("execute 'close' on", "The message must not be greater than " + MAX_REASON + " bytes.", "SyntaxError");
      if (this.#state === CONNECTING) {
        this.#state = CLOSING;
        if (this.#id) network().close(this.#id);
        this.#id = 0;
        later(() => this.#fail("it was closed before it was open"), 0);
      } else if (this.#state === OPEN) {
        this.#state = CLOSING;
        H.socketClose(this.#id, code === undefined ? 0 : code, reason);
      }
    }
    #tell(event) {
      event.isTrusted = true;
      fire(this, event);
    }
    #listen() { network().expect(this.#id, (kind, fields) => this.#onAnswer(kind, fields)); }
    // `fields`: see `answer_fields` of the natives.
    #onAnswer(kind, fields) {
      if (kind === "failed") { this.#id = 0; this.#fail(fields[2]); return; }
      if (kind === "closed") {
        this.#id = 0;
        this.#lost += Number(fields[5]);
        this.#end(Number(fields[2]), fields[3], fields[4] === "1", fields[6]);
        return;
      }
      this.#listen();
      if (kind === "socket") {
        this.#state = OPEN;
        this.#protocol = fields[2];
        this.#tell(new Event("open"));
      } else if (this.#state === OPEN) {
        const data = kind === "text" ? fields[2] : this.#binaryType === "blob" ? makeBlob(Blob, fields[2], "") : viewBytes(fields[2]).buffer;
        this.#tell(new MessageEvent("message", { data, origin: this.#origin }));
      }
    }
    #fail(reason) { this.#end(1006, "", false, reason); }
    #end(code, reason, wasClean, error) {
      this.#state = CLOSED;
      if (error !== undefined) {
        H.log(2, "WebSocket connection to '" + this.#url + "' failed: " + error);
        this.#tell(new Event("error"));
      }
      this.#tell(new CloseEvent("close", { wasClean, code, reason }));
    }
  }
  for (const [name, value] of [["CONNECTING", CONNECTING], ["OPEN", OPEN], ["CLOSING", CLOSING], ["CLOSED", CLOSED]]) {
    for (const holder of [WebSocket, WebSocket.prototype]) Object.defineProperty(holder, name, { value, enumerable: true });
  }
  for (const name of ["url", "readyState", "protocol", "extensions", "bufferedAmount", "binaryType", "send", "close"]) Object.defineProperty(WebSocket.prototype, name, { enumerable: true });
  Object.defineProperty(WebSocket.prototype, Symbol.toStringTag, { value: "WebSocket", configurable: true });
  return { WebSocket, CloseEvent };
})
