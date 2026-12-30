// Node's `dns/promises`.
(function (natives, require) {
  "use strict";
  const { refusing } = require("internal/stand-ins");
  const { wantString } = require("internal/errors");
  const { ResolverBase, KINDS, kAsk, chosen, codes, current, reversed, setServers } = require("internal/resolver");
  const dns = require("dns");

  const promised = (resolver, method, name, ttl, asked) => new Promise((resolve, reject) => {
    resolver[kAsk](method, name, ttl, (error, result) => (error ? reject(error) : resolve(result)), asked);
  });

  class Resolver extends ResolverBase {}
  for (const method of Object.keys(KINDS)) {
    Object.defineProperty(Resolver.prototype, method, {
      value: {
        [method](name, options) {
          wantString(name, "name");
          return promised(this, method, name, Boolean(options?.ttl));
        },
      }[method], writable: true, configurable: true,
    });
  }
  Object.assign(Resolver.prototype, {
    reverse(address) {
      wantString(address, "name");
      return promised(this, "reverse", address, false, reversed(address));
    },
    resolve(name, type = "A") { return Resolver.prototype[chosen(type)].call(this, name); },
  });

  const { getDefaultResultOrder, setDefaultResultOrder, getServers } = dns;
  function lookup(hostname, options) {
    return new Promise((resolve, reject) => {
      dns.lookup(hostname, options, (error, address, family) => {
        if (error) reject(error);
        else resolve(options?.all ? address : { address, family });
      });
    });
  }
  const functions = {};
  for (const method of [...Object.keys(KINDS), "resolve", "reverse"]) {
    functions[method] = { [method](...args) { return Resolver.prototype[method].apply(current(), args); } }[method];
  }
  return {
    Resolver, lookup, lookupService: refusing("dns.promises.lookupService", true), ...functions, getServers, setServers, getDefaultResultOrder, setDefaultResultOrder, ...codes,
  };
})
