// The sockets and servers of Node's `tls`. The host seals and opens their bytes; those go over a
// socket of `net`, or any other stream.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, wantFunction, wantNumber } = require("internal/errors");
  const { unavailable, inherit, lacking } = require("internal/stand-ins");
  const { Socket, Server: NetServer, normalize, calm } = require("internal/sockets");
  const { isIP } = require("net");
  const { nextTick } = process;
  const { setTimeout, clearTimeout } = require("timers");
  const host = natives.sockets();
  const { defineProperties, getOwnPropertyDescriptors } = Object;

  const kRaw = Symbol("stream"), kSession = Symbol("session"), kFacts = Symbol("facts"), kSecure = Symbol("secure"), kOptions = Symbol("options"), kContexts = Symbol("contexts"), kTells = Symbol("tells"), kAsked = Symbol("asked");
  const reset = (message) => Object.assign(new Error(message), { code: "ECONNRESET" });

  // ---------- what is wrong with certificates ----------
  const PROBLEMS = {
    __proto__: null,
    CERT_HAS_EXPIRED: "certificate has expired", CERT_NOT_YET_VALID: "certificate is not yet valid", CERT_REVOKED: "certificate revoked",
    CERT_SIGNATURE_FAILURE: "certificate signature failure", DEPTH_ZERO_SELF_SIGNED_CERT: "self-signed certificate", SELF_SIGNED_CERT_IN_CHAIN: "self-signed certificate in certificate chain",
    UNABLE_TO_VERIFY_LEAF_SIGNATURE: "unable to verify the first certificate", UNABLE_TO_GET_ISSUER_CERT: "unable to get issuer certificate",
    UNABLE_TO_GET_ISSUER_CERT_LOCALLY: "unable to get local issuer certificate", ERR_TLS_CERT_ALTNAME_INVALID: "Hostname/IP does not match certificate's altnames",
  };
  // The error for a code of the host, with its explanation.
  function failure(code, words) {
    const error = Object.assign(new Error(PROBLEMS[code] ?? (words || "certificate rejected")), { code });
    if (code.startsWith("ERR_SSL_")) Object.assign(error, { library: "SSL routines", reason: words });
    return error;
  }
  const certificate = (chain, detailed) => require("internal/certificates").certificate(chain, detailed);

  // Whether `pattern`, in which a `*` stands for the first part or some of it, is for `name`.
  function matches(name, pattern) {
    if (!pattern || /[^\x21-\x7e]/.test(pattern)) return false;
    const names = name.toLowerCase().split("."), patterns = pattern.replace(/\.$/, "").toLowerCase().split(".");
    if (names.length !== patterns.length || patterns.includes("")) return false;
    if (names.slice(1).some((part, at) => part !== patterns[at + 1])) return false;
    const [first] = names, [start, end, ...more] = patterns[0].split("*");
    if (end === undefined || patterns[0].includes("xn--")) return first === patterns[0];
    return more.length === 0 && patterns.length > 2 && first.length >= start.length + end.length && first.startsWith(start) && first.endsWith(end);
  }
  // One way to write an address.
  function plain(address) {
    try {
      return new URL(`http://${address.includes(":") ? `[${address}]` : address}`).hostname;
    } catch {
      return address;
    }
  }
  function checkServerIdentity(hostname, cert) {
    const { subject, subjectaltname } = cert;
    const name = String(hostname).replace(/\.$/, "");
    const all = (subjectaltname?.match(/(?:[^",]|"(?:[^"\\]|\\.)*")+/g) ?? []).map((one) => one.trim());
    const named = (kind) => all.filter((one) => one.startsWith(kind)).map((one) => {
      const rest = one.slice(kind.length);
      return rest.startsWith('"') ? JSON.parse(rest) : rest;
    });
    const domains = named("DNS:"), addresses = named("IP Address:");
    let reason;
    if (isIP(name)) {
      if (!addresses.some((address) => plain(address) === plain(name))) reason = `IP: ${name} is not in the cert's list: ${addresses.join(", ")}`;
    } else if (domains.length > 0) {
      if (!domains.some((pattern) => matches(name, pattern))) reason = `Host: ${name}. is not in the cert's altnames: ${subjectaltname}`;
    } else if (subject?.CN) {
      if (![].concat(subject.CN).some((pattern) => matches(name, pattern))) reason = `Host: ${name}. is not cert's CN: ${subject.CN}`;
    } else reason = "Cert does not contain a DNS name";
    if (reason === undefined) return undefined;
    return Object.assign(fail(Error, "ERR_TLS_CERT_ALTNAME_INVALID", `Hostname/IP does not match certificate's altnames: ${reason}`), { reason, host: name, cert });
  }

  // ---------- certificates and keys of the script ----------
  function SecureContext(context) { this.context = context; }
  // Options that mean something, but that do nothing here: with what to do instead.
  const REFUSED = {
    __proto__: null,
    pfx: "convert it to PEM, and give `key` and `cert`", passphrase: "give a `key` that is not encrypted", secureProtocol: "use `minVersion` and `maxVersion`", ALPNCallback: "use `ALPNProtocols`",
    ciphers: "", crl: "", dhparam: "", sigalgs: "", secureOptions: "", clientCertEngine: "", privateKeyEngine: "", privateKeyIdentifier: "", pskCallback: "", enableTrace: "",
  };
  function refuse(options, what) {
    for (const name in REFUSED) if (options[name]) throw unavailable(what, ` with ${name}${REFUSED[name] && `: ${REFUSED[name]}`}`);
    if (options.ecdhCurve !== undefined && options.ecdhCurve !== "auto") throw unavailable(what, " with ecdhCurve");
  }

  function list(value, name) {
    if (value === undefined || value === null || value === false || value === "") return [];
    return [].concat(value).map((one) => {
      if (one?.pem !== undefined) {
        refuse({ passphrase: one.passphrase }, "tls.createSecureContext");
        one = one.pem;
      }
      if (typeof one === "string") return Buffer.from(one);
      if (ArrayBuffer.isView(one)) return Buffer.from(one.buffer, one.byteOffset, one.byteLength);
      throw invalidType(`options.${name}`, ["string", "Buffer", "TypedArray", "DataView"], one);
    });
  }

  const VERSIONS = ["TLSv1", "TLSv1.1", "TLSv1.2", "TLSv1.3"];
  function version(name, usual, which) {
    if (!name) name = usual;
    if (!VERSIONS.includes(name)) throw fail(TypeError, "ERR_TLS_INVALID_PROTOCOL_VERSION", `${typeof name === "string" ? JSON.stringify(name) : String(name)} is not a valid ${which} TLS protocol version`);
    return VERSIONS.indexOf(name);
  }

  const UNUSABLE = {
    __proto__: null,
    Certificate: ["ERR_OSSL_PEM_NO_START_LINE", "the certificate is no PEM"], Key: ["ERR_OSSL_UNSUPPORTED", "the key is no PEM of a kind that is supported"],
    Encrypted: ["ERR_OSSL_UNSUPPORTED", "the key is encrypted; give one that is not"], Mismatch: ["ERR_OSSL_X509_KEY_VALUES_MISMATCH", "key values mismatch"],
  };
  function createSecureContext(options = {}) {
    const what = "tls.createSecureContext";
    refuse(options, what);
    const keys = list(options.key, "key"), certs = list(options.cert, "cert"), ca = list(options.ca, "ca");
    const least = version(options.minVersion, "TLSv1.2", "minimum"), most = version(options.maxVersion, "TLSv1.3", "maximum");
    if (most < 2) throw unavailable(what, ` with maxVersion ${options.maxVersion}`);
    if (least > most) throw invalidValue("options.minVersion", options.minVersion, "is above maxVersion");
    if (certs.length !== keys.length) throw unavailable(what, " with another number of certificates than of keys");
    const trusted = options.ca === undefined || options.ca === null ? undefined : Buffer.concat(ca.flatMap((one) => [one, Buffer.from("\n")]));
    const context = host.tlsContext(trusted, least <= 2, most >= 3, ...certs.flatMap((cert, at) => [cert, keys[at]]));
    if (typeof context === "string") {
      const [code, words] = UNUSABLE[context];
      throw Object.assign(new Error(words), { code });
    }
    return new SecureContext(context);
  }
  const contextOf = (options) => options.secureContext ?? createSecureContext(options);

  // Protocols as they are sent: each after its length.
  function convertALPNProtocols(protocols, out) {
    if (Array.isArray(protocols)) {
      out.ALPNProtocols = Buffer.concat(protocols.map((one, at) => {
        const bytes = Buffer.from(one);
        if (bytes.length > 255) throw fail(RangeError, "ERR_OUT_OF_RANGE", `The byte length of the protocol at index ${at} exceeds the maximum length. It must be <= 255. Received ${bytes.length}`);
        return Buffer.concat([Buffer.from([bytes.length]), bytes]);
      }));
    } else if (ArrayBuffer.isView(protocols)) out.ALPNProtocols = Buffer.from(Buffer.from(protocols.buffer, protocols.byteOffset, protocols.byteLength));
  }
  function wireOf(protocols) {
    const out = {};
    if (protocols) convertALPNProtocols(protocols, out);
    return out.ALPNProtocols;
  }

  // ---------- sockets ----------
  // `stream` carries the bytes.
  function TLSSocket(stream, options) {
    if (!(this instanceof TLSSocket)) return new TLSSocket(stream, options);
    options = { ...options };
    refuse({ enableTrace: options.enableTrace }, "tls.TLSSocket");
    Socket.call(this, { allowHalfOpen: stream ? stream.allowHalfOpen : options.allowHalfOpen, signal: options.signal });
    this[kOptions] = options;
    this[kSecure] = this[kAsked] = false;
    dress(this, undefined);
    this.secureConnecting = true;
    this.server = options.server ?? null;
    // (Without a stream, somebody will `connect` it.)
    carry(this, stream ?? new Socket({ allowHalfOpen: true }), !stream);
  }
  inherit(TLSSocket, Socket);

  // What is known of the other side.
  function dress(socket, facts) {
    socket[kFacts] = facts;
    socket.encrypted = true;
    socket.alpnProtocol = facts ? facts[2] : null;
    socket.servername = facts ? facts[3] : null;
    socket.authorized = false;
    socket.authorizationError = facts?.[4] ?? null;
  }

  // A class that is only there to be compared with.
  function JSStreamSocket() { throw unavailable("tls.JSStreamSocket"); }
  inherit(JSStreamSocket, Socket);

  // From here on the bytes go over `raw`, which may be about to connect. A client that nobody told
  // to begin waits until there is something to say.
  function carry(socket, raw, connects) {
    const isSocket = raw instanceof Socket;
    if (!isSocket && !(typeof raw?.on === "function" && typeof raw.write === "function")) throw invalidType("socket", "stream.Duplex", raw);
    socket[kRaw] = raw;
    if (isSocket) raw._parent = socket;
    // The other side is told of the end also after it said its last.
    raw.allowHalfOpen = true;
    // (Some look here for the class of what is around streams.)
    socket._handle = { _parentWrap: isSocket ? undefined : Object.setPrototypeOf({ stream: raw }, JSStreamSocket.prototype) };
    raw.on("error", (error) => socket.destroy(error)).on("close", () => gone(socket));
    raw.on("data", (bytes) => take(socket, typeof bytes === "string" ? Buffer.from(bytes) : bytes));
    raw.on("end", () => (socket[kSecure] ? finish(socket) : gone(socket)));
    if (isSocket) for (const name of ["lookup", "connectionAttempt", "connectionAttemptFailed", "connectionAttemptTimeout"]) raw.on(name, (...args) => socket.emit(name, ...args));
    if (connects || raw.connecting) {
      socket.connecting = true;
      raw.once("connect", () => {
        socket.connecting = false;
        socket.emit("connect");
        socket.emit("ready");
        greet(socket);
      });
    } else if (socket[kOptions].isServer || socket[kOptions].begins) nextTick(greet, socket);
  }

  // The other side says no more.
  function finish(socket) {
    if (socket.destroyed || socket._readableState.ended) return;
    socket.push(null);
    socket.read(0);
  }
  // The stream is over.
  function gone(socket) {
    if (socket.destroyed) return;
    if (socket[kSecure]) {
      finish(socket);
      if (socket[kRaw].destroyed) socket.destroy();
    } else if (socket[kOptions].isServer) socket.destroy(reset("socket hang up"));
    else {
      const { host, port, path } = socket[kOptions];
      socket.destroy(Object.assign(reset("Client network socket disconnected before secure TLS connection was established"), { path, host, port, localAddress: undefined }));
    }
  }

  // Begins the handshake.
  function greet(socket) {
    if (socket.destroyed || socket[kSession]) return;
    const options = socket[kOptions];
    if (options.isServer) socket[kSession] = host.tlsServer();
    else {
      const name = options.expects = String(options.servername || options.host || options.socket?._host || "localhost").replace(/^\[(.*)\]$/, "$1");
      const check = options.checkServerIdentity;
      let session;
      try {
        session = host.tlsClient(contextOf(options).context, name.replace(/\.$/, ""), Boolean(options.servername), check === undefined || check === checkServerIdentity, options.rejectUnauthorized !== false, wireOf(options.ALPNProtocols));
      } catch (error) {
        return void socket.destroy(error);
      }
      if (typeof session === "string") return void socket.destroy(invalidValue("options.host", name));
      socket[kSession] = session;
    }
    step(socket);
  }

  // Opens `came` and seals `text`; `sent` hears when the stream has it.
  const step = (socket, came, text, closes = false, sent) => act(socket, host.tlsStep(socket[kSession], came, text, closes), sent);
  function act(socket, [sealed, opened, hasEnded, code, words], sent) {
    const raw = socket[kRaw];
    if (sealed && raw.writable) raw.write(Buffer.from(sealed.buffer, 0, sealed.length), sent);
    else if (sent) nextTick(sent, raw.writable ? undefined : fail(Error, "ERR_SOCKET_CLOSED", "Socket is closed"));
    if (code !== undefined) return refused(socket, code, words);
    if (!socket[kSecure]) {
      const state = host.tlsState(socket[kSession]);
      if (state === true) secured(socket);
      else if (state !== false) choose(socket, state);
    }
    if (socket.destroyed) return;
    if (opened && !socket.push(Buffer.from(opened.buffer, 0, opened.length))) raw.pause();
    if (hasEnded) finish(socket);
  }

  function take(socket, bytes) {
    if (socket.destroyed) return;
    socket._unrefTimer();
    // (A stream may give its first bytes before it was the turn of the handshake.)
    greet(socket);
    if (!socket.destroyed) step(socket, bytes);
  }

  function refused(socket, code, words) {
    const { isServer, expects } = socket[kOptions];
    let error = failure(code, words);
    if (!isServer && code === "ERR_TLS_CERT_ALTNAME_INVALID") {
      // It helps to know for whom the certificate is.
      try {
        error = checkServerIdentity(expects, certificate(host.tlsChain(socket[kSession]), false)) ?? error;
      } catch {}
    }
    // The other side is told why.
    socket[kTells] = true;
    socket.destroy(error);
  }

  // A client asks for `name`, or for none, once.
  function choose(socket, name) {
    if (socket[kAsked]) return;
    socket[kAsked] = true;
    const options = socket[kOptions];
    const go = (error, side) => {
      if (socket.destroyed) return;
      if (error) socket.destroy(error);
      else act(socket, host.tlsGo(socket[kSession], side));
    };
    if (options.server?.[kContexts]) pick(options.server, name, go);
    else {
      let usual, side;
      try {
        usual = contextOf(options);
        side = sides(options, usual);
      } catch (error) {
        return go(error);
      }
      ask(options.SNICallback, name, side, (context) => sides(options, context, usual), go);
    }
  }

  function secured(socket) {
    const options = socket[kOptions], { isServer, server, checkServerIdentity: check = checkServerIdentity } = options;
    dress(socket, host.tlsFacts(socket[kSession]));
    if (!isServer && check !== checkServerIdentity && !socket.authorizationError) {
      let error;
      try {
        error = check(options.expects, socket.getPeerCertificate(true));
      } catch (thrown) {
        return void socket.destroy(thrown);
      }
      if (error) {
        if (options.rejectUnauthorized !== false) return void socket.destroy(error);
        socket.authorizationError = error.code ?? error.message;
      }
    }
    socket.authorized = socket.authorizationError === null && (!isServer || Boolean(options.requestCert));
    socket[kSecure] = true;
    socket.secureConnecting = false;
    socket.emit("secure");
    if (isServer) server?.emit("secureConnection", socket);
    else socket.emit("secureConnect");
    socket.emit(kSecure);
  }

  // Calls `go` once the handshake is done, or `never` with an error.
  function whenSecure(socket, go, never) {
    if (socket[kSecure]) return go();
    const onSecure = () => {
      socket.off("close", onClose);
      go();
    };
    const onClose = () => {
      socket.off(kSecure, onSecure);
      never(socket.errored ?? fail(Error, "ERR_SOCKET_CLOSED", "Socket is closed"));
    };
    socket.once(kSecure, onSecure).once("close", onClose);
  }

  defineProperties(TLSSocket.prototype, getOwnPropertyDescriptors({
    get pending() { return this.connecting; },
    get bytesRead() { return this[kRaw].bytesRead; },
    get bytesWritten() { return this[kRaw].bytesWritten; },
    get _bytesDispatched() { return this[kRaw]._bytesDispatched; },
    get localAddress() { return this[kRaw].localAddress; },
    get localPort() { return this[kRaw].localPort; },
    get localFamily() { return this[kRaw].localFamily; },
    get remoteAddress() { return this[kRaw].remoteAddress; },
    get remotePort() { return this[kRaw].remotePort; },
    get remoteFamily() { return this[kRaw].remoteFamily; },
    address() { return this[kRaw].address?.() ?? {}; },
    setNoDelay(is) { this[kRaw].setNoDelay?.(is); return this; },
    setKeepAlive(is, delay) { this[kRaw].setKeepAlive?.(is, delay); return this; },
    ref() { this[kRaw].ref?.(); return this; },
    unref() { this[kRaw].unref?.(); return this; },
    connect(...args) {
      const [options, callback] = normalize(args);
      Object.assign(this[kOptions], { host: options.host, port: options.port });
      if (callback) this.once("connect", callback);
      this[kRaw].connect(options);
      return this;
    },
    _read() { if (this[kSecure]) this[kRaw].resume(); },
    _write(chunk, encoding, callback) {
      if (!this.connecting) greet(this);
      whenSecure(this, () => {
        this._unrefTimer();
        step(this, undefined, chunk, false, callback);
      }, callback);
    },
    _writev(chunks, callback) { this._write(Buffer.concat(chunks.map(({ chunk }) => chunk)), "buffer", callback); },
    _final(callback) {
      whenSecure(this, () => {
        step(this, undefined, undefined, true);
        const raw = this[kRaw];
        if (raw.writable) raw.end(() => callback());
        else callback();
      }, () => callback());
    },
    _destroy(error, callback) {
      calm(this);
      this.connecting = false;
      const raw = this[kRaw], over = () => this.emit("close", Boolean(error));
      // (An error is told first.)
      callback(error);
      if (raw.closed) nextTick(over);
      else raw.once("close", () => nextTick(over));
      // An alert has to leave before the connection closes, but nobody waits long for that.
      if (this[kTells] && raw.writableLength > 0) {
        const late = setTimeout(() => raw.destroy(), 1000).unref();
        raw.end(() => {
          clearTimeout(late);
          raw.destroy();
        });
      } else raw.destroy();
    },
    resetAndDestroy() {
      this[kRaw].resetAndDestroy?.();
      return this.destroy();
    },
    getPeerCertificate(detailed) { return certificate(this[kFacts]?.slice(5) ?? [], detailed); },
    getProtocol() { return this[kFacts]?.[0] ?? (this.destroyed ? null : "TLSv1.3"); },
    getCipher() {
      const name = this[kFacts]?.[1];
      if (!name) return {};
      const isNew = name.startsWith("TLS_");
      return { name, standardName: isNew ? name : standardOf(name), version: isNew ? "TLSv1.3" : "TLSv1.2" };
    },
    isSessionReused() { return false; },
    getSession() { return undefined; },
    disableRenegotiation() {},
  }));
  // The name of `ECDHE-RSA-AES128-GCM-SHA256` in the standard.
  const standardOf = (name) => `TLS_${name.replace(/^(ECDHE-\w+)-/, "$1_WITH_").replace("AES", "AES_").replace("POLY1305", "POLY1305_SHA256").replaceAll("-", "_")}`;
  lacking(TLSSocket, "tls.TLSSocket", "renegotiate exportKeyingMaterial setMaxSendFragment setServername setSession getTLSTicket getCertificate getPeerX509Certificate getX509Certificate setKeyCert getSharedSigalgs getEphemeralKeyInfo getFinished getPeerFinished enableTrace");

  // A socket whose handshake was done elsewhere: from here on its bytes go over `raw`.
  function adopt(socket, raw, session) {
    Object.setPrototypeOf(socket, TLSSocket.prototype);
    socket[kOptions] = { isServer: true };
    socket[kSession] = session;
    socket[kSecure] = true;
    carry(socket, raw, false);
    // (The host may have bytes that came with the last request.)
    step(socket);
  }

  function connect(...args) {
    const [first, callback] = normalize(args);
    let options = { ...first };
    // `(port, host, options)`, `(port, options)` or `(options, options)`
    for (const more of args.slice(1)) if (typeof more === "object" && more !== null) options = { ...options, ...more };
    if (options.checkServerIdentity !== undefined) wantFunction(options.checkServerIdentity, "options.checkServerIdentity");
    if (options.onread) throw unavailable("tls.connect", " with onread");
    if (options.servername && isIP(options.servername)) options.servername = "";
    options.secureContext = contextOf(options);
    options.isServer = false;
    options.begins = true;
    options.server = undefined;
    const { signal: _, timeout, ...way } = options;
    const raw = options.socket ?? new Socket({ ...way, allowHalfOpen: true });
    if (!options.socket) raw.connect(way);
    const socket = new TLSSocket(raw, options);
    socket.allowHalfOpen = Boolean(options.allowHalfOpen);
    if (callback) socket.once("secureConnect", callback);
    if (timeout) socket.setTimeout(timeout);
    return socket;
  }

  // ---------- servers ----------
  const NONE = 0, TOLD = 1, NEEDED = 2;
  // How a server with these options speaks: as `own`, and as others by name. The `usual` context of
  // the server says which versions of TLS.
  function sides(options, own, usual = own, named = []) {
    const proof = !options.requestCert ? NONE : options.rejectUnauthorized === false ? TOLD : NEEDED;
    const side = host.tlsSide(own.context, proof, wireOf(options.ALPNProtocols), usual.context, ...named.flatMap(([name, { context }]) => [name, context]));
    if (typeof side !== "object") throw fail(TypeError, "ERR_INVALID_ARG_VALUE", String(side));
    return side;
  }
  // Tells `done` of the side for `name`: what `callback` answers, or `usual`.
  function ask(callback, name, usual, make, done) {
    if (!callback || !name) return done(null, usual);
    let isDone = false;
    callback(name, (error, context) => {
      if (isDone) return;
      isDone = true;
      if (error) return done(error);
      if (!context) return done(null, usual);
      const inner = context instanceof SecureContext ? context : context.context;
      if (!(inner instanceof SecureContext)) return done(fail(TypeError, "ERR_TLS_INVALID_CONTEXT", "context must be a SecureContext"));
      let side;
      try {
        side = make(inner);
      } catch (error) {
        return done(error);
      }
      done(null, side);
    });
  }
  function pick(server, name, done) {
    const { options, usual, side, made } = server[kContexts];
    ask(options.SNICallback, name, side, (context) => {
      if (!made.has(context)) made.set(context, sides(options, context, usual));
      return made.get(context);
    }, done);
  }

  // Gives `server` its certificates and keys, where `inspect` does not show them.
  function prepare(server, options, protocols) {
    const { requestCert, rejectUnauthorized, SNICallback, handshakeTimeout, ALPNProtocols = protocols } = options;
    if (SNICallback) wantFunction(SNICallback, "options.SNICallback");
    if (handshakeTimeout !== undefined) wantNumber(handshakeTimeout, "options.handshakeTimeout");
    const own = { requestCert, rejectUnauthorized, SNICallback, ALPNProtocols, time: Math.min(Math.max(handshakeTimeout || 120_000, 1), 2 ** 31 - 1) };
    Object.defineProperty(server, kContexts, { value: { options: own, named: [] } });
    configure(server, contextOf(options));
  }
  function configure(server, usual) {
    const all = server[kContexts];
    // (As in Node, a callback of the script takes the place of the names that were added.)
    const named = all.options.SNICallback ? [] : all.named;
    Object.assign(all, { usual, side: sides(all.options, usual, usual, named), made: new WeakMap() });
    server._secured?.();
  }
  // What the host is told of it.
  function securityOf(server) {
    const { side, options } = server[kContexts];
    return [side, Boolean(options.SNICallback), options.time];
  }

  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    if (typeof options === "function") [options, listener] = [{}, options];
    else if (options === undefined || options === null) options = {};
    else if (typeof options !== "object") throw invalidType("options", "Object", options);
    NetServer.call(this, options, function onConnection(raw) { welcome(this, raw); });
    prepare(this, options);
    if (listener) this.on("secureConnection", listener);
  }
  inherit(Server, NetServer);
  defineProperties(Server.prototype, getOwnPropertyDescriptors({
    setSecureContext(options) { configure(this, contextOf(options)); },
    addContext(name, context) {
      if (!name) throw fail(Error, "ERR_TLS_REQUIRED_SERVER_NAME", '"servername" is required parameter for Server.addContext');
      this[kContexts].named.push([String(name), context instanceof SecureContext ? context : createSecureContext(context)]);
      configure(this, this[kContexts].usual);
    },
  }));
  lacking(Server, "tls.Server", "getTicketKeys setTicketKeys");

  function welcome(server, raw) {
    const { options } = server[kContexts];
    const socket = new TLSSocket(raw, { isServer: true, server, requestCert: options.requestCert });
    socket.allowHalfOpen = server.allowHalfOpen;
    const failed = (error) => server.emit("tlsClientError", error, socket);
    const late = setTimeout(() => {
      // It is told while it is open. (Node never closes it.)
      failed(fail(Error, "ERR_TLS_HANDSHAKE_TIMEOUT", "TLS handshake timeout"));
      socket.destroy();
    }, options.time).unref();
    socket.on("error", failed).once("close", () => clearTimeout(late)).once("secure", () => {
      clearTimeout(late);
      socket.off("error", failed);
    });
  }

  return { TLSSocket, Server, SecureContext, createSecureContext, convertALPNProtocols, checkServerIdentity, connect, prepare, welcome, securityOf, pick, dress, adopt, failure, JSStreamSocket };
})
