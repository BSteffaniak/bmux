// Node's `tls`: its constants, and classes that cannot connect or listen.
(function (natives, require) {
  "use strict";
  const { closed, inherit, lacking, lazily } = require("internal/stand-ins");
  const net = require("net");

  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    if (typeof options === "function") [options, listener] = [{}, options];
    net.Server.call(this, options);
    if (listener) this.on("secureConnection", listener);
  }
  inherit(Server, net.Server);
  lacking(Server, "tls.Server", "setSecureContext getTicketKeys setTicketKeys addContext");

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
    Server,
    createServer(options, listener) { return new Server(options, listener); },
  }, {
    SecureContext: () => closed("tls.SecureContext"),
    TLSSocket: () => closed("tls.TLSSocket", net.Socket, "disableRenegotiation renegotiate exportKeyingMaterial setMaxSendFragment setServername setSession getSession getPeerCertificate getCertificate getPeerX509Certificate getX509Certificate setKeyCert getCipher getSharedSigalgs getEphemeralKeyInfo getFinished getPeerFinished getProtocol getTLSTicket isSessionReused enableTrace"),
  });
})
