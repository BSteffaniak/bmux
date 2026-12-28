// Node's `tls`: its constants. Its sockets and servers are in `internal/secure.js`.
(function (natives, require) {
  "use strict";
  const { lazily } = require("internal/stand-ins");
  const secure = () => require("internal/secure");

  return lazily({
    CLIENT_RENEG_LIMIT: 3,
    CLIENT_RENEG_WINDOW: 600,
    DEFAULT_CIPHERS: "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:"
      + "ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:"
      + "ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:"
      + "!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA",
    DEFAULT_ECDH_CURVE: "auto",
    DEFAULT_MIN_VERSION: "TLSv1.2",
    DEFAULT_MAX_VERSION: "TLSv1.3",
    rootCertificates: Object.freeze([]),
    createServer(options, listener) { return new (secure().Server)(options, listener); },
    connect(...args) { return secure().connect(...args); },
    createSecureContext(options) { return secure().createSecureContext(options); },
    checkServerIdentity(hostname, cert) { return secure().checkServerIdentity(hostname, cert); },
    convertALPNProtocols(protocols, out) { secure().convertALPNProtocols(protocols, out); },
  }, {
    SecureContext: () => secure().SecureContext,
    Server: () => secure().Server,
    TLSSocket: () => secure().TLSSocket,
  });
})
