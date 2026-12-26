// Node's `https`: agents that hold no connections, and servers that cannot listen.
(function (natives, require) {
  "use strict";
  const { inherit, lacking, lazily } = require("internal/stand-ins");
  const http = require("http");

  function Agent(options) {
    if (!(this instanceof Agent)) return new Agent(options);
    http.Agent.call(this, { ...options, defaultPort: options?.defaultPort ?? 443, protocol: options?.protocol ?? "https:" });
    this.maxCachedSessions = this.options.maxCachedSessions ?? 100;
  }
  inherit(Agent, http.Agent);
  lacking(Agent, "https.Agent", "createConnection getName");

  let Server;
  function server() {
    if (Server) return Server;
    const tls = require("tls");
    Server = function Server(options, listener) {
      if (!(this instanceof Server)) return new Server(options, listener);
      if (typeof options === "function") [options, listener] = [{}, options];
      tls.Server.call(this, { noDelay: true, ...options });
      if (listener) this.on("request", listener);
      this.timeout = 0;
      this.requestTimeout = options?.requestTimeout ?? 300000;
      this.headersTimeout = options?.headersTimeout ?? Math.min(60000, this.requestTimeout);
      this.keepAliveTimeout = options?.keepAliveTimeout ?? 5000;
      this.maxHeadersCount = null;
    };
    inherit(Server, tls.Server);
    const { closeAllConnections, closeIdleConnections, setTimeout } = http.Server.prototype;
    Object.assign(Server.prototype, { closeAllConnections, closeIdleConnections, setTimeout });
    return Server;
  }

  return lazily({
    Agent,
    createServer(options, listener) { return new (server())(options, listener); },
  }, {
    globalAgent: () => new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000, proxyEnv: undefined }),
    Server: server,
  });
})
