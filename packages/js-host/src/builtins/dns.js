// Node's `dns`: `lookup`, its constants, and functions that cannot ask servers yet.
(function (natives, require) {
  "use strict";
  const { lacking, lazily } = require("internal/stand-ins");
  const { promisedNames, wantOneOf } = require("internal/errors");
  const { hints } = require("internal/system");

  let order = "verbatim";
  const codes = { NODATA: "ENODATA", FORMERR: "EFORMERR", SERVFAIL: "ESERVFAIL", NOTFOUND: "ENOTFOUND", NOTIMP: "ENOTIMP", REFUSED: "EREFUSED", BADQUERY: "EBADQUERY", BADNAME: "EBADNAME", BADFAMILY: "EBADFAMILY", BADRESP: "EBADRESP", CONNREFUSED: "ECONNREFUSED", TIMEOUT: "ETIMEOUT", EOF: "EOF", FILE: "EFILE", NOMEM: "ENOMEM", DESTRUCTION: "EDESTRUCTION", BADSTR: "EBADSTR", BADFLAGS: "EBADFLAGS", NONAME: "ENONAME", BADHINTS: "EBADHINTS", NOTINITIALIZED: "ENOTINITIALIZED", LOADIPHLPAPI: "ELOADIPHLPAPI", ADDRGETNETWORKPARAMS: "EADDRGETNETWORKPARAMS", CANCELLED: "ECANCELLED" };

  class Resolver { cancel() {} }
  lacking(Resolver, "dns.Resolver", "resolve resolve4 resolve6 resolveAny resolveCaa resolveCname resolveMx resolveNaptr resolveNs resolvePtr resolveSoa resolveSrv resolveTlsa resolveTxt reverse getServers setServers setLocalAddress");

  function lookup(hostname, options, callback) { return require("internal/look-up")(hostname, options, callback, order); }
  Object.defineProperty(lookup, promisedNames, { value: ["address", "family"] });

  return lazily({
    Resolver, lookup,
    getDefaultResultOrder() { return order; },
    setDefaultResultOrder(value) {
      wantOneOf(value, "dnsOrder", ["verbatim", "ipv4first", "ipv6first"]);
      order = value;
    },
    ...hints,
    ...codes,
  }, { promises: () => require("dns/promises") });
})
