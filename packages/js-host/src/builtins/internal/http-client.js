// The client side of Node's `http`: requests, and agents that keep their connections. The answers
// are read by `machine/replies.rs`, from any stream.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, wantFunction, wantNumber, wantBoolean, wantInteger, wantOneOf, wantSignal, aborted } = require("internal/errors");
  const { inherit } = require("internal/stand-ins");
  const { IncomingMessage, OutgoingMessage, parseError } = require("internal/http-server");
  const EventEmitter = require("events");
  const http = require("http");
  const { urlToHttpOptions } = require("url");
  const { isIP } = require("net");
  const { nextTick } = process;
  const host = natives.sockets();
  const { defineProperties, getOwnPropertyDescriptors } = Object;

  // The kinds of what comes, and what follows a head.
  const HEAD = 0, BODY = 1, END = 2;
  const MORE_HEADS = 0, STAYS = 2, NO_HTTP = 3;

  const kExchange = Symbol("exchange"), kError = Symbol("error"), kReplies = Symbol("replies"), kFree = Symbol("free");
  const reset = (message) => Object.assign(new Error(message), { code: "ECONNRESET" });

  // ---------- agents ----------
  function Agent(options) {
    if (!(this instanceof Agent)) return new Agent(options);
    EventEmitter.call(this);
    options = this.options = { __proto__: null, ...options };
    options.noDelay ??= true;
    options.path = null;
    this.defaultPort = options.defaultPort || 80;
    this.protocol = options.protocol || "http:";
    this.requests = { __proto__: null };
    this.sockets = { __proto__: null };
    this.freeSockets = { __proto__: null };
    this.keepAliveMsecs = options.keepAliveMsecs || 1000;
    this.keepAlive = options.keepAlive || false;
    this.maxSockets = options.maxSockets || Agent.defaultMaxSockets;
    this.maxFreeSockets = options.maxFreeSockets || 256;
    this.scheduling = options.scheduling || "lifo";
    wantOneOf(this.scheduling, "scheduling", ["fifo", "lifo"]);
    if (options.maxTotalSockets !== undefined) wantNumber(options.maxTotalSockets, "maxTotalSockets", 1);
    this.maxTotalSockets = options.maxTotalSockets ?? Infinity;
    this.totalSocketCount = 0;
    if (options.agentKeepAliveTimeoutBuffer !== undefined) wantInteger(options.agentKeepAliveTimeoutBuffer, "agentKeepAliveTimeoutBuffer", 0);
    this.agentKeepAliveTimeoutBuffer = options.agentKeepAliveTimeoutBuffer ?? 1000;
    this.on("free", (socket, options) => reuseOrClose(this, socket, options));
  }
  inherit(Agent, EventEmitter);
  Agent.defaultMaxSockets = Infinity;

  function add(lists, name, one) { (lists[name] ??= []).push(one); }
  function drop(lists, name, one) {
    const list = lists[name], at = list ? list.indexOf(one) : -1;
    if (at < 0) return false;
    list.splice(at, 1);
    if (list.length === 0) delete lists[name];
    return true;
  }
  const count = (lists, name) => lists[name]?.length ?? 0;

  // Whom a certificate has to be for.
  function nameServer(options, request) {
    if (options.servername || options.servername === "") return;
    const header = request.getHeader("host");
    if (header && typeof header !== "string") throw invalidType("options.headers.host", "string", header);
    const name = !header ? options.host : header.startsWith("[") ? header.slice(1).split("]", 1)[0] : header.split(":", 1)[0];
    options.servername = isIP(name) ? "" : name;
  }

  // A request is over, and its connection can be used again.
  function reuseOrClose(agent, socket, options) {
    const name = agent.getName(options);
    if (!socket.writable) {
      socket.destroy();
      return;
    }
    const waiting = agent.requests[name]?.shift();
    if (waiting) {
      if (agent.requests[name].length === 0) delete agent.requests[name];
      agent.reuseSocket(socket, waiting);
      give(agent, waiting, socket);
      return;
    }
    const request = socket._httpMessage;
    const free = count(agent.freeSockets, name);
    if (
      !request?.shouldKeepAlive || !agent.keepAlive || agent.totalSocketCount > agent.maxTotalSockets
      || free + count(agent.sockets, name) > agent.maxSockets || free >= agent.maxFreeSockets || !agent.keepSocketAlive(socket)
    ) {
      socket.destroy();
      return;
    }
    socket._httpMessage = null;
    agent.removeSocket(socket, options);
    // Nobody asked for anything: whatever comes now is wrong, and no answer for the next request.
    const wrong = () => socket.destroy();
    socket[kFree] = wrong;
    socket.on("error", wrong).on("data", wrong);
    add(agent.freeSockets, name, socket);
  }

  function give(agent, request, socket) {
    if (socket[kFree]) {
      socket.off("error", socket[kFree]).off("data", socket[kFree]);
      socket[kFree] = null;
    }
    request.onSocket(socket);
    const usual = agent.options.timeout || 0;
    if (request.timeout !== undefined && request.timeout !== usual) socket.setTimeout(request.timeout);
  }

  function watch(agent, socket, options) {
    const onFree = () => agent.emit("free", socket, options);
    const onClose = () => {
      agent.totalSocketCount--;
      agent.removeSocket(socket, options);
    };
    const onTimeout = () => {
      if (agent.freeSockets[agent.getName(options)]?.includes(socket)) socket.destroy();
    };
    const onRemove = () => {
      agent.totalSocketCount--;
      agent.removeSocket(socket, options);
      socket.off("free", onFree).off("close", onClose).off("timeout", onTimeout).off("agentRemove", onRemove);
    };
    socket.on("free", onFree).on("close", onClose).on("timeout", onTimeout).on("agentRemove", onRemove);
    if (agent.options.timeout) socket.setTimeout(agent.options.timeout);
  }

  defineProperties(Agent.prototype, getOwnPropertyDescriptors({
    createConnection(...args) { return require("net").createConnection(...args); },
    getName(options = {}) {
      let name = `${options.host || "localhost"}:${options.port || ""}:${options.localAddress || ""}`;
      if (options.family === 4 || options.family === 6) name += `:${options.family}`;
      if (options.socketPath) name += `:${options.socketPath}`;
      return name;
    },
    addRequest(request, options, port, localAddress) {
      if (typeof options === "string") options = { __proto__: null, host: options, port, localAddress };
      options = { __proto__: null, ...options, ...this.options };
      if (options.socketPath) options.path = options.socketPath;
      nameServer(options, request);
      const name = this.getName(options);
      let socket;
      const free = this.freeSockets[name];
      while (free?.length && !socket) {
        socket = this.scheduling === "fifo" ? free.shift() : free.pop();
        if (socket.destroyed || !socket.writable) socket = undefined;
      }
      if (free?.length === 0) delete this.freeSockets[name];
      if (socket) {
        this.reuseSocket(socket, request);
        add(this.sockets, name, socket);
        give(this, request, socket);
      } else if (count(this.sockets, name) < this.maxSockets && this.totalSocketCount < this.maxTotalSockets) {
        this.createSocket(request, options, (error, socket) => {
          if (error) request.onSocket(socket, error);
          else give(this, request, socket);
        });
      } else add(this.requests, name, request);
    },
    createSocket(request, options, callback) {
      options = { __proto__: null, ...options, ...this.options };
      if (options.socketPath) options.path = options.socketPath;
      nameServer(options, request);
      const name = this.getName(options);
      options._agentKey = name;
      options.encoding = null;
      let isDone = false;
      const onCreate = (error, socket) => {
        if (isDone) return;
        isDone = true;
        if (error) return callback(error);
        add(this.sockets, name, socket);
        this.totalSocketCount++;
        watch(this, socket, options);
        callback(null, socket);
      };
      if (this.keepAlive) Object.assign(options, { keepAlive: this.keepAlive, keepAliveInitialDelay: this.keepAliveMsecs });
      const socket = this.createConnection(options, onCreate);
      if (socket) onCreate(null, socket);
    },
    removeSocket(socket, options) {
      const name = this.getName(options);
      drop(this.sockets, name, socket);
      if (!socket.writable) drop(this.freeSockets, name, socket);
      // There may be room now for a request that waits.
      const waiting = this.requests[name]?.[0];
      if (!waiting || count(this.sockets, name) >= this.maxSockets || this.totalSocketCount >= this.maxTotalSockets) return;
      this.createSocket(waiting, options, (error, socket) => {
        if (error) {
          drop(this.requests, name, waiting);
          waiting.onSocket(null, error);
        } else socket.emit("free");
      });
    },
    keepSocketAlive(socket) {
      socket.setKeepAlive(true, this.keepAliveMsecs);
      socket.unref();
      let timeout = this.options.timeout || 0;
      // The server may say how long it waits; a little less is safe.
      const said = /^timeout=(\d+)/.exec(socket._httpMessage?.res?.headers["keep-alive"]);
      if (said) {
        const time = said[1] * 1000 - this.agentKeepAliveTimeoutBuffer;
        if (time <= 0) return false;
        if (timeout === 0 || time < timeout) timeout = time;
      }
      if (socket.timeout !== timeout) socket.setTimeout(timeout);
      return true;
    },
    reuseSocket(socket, request) {
      request.reusedSocket = true;
      socket.ref();
    },
    destroy() {
      for (const sockets of [this.freeSockets, this.sockets]) {
        for (const list of Object.values(sockets)) for (const socket of [...list]) socket.destroy();
      }
    },
  }));

  // ---------- requests ----------
  const NO_BODY = new Set(["GET", "HEAD", "DELETE", "OPTIONS", "TRACE", "CONNECT"]);
  function wantHost(value, name) {
    if (value !== null && value !== undefined && typeof value !== "string") throw invalidType(`options.${name}`, ["string", "undefined", "null"], value);
    return value;
  }

  function ClientRequest(input, options, callback) {
    if (!(this instanceof ClientRequest)) return new ClientRequest(input, options, callback);
    OutgoingMessage.call(this);
    if (typeof input === "string") input = urlToHttpOptions(new URL(input));
    else if (input instanceof URL) input = urlToHttpOptions(input);
    else {
      callback = options;
      options = input;
      input = null;
    }
    if (typeof options === "function") {
      callback = options;
      options = input || {};
    } else options = Object.assign(input || {}, options);

    let { agent } = options;
    const usual = options._defaultAgent || http.globalAgent;
    if (agent === false) agent = new usual.constructor();
    else if (agent === null || agent === undefined) {
      if (typeof options.createConnection !== "function") agent = usual;
    } else if (typeof agent.addRequest !== "function") throw invalidType("options.agent", ["Agent-like Object", "undefined", "false"], agent);
    this.agent = agent;

    const protocol = options.protocol || usual.protocol;
    const expected = this.agent?.protocol ?? usual.protocol;
    if (options.path) {
      const path = String(options.path);
      if (/[^\u0021-\u00ff]/.test(path)) throw fail(TypeError, "ERR_UNESCAPED_CHARACTERS", "Request path contains unescaped characters");
    }
    if (protocol !== expected) throw fail(TypeError, "ERR_INVALID_PROTOCOL", `Protocol "${protocol}" not supported. Expected "${expected}"`);

    const usualPort = options.defaultPort || this.agent?.defaultPort;
    const port = options.port = options.port || usualPort || 80;
    const server = options.host = wantHost(options.hostname, "hostname") || wantHost(options.host, "host") || "localhost";
    const setHost = options.setHost !== undefined ? Boolean(options.setHost) : options.setDefaultHeaders !== false;
    if (options.timeout !== undefined) this.timeout = wantTime(options.timeout, "timeout");
    const { signal } = options;
    if (signal) wantSignal(signal, "signal");

    let { method } = options;
    if (method !== null && method !== undefined && typeof method !== "string") throw invalidType("options.method", "string", method);
    if (method) {
      if (!/^[\w!#$%&'*+.^\`|~-]+$/.test(method)) throw fail(TypeError, "ERR_INVALID_HTTP_TOKEN", `Method must be a valid HTTP token ["${method}"]`);
      method = method.toUpperCase();
    } else method = "GET";
    this.method = method;

    const { maxHeaderSize, insecureHTTPParser, joinDuplicateHeaders } = options;
    if (maxHeaderSize !== undefined) wantInteger(maxHeaderSize, "maxHeaderSize", 0);
    this.maxHeaderSize = maxHeaderSize;
    if (insecureHTTPParser !== undefined) wantBoolean(insecureHTTPParser, "options.insecureHTTPParser");
    this.insecureHTTPParser = insecureHTTPParser;
    if (joinDuplicateHeaders !== undefined) wantBoolean(joinDuplicateHeaders, "options.joinDuplicateHeaders");
    this.joinDuplicateHeaders = joinDuplicateHeaders;

    this.path = options.path || "/";
    if (callback) this.once("response", callback);
    this.useChunkedEncodingByDefault = !NO_BODY.has(method);
    this._ended = false;
    this.res = null;
    this.aborted = false;
    this.timeoutCb = null;
    this.upgradeOrConnect = false;
    this.parser = null;
    this.maxHeadersCount = null;
    this.reusedSocket = false;
    this.host = server;
    this.protocol = protocol;
    this[kError] = null;
    this[kExchange] = null;

    if (this.agent) {
      // An agent without a limit that keeps nothing alive needs each connection only once.
      const isOnce = !this.agent.keepAlive && !Number.isFinite(this.agent.maxSockets);
      this._last = isOnce;
      this.shouldKeepAlive = !isOnce;
    } else {
      this._last = true;
      this.shouldKeepAlive = false;
    }

    const first = `${method} ${this.path} HTTP/1.1\r\n`;
    if (Array.isArray(options.headers)) this._storeHeader(first, options.headers);
    else {
      const headers = options.headers ?? {};
      for (const name of Object.keys(headers)) this.setHeader(name, headers[name]);
      if (setHost && !this.getHeader("host")) {
        let name = server;
        if (name.includes(":") && name.includes(":", name.indexOf(":") + 1) && !name.startsWith("[")) name = `[${name}]`;
        if (port && +port !== usualPort) name += `:${port}`;
        this.setHeader("Host", name);
      }
      if (options.auth && !this.getHeader("Authorization")) this.setHeader("Authorization", `Basic ${Buffer.from(options.auth).toString("base64")}`);
      if (this.getHeader("expect")) this._storeHeader(first, list(this));
    }
    if (options.uniqueHeaders !== undefined && !Array.isArray(options.uniqueHeaders)) throw invalidType("options.uniqueHeaders", "Array", options.uniqueHeaders);

    if (signal) {
      const stop = () => this.destroy(aborted(signal));
      if (signal.aborted) nextTick(stop);
      else {
        signal.addEventListener("abort", stop, { once: true });
        this.once("close", () => signal.removeEventListener("abort", stop));
      }
    }

    const { signal: _, ...rest } = options;
    if (this.agent) {
      this.agent.addRequest(this, rest);
      return;
    }
    // (The path of a connection is something else.)
    rest.path = options.socketPath;
    let isDone = false;
    const onCreate = (error, socket) => {
      if (isDone) return;
      isDone = true;
      this.onSocket(socket, error);
    };
    const socket = options.createConnection(rest, onCreate);
    if (socket) onCreate(null, socket);
  }
  inherit(ClientRequest, OutgoingMessage);

  function wantTime(value, name) {
    wantNumber(value, name);
    if (value < 0 || !Number.isFinite(value)) throw fail(RangeError, "ERR_OUT_OF_RANGE", `The value of "${name}" is out of range. It must be a non-negative finite number. Received ${value}`);
    return Math.min(value, 2 ** 31 - 1);
  }

  defineProperties(ClientRequest.prototype, getOwnPropertyDescriptors({
    _implicitHeader() {
      if (this._header) throw fail(Error, "ERR_HTTP_HEADERS_SENT", "Cannot render headers after they are sent to the client");
      this._storeHeader(`${this.method} ${this.path} HTTP/1.1\r\n`, this.getHeaderNames().length ? list(this) : null);
    },
    abort() {
      if (this.aborted) return;
      this.aborted = true;
      nextTick(() => this.emit("abort"));
      this.destroy();
    },
    destroy(error) {
      if (this.destroyed) return this;
      this.destroyed = true;
      this.res?._dump();
      this[kError] = error;
      this.socket?.destroy(error);
      return this;
    },
    get errored() { return this[kError]; },
    onSocket(socket, error) { nextTick(begin, this, socket, error); },
    onTimeout() { this.emit("timeout"); },
    setTimeout(milliseconds, callback) {
      if (this._ended) return this;
      milliseconds = wantTime(milliseconds, "msecs");
      if (callback) this.once("timeout", callback);
      this.timeout = milliseconds;
      const { socket } = this;
      if (socket) time(this, socket);
      else this.once("socket", (socket) => time(this, socket));
      return this;
    },
    setNoDelay(is) { return withSocket(this, (socket) => socket.setNoDelay?.(is)); },
    setSocketKeepAlive(is, delay) { return withSocket(this, (socket) => socket.setKeepAlive?.(is, delay)); },
    clearTimeout(callback) { this.setTimeout(0, callback); },
  }));
  // The headers with their names as the script wrote them.
  const list = (message) => message.getRawHeaderNames().map((name) => [name, message.getHeader(name)]);

  function withSocket(request, act) {
    if (request.socket) act(request.socket);
    else request.once("socket", act);
  }
  function time(request, socket) {
    if (socket.connecting) socket.once("connect", () => socket.setTimeout(request.timeout));
    else socket.setTimeout(request.timeout);
  }

  // ---------- a request and its connection ----------
  function begin(request, socket, error) {
    if (request.destroyed || error) {
      // It was given up before.
      error ??= request[kError];
      if (socket && !request.agent) socket.destroy(error ?? undefined);
      else if (socket) socket.emit("free");
      if (!request.aborted && !error) error = reset("socket hang up");
      request.destroyed = true;
      if (error) request.emit("error", error);
      finish(request);
      return;
    }
    const exchange = request[kExchange] = new Exchange(request, socket);
    request.socket = socket;
    socket._httpMessage = request;
    exchange.start();
    if (request.timeout !== undefined) time(request, socket);
    request.emit("socket", socket);
    request._flush();
  }

  function finish(request) {
    if (request._closed) return;
    request._closed = true;
    request.emit("close");
  }

  // Of a socket whose connection was used before, the replies are read on.
  class Exchange {
    constructor(request, socket) {
      this.request = request;
      this.socket = socket;
      this.replies = socket[kReplies] ??= host.replies(request.maxHeaderSize || http.maxHeaderSize);
      host.expect(this.replies, request.method);
      this.listeners = {
        data: (piece) => this.take(piece),
        end: () => this.end(),
        close: () => this.close(),
        error: (error) => this.fail(error),
        drain: () => request._drained(),
        timeout: () => request.emit("timeout"),
      };
    }

    start() {
      const { socket, listeners } = this;
      for (const name in listeners) socket.on(name, listeners[name]);
      if (socket.isPaused?.()) socket.resume();
    }

    stop() {
      for (const name in this.listeners) this.socket.off(name, this.listeners[name]);
    }

    fail(error) {
      const { request, socket } = this;
      socket._hadError = true;
      this.failed = true;
      request.emit("error", error);
    }

    take(piece) {
      if (piece !== undefined && typeof piece === "string") piece = Buffer.from(piece);
      host.take(this.replies, piece);
      for (;;) {
        if (this.isOver) return;
        const next = host.nextReply(this.replies);
        if (next === undefined) return;
        if (typeof next === "string") return this.wrong(next);
        const { response } = this;
        if (next[0] === HEAD) this.head(next);
        else if (next[0] === BODY) {
          if (!response.destroyed && !response._dumped && !response.push(Buffer.from(next[1].buffer, 0, next[1].length))) this.socket.pause();
        } else if (next[0] === END) {
          response.rawTrailers = next.slice(1);
          response.complete = true;
          response.push(null);
        }
      }
    }

    // What came is no answer.
    wrong(name) {
      const { request, socket, response } = this;
      this.isOver = true;
      // (An answer that ends too early is told when the connection closes.)
      if (name === "IncompleteBody") {
        if (!response) {
          this.failed = true;
          socket._hadError = true;
          request.emit("error", reset("socket hang up"));
        }
        socket.destroy();
        return;
      }
      if (response?.complete) {
        socket.destroy();
        return;
      }
      const error = parseError(name);
      this.failed = true;
      socket._hadError = true;
      socket.destroy();
      request.emit("error", error);
    }

    head([, statusCode, statusMessage, isNew, follows, ...rawHeaders]) {
      const { request, socket } = this;
      const response = new IncomingMessage(socket);
      Object.assign(response, {
        httpVersionMajor: 1, httpVersionMinor: isNew ? 1 : 0, httpVersion: isNew ? "1.1" : "1.0", rawHeaders, statusCode, statusMessage, upgrade: follows === NO_HTTP,
        joinDuplicateHeaders: request.joinDuplicateHeaders,
      });
      if (follows === MORE_HEADS) {
        if (statusCode === 100) request.emit("continue");
        const { httpVersion, httpVersionMajor, httpVersionMinor, headers } = response;
        request.emit("information", { statusCode, statusMessage, httpVersion, httpVersionMajor, httpVersionMinor, headers, rawHeaders });
        return;
      }
      request.res = response;
      response.req = request;
      if (follows === NO_HTTP) return this.leave(response);
      this.response = response;
      if (follows !== STAYS) request.shouldKeepAlive = false;
      response.on("end", () => this.ended());
      request.once("finish", () => { if (request._ended) this.over(); });
      if (request.aborted || !request.emit("response", response)) response._dump();
    }

    // The connection is only bytes from here on.
    leave(response) {
      const { request, socket } = this;
      this.isOver = true;
      request.upgradeOrConnect = true;
      response.complete = true;
      response.push(null);
      this.stop();
      socket.emit("agentRemove");
      const event = request.method === "CONNECT" ? "connect" : "upgrade";
      const rest = host.restOfReplies(this.replies);
      socket[kReplies] = undefined;
      if (request.listenerCount(event) === 0) {
        request.destroyed = true;
        socket.destroy();
        return finish(request);
      }
      // It flows again when somebody listens.
      if (socket._readableState) socket._readableState.flowing = null;
      request.destroyed = true;
      socket._httpMessage = null;
      request.emit(event, response, socket, Buffer.from(rest.buffer, 0, rest.length));
      finish(request);
    }

    // The script has read the answer.
    ended() {
      const { request, socket, response } = this;
      request._ended = true;
      if (!request.shouldKeepAlive) {
        if (socket.writable) {
          if (typeof socket.destroySoon === "function") socket.destroySoon();
          else socket.end();
        }
      } else if (request.writableFinished && !response.aborted) this.over();
    }

    // The connection is free for the next request.
    over() {
      const { request, socket } = this;
      if (this.isOver || !request.shouldKeepAlive || request.destroyed) return;
      this.isOver = true;
      this.stop();
      if (request.timeout) socket.setTimeout(0);
      request.destroyed = true;
      nextTick(() => {
        finish(request);
        socket.emit("free");
      });
    }

    end() {
      const { request, socket } = this;
      this.take(undefined);
      if (!request.res && !this.failed && !socket._hadError) {
        this.failed = true;
        socket._hadError = true;
        request.emit("error", reset("socket hang up"));
      }
      socket.end();
    }

    close() {
      const { request, socket } = this;
      const { res } = request;
      this.isOver = true;
      this.stop();
      request.destroyed = true;
      if (res) {
        if (!res.complete) res.destroy(reset("aborted"));
        finish(request);
      } else {
        if (!this.failed && !socket._hadError) request.emit("error", request[kError] ?? reset("socket hang up"));
        finish(request);
      }
      request.outputData.length = 0;
    }
  }

  return { Agent, ClientRequest };
})
