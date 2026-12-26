// Node's `dns`: its constants, and functions that cannot look anything up yet.
(function (natives, require) {
  "use strict";
  const { lacking, lazily } = require("internal/stand-ins");
  const { wantOneOf } = require("internal/errors");

  let order = "verbatim";
  const codes = { NODATA: "ENODATA", FORMERR: "EFORMERR", SERVFAIL: "ESERVFAIL", NOTFOUND: "ENOTFOUND", NOTIMP: "ENOTIMP", REFUSED: "EREFUSED", BADQUERY: "EBADQUERY", BADNAME: "EBADNAME", BADFAMILY: "EBADFAMILY", BADRESP: "EBADRESP", CONNREFUSED: "ECONNREFUSED", TIMEOUT: "ETIMEOUT", EOF: "EOF", FILE: "EFILE", NOMEM: "ENOMEM", DESTRUCTION: "EDESTRUCTION", BADSTR: "EBADSTR", BADFLAGS: "EBADFLAGS", NONAME: "ENONAME", BADHINTS: "EBADHINTS", NOTINITIALIZED: "ENOTINITIALIZED", LOADIPHLPAPI: "ELOADIPHLPAPI", ADDRGETNETWORKPARAMS: "EADDRGETNETWORKPARAMS", CANCELLED: "ECANCELLED" };

  class Resolver { cancel() {} }
  lacking(Resolver, "dns.Resolver", "resolve resolve4 resolve6 resolveAny resolveCaa resolveCname resolveMx resolveNaptr resolveNs resolvePtr resolveSoa resolveSrv resolveTlsa resolveTxt reverse getServers setServers setLocalAddress");

  return lazily({
    Resolver,
    getDefaultResultOrder() { return order; },
    setDefaultResultOrder(value) {
      wantOneOf(value, "dnsOrder", ["verbatim", "ipv4first", "ipv6first"]);
      order = value;
    },
    ADDRCONFIG: 32, ALL: 16, V4MAPPED: 8,
    ...codes,
  }, { promises: () => require("dns/promises") });
})
