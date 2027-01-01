// The servers of Node's `http`. A connection speaks HTTP by itself on another thread
// (`machine/serve.rs`): here come whole requests, and what a response sends goes back as bytes.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, wantFunction, wantInteger, wantBoolean } = require("internal/errors");
  const { inherit } = require("internal/stand-ins");
  const { Readable, Stream } = require("internal/streams");
  const net = require("net");
  const { TCP, Pipe, Socket, kServe, kShutting, kLeave, attach, calm, holdTurns } = require("internal/sockets");
  const { STATUS_CODES, validateHeaderName, validateHeaderValue } = require("http");
  const { nextTick } = process;
  const host = natives.sockets();
  const { defineProperties, getOwnPropertyDescriptors } = Object;

  // What the host counts up in `send`, and its ways to hang up.
  const CHUNK = 1, LAST = 2, STAYS = 4, TELLS = 8;
  const IF_IDLE = 0, WHEN_SENT = 1, AT_ONCE = 2;
  // The kinds of what it says.
  const OPEN = 0, REQUEST = 1, BODY = 2, END = 3, TROUBLE = 4, LEFT = 5, SENT = 6, CLOSED = 7, FREED = 8, HELLO = 9, FAILED = 10, SHUT = 11, ROOM = 12;
  const HIGH = 64 * 1024;

  const kLine = Symbol("connection"), kHeaders = Symbol("headers"), kTrailers = Symbol("trailers"), kDistinct = Symbol("headersDistinct"), kTrailersDistinct = Symbol("trailersDistinct");
  const kOut = Symbol("outHeaders"), kCorked = Symbol("corked"), kDrain = Symbol("needDrain"), kUnsent = Symbol("unsent"), kSocket = Symbol("socket"), kErrored = Symbol("errored"), kBytes = Symbol("bytesWritten"), kRejects = Symbol("rejectNonStandardBodyWrites");
  const kAsks = Symbol("requestCert"), kSecurity = Symbol("security");
  const kLines = Symbol("connections"), kHandle = Symbol("handle"), kWork = Symbol("work"), kStreams = Symbol("streams"), kGuests = Symbol("guests"), kListened = Symbol("listened"), kListener = Symbol("listener");

  const sentAlready = (what) => fail(Error, "ERR_HTTP_HEADERS_SENT", `Cannot ${what} headers after they are sent to the client`);
  const reset = (message = "aborted") => Object.assign(new Error(message), { code: "ECONNRESET" });

  // ---------- requests ----------
  function IncomingMessage(socket) {
    if (!(this instanceof IncomingMessage)) return new IncomingMessage(socket);
    const line = socket instanceof Line ? socket : null;
    Readable.call(this, line ? { highWaterMark: HIGH } : socket ? { highWaterMark: socket.readableHighWaterMark } : {});
    this[kLine] = line;
    this[kSocket] = line ? undefined : socket;
    this.httpVersionMajor = null;
    this.httpVersionMinor = null;
    this.httpVersion = null;
    this.complete = false;
    this[kHeaders] = null;
    this.rawHeaders = [];
    this.rawTrailers = [];
    this.joinDuplicateHeaders = false;
    this.aborted = false;
    this.upgrade = null;
    this.url = "";
    this.method = null;
    this.statusCode = null;
    this.statusMessage = null;
    if (!line) this.client = socket;
    this._consuming = false;
    this._dumped = false;
  }
  inherit(IncomingMessage, Readable);

  // Of these, the first counts, and the others are no list.
  const SINGLE = new Set([
    "content-type", "content-length", "user-agent", "referer", "host", "authorization", "proxy-authorization", "if-modified-since", "if-unmodified-since",
    "from", "location", "max-forwards", "retry-after", "etag", "last-modified", "server", "age", "expires",
  ]);
  function addHeader(headers, name, value, joins) {
    name = name.toLowerCase();
    if (name === "set-cookie") {
      if (headers[name] === undefined) headers[name] = [value];
      else headers[name].push(value);
    } else if (headers[name] === undefined || !Object.hasOwn(headers, name)) headers[name] = value;
    else if (joins || !SINGLE.has(name)) headers[name] += (name === "cookie" ? "; " : ", ") + value;
  }
  function pairs(raw, add) {
    for (let i = 0; i + 1 < raw.length; i += 2) add(raw[i], raw[i + 1]);
  }
  const joined = (message, raw) => {
    const headers = {};
    pairs(raw, (name, value) => addHeader(headers, name, value, message.joinDuplicateHeaders));
    return headers;
  };
  const distinct = (raw) => {
    const headers = { __proto__: null };
    pairs(raw, (name, value) => { (headers[name.toLowerCase()] ??= []).push(value); });
    return headers;
  };

  defineProperties(IncomingMessage.prototype, getOwnPropertyDescriptors({
    get headers() { return this[kHeaders] ??= joined(this, this.rawHeaders); },
    set headers(value) { this[kHeaders] = value; },
    get headersDistinct() { return this[kDistinct] ??= distinct(this.rawHeaders); },
    set headersDistinct(value) { this[kDistinct] = value; },
    get trailers() { return this[kTrailers] ??= joined(this, this.rawTrailers); },
    set trailers(value) { this[kTrailers] = value; },
    get trailersDistinct() { return this[kTrailersDistinct] ??= distinct(this.rawTrailers); },
    set trailersDistinct(value) { this[kTrailersDistinct] = value; },
    get socket() { return this[kSocket] === undefined && this[kLine] ? this[kLine].socket : this[kSocket]; },
    set socket(value) { this[kSocket] = value; },
    get connection() { return this.socket; },
    set connection(value) { this.socket = value; },
    setTimeout(milliseconds, callback) {
      if (callback) this.on("timeout", callback);
      this.socket.setTimeout(milliseconds);
      return this;
    },
    _read() {
      if (!this._consuming) {
        this._readableState.readingMore = false;
        this._consuming = true;
      }
      const line = this[kLine];
      if (!line) {
        if (this[kSocket]?.readable) this[kSocket].resume?.();
      } else if (!this.complete) host.wantBody(line.handle, line.id);
    },
    _destroy(error, callback) {
      if (!this.readableEnded || !this.complete) {
        this.aborted = true;
        this.emit("aborted");
      }
      const line = this[kLine];
      // Who destroys a request that still comes ends the connection.
      if (line && line.request === this && this.aborted && !line.isOver) line.hangUp(AT_ONCE);
      const socket = line ? undefined : this[kSocket];
      if (socket && !socket.destroyed && this.aborted) {
        socket.destroy(error ?? undefined);
        error ??= undefined;
      }
      // Nobody has to listen for the end of a connection.
      if (!error && !this.readableEnded && !this.complete) error = reset();
      if (error && this.listenerCount("error") === 0) error = null;
      nextTick(callback, error);
    },
    _dump() {
      if (this._dumped) return;
      this._dumped = true;
      this.resume();
    },
    _addHeaderLine(name, value, headers) { addHeader(headers, name, value, this.joinDuplicateHeaders); },
    _addHeaderLines(all) {
      if (all?.length) this.rawHeaders = all;
    },
  }));

  // ---------- what is sent ----------
  let second = 0, date = "";
  function now() {
    const time = Date.now();
    if (time - second >= 1000 || time < second) {
      second = time - (time % 1000);
      date = new Date(time).toUTCString();
    }
    return date;
  }
  const isBytes = (chunk) => ArrayBuffer.isView(chunk) && !(chunk instanceof DataView) && chunk instanceof Uint8Array;
  const lengthOf = (chunk, encoding) => (typeof chunk === "string" ? Buffer.byteLength(chunk, encoding) : chunk.byteLength);
  const latin = (encoding) => encoding === undefined || encoding === null || /^utf-?8$/i.test(encoding);

  function OutgoingMessage(options) {
    if (!(this instanceof OutgoingMessage)) return new OutgoingMessage(options);
    Stream.call(this);
    this.outputData = [];
    this.outputSize = 0;
    this.writable = true;
    this.destroyed = false;
    this._last = false;
    this.chunkedEncoding = false;
    this.shouldKeepAlive = true;
    this.maxRequestsOnConnectionReached = false;
    this._defaultKeepAlive = true;
    this.useChunkedEncodingByDefault = true;
    this.sendDate = false;
    this._removedConnection = false;
    this._removedContLen = false;
    this._removedTE = false;
    this.strictContentLength = false;
    this._contentLength = null;
    this._hasBody = true;
    this._trailer = "";
    this.finished = false;
    this._headerSent = false;
    this._closed = false;
    this[kSocket] = null;
    this[kLine] = null;
    this[kCorked] = 0;
    this[kDrain] = false;
    this[kUnsent] = 0;
    this[kBytes] = 0;
    this[kRejects] = Boolean(options?.rejectNonStandardBodyWrites);
    this[kOut] = null;
    this[kErrored] = null;
    this._header = null;
    this._keepAliveTimeout = 0;
    this._onPendingData = nothing;
  }
  function nothing() {}
  inherit(OutgoingMessage, Stream);

  function wantUnsent(message, what) {
    if (message._header) throw sentAlready(what);
  }
  function store(message, name, value) {
    (message[kOut] ??= { __proto__: null })[name.toLowerCase()] = [name, value];
  }
  function checked(name, value) {
    validateHeaderName(name);
    if (Array.isArray(value) && value.length > 0) for (const one of value) validateHeaderValue(name, one);
    else validateHeaderValue(name, value);
  }

  // The head, with what a client needs to know that the script did not say.
  function storeHeader(message, first, headers) {
    let head = first, hasConnection = false, hasLength = false, hasEncoding = false, hasDate = false, hasTrailer = false;
    const add = (name, value) => {
      head += `${name}: ${value}\r\n`;
      switch (name.toLowerCase()) {
        case "connection":
          hasConnection = true;
          message._removedConnection = false;
          if (/(?:^|\W)close(?:$|\W)/i.test(value)) message._last = true;
          else message.shouldKeepAlive = true;
          break;
        case "transfer-encoding":
          hasEncoding = true;
          message._removedTE = false;
          if (/(?:^|\W)chunked(?:$|\W)/i.test(value)) message.chunkedEncoding = true;
          break;
        case "content-length":
          hasLength = true;
          message._contentLength = +value;
          message._removedContLen = false;
          break;
        case "date": hasDate = true; break;
        case "trailer": hasTrailer = true; break;
        case "keep-alive": message._defaultKeepAlive = false; break;
      }
    };
    const each = (name, value, isChecked) => {
      if (!isChecked) checked(name, value);
      // One line for each value of a list, but `Cookie` has one line.
      if (!Array.isArray(value)) add(name, value);
      else if (/^cookie$/i.test(name)) add(name, value.join("; "));
      else for (const one of value) add(name, one);
    };
    if (headers) {
      if (headers === message[kOut]) for (const key in headers) each(headers[key][0], headers[key][1], true);
      else if (Array.isArray(headers)) {
        if (headers.length && Array.isArray(headers[0])) for (const [name, value] of headers) each(name, value);
        else {
          if (headers.length % 2 !== 0) throw fail(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'headers' is invalid. Received ${require("util").inspect(headers)}`);
          pairs(headers, each);
        }
      } else for (const name of Object.keys(headers)) each(name, headers[name]);
    }
    if (message.sendDate && !hasDate) head += `Date: ${now()}\r\n`;
    if (message.chunkedEncoding && (message.statusCode === 204 || message.statusCode === 304)) {
      message.chunkedEncoding = false;
      message.shouldKeepAlive = false;
    }
    if (message._removedConnection) message._last = !message.shouldKeepAlive;
    else if (!hasConnection) {
      const stays = message.shouldKeepAlive && (hasLength || message.useChunkedEncodingByDefault || message.agent);
      if (stays && message.maxRequestsOnConnectionReached) head += "Connection: close\r\n";
      else if (stays) {
        head += "Connection: keep-alive\r\n";
        if (message._keepAliveTimeout && message._defaultKeepAlive) {
          head += `Keep-Alive: timeout=${Math.floor(message._keepAliveTimeout / 1000)}${message._maxRequestsPerSocket > 0 ? `, max=${message._maxRequestsPerSocket}` : ""}\r\n`;
        }
      } else {
        message._last = true;
        head += "Connection: close\r\n";
      }
    }
    if (!hasLength && !hasEncoding) {
      if (!message._hasBody) message.chunkedEncoding = false;
      else if (!message.useChunkedEncodingByDefault) message._last = true;
      else if (!hasTrailer && !message._removedContLen && typeof message._contentLength === "number") head += `Content-Length: ${message._contentLength}\r\n`;
      else if (!message._removedTE) {
        head += "Transfer-Encoding: chunked\r\n";
        message.chunkedEncoding = true;
      }
    }
    if (message.chunkedEncoding !== true && hasTrailer) throw fail(Error, "ERR_HTTP_TRAILER_INVALID", "Trailers are invalid with this transfer encoding");
    message._header = `${head}\r\n`;
    message._headerSent = false;
  }

  // Sends `body`, if there is any, with the head before it if that is not sent, and the end after it
  // if it is the `last`.
  function put(message, body, encoding, last, callback) {
    const head = message._headerSent ? undefined : message._header;
    message._headerSent = true;
    const isChunked = message.chunkedEncoding && message._hasBody;
    const line = message[kLine];
    if (!line) return putElsewhere(message, head, body, encoding, isChunked, last, callback);
    if (typeof body === "string" && !latin(encoding)) body = Buffer.from(body, encoding);
    const size = (head?.length ?? 0) + (body === undefined ? 0 : body.length);
    message[kUnsent] += size;
    line.written += size;
    const tells = message[kUnsent] >= HIGH;
    if (tells) line.waiting.push(callback);
    const how = (isChunked ? CHUNK : 0) + (tells ? TELLS : 0);
    if (last) line.finish(message, head, body, how);
    else line.send(head, body, how);
    if (!tells) {
      // As good as sent.
      message[kUnsent] -= size;
      nextTick(callback);
    }
    line.touch();
    return !tells;
  }

  // To a stream of the script's own, now or when there is one.
  function putElsewhere(message, head, body, encoding, isChunked, last, callback) {
    const parts = [];
    if (head !== undefined) parts.push(Buffer.from(head, "latin1"));
    if (body !== undefined && body.length) {
      const bytes = typeof body === "string" ? Buffer.from(body, encoding ?? "utf8") : Buffer.from(body.buffer, body.byteOffset, body.byteLength);
      if (isChunked) parts.push(Buffer.from(`${bytes.length.toString(16)}\r\n`), bytes, Buffer.from("\r\n"));
      else parts.push(bytes);
    }
    if (last && isChunked) parts.push(Buffer.from(`0\r\n${message._trailer}\r\n`, "latin1"));
    const data = Buffer.concat(parts);
    const socket = message[kSocket];
    if (socket && socket._httpMessage === message && socket.writable) return socket.write(data, callback);
    message.outputData.push({ data, encoding: "latin1", callback });
    message.outputSize += data.length;
    message._onPendingData(data.length);
    return message.outputSize < HIGH;
  }

  function failed(message, error, callback) {
    if (message.destroyed) nextTick(callback, error);
    else {
      nextTick(() => {
        callback(error);
        if (!message._closed) message.emit("error", error);
      });
    }
  }

  function write(message, chunk, encoding, callback, isLast) {
    if (typeof callback !== "function") callback = nothing;
    if (chunk === null) throw fail(TypeError, "ERR_STREAM_NULL_VALUES", "May not write null values to stream");
    if (typeof chunk !== "string" && !isBytes(chunk)) throw invalidType("chunk", ["string", "Buffer", "Uint8Array"], chunk);
    let error;
    if (message.finished) error = fail(Error, "ERR_STREAM_WRITE_AFTER_END", "write after end");
    else if (message.destroyed) error = fail(Error, "ERR_STREAM_DESTROYED", "Cannot call write after a stream was destroyed");
    if (error) {
      failed(message, error, callback);
      return false;
    }
    if (message.strictContentLength) {
      const size = message[kBytes] + lengthOf(chunk, encoding);
      if (isHeld(message) && (isLast ? size !== message._contentLength : size > message._contentLength)) throw mismatch(message, size);
      message[kBytes] = size;
    }
    if (!message._header) {
      if (isLast) message._contentLength = lengthOf(chunk, encoding);
      message._implicitHeader();
    }
    if (!message._hasBody) {
      if (message[kRejects]) throw fail(Error, "ERR_HTTP_BODY_NOT_ALLOWED", "Adding content for this request method or response status is not allowed.");
      if (isLast) return true;
      if (!message._headerSent) put(message, undefined, undefined, false, nothing);
      nextTick(callback);
      return true;
    }
    if (chunk.length === 0 && !isLast) {
      if (!message._headerSent) put(message, undefined, undefined, false, nothing);
      nextTick(callback);
      return true;
    }
    const goesOn = put(message, chunk, encoding, isLast, callback);
    if (!goesOn) message[kDrain] = true;
    return goesOn;
  }
  const isHeld = (message) => message._contentLength !== null && message._hasBody && !message._removedContLen;
  const mismatch = (message, size) => fail(Error, "ERR_HTTP_CONTENT_LENGTH_MISMATCH", `Response body's content-length of ${size} byte(s) does not match the content-length of ${message._contentLength} byte(s) set in header`);

  function finished(message) {
    message.emit("finish");
  }

  defineProperties(OutgoingMessage.prototype, getOwnPropertyDescriptors({
    get socket() { return this[kLine] && this[kSocket] === null ? this[kLine].socket : this[kSocket]; },
    set socket(value) { this[kSocket] = value; },
    get connection() { return this.socket; },
    set connection(value) { this.socket = value; },
    get headersSent() { return Boolean(this._header); },
    get errored() { return this[kErrored]; },
    get closed() { return this._closed; },
    get writableFinished() { return this.finished && this.outputSize === 0 && this[kUnsent] === 0 && (!this[kSocket] || this[kSocket].writableLength === 0); },
    get writableObjectMode() { return false; },
    get writableLength() { return this.outputSize + this[kUnsent] + (this[kSocket] ? this[kSocket].writableLength : 0); },
    get writableHighWaterMark() { return this[kSocket] ? this[kSocket].writableHighWaterMark : HIGH; },
    get writableCorked() { return this[kCorked]; },
    get writableEnded() { return this.finished; },
    get writableNeedDrain() { return !this.destroyed && !this.finished && this[kDrain]; },
    cork() { this[kCorked]++; },
    uncork() { if (this[kCorked]) this[kCorked]--; },
    setTimeout(milliseconds, callback) {
      if (callback) this.on("timeout", callback);
      const { socket } = this;
      if (socket) socket.setTimeout(milliseconds);
      else this.once("socket", (socket) => socket.setTimeout(milliseconds));
      return this;
    },
    destroy(error) {
      if (this.destroyed) return this;
      this.destroyed = true;
      this[kErrored] = error;
      if (this[kLine]) this[kLine].destroy(error);
      else if (this[kSocket]) this[kSocket].destroy(error);
      else this.once("socket", (socket) => socket.destroy(error));
      return this;
    },
    setHeader(name, value) {
      wantUnsent(this, "set");
      checked(name, value);
      store(this, name, value);
      return this;
    },
    setHeaders(headers) {
      wantUnsent(this, "set");
      if (!headers || Array.isArray(headers) || typeof headers.keys !== "function" || typeof headers.get !== "function") throw invalidType("headers", ["Headers", "Map"], headers);
      // Each value of `Set-Cookie` comes by itself.
      const cookies = [];
      for (const [name, value] of headers) {
        if (name === "set-cookie") Array.isArray(value) ? cookies.push(...value) : cookies.push(value);
        else this.setHeader(name, value);
      }
      if (cookies.length) this.setHeader("set-cookie", cookies);
      return this;
    },
    appendHeader(name, value) {
      wantUnsent(this, "append");
      checked(name, value);
      const known = this[kOut]?.[name.toLowerCase()];
      if (known) known[1] = [].concat(known[1], value);
      else store(this, name, value);
      return this;
    },
    getHeader(name) {
      if (typeof name !== "string") throw invalidType("name", "string", name);
      return this[kOut]?.[name.toLowerCase()]?.[1];
    },
    getHeaderNames() { return this[kOut] ? Object.keys(this[kOut]) : []; },
    getRawHeaderNames() { return this[kOut] ? Object.values(this[kOut]).map(([name]) => name) : []; },
    getHeaders() {
      const all = { __proto__: null };
      for (const key in this[kOut]) all[key] = this[kOut][key][1];
      return all;
    },
    hasHeader(name) {
      if (typeof name !== "string") throw invalidType("name", "string", name);
      return this[kOut] !== null && name.toLowerCase() in this[kOut];
    },
    removeHeader(name) {
      if (typeof name !== "string") throw invalidType("name", "string", name);
      wantUnsent(this, "remove");
      const key = name.toLowerCase();
      if (key === "connection") this._removedConnection = true;
      else if (key === "content-length") this._removedContLen = true;
      else if (key === "transfer-encoding") this._removedTE = true;
      else if (key === "date") this.sendDate = false;
      if (this[kOut]) delete this[kOut][key];
    },
    addTrailers(headers) {
      this._trailer = "";
      const add = (name, value) => {
        validateHeaderName(name, "Trailer name");
        for (const one of Array.isArray(value) ? value : [value]) {
          if (/[^\t\x20-\x7e\x80-\xff]/.test(one)) throw fail(TypeError, "ERR_INVALID_CHAR", `Invalid character in trailer content ["${name}"]`);
          this._trailer += `${name}: ${one}\r\n`;
        }
      };
      if (Array.isArray(headers)) for (const [name, value] of headers) add(name, value);
      else for (const name of Object.keys(headers)) add(name, headers[name]);
    },
    _implicitHeader() { throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "The _implicitHeader() method is not implemented"); },
    _storeHeader(first, headers) { storeHeader(this, first, headers); },
    write(chunk, encoding, callback) {
      if (typeof encoding === "function") [encoding, callback] = [null, encoding];
      return write(this, chunk, encoding, callback, false);
    },
    end(chunk, encoding, callback) {
      if (typeof chunk === "function") [chunk, encoding, callback] = [null, null, chunk];
      else if (typeof encoding === "function") [encoding, callback] = [null, encoding];
      if (this.finished) {
        if (chunk) {
          failed(this, fail(Error, "ERR_STREAM_WRITE_AFTER_END", "write after end"), typeof callback === "function" ? callback : nothing);
        } else if (typeof callback === "function") {
          if (this.writableFinished) callback(fail(Error, "ERR_STREAM_ALREADY_FINISHED", "Cannot call end after a stream was finished"));
          else this.on("finish", callback);
        }
        return this;
      }
      if (typeof callback === "function") this.once("finish", callback);
      const finish = () => finished(this);
      let isPut = false;
      if (chunk) {
        const goesOn = write(this, chunk, encoding, finish, true);
        if (this.destroyed) return this;
        isPut = this._hasBody && (goesOn || this._headerSent);
      } else {
        if (!this._header) {
          this._contentLength = 0;
          this._implicitHeader();
        }
        if (this.strictContentLength && isHeld(this) && this[kBytes] !== this._contentLength) throw mismatch(this, this[kBytes]);
      }
      if (!isPut) put(this, undefined, undefined, true, finish);
      this[kCorked] = 0;
      this.finished = true;
      this.emit("prefinish");
      return this;
    },
    flushHeaders() {
      if (!this._header) this._implicitHeader();
      if (!this._headerSent) put(this, undefined, undefined, false, nothing);
    },
    pipe() { this.emit("error", fail(Error, "ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable")); },
    _flush() {
      const socket = this[kSocket];
      if (!socket?.writable) return;
      const { outputData } = this;
      this.outputData = [];
      this.outputSize = 0;
      let goesOn = true;
      for (const { data, callback } of outputData) goesOn = socket.write(data, callback);
      if (goesOn) this._drained();
    },
    _drained() {
      if (!this[kDrain] || this.finished) return;
      this[kDrain] = false;
      this.emit("drain");
    },
  }));

  // ---------- responses ----------
  function ServerResponse(request, options) {
    if (!(this instanceof ServerResponse)) return new ServerResponse(request, options);
    OutgoingMessage.call(this, options);
    if (request.method === "HEAD") this._hasBody = false;
    this.req = request;
    this.sendDate = true;
    this._sent100 = false;
    this._expect_continue = false;
    if (request.httpVersionMajor < 1 || request.httpVersionMinor < 1) {
      this.useChunkedEncodingByDefault = /(?:^|\W)chunked(?:$|\W)/i.test(request.headers.te);
      this.shouldKeepAlive = false;
    }
  }
  inherit(ServerResponse, OutgoingMessage);
  ServerResponse.prototype.statusCode = 200;
  ServerResponse.prototype.statusMessage = undefined;

  // What comes before the answer.
  function inform(message, text, callback) {
    const line = message[kLine];
    if (line) {
      line.send(text, undefined, 0);
      if (callback) nextTick(callback);
    } else message[kSocket]?.write(text, "latin1", callback);
  }

  defineProperties(ServerResponse.prototype, getOwnPropertyDescriptors({
    assignSocket(socket) {
      if (socket._httpMessage) throw fail(Error, "ERR_HTTP_SOCKET_ASSIGNED", "ServerResponse has an already assigned socket");
      socket._httpMessage = this;
      socket.on("close", closeResponse);
      this[kSocket] = socket;
      this.emit("socket", socket);
      this._flush();
    },
    detachSocket(socket) {
      socket.removeListener("close", closeResponse);
      socket._httpMessage = null;
      this[kSocket] = null;
    },
    _implicitHeader() { this.writeHead(this.statusCode); },
    writeContinue(callback) {
      inform(this, "HTTP/1.1 100 Continue\r\n\r\n", callback);
      this._sent100 = true;
    },
    writeProcessing(callback) { inform(this, "HTTP/1.1 102 Processing\r\n\r\n", callback); },
    writeEarlyHints(hints, callback) {
      if (hints === null || typeof hints !== "object") throw invalidType("hints", "Object", hints);
      if (hints.link === null || hints.link === undefined) return;
      const links = [hints.link].flat();
      for (const link of links) {
        if (typeof link !== "string" || !/^(?:<[^>\r\n]*>)(?:\s*;\s*[^;"\s]+(?:=(")?[^;"\s]*\1)?)*$/.test(link)) {
          throw fail(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'hints' must be an array or string of format "</styles.css>; rel=preload; as=style". Received ${require("util").inspect(link)}`);
        }
      }
      if (links.length === 0) return;
      validateHeaderValue("Link", links.join(", "));
      let text = `HTTP/1.1 103 Early Hints\r\nLink: ${links.join(", ")}\r\n`;
      for (const name of Object.keys(hints)) {
        if (name === "link") continue;
        checked(name, hints[name]);
        text += `${name}: ${hints[name]}\r\n`;
      }
      inform(this, `${text}\r\n`, callback);
    },
    writeHead(code, reason, headers) {
      wantUnsent(this, "write");
      const given = code;
      code |= 0;
      if (code < 100 || code > 999) throw fail(RangeError, "ERR_HTTP_INVALID_STATUS_CODE", `Invalid status code: ${given}`);
      if (typeof reason === "string") this.statusMessage = reason;
      else {
        this.statusMessage ||= STATUS_CODES[code] || "unknown";
        headers ??= reason;
      }
      this.statusCode = code;
      if (this[kOut] && headers) {
        // Those that were set go on, and these come over them.
        if (Array.isArray(headers)) {
          if (headers.length && Array.isArray(headers[0])) headers = headers.flat();
          if (headers.length % 2 !== 0) throw fail(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'headers' is invalid. Received ${require("util").inspect(headers)}`);
          pairs(headers, (name) => this.removeHeader(name));
          pairs(headers, (name, value) => { if (name) this.appendHeader(name, value); });
        } else for (const name of Object.keys(headers)) if (name) this.setHeader(name, headers[name]);
        headers = this[kOut];
      } else headers ??= this[kOut];
      if (/[^\t\x20-\x7e\x80-\xff]/.test(this.statusMessage)) throw fail(TypeError, "ERR_INVALID_CHAR", "Invalid character in statusMessage");
      if (code === 204 || code === 304 || code < 200) this._hasBody = false;
      if (this._expect_continue && !this._sent100) this.shouldKeepAlive = false;
      storeHeader(this, `HTTP/1.1 ${code} ${this.statusMessage}\r\n`, headers);
      return this;
    },
    writeHeader(...args) { return this.writeHead(...args); },
  }));
  function closeResponse() {
    // (`this` is the stream of the script's own.)
    if (this._httpMessage) emitClose(this._httpMessage);
  }
  function emitClose(message) {
    if (message._closed) return;
    message.destroyed = true;
    message._closed = true;
    message.emit("close");
  }

  // ---------- connections ----------
  class Line {
    constructor(server, id, addresses) {
      this.server = server;
      this.handle = server[kHandle];
      this.id = id;
      this.addresses = addresses;
      this.request = null;
      this.response = null;
      // Who hears when all is sent.
      this.waiting = [];
      this.requests = 0;
      this.read = 0;
      this.written = 0;
      this.isOver = false;
      this.answers = undefined;
      this.own = null;
      // The event that gets the connection itself.
      this.leaves = undefined;
      // What TLS tells of the client.
      this.facts = undefined;
      // Whether it is the server's to answer.
      this.isServed = false;
    }

    // Most programs never look at it.
    get socket() { return this.own ??= this.facts ? new (secureSocket())(this) : new LineSocket(this); }

    touch() { this.own?._refresh(); }

    send(head, body, how, trailers) { host.send(this.handle, this.id, head, body, how, trailers); }

    hangUp(how) { host.hangUp(this.handle, this.id, how); }

    // Whether it ends after this answer, because the server closed.
    get isLast() { return !this.server._handle; }

    destroy(error) {
      if (this.own || error) this.socket.destroy(error);
      else this.hangUp(AT_ONCE);
    }

    // Sends the last of a response. Once it is finished, the connection is free for the next.
    finish(response, head, body, how) {
      const { request } = this;
      const last = LAST + (response._last || response.maxRequestsOnConnectionReached ? 0 : STAYS);
      const trailers = response._trailer || undefined;
      if (request.complete || !isRead(request)) this.send(head, body, how + last, trailers);
      else {
        // Somebody still reads the request: that comes first, though the client has the answer.
        this.send(head, body, how);
        if (how & CHUNK) this.send(`0\r\n${response._trailer}\r\n`, undefined, 0);
        this.answers = () => this.send(undefined, undefined, last);
      }
      response.once("finish", () => this.free(request, response));
    }

    free(request, response) {
      if (this.response === response) {
        this.response = null;
        if (this.own) this.own._httpMessage = null;
        if (!this.answers) {
          this.request = null;
          if (!request.complete) {
            // What is left of it is thrown away.
            request.complete = true;
            request.push(null);
          }
        }
      }
      if (!request._consuming) request._dump();
      // A server that closes waits for nobody who only might ask again.
      if (this.isLast && !this.answers) this.hangUp(IF_IDLE);
      nextTick(() => {
        response[kLine] = null;
        emitClose(response);
      });
    }
  }
  const isRead = (request) => request._consuming && !request._dumped && !request.destroyed;

  // What `req.socket` is. It has no bytes of its own while the connection speaks HTTP.
  function LineSocket(line) {
    Socket.call(this, { allowHalfOpen: true });
    this._handle = { native: undefined, reading: 0, keeps: true };
    this[kLine] = line;
    this.server = line.server;
    this._server = null;
    this._httpMessage = line.response;
    this.on("timeout", late);
    this.on("error", broke);
  }
  // Nobody sent anything for a while.
  function late() {
    const { server, request, response } = this[kLine];
    const heard = [request && !request.complete && request.emit("timeout", this), response?.emit("timeout", this), server.emit("timeout", this)];
    if (!heard.includes(true)) this.destroy();
  }
  // A connection that breaks is no error of the program.
  function broke(error) {
    this.off("error", broke).on("error", nothing);
    this.server.emit("clientError", error, this);
  }
  inherit(LineSocket, Socket);
  Object.defineProperty(LineSocket.prototype, "constructor", { value: Socket, writable: true, configurable: true });
  defineProperties(LineSocket.prototype, getOwnPropertyDescriptors({
    get localAddress() { return this[kLine].addresses[0]; },
    get localPort() { return this[kLine].addresses[1]; },
    get localFamily() { return family(this[kLine].addresses[0]); },
    get remoteAddress() { return this[kLine].isOver ? undefined : this[kLine].addresses[2]; },
    get remotePort() { return this[kLine].isOver ? undefined : this[kLine].addresses[3]; },
    get remoteFamily() { return this[kLine].isOver ? undefined : family(this[kLine].addresses[2]); },
    get bytesRead() { return this[kLine].read; },
    get bytesWritten() { return this[kLine].written; },
    get _bytesDispatched() { return this[kLine].written; },
    address() {
      const [address, port] = this[kLine].addresses;
      return address === undefined ? {} : { address, family: family(address), port };
    },
    setNoDelay() { return this; },
    setKeepAlive() { return this; },
    ref() { return this; },
    unref() { return this; },
    _refresh() { this._unrefTimer?.(); },
    // (What comes goes to requests.)
    _read() {},
    _write(chunk, encoding, callback) {
      const line = this[kLine];
      if (line.leaves === RAW) return void (line.delayed = () => this._write(chunk, encoding, callback));
      line.written += chunk.length;
      line.send(undefined, chunk, TELLS);
      line.waiting.push(callback);
    },
    _writev(chunks, callback) { this._write(Buffer.concat(chunks.map(({ chunk }) => chunk)), "buffer", callback); },
    _final(callback) {
      const line = this[kLine];
      if (line.leaves === RAW) return void (line.delayed = () => this._final(callback));
      line.hangUp(WHEN_SENT);
      callback();
    },
    _destroy(error, callback) {
      const line = this[kLine];
      calm(this);
      if (!line.isOver) line.hangUp(AT_ONCE);
      this._handle = null;
      line.whenOver(() => this.emit("close", Boolean(error)));
      callback(error);
    },
    resetAndDestroy() { return this.destroy(); },
  }));
  let SecureLineSocket;
  function secureSocket() {
    if (SecureLineSocket) return SecureLineSocket;
    const { TLSSocket, dress } = require("internal/secure");
    SecureLineSocket = function TLSSocket(line) {
      LineSocket.call(this, line);
      dress(this, line.facts);
      this.authorized = line.server[kAsks] && this.authorizationError === null;
      this.secureConnecting = false;
    };
    inherit(SecureLineSocket, TLSSocket);
    defineProperties(SecureLineSocket.prototype, {
      ...getOwnPropertyDescriptors(LineSocket.prototype),
      constructor: { value: TLSSocket, writable: true, configurable: true }, pending: { value: false, configurable: true },
    });
    return SecureLineSocket;
  }
  Line.prototype.whenOver = function whenOver(callback) {
    if (this.isOver) nextTick(callback);
    else (this.enders ??= []).push(callback);
  };
  const family = (address) => (address === undefined ? undefined : address.includes(":") ? "IPv6" : "IPv4");

  // ---------- servers ----------
  const wantTime = (value, name) => wantInteger(value, name, 0);
  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    if (typeof options === "function") [options, listener] = [{}, options];
    setUp(this, options, listener);
  }
  inherit(Server, net.Server);

  // Makes `server` one that speaks HTTP.
  // `greet` is what it does with connections that do not speak HTTP right away.
  function setUp(server, options, listener, greet) {
    if (options === undefined || options === null) options = {};
    else if (typeof options !== "object") throw invalidType("options", "Object", options);
    net.Server.call(server, { allowHalfOpen: true, noDelay: options.noDelay ?? true, keepAlive: options.keepAlive, keepAliveInitialDelay: options.keepAliveInitialDelay, highWaterMark: options.highWaterMark });
    server._incoming = options.IncomingMessage ?? IncomingMessage;
    server._response = options.ServerResponse ?? ServerResponse;
    const { maxHeaderSize, requireHostHeader, joinDuplicateHeaders, rejectNonStandardBodyWrites, requestTimeout, headersTimeout, keepAliveTimeout, connectionsCheckingInterval } = options;
    if (maxHeaderSize !== undefined) wantInteger(maxHeaderSize, "maxHeaderSize", 0);
    server.maxHeaderSize = maxHeaderSize;
    if (requestTimeout !== undefined) wantTime(requestTimeout, "requestTimeout");
    server.requestTimeout = requestTimeout ?? 300_000;
    if (headersTimeout !== undefined) wantTime(headersTimeout, "headersTimeout");
    server.headersTimeout = headersTimeout ?? (server.requestTimeout > 0 ? Math.min(60_000, server.requestTimeout) : 60_000);
    if (server.requestTimeout > 0 && server.headersTimeout > 0 && server.headersTimeout > server.requestTimeout) {
      throw fail(RangeError, "ERR_OUT_OF_RANGE", `The value of "headersTimeout" is out of range. It must be <= requestTimeout. Received ${headersTimeout}`);
    }
    if (keepAliveTimeout !== undefined) wantTime(keepAliveTimeout, "keepAliveTimeout");
    server.keepAliveTimeout = keepAliveTimeout ?? 5000;
    if (connectionsCheckingInterval !== undefined) wantTime(connectionsCheckingInterval, "connectionsCheckingInterval");
    if (requireHostHeader !== undefined) wantBoolean(requireHostHeader, "options.requireHostHeader");
    server.requireHostHeader = requireHostHeader ?? true;
    if (joinDuplicateHeaders !== undefined) wantBoolean(joinDuplicateHeaders, "options.joinDuplicateHeaders");
    server.joinDuplicateHeaders = joinDuplicateHeaders ?? false;
    if (rejectNonStandardBodyWrites !== undefined) wantBoolean(rejectNonStandardBodyWrites, "options.rejectNonStandardBodyWrites");
    server.rejectNonStandardBodyWrites = rejectNonStandardBodyWrites ?? false;
    const { shouldUpgradeCallback } = options;
    if (shouldUpgradeCallback !== undefined) wantFunction(shouldUpgradeCallback, "options.shouldUpgradeCallback");
    server.shouldUpgradeCallback = shouldUpgradeCallback ?? function () { return this.listenerCount("upgrade") > 0; };
    if (listener) server.on("request", listener);
    server[kListener] = greet ? function onConnection(socket) { if (!socket[kLine]) greet(this, socket); } : connectionListener;
    server.on("connection", server[kListener]);
    if (greet) server.on("secureConnection", connectionListener);
    server.httpAllowHalfOpen = false;
    server.timeout = 0;
    server.maxHeadersCount = null;
    server.maxRequestsPerSocket = 0;
    server[kLines] = new Map();
    server[kHandle] = undefined;
    server[kStreams] = new Set();
    server[kGuests] = 0;
    server[kListened] = false;
    server[kAsks] = Boolean(options.requestCert);
  }

  const rules = (server) => [
    server.maxHeaderSize || require("http").maxHeaderSize, clamp(server.headersTimeout), clamp(server.requestTimeout),
    // As Node: a little longer than what the client is told.
    server.keepAliveTimeout ? clamp(server.keepAliveTimeout + 1000) : 0, server.requireHostHeader === false,
  ];
  const clamp = (time) => Math.min(Math.max(Math.trunc(time) || 0, 0), 2 ** 31 - 1);

  // Servers may get other times also while they listen.
  function times(Class) {
    for (const name of ["headersTimeout", "requestTimeout", "keepAliveTimeout"]) {
      const key = Symbol(name);
      Object.defineProperty(Class.prototype, name, {
        get() { return this[key]; },
        set(value) {
          this[key] = value;
          if (this._handle && this[kHandle]) host.setRules(this[kHandle], ...rules(this));
        },
        configurable: true, enumerable: true,
      });
    }
  }

  const serving = getOwnPropertyDescriptors({
    [kServe](address, port, backlog, how) {
      const tell = (error, said) => { if (said) hear(this, said); };
      const found = host.serve(tell, address, port, backlog, how, ...rules(this), ...(this[kSecurity]?.() ?? []));
      if (typeof found === "number") return found;
      const [id, handle, own, ownPort] = found;
      this[kHandle] = handle;
      this[kLines].clear();
      this[kWork] = id;
      return [id, handle, own, ownPort];
    },
    close(callback) {
      const isOpen = Boolean(this._handle);
      this[kListened] ||= isOpen;
      net.Server.prototype.close.call(this, callback);
      if (isOpen) this.closeIdleConnections();
      return this;
    },
    closeAllConnections() {
      for (const line of [...this[kLines].values(), ...this[kStreams]]) line.destroy();
    },
    closeIdleConnections() {
      for (const line of [...this[kLines].values(), ...this[kStreams]]) if (line.requests && !line.response) line.hangUp(IF_IDLE);
    },
    // Of `net`: the door closes, but the connections go on.
    // If others have the socket, too, all are served that this one took: `SHUT` comes after them.
    _unlisten(isShared) {
      this[kShutting] = isShared;
      host.closeDoor(this[kHandle]);
      settle(this);
    },
    ref() {
      this._unref = false;
      settle(this);
      return this;
    },
    unref() {
      this._unref = true;
      settle(this);
      return this;
    },
    setTimeout(milliseconds, callback) {
      this.timeout = milliseconds;
      if (callback) {
        wantFunction(callback, "callback");
        this.on("timeout", callback);
      }
      return this;
    },
  });
  times(Server);
  defineProperties(Server.prototype, serving);

  // Gives `Class`, whose servers have certificates, what servers of HTTP can do.
  function methods(Class) {
    const { securityOf } = require("internal/secure");
    times(Class);
    defineProperties(Class.prototype, serving);
    defineProperties(Class.prototype, getOwnPropertyDescriptors({
      [kSecurity]() { return securityOf(this); },
      _secured() { if (this._handle) host.setSecure(this[kHandle], ...securityOf(this)); },
    }));
  }

  // The program goes on for a server that listens, and for connections.
  function settle(server) {
    if (server._handle?.take) return holdTurns(server);
    if (server[kWork] === undefined) return;
    const { size } = server[kLines];
    if (server[kShutting]) host.keepListening(server[kWork], true);
    else if (!server._handle && size === 0) {
      host.unlisten(server[kWork]);
      server[kWork] = undefined;
    } else host.keepListening(server[kWork], size > 0 || !server._unref);
  }

  function hear(server, said) {
    const [id, kind] = said;
    if (kind === OPEN) return open(server, id, said);
    if (kind === HELLO) return choose(server, id, said[2]);
    if (kind === FAILED) return noHandshake(server, said[2], said[3]);
    if (kind === SHUT) {
      server[kShutting] = false;
      server.closeIdleConnections();
      settle(server);
      server._emitCloseIfDrained();
      return;
    }
    const line = server[kLines].get(id);
    // (A connection that is to be a socket is told of again by that.)
    if (line && (line.leaves !== RAW || kind === FREED || kind === SENT || kind === CLOSED)) act(server, line, kind, said);
  }

  function act(server, line, kind, said) {
    switch (kind) {
      case REQUEST: return come(server, line, said);
      case BODY: {
        const { request } = line, piece = Buffer.from(said[2].buffer, 0, said[2].length);
        line.read += piece.length;
        line.touch();
        if (request && !request.destroyed) request.push(piece);
        return;
      }
      case END: {
        const { request } = line;
        if (!request) return;
        request.rawTrailers = said.slice(2);
        complete(line);
        return;
      }
      case TROUBLE: return trouble(server, line, said[2], said[3]);
      case FREED: return line.leaves === RAW ? itself(server, line, said[2], said[3]) : free(server, line, said[2], said[3], said[4]);
      case LEFT:
        // (Who gets the connection hears it by itself.)
        if (line.leaves) return;
        // As Node: what is written by now is sent, and nothing after it.
        line.hangUp(WHEN_SENT);
        return;
      case SENT: return sent(line);
      case CLOSED: return over(server, line, said[2]);
    }
  }

  function open(server, id, said) {
    const line = new Line(server, id, said.slice(3));
    line.facts = said[2];
    if (isFull(server)) {
      host.hangUp(server[kHandle], id, AT_ONCE);
      return drop(server, line.addresses);
    }
    server[kLines].set(id, line);
    server._connections++;
    if (server._unref || !server._handle) settle(server);
    if (server.timeout) line.socket.setTimeout(server.timeout);
    const { connection, secureConnection } = server._events;
    if (line.facts) {
      if (connection && connection !== server[kListener]) server.emit("connection", line.socket);
      if (secureConnection && secureConnection !== connectionListener) server.emit("secureConnection", line.socket);
    } else if (connection !== connectionListener) {
      if (connection) server.emit("connection", line.socket);
      const { own } = line;
      if (own?.destroyed) return;
      if (line.isServed && !(own.listenerCount("data") > 0 || own.listenerCount("readable") > 0 || own.readableFlowing)) return;
      // The program reads what comes, or is alone with the connection.
      line.leaves = RAW;
      host.free(server[kHandle], id, true);
    }
  }
  const RAW = "raw";

  function isFull(server) {
    const { maxConnections } = server;
    return typeof maxConnections === "number" && server._connections + server[kGuests] >= maxConnections;
  }
  function drop(server, [localAddress, localPort, remoteAddress, remotePort]) {
    if (localAddress === undefined) server.emit("drop");
    else server.emit("drop", { localAddress, localPort, localFamily: family(localAddress), remoteAddress, remotePort, remoteFamily: family(remoteAddress) });
  }

  // The socket of a connection is one like any other from here on, as if nobody had read.
  function itself(server, line, native, bytes) {
    const { socket } = line;
    if (socket.destroyed) {
      host.close(native, false);
      return over(server, line);
    }
    become(server, line, socket, native, bytes.length);
    if (line.isServed) take(server, socket, true);
    settle(server);
    if (bytes.length > 0) socket.push(Buffer.from(bytes.buffer, 0, bytes.length));
    else if (socket._readableState.reading) socket._read();
    if (!socket.isPaused()) socket.read(0);
    line.delayed?.();
  }

  // ---------- streams that a program hands over ----------
  // What the host has for them, with all there are by number.
  let desk;
  function openDesk(server) {
    const all = new Map();
    const tell = (error, said) => { if (said) all.get(said[0])?.hear(said); };
    const [work, handle] = host.serveStreams(tell, ...rules(server));
    desk = { work, handle, all, keeping: 0 };
  }

  // A connection whose bytes come from a stream of the program, and go there.
  class StreamLine extends Line {
    constructor(server, socket, isGuest) {
      if (!desk) openDesk(server);
      super(server, host.takeStream(desk.handle, ...rules(server)), []);
      this.handle = desk.handle;
      this.own = socket;
      this.isGuest = isGuest;
      this.sending = 0;
      this.isWaiting = false;
      this.keeps = false;
      this.hasEnded = false;
      this.within = require("async_hooks").AsyncLocalStorage.snapshot();
      desk.all.set(this.id, this);
      this.keep(true);
      this.heard = {
        data: (piece) => {
          if (typeof piece === "string") piece = Buffer.from(piece, socket.readableEncoding ?? "utf8");
          this.keep(true);
          if (host.feed(this.handle, this.id, piece) || this.isWaiting) return;
          this.isWaiting = true;
          socket.pause();
        },
        end: () => {
          this.hasEnded = true;
          this.keep(true);
          host.feed(this.handle, this.id, undefined);
        },
        close: () => { host.hangUp(this.handle, this.id, AT_ONCE); },
        error: (error) => { server.emit("clientError", error, socket); },
        timeout: late,
      };
    }

    touch() {}

    hear(said) { this.within(hearStream, this, said); }

    // Whether the program goes on for it. (A socket does that by itself, but not while it is paused.)
    keep(keeps) {
      if (this.keeps === keeps) return;
      this.keeps = keeps;
      desk.keeping += keeps ? 1 : -1;
      host.keepListening(desk.work, desk.keeping > 0);
    }

    send(head, body, how, trailers) {
      const bytes = host.send(this.handle, this.id, head, body, how, trailers), { own } = this;
      if (!bytes || !own.writable || (bytes.length === 0 && !(how & TELLS))) return;
      const piece = Buffer.from(bytes.buffer, 0, bytes.length);
      if (!(how & TELLS)) return void own.write(piece);
      this.sending++;
      own.write(piece, (error) => { if (--this.sending === 0 && !error) sent(this); });
    }

    hangUp(how) {
      if (how === AT_ONCE) this.own.destroy();
      else super.hangUp(how);
    }

    // (Who never listened does not close, either.)
    get isLast() { return !this.server._handle && (!this.isGuest || this.server[kListened]); }

    free(request, response) {
      super.free(request, response);
      // (After the end of the stream, its other side is yet to be ended.)
      if (!this.request && !this.hasEnded && !(this.own instanceof Socket)) this.keep(false);
    }

    // Has nothing to do with the stream any more.
    leave() {
      const { own, server } = this;
      for (const [name, heard] of Object.entries(this.heard)) own.off(name, heard);
      own[kLine] = null;
      own[kLeave] = undefined;
      own._httpMessage = null;
      if (server[kStreams].delete(this) && this.isGuest) server[kGuests]--;
      desk.all.delete(this.id);
      this.keep(false);
    }
  }

  function hearStream(line, said) {
    const { server, own } = line, [, kind] = said;
    if (kind === ROOM) {
      line.isWaiting = false;
      own.resume();
    } else if (kind === CLOSED) {
      line.isOver = true;
      line.leave();
      if (!own.destroyed) {
        // As Node: what was written is sent.
        own.on("error", nothing);
        if (typeof own.destroySoon === "function") own.destroySoon();
        else own.end();
      }
      abandon(server, line);
    } else act(server, line, kind, said);
  }

  // Serves `socket`, any stream with two sides, as if it had been accepted here.
  function take(server, socket, isFirst) {
    const isGuest = socket._server !== server;
    if (isGuest && isFull(server)) {
      drop(server, [socket.localAddress, socket.localPort, socket.remoteAddress, socket.remotePort]);
      socket.destroy();
      return;
    }
    const line = socket[kLine] = new StreamLine(server, socket, isGuest);
    line.isServed = true;
    server[kStreams].add(line);
    if (isGuest) server[kGuests]++;
    socket.server = server;
    if (server.timeout && typeof socket.setTimeout === "function") socket.setTimeout(server.timeout);
    // For who sends it to another program.
    socket[kLeave] = () => {
      line.leave();
      line.request = line.response = null;
      host.hangUp(line.handle, line.id, AT_ONCE);
    };
    for (const [name, heard] of Object.entries(line.heard)) {
      if (isFirst) socket.prependListener(name, heard);
      else socket.on(name, heard);
    }
    if (socket.destroyed) line.heard.close();
    else if (socket.readableEnded) line.heard.end();
  }

  // What a server does with a connection. Programs may call it, by `emit` or themselves.
  function connectionListener(socket) {
    const line = socket[kLine];
    if (line) line.isServed = true;
    else take(this, socket, false);
  }

  // A client asks for the certificate of `name`.
  function choose(server, id, name) {
    try {
      require("internal/secure").pick(server, name, (error, side) => {
        host.chooseSide(server[kHandle], id, side);
        if (error) server.emit("tlsClientError", error, closedSocket());
      });
    } catch (error) {
      host.chooseSide(server[kHandle], id, undefined);
      throw error;
    }
  }
  function noHandshake(server, code, words) {
    if (server.listenerCount("tlsClientError") === 0) return;
    let error;
    if (typeof code === "number") error = require("util")._errnoException(code, "read");
    else if (code === "Late") error = fail(Error, "ERR_TLS_HANDSHAKE_TIMEOUT", "TLS handshake timeout");
    else if (code === "Gone") error = reset("socket hang up");
    else error = require("internal/secure").failure(code, words);
    server.emit("tlsClientError", error, closedSocket());
  }
  // There is no connection any more, but programs may want to end it.
  function closedSocket() {
    const socket = new Socket();
    require("internal/secure").dress(socket, undefined);
    return socket.on("error", nothing).destroy();
  }

  function complete(line) {
    const { request, answers } = line;
    request.complete = true;
    request.push(null);
    if (!answers) return;
    line.answers = undefined;
    answers();
    if (line.isLast) line.hangUp(IF_IDLE);
  }

  function come(server, line, said) {
    const [, , method, url, isNew, hasBody, stays] = said;
    const request = new server._incoming(line);
    request.httpVersionMajor = 1;
    request.httpVersionMinor = isNew ? 1 : 0;
    request.httpVersion = isNew ? "1.1" : "1.0";
    request.joinDuplicateHeaders = server.joinDuplicateHeaders;
    request.rawHeaders = said.slice(7);
    request.url = url;
    request.method = method;
    request.upgrade = false;
    line.request = request;
    line.requests++;
    line.read += url.length;
    line.touch();
    if (!hasBody && isUpgrade(server, request, method)) {
      // The script gets the connection once it is free. Nothing answers this request here.
      request.upgrade = true;
      request.complete = true;
      request.push(null);
      line.leaves = method === "CONNECT" ? "connect" : "upgrade";
      if (line instanceof StreamLine) line.own.off("data", line.heard.data).pause();
      host.free(line.handle, line.id, false);
      return;
    }
    const response = new server._response(request, { rejectNonStandardBodyWrites: server.rejectNonStandardBodyWrites });
    response._keepAliveTimeout = server.keepAliveTimeout;
    response._maxRequestsPerSocket = server.maxRequestsPerSocket;
    response.shouldKeepAlive = stays;
    response[kLine] = line;
    line.response = response;
    if (line.own) line.own._httpMessage = response;
    if (!hasBody) {
      request.complete = true;
      request.push(null);
    }
    if (server.maxRequestsPerSocket > 0) {
      response.maxRequestsOnConnectionReached = server.maxRequestsPerSocket <= line.requests;
      if (server.maxRequestsPerSocket < line.requests) {
        server.emit("dropRequest", request, line.socket);
        response.writeHead(503).end();
        return;
      }
    }
    if (method === "CONNECT") {
      line.destroy();
      return;
    }
    const { expect } = request.headers;
    if (expect !== undefined && isNew) {
      if (/(?:^|\W)100-continue(?:$|\W)/i.test(expect)) {
        response._expect_continue = true;
        if (server.listenerCount("checkContinue") > 0) server.emit("checkContinue", request, response);
        else {
          response.writeContinue();
          server.emit("request", request, response);
        }
      } else if (server.listenerCount("checkExpectation") > 0) server.emit("checkExpectation", request, response);
      else response.writeHead(417).end();
      return;
    }
    server.emit("request", request, response);
  }

  function isUpgrade(server, request, method) {
    if (method === "CONNECT") return server.listenerCount("connect") > 0;
    const { upgrade, connection } = request.headers;
    return upgrade !== undefined && connection !== undefined && /(?:^|[\s,])upgrade(?:$|[\s,])/i.test(connection) && Boolean(server.shouldUpgradeCallback(request));
  }

  // Makes `raw` the socket of a connection, which is only bytes from here on.
  function become(server, line, raw, native, received) {
    const { socket } = line;
    server[kLines].delete(line.id);
    socket.off("timeout", late).off("error", broke);
    socket[kLine] = null;
    Object.setPrototypeOf(raw, Socket.prototype);
    raw._server = server;
    attach(raw, line.addresses[0] === undefined ? new Pipe(native) : new TCP(native), received, line.written);
  }

  // Who asked for something else gets the connection.
  function free(server, line, native, rest, session) {
    const { socket, request, leaves } = line;
    line.request = null;
    request.socket = socket;
    if (line instanceof StreamLine) {
      line.leave();
      socket.readableFlowing = null;
    } else {
      const raw = session ? new Socket({ allowHalfOpen: true }) : socket;
      become(server, line, raw, native, line.read + rest.length);
      if (session) require("internal/secure").adopt(socket, raw, session);
      settle(server);
      if (socket._readableState.reading) socket._read();
    }
    server.emit(leaves, request, socket, Buffer.from(rest.buffer, 0, rest.length));
  }

  // All that was written is with the system.
  function sent(line) {
    const { response, waiting } = line;
    line.waiting = [];
    if (response) response[kUnsent] = 0;
    for (const callback of waiting) callback();
    if (response?.[kDrain] && !response.finished) {
      response[kDrain] = false;
      response.emit("drain");
    }
  }

  // Names of Node's parser for what is wrong, and the error for one.
  function parseError(name) {
    const [code, reason] = PARSE_ERRORS[name] ?? ["HPE_INTERNAL", name];
    return Object.assign(new Error(`Parse Error: ${reason}`), { bytesParsed: 0, code, reason });
  }
  const PARSE_ERRORS = {
    __proto__: null,
    HeadTooLarge: ["HPE_HEADER_OVERFLOW", "Header overflow"], TooManyHeaders: ["HPE_HEADER_OVERFLOW", "Header overflow"],
    InvalidStartLine: ["HPE_INVALID_CONSTANT", "Expected HTTP/"], InvalidMethod: ["HPE_INVALID_METHOD", "Invalid method encountered"],
    InvalidTarget: ["HPE_INVALID_URL", "Invalid characters in url"], UnsupportedVersion: ["HPE_INVALID_VERSION", "Invalid HTTP version"],
    InvalidHeaderName: ["HPE_INVALID_HEADER_TOKEN", "Invalid header token"], MissingColon: ["HPE_INVALID_HEADER_TOKEN", "Invalid header token"],
    InvalidHeaderValue: ["HPE_INVALID_HEADER_TOKEN", "Invalid header value char"], ObsoleteLineFolding: ["HPE_INVALID_HEADER_TOKEN", "Unexpected whitespace after header value"],
    BareLineEnding: ["HPE_CR_EXPECTED", "Missing expected CR after header value"],
    InvalidContentLength: ["HPE_INVALID_CONTENT_LENGTH", "Invalid character in Content-Length"], ConflictingFraming: ["HPE_INVALID_TRANSFER_ENCODING", "Transfer-Encoding can't be present with Content-Length"],
    InvalidTransferEncoding: ["HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"], UnsupportedTransferCoding: ["HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"],
    TransferEncodingInHttp10: ["HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"], InvalidChunk: ["HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size"],
    InvalidTrailer: ["HPE_INVALID_HEADER_TOKEN", "Invalid header token"], Gone: ["HPE_INVALID_EOF_STATE", "Invalid EOF state"],
  };

  // The client does not speak HTTP, was too slow, or left in the middle.
  function trouble(server, line, name, status) {
    if (name === "HostField") {
      // Node says this by itself.
      line.send(`HTTP/1.1 400 Bad Request\r\nConnection: close\r\nDate: ${now()}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n`, undefined, 0);
      line.hangUp(WHEN_SENT);
      return;
    }
    let error;
    if (name === "Late") error = fail(Error, "ERR_HTTP_REQUEST_TIMEOUT", "Request timeout");
    else error = parseError(name);
    if (server.listenerCount("clientError") > 0) {
      server.emit("clientError", error, line.socket);
      return;
    }
    if (!line.response?._headerSent) {
      // (Node has no other answers.)
      if (status !== 431 && status !== 408) status = 400;
      line.send(`HTTP/1.1 ${status} ${STATUS_CODES[status]}\r\nConnection: close\r\n\r\n`, undefined, 0);
    }
    line.hangUp(WHEN_SENT);
  }

  function over(server, line, number) {
    line.isOver = true;
    server[kLines].delete(line.id);
    server._connections--;
    // (Who hears of errors gets the socket of this one, too.)
    const own = line.own ?? (number !== undefined && server.listenerCount("clientError") > 0 ? line.socket : null);
    if (own && !own.destroyed) {
      own.push(null);
      own.destroy(number === undefined ? undefined : require("util")._errnoException(number, "read"));
      // What is wrong is told before the requests end.
      if (number !== undefined) return nextTick(abandon, server, line);
    }
    abandon(server, line);
  }
  function abandon(server, line) {
    const { request, response, enders } = line;
    line.request = line.response = null;
    if (request && !request.destroyed) request.destroy(reset());
    if (response) emitClose(response);
    if (enders) for (const callback of enders) callback();
    // (Those have sockets that count by themselves, or do not count.)
    if (line instanceof StreamLine) return;
    settle(server);
    server._emitCloseIfDrained();
  }

  return { IncomingMessage, OutgoingMessage, ServerResponse, Server, parseError, setUp, methods };
})
