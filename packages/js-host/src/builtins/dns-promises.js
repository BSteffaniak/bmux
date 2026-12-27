// Node's `dns/promises`. What it cannot look up yet rejects.
(function (natives, require) {
  "use strict";
  const { lacking, refusing } = require("internal/stand-ins");
  const dns = require("dns");
  const NAMES = "resolve resolve4 resolve6 resolveAny resolveCaa resolveCname resolveMx resolveNaptr resolveNs resolvePtr resolveSoa resolveSrv resolveTlsa resolveTxt reverse";

  class Resolver { cancel() {} }
  lacking(Resolver, "dns.promises.Resolver", NAMES, true);
  lacking(Resolver, "dns.promises.Resolver", "getServers setServers setLocalAddress");

  const { getDefaultResultOrder, setDefaultResultOrder } = dns;
  function lookup(hostname, options) {
    return new Promise((resolve, reject) => {
      dns.lookup(hostname, options, (error, address, family) => {
        if (error) reject(error);
        else resolve(options?.all ? address : { address, family });
      });
    });
  }
  const exports = { Resolver, lookup, getDefaultResultOrder, setDefaultResultOrder };
  for (const name of `lookupService ${NAMES}`.split(" ")) exports[name] = refusing(`dns.promises.${name}`, true);
  for (const name of Object.keys(dns)) {
    if (name !== "promises" && typeof dns[name] === "string") exports[name] = dns[name];
  }
  return exports;
})
