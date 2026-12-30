// Modules of Node with a line before their name: parts of others under names that programs used
// before there were better ones.
(function (natives, require) {
  "use strict";
  const { closed, lazily } = require("internal/stand-ins");

  // The same values, also when a program puts others in their place there.
  function part(module, names, more = {}) {
    const from = require(module);
    for (const name of names.split(" ")) Object.defineProperty(more, name, { get: () => from[name], enumerable: true, configurable: true });
    return more;
  }

  // `subject=...` lines of old programs, and the places to ask about a certificate.
  function translatePeerCertificate(certificate) {
    if (!certificate) return null;
    if (certificate.issuerCertificate != null && certificate.issuerCertificate !== certificate) {
      certificate.issuerCertificate = translatePeerCertificate(certificate.issuerCertificate);
    }
    if (typeof certificate.infoAccess === "string") {
      const places = { __proto__: null };
      for (const [, key, value] of certificate.infoAccess.matchAll(/([^\n:]*):([^\n]*)(?:\n|$)/g)) (places[key] ??= []).push(value);
      certificate.infoAccess = places;
    }
    return certificate;
  }

  function common() {
    const { validateHeaderName, validateHeaderValue } = require("http");
    const passes = (check, value) => {
      try {
        check("x", value);
        return true;
      } catch {
        return false;
      }
    };
    const HTTPParser = closed("_http_common.HTTPParser");
    return {
      _checkInvalidHeaderChar: (value) => !passes(validateHeaderValue, `${value}`),
      _checkIsHttpToken: (value) => passes((_, name) => validateHeaderName(name), value),
      chunkExpression: /(?:^|\W)chunked(?:$|\W)/i,
      continueExpression: /(?:^|\W)100-continue(?:$|\W)/i,
      CRLF: "\r\n",
      // (In the order of the parser's numbers.)
      methods: ("DELETE GET HEAD POST PUT CONNECT OPTIONS TRACE COPY LOCK MKCOL MOVE PROPFIND PROPPATCH SEARCH UNLOCK BIND REBIND UNBIND ACL REPORT"
        + " MKACTIVITY CHECKOUT MERGE M-SEARCH NOTIFY SUBSCRIBE UNSUBSCRIBE PATCH PURGE MKCALENDAR LINK UNLINK SOURCE QUERY").split(" "),
      HTTPParser,
      isLenient() { return false; },
      kIncomingMessage: Symbol("IncomingMessage"),
      kSkipPendingData: Symbol("SkipPendingData"),
    };
  }

  return lazily({}, {
    _http_agent: () => part("http", "Agent globalAgent"),
    _http_client: () => part("http", "ClientRequest"),
    _http_common: common,
    _http_incoming: () => part("http", "IncomingMessage"),
    _http_outgoing: () => part("http", "OutgoingMessage validateHeaderName validateHeaderValue"),
    _http_server: () => part("http", "STATUS_CODES Server ServerResponse"),
    _stream_wrap: () => require("internal/secure").JSStreamSocket,
    _tls_common: () => part("tls", "SecureContext createSecureContext", { translatePeerCertificate }),
    _tls_wrap: () => part("tls", "Server TLSSocket connect createServer"),
  });
})
