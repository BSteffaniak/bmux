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
  const exports = { Resolver, getDefaultResultOrder, setDefaultResultOrder };
  for (const name of `lookup lookupService ${NAMES}`.split(" ")) exports[name] = refusing(`dns.promises.${name}`, true);
  for (const name of Object.keys(dns)) {
    if (name !== "promises" && typeof dns[name] === "string") exports[name] = dns[name];
  }
  return exports;
})
