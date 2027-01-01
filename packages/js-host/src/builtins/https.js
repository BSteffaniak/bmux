// Node's `https`: `http` over TLS.
(function (natives, require) {
  "use strict";
  const { inherit, lazily } = require("internal/stand-ins");
  const http = require("http");

  // What tells connections apart that cannot be used for each other, in Node's order.
  const PARTS = ["ca", "cert", "clientCertEngine", "ciphers", "key", "pfx", "rejectUnauthorized", "servername", "minVersion", "maxVersion", "secureProtocol", "crl", "honorCipherOrder", "ecdhCurve", "dhparam", "secureOptions", "sessionIdContext", "sigalgs", "privateKeyIdentifier", "privateKeyEngine"];

  let Agent;
  function agent() {
    if (Agent) return Agent;
    Agent = function Agent(options) {
      if (!(this instanceof Agent)) return new Agent(options);
      http.Agent.call(this, { ...options, defaultPort: options?.defaultPort ?? 443, protocol: options?.protocol ?? "https:" });
      this.maxCachedSessions = this.options.maxCachedSessions ?? 100;
    };
    inherit(Agent, http.Agent);
    Object.assign(Agent.prototype, {
      createConnection(...args) { return require("tls").connect(...args); },
      getName(options = {}) {
        let name = http.Agent.prototype.getName.call(this, options);
        for (const part of PARTS) {
          name += ":";
          const value = options[part];
          if (part === "rejectUnauthorized" ? value !== undefined : value && !(part === "servername" && value === options.host)) name += value;
        }
        return name;
      },
    });
    return Agent;
  }

  let Server;
  function server() {
    if (Server) return Server;
    const { setUp, methods } = require("internal/http-server");
    const { prepare, welcome, Server: Secure } = require("internal/secure");
    Server = function Server(options, listener) {
      if (!(this instanceof Server)) return new Server(options, listener);
      if (typeof options === "function") [options, listener] = [{}, options];
      setUp(this, options, listener, welcome);
      this.allowHalfOpen = false;
      prepare(this, options ?? {}, ["http/1.1"]);
    };
    inherit(Server, Secure);
    methods(Server);
    return Server;
  }

  // `([address], [options], [callback])`
  function request(...args) {
    let options = {};
    const [first] = args;
    if (typeof first === "string" || first instanceof URL) options = require("url").urlToHttpOptions(new URL(args.shift()));
    if (args[0] && typeof args[0] !== "function") Object.assign(options, args.shift());
    options._defaultAgent = exports.globalAgent;
    return new http.ClientRequest(options, ...args.filter((one) => typeof one === "function"));
  }

  const exports = lazily({
    createServer(options, listener) { return new (server())(options, listener); },
    request,
    get(...args) {
      const asked = request(...args);
      asked.end();
      return asked;
    },
  }, {
    Agent: agent,
    globalAgent: () => new (agent())({ keepAlive: true, scheduling: "lifo", timeout: 5000, proxyEnv: undefined }),
    Server: server,
  });
  return exports;
})
