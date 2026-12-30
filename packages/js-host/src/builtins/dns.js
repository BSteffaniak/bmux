// Node's `dns`.
(function (natives, require) {
  "use strict";
  const { lazily } = require("internal/stand-ins");
  const { promisedNames, wantFunction, wantOneOf } = require("internal/errors");
  const { hints } = require("internal/system");
  const { ResolverBase, KINDS, kAsk, chosen, codes, current, reversed, setServers } = require("internal/resolver");

  let order = "verbatim";

  // What waits for an answer.
  class QueryReqWrap {
    constructor(bindingName, hostname, callback, ttl) { Object.assign(this, { bindingName, callback, hostname, ttl }); }
  }

  function begin(resolver, method, name, options, callback) {
    const ttl = Boolean(options?.ttl);
    resolver[kAsk](method, name, ttl, callback);
    return new QueryReqWrap(KINDS[method].syscall, name, callback, ttl);
  }

  class Resolver extends ResolverBase {}
  for (const method of Object.keys(KINDS)) {
    Object.defineProperty(Resolver.prototype, method, {
      value: {
        [method](name, options, callback) {
          resolved(name);
          if (arguments.length > 2) return begin(this, method, name, options, wanted(callback));
          return begin(this, method, name, undefined, wanted(options));
        },
      }[method], writable: true, configurable: true,
    });
  }
  Object.assign(Resolver.prototype, {
    reverse(address, callback) {
      resolved(address);
      wanted(callback);
      const name = reversed(address);
      this[kAsk]("reverse", address, false, callback, name);
      return new QueryReqWrap("getHostByAddr", address, callback, false);
    },
    resolve(name, type, callback) {
      if (typeof type === "function") [type, callback] = ["A", type];
      return Resolver.prototype[chosen(type)].call(this, name, callback);
    },
  });

  function resolved(name) {
    if (typeof name !== "string") throw require("internal/errors").invalidType("name", "string", name);
  }
  function wanted(callback) {
    wantFunction(callback, "callback");
    return callback;
  }

  function lookup(hostname, options, callback) { return require("internal/look-up")(hostname, options, callback, order); }
  Object.defineProperty(lookup, promisedNames, { value: ["address", "family"] });

  const functions = {};
  for (const method of [...Object.keys(KINDS), "resolve", "reverse"]) {
    functions[method] = { [method](...args) { return Resolver.prototype[method].apply(current(), args); } }[method];
  }

  return lazily({
    Resolver, lookup, ...functions,
    getServers() { return current().getServers(); },
    setServers,
    getDefaultResultOrder() { return order; },
    setDefaultResultOrder(value) {
      wantOneOf(value, "dnsOrder", ["verbatim", "ipv4first", "ipv6first"]);
      order = value;
    },
    ...hints,
    ...codes,
  }, { promises: () => require("dns/promises") });
})
