// Node's `http`: its constants, and agents that hold no connections. Its servers are in
// `internal/http-server.js`.
(function (natives, require) {
  "use strict";
  const { fail, wantNumber, wantOneOf } = require("internal/errors");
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

  const servers = () => require("internal/http-server");

  const exports = {
    METHODS, STATUS_CODES, Agent,
    createServer(options, listener) { return new (servers().Server)(options, listener); },
    validateHeaderName, validateHeaderValue,
    maxHeaderSize: 16384,
  };
  return lazily(exports, {
    globalAgent: () => new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000, proxyEnv: undefined }),
    Server: () => servers().Server,
    IncomingMessage: () => servers().IncomingMessage,
    OutgoingMessage: () => servers().OutgoingMessage,
    ServerResponse: () => servers().ServerResponse,
    ClientRequest: () => closed("http.ClientRequest", exports.OutgoingMessage, "abort destroy onSocket setTimeout setNoDelay setSocketKeepAlive clearTimeout"),
  });
})
