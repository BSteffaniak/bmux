// Node's `http`: its constants, agents that hold no connections, and servers that cannot listen.
(function (natives, require) {
  "use strict";
  const { fail, wantFunction, wantNumber, wantOneOf } = require("internal/errors");
  const { inherit, lacking, closed, lazily } = require("internal/stand-ins");
  const EventEmitter = require("events");

  const STATUS_CODES = {
    100: "Continue", 101: "Switching Protocols", 102: "Processing", 103: "Early Hints", 200: "OK", 201: "Created", 202: "Accepted",
    203: "Non-Authoritative Information", 204: "No Content", 205: "Reset Content", 206: "Partial Content", 207: "Multi-Status", 208: "Already Reported",
    226: "IM Used", 300: "Multiple Choices", 301: "Moved Permanently", 302: "Found", 303: "See Other", 304: "Not Modified", 305: "Use Proxy",
    307: "Temporary Redirect", 308: "Permanent Redirect", 400: "Bad Request", 401: "Unauthorized", 402: "Payment Required", 403: "Forbidden",
    404: "Not Found", 405: "Method Not Allowed", 406: "Not Acceptable", 407: "Proxy Authentication Required", 408: "Request Timeout", 409: "Conflict",
    410: "Gone", 411: "Length Required", 412: "Precondition Failed", 413: "Payload Too Large", 414: "URI Too Long", 415: "Unsupported Media Type",
    416: "Range Not Satisfiable", 417: "Expectation Failed", 418: "I'm a Teapot", 421: "Misdirected Request", 422: "Unprocessable Entity", 423: "Locked",
    424: "Failed Dependency", 425: "Too Early", 426: "Upgrade Required", 428: "Precondition Required", 429: "Too Many Requests",
    431: "Request Header Fields Too Large", 451: "Unavailable For Legal Reasons", 500: "Internal Server Error", 501: "Not Implemented",
    502: "Bad Gateway", 503: "Service Unavailable", 504: "Gateway Timeout", 505: "HTTP Version Not Supported", 506: "Variant Also Negotiates",
    507: "Insufficient Storage", 508: "Loop Detected", 509: "Bandwidth Limit Exceeded", 510: "Not Extended", 511: "Network Authentication Required",
  };
  const METHODS = (
    "ACL BIND CHECKOUT CONNECT COPY DELETE GET HEAD LINK LOCK M-SEARCH MERGE MKACTIVITY MKCALENDAR MKCOL MOVE NOTIFY OPTIONS PATCH POST PROPFIND PROPPATCH"
    + " PURGE PUT QUERY REBIND REPORT SEARCH SOURCE SUBSCRIBE TRACE UNBIND UNLINK UNLOCK UNSUBSCRIBE"
  ).split(" ");

  function validateHeaderName(name, label) {
    if (typeof name !== "string" || !/^[\w!#$%&'*+.^`|~-]+$/.test(name)) {
      throw fail(TypeError, "ERR_INVALID_HTTP_TOKEN", `${label || "Header name"} must be a valid HTTP token ["${name}"]`);
    }
  }
  function validateHeaderValue(name, value) {
    if (value === undefined) throw fail(TypeError, "ERR_HTTP_INVALID_HEADER_VALUE", `Invalid value "${value}" for header "${name}"`);
    if (/[^\t\x20-\x7e\x80-\xff]/.test(value)) throw fail(TypeError, "ERR_INVALID_CHAR", `Invalid character in header content ["${name}"]`);
  }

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
  }
  inherit(Agent, EventEmitter);
  Agent.defaultMaxSockets = Infinity;
  Agent.prototype.getName = function getName(options = {}) {
    let name = `${options.host || "localhost"}:${options.port || ""}:${options.localAddress || ""}`;
    if (options.family === 4 || options.family === 6) name += `:${options.family}`;
    if (options.socketPath) name += `:${options.socketPath}`;
    return name;
  };
  Agent.prototype.destroy = function destroy() {
    for (const sockets of [this.freeSockets, this.sockets]) {
      for (const list of Object.values(sockets)) for (const socket of list) socket.destroy();
    }
  };
  lacking(Agent, "http.Agent", "createConnection addRequest createSocket removeSocket keepSocketAlive reuseSocket");

  let Server;
  function server() {
    if (Server) return Server;
    const net = require("net");
    Server = function Server(options, listener) {
      if (!(this instanceof Server)) return new Server(options, listener);
      if (typeof options === "function") [options, listener] = [{}, options];
      net.Server.call(this, { allowHalfOpen: true, noDelay: true, ...options });
      if (listener) this.on("request", listener);
      this.timeout = 0;
      this.requestTimeout = options?.requestTimeout ?? 300000;
      this.headersTimeout = options?.headersTimeout ?? Math.min(60000, this.requestTimeout);
      this.keepAliveTimeout = options?.keepAliveTimeout ?? 5000;
      this.maxHeadersCount = null;
      this.maxRequestsPerSocket = 0;
    };
    inherit(Server, net.Server);
    Object.assign(Server.prototype, {
      closeAllConnections() {},
      closeIdleConnections() {},
      setTimeout(milliseconds, callback) {
        this.timeout = milliseconds;
        if (callback) {
          wantFunction(callback, "callback");
          this.on("timeout", callback);
        }
        return this;
      },
    });
    lacking(Server, "http.Server", "listen");
    return Server;
  }

  function incoming() {
    const { Readable } = require("internal/streams");
    function IncomingMessage(socket) {
      if (!(this instanceof IncomingMessage)) return new IncomingMessage(socket);
      Readable.call(this, socket ? { highWaterMark: socket.readableHighWaterMark } : {});
      this.socket = socket;
      this.httpVersionMajor = null;
      this.httpVersionMinor = null;
      this.httpVersion = null;
      this.complete = false;
      this.rawHeaders = [];
      this.rawTrailers = [];
      this.aborted = false;
      this.upgrade = null;
      this.url = "";
      this.method = null;
      this.statusCode = null;
      this.statusMessage = null;
      this.client = socket;
    }
    inherit(IncomingMessage, Readable);
    IncomingMessage.prototype._read = function _read() {};
    for (const name of ["headers", "headersDistinct", "trailers", "trailersDistinct"]) {
      const kept = Symbol(name);
      Object.defineProperty(IncomingMessage.prototype, name, {
        get() { return this[kept] ??= name.endsWith("Distinct") ? { __proto__: null } : {}; },
        set(value) { this[kept] = value; },
        configurable: true,
      });
    }
    Object.defineProperty(IncomingMessage.prototype, "connection", {
      get() { return this.socket; },
      set(value) { this.socket = value; },
      configurable: true,
    });
    lacking(IncomingMessage, "http.IncomingMessage", "setTimeout");
    return IncomingMessage;
  }

  const exports = {
    METHODS, STATUS_CODES, Agent,
    createServer(options, listener) { return new (server())(options, listener); },
    validateHeaderName, validateHeaderValue,
    maxHeaderSize: 16384,
  };
  return lazily(exports, {
    globalAgent: () => new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000, proxyEnv: undefined }),
    Server: server,
    IncomingMessage: incoming,
    OutgoingMessage: () => closed("http.OutgoingMessage", require("internal/streams").Stream, "cork uncork setTimeout destroy setHeader setHeaders appendHeader getHeader getHeaderNames getRawHeaderNames getHeaders hasHeader removeHeader write addTrailers end flushHeaders pipe"),
    ServerResponse: () => closed("http.ServerResponse", exports.OutgoingMessage, "assignSocket detachSocket writeInformation writeContinue writeProcessing writeEarlyHints writeHead writeHeader"),
    ClientRequest: () => closed("http.ClientRequest", exports.OutgoingMessage, "abort destroy onSocket setTimeout setNoDelay setSocketKeepAlive clearTimeout"),
  });
})
