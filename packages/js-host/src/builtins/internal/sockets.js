// The sockets and servers of Node's `net`.
(function (natives, require, process) {
  "use strict";
  const { described, fail, invalidType, invalidValue, outOfRange, wantBoolean, wantFunction, wantInteger, wantNumber, wantSignal, aborted } = require("internal/errors");
  const { unavailable, inherit, lacking } = require("internal/stand-ins");
  const { Duplex } = require("internal/streams");
  const { _errnoException: systemError, _exceptionWithHostPort: errorAt } = require("util");
  const EventEmitter = require("events");
  const net = require("net");
  const { isIP } = net;
  const { nextTick } = process;
  const { setTimeout, clearTimeout, setImmediate } = require("timers");
  const host = natives.sockets();
  const { later } = host;

  const UNKNOWN = -4094;
  const { errors, hints: { ADDRCONFIG } } = require("internal/system");
  // What is kept here of each socket.
  const kNormalized = Symbol("normalizedArgs");
  const kSent = Symbol("bytes sent"), kReceived = Symbol("bytes received"), kReset = Symbol("reset"), kPeer = Symbol("addresses"), kIdle = Symbol("timeout"), kOptions = Symbol("options");
  // How a server listens that speaks more than TCP; it then also has `_unlisten`.
  const kServe = Symbol("serve");
  // A server that was closed, but has yet to hear of connections it took.
  const kShutting = Symbol("shutting");
  // Of a socket that goes to another program: what has yet to be done here before.
  const kMoving = Symbol("moving");
  // What a socket calls when it goes there, for what reads it here.
  const kLeave = Symbol("leave");
  const { defineProperties, getOwnPropertyDescriptors } = Object;
  // Sockets that are open: one that nobody holds stays open, too.
  const open = new Set();

  // What Node calls a handle: the connection of the host.
  class TCP {
    constructor(native) {
      this.native = native;
      this.reading = 0;
      this.keeps = true;
    }
  }

  // The same for a socket that has a path.
  class Pipe extends TCP {}

  function wantPort(port, name = "Port", zero = true) {
    const number = typeof port === "string" && port.trim() === "" ? NaN : +port;
    if ((typeof port !== "number" && typeof port !== "string") || number !== number >>> 0 || number > 65535 || (number === 0 && !zero)) {
      throw fail(RangeError, "ERR_SOCKET_BAD_PORT", `${name} should be ${zero ? ">=" : ">"} 0 and < 65536. Received ${described(port)}.`);
    }
    return number;
  }

  const toPort = (value) => {
    const number = Number(value);
    return number >= 0 ? number : false;
  };
  const isPath = (value) => typeof value === "string" && toPort(value) === false;

  // `[options, callback]` for what `connect` and `listen` are called with.
  function normalize(args) {
    if (args[0]?.[kNormalized]) return args[0];
    let options = {};
    const [first, second] = args;
    const marked = (all) => Object.defineProperty(all, kNormalized, { value: true, writable: true, enumerable: true, configurable: true });
    if (args.length === 0) return marked([options, null]);
    if (typeof first === "object" && first !== null) options = first;
    else if (isPath(first)) options.path = first;
    else {
      options.port = first;
      if (args.length > 1 && typeof second === "string") options.host = second;
    }
    const last = args[args.length - 1];
    return marked([options, typeof last === "function" ? last : null]);
  }

  // ---------- sockets ----------
  const closed = () => fail(Error, "ERR_SOCKET_CLOSED", "Socket is closed");

  function writeAfterEnd(chunk, encoding, callback) {
    if (typeof encoding === "function") callback = encoding;
    const error = fail(Error, "EPIPE", "This socket has been ended by the other party");
    if (typeof callback === "function") nextTick(callback, error);
    this.destroy(error);
    return false;
  }
  function onEnd() {
    if (!this.allowHalfOpen) this.write = writeAfterEnd;
  }

  function Socket(options) {
    if (!(this instanceof Socket)) return new Socket(options);
    if (options?.objectMode) throw invalidValue("options.objectMode", options.objectMode, "is not supported");
    for (const name of ["readableObjectMode", "writableObjectMode"]) {
      if (options?.[name]) throw invalidValue(`options.${name}`, options[name], "is not supported");
    }
    if (typeof options === "number" || options?.fd !== undefined || options?.onread) throw unavailable("net.Socket", " with fd or onread");
    const handle = options?.handle;
    if (handle && !(handle instanceof TCP)) throw unavailable("net.Socket");
    if (options?.keepAliveInitialDelay !== undefined) wantNumber(options.keepAliveInitialDelay, "options.keepAliveInitialDelay", 0);

    this.connecting = false;
    this._hadError = false;
    this._handle = null;
    this._parent = null;
    this._host = null;
    this[kSent] = 0;
    this[kReceived] = 0;
    this[kReset] = false;
    this[kIdle] = null;
    this[kOptions] = {
      noDelay: Boolean(options?.noDelay), keepAlive: Boolean(options?.keepAlive), keepAliveInitialDelay: Math.trunc(Number(options?.keepAliveInitialDelay) / 1000) || 0,
    };
    const { signal, handle: _, ...rest } = options ?? {};
    Duplex.call(this, { ...rest, allowHalfOpen: Boolean(options?.allowHalfOpen), emitClose: false, autoDestroy: true, decodeStrings: true });
    this.on("end", onEnd);
    this._server = null;
    this.server = null;
    if (signal) {
      wantSignal(signal, "options.signal");
      const stop = () => this.destroy(aborted(signal));
      if (signal.aborted) nextTick(stop);
      else {
        signal.addEventListener("abort", stop, { once: true });
        this.once("close", () => signal.removeEventListener("abort", stop));
      }
    }
    if (handle) attach(this, handle);
  }
  inherit(Socket, Duplex);

  // From here on the socket is connected through `handle`, which has sent and received so much.
  function attach(socket, handle, received = 0, sent = 0) {
    socket._handle = handle;
    socket[kReceived] = received;
    socket[kSent] = sent;
    open.add(socket);
    const { noDelay, keepAlive, keepAliveInitialDelay } = socket[kOptions];
    if (noDelay) host.noDelay(handle.native, true);
    if (keepAlive) host.keepAlive(handle.native, true, keepAliveInitialDelay);
  }

  function touch(socket) {
    for (let s = socket; s; s = s._parent) s[kIdle]?.refresh();
  }

  // Forgets the timeout.
  function calm(socket) {
    clearTimeout(socket[kIdle]);
    socket[kIdle] = null;
  }

  function receive(socket) {
    const handle = socket._handle;
    if (handle.reading) return;
    // (The number is 0 for the first work of a program.)
    handle.reading = 1 + later.read((error, piece) => {
      handle.reading = 0;
      if (socket[kMoving]?.handle === handle) return socket[kMoving].came(piece);
      if (socket._handle !== handle) return;
      touch(socket);
      if (error) socket.destroy(error);
      else if (typeof piece === "number") socket.destroy(systemError(piece, "read"));
      else if (piece === null) {
        // `end` comes when all before it was read.
        socket.push(null);
        socket.read(0);
      } else {
        socket[kReceived] += piece.length;
        socket.push(Buffer.from(piece.buffer, piece.byteOffset, piece.length));
      }
    }, handle.native);
    if (!handle.keeps) host.keep(handle.reading - 1, false);
  }

  // The handle of a socket that still sends.
  const sender = (socket) => socket._handle ?? socket[kMoving]?.handle ?? null;

  function send(socket, bytes, callback) {
    const handle = sender(socket);
    if (!handle) return callback(closed());
    touch(socket);
    later.write((error, result) => {
      if (socket[kMoving]) nextTick(() => socket[kMoving]?.settle());
      if (sender(socket) !== handle) return callback(socket.errored ?? closed());
      touch(socket);
      if (typeof result === "number") error = systemError(result, "write");
      if (error) return callback(error);
      socket[kSent] += bytes.length;
      callback();
    }, handle.native, bytes);
  }

  // Calls `go` once `socket` is connected, or `callback` with an error if it never is.
  function whenConnected(socket, go, callback) {
    const onConnect = () => {
      socket.off("close", onClose);
      go();
    };
    const onClose = () => {
      socket.off("connect", onConnect);
      callback(fail(Error, "ERR_SOCKET_CLOSED_BEFORE_CONNECTION", "Socket closed before the connection was established"));
    };
    socket.once("connect", onConnect);
    socket.once("close", onClose);
  }

  const isConnected = (socket) => Boolean(socket._handle) && !socket.connecting;
  // An address or port of this side.
  function place(socket, at) {
    if (!isConnected(socket)) return undefined;
    socket._handle.addresses ??= host.addresses(socket._handle.native);
    return socket._handle.addresses?.[at];
  }
  // The same of the other side, which is known after the end if somebody asked before.
  function peer(socket, at) {
    if (!isConnected(socket)) return socket[kPeer]?.[at];
    if (place(socket, 0) !== undefined) socket[kPeer] = socket._handle.addresses;
    return socket[kPeer]?.[at];
  }
  const familyOf = (address) => (address === undefined ? undefined : `IPv${isIP(address)}`);

  defineProperties(Socket.prototype, getOwnPropertyDescriptors({
    get pending() { return !this._handle || this.connecting; },
    get readyState() {
      if (this.connecting) return "opening";
      if (this.readable) return this.writable ? "open" : "readOnly";
      return this.writable ? "writeOnly" : "closed";
    },
    get bufferSize() { return this._handle ? this.writableLength : undefined; },
    get bytesRead() { return this[kReceived]; },
    get bytesWritten() { return this[kSent] + this.writableLength; },
    get _bytesDispatched() { return this[kSent]; },
    get _connecting() { return this.connecting; },
    get localAddress() { return place(this, 0); },
    get localPort() { return place(this, 1); },
    get localFamily() { return familyOf(place(this, 0)); },
    get remoteAddress() { return peer(this, 2); },
    get remotePort() { return peer(this, 3); },
    get remoteFamily() { return familyOf(peer(this, 2)); },
    address() {
      const address = place(this, 0);
      return address === undefined ? {} : { address, family: familyOf(address), port: place(this, 1) };
    },
    setNoDelay(enable) {
      const is = enable === undefined ? true : Boolean(enable);
      this[kOptions].noDelay = is;
      if (isConnected(this)) host.noDelay(this._handle.native, is);
      return this;
    },
    setKeepAlive(enable, initialDelay) {
      if (typeof enable === "object" && enable !== null) ({ enable, initialDelay } = enable);
      const seconds = Math.max(Math.trunc(Number(initialDelay) / 1000) || 0, 0);
      Object.assign(this[kOptions], { keepAlive: Boolean(enable), keepAliveInitialDelay: seconds });
      if (isConnected(this)) host.keepAlive(this._handle.native, Boolean(enable), seconds);
      return this;
    },
    setTimeout(msecs, callback) {
      if (this.destroyed) return this;
      this.timeout = msecs;
      wantNumber(msecs, "msecs");
      if (msecs < 0 || !Number.isFinite(msecs)) throw outOfRange("msecs", "a non-negative finite number", msecs);
      if (callback !== undefined) wantFunction(callback, "callback");
      clearTimeout(this[kIdle]);
      this[kIdle] = null;
      if (msecs === 0) {
        if (callback) this.removeListener("timeout", callback);
        return this;
      }
      this[kIdle] = setTimeout(() => this._onTimeout(), msecs).unref();
      if (callback) this.once("timeout", callback);
      return this;
    },
    _onTimeout() { this.emit("timeout"); },
    _unrefTimer() { touch(this); },
    ref() { return keep(this, true); },
    unref() { return keep(this, false); },
    connect(...args) {
      const [options, callback] = normalize(args);
      return connect(this, options, callback);
    },
    _read(size) {
      if (this.connecting || !this._handle) this.once("connect", () => this._read(size));
      else receive(this);
    },
    _write(chunk, encoding, callback) {
      if (this.connecting) whenConnected(this, () => send(this, chunk, callback), callback);
      else send(this, chunk, callback);
    },
    _writev(chunks, callback) {
      this._write(Buffer.concat(chunks.map(({ chunk }) => chunk)), "buffer", callback);
    },
    _final(callback) {
      if (this.connecting) {
        this.once("connect", () => this._final(callback));
        return;
      }
      const handle = sender(this);
      if (!handle) return callback();
      later.end((error, result) => {
        if (this[kMoving]) nextTick(() => this[kMoving]?.settle());
        // That the other side is gone already is told by reading.
        if (sender(this) === handle && typeof result === "number") {
          const failure = systemError(result, "shutdown");
          if (failure.code !== "ENOTCONN") error ??= failure;
        }
        callback(error);
      }, handle.native);
    },
    _destroy(error, callback) {
      const isKnown = this.connecting;
      this.connecting = false;
      calm(this);
      const handle = this._handle;
      const finish = () => { this.emit("close", Boolean(error)); };
      if (handle) {
        this._hadError = Boolean(error);
        host.close(handle.native, this[kReset]);
        this._handle = null;
        open.delete(this);
        // As Node: when the turn of the event loop is over.
        setImmediate(finish);
        callback(error);
      } else {
        callback(error);
        // (As in Node, of one that was never there, or went elsewhere, it does not say so.)
        nextTick(isKnown ? finish : () => { this.emit("close"); });
      }
      uncount(this);
      this[kMoving]?.settle();
    },
    resetAndDestroy() {
      if (this._handle instanceof Pipe) throw fail(TypeError, "ERR_INVALID_HANDLE_TYPE", "This handle type cannot be sent");
      if (!this._handle && !this.connecting) this.destroy(closed());
      else if (this.connecting) this.once("connect", () => this.resetAndDestroy());
      else {
        this[kReset] = true;
        this.destroy();
      }
      return this;
    },
    destroySoon() {
      if (this.writable) this.end();
      if (this.writableFinished) this.destroy();
      else this.once("finish", this.destroy);
    },
  }));
  lacking(Socket, "net.Socket", "setTypeOfService getTypeOfService");

  // Its server knows of it no more.
  function uncount(socket) {
    const server = socket._server;
    if (!server) return;
    socket._server = null;
    server._connections--;
    server._emitCloseIfDrained();
  }

  function keep(socket, keeps) {
    const handle = socket._handle;
    if (!handle) {
      socket.once("connect", () => keep(socket, keeps));
      return socket;
    }
    handle.keeps = keeps;
    if (handle.reading) host.keep(handle.reading - 1, keeps);
    return socket;
  }

  // ---------- connecting ----------
  function connect(socket, options, callback) {
    if (socket.write !== Socket.prototype.write) socket.write = Socket.prototype.write;
    if (socket.destroyed) {
      socket._undestroy();
      socket._handle = null;
      socket[kReset] = false;
    }
    socket[kSent] = 0;
    socket[kReceived] = 0;
    socket[kPeer] = undefined;
    if (!options.path && (options.localAddress !== undefined || options.localPort !== undefined)) throw unavailable("net.connect", " with localAddress or localPort");
    if (callback !== null) socket.once("connect", callback);
    touch(socket);
    socket.connecting = true;
    try {
      if (options.path) toPath(socket, options.path);
      else find(socket, options);
    } catch (error) {
      socket.connecting = false;
      throw error;
    }
    return socket;
  }

  // Looks up where to connect to.
  function find(socket, options) {
    const name = options.host || "localhost";
    let { port } = options;
    let chooses = options.autoSelectFamily;
    if (chooses != null) wantBoolean(chooses, "options.autoSelectFamily");
    else chooses = net.getDefaultAutoSelectFamily();
    let attempt = options.autoSelectFamilyAttemptTimeout;
    if (attempt != null) {
      wantInteger(attempt, "options.autoSelectFamilyAttemptTimeout", 1, 2 ** 31 - 1);
      attempt = Math.max(attempt, 10);
    } else attempt = net.getDefaultAutoSelectFamilyAttemptTimeout();
    if (port === undefined && options.path == null) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "options" or "port" or "path" argument must be specified');
    if (port !== undefined && typeof port !== "number" && typeof port !== "string") throw invalidType("options.port", ["number", "string"], port);
    port = port === undefined ? 0 : wantPort(port);
    const { lookup, family } = options;
    if (lookup != null) wantFunction(lookup, "options.lookup");
    const own = isIP(name);
    if (own) {
      nextTick(() => {
        if (socket.connecting) one(socket, name, port, own);
      });
      return;
    }
    const wanted = { family, hints: options.hints || 0 };
    if (process.platform !== "win32" && family !== 4 && family !== 6 && wanted.hints === 0) wanted.hints = ADDRCONFIG;
    socket._host = name;
    const isChoosing = chooses && wanted.family !== 4 && wanted.family !== 6;
    if (isChoosing) wanted.all = true;
    const look = lookup ?? require("dns").lookup;
    look(name, wanted, (error, found, foundFamily) => {
      if (isChoosing && !error) return choose(socket, found, port, name, attempt);
      socket.emit("lookup", error, found, foundFamily, name);
      if (!socket.connecting) return;
      if (error) nextTick(() => socket.destroy(error));
      else if (!isIP(found)) nextTick(() => socket.destroy(notAddress(name, found, foundFamily)));
      else if (foundFamily !== 4 && foundFamily !== 6 && foundFamily !== "IPv4" && foundFamily !== "IPv6") {
        nextTick(() => socket.destroy(Object.assign(fail(RangeError, "ERR_INVALID_ADDRESS_FAMILY", `Invalid address family: ${foundFamily} ${name}:${port}`), { host: name, port })));
      } else {
        touch(socket);
        one(socket, found, port, isIP(found));
      }
    });
  }
  const notAddress = (name, address, family) => Object.assign(fail(TypeError, "ERR_INVALID_IP_ADDRESS", `Invalid IP address: ${address}`), { host: name, family });

  // Tries `address`; `done` hears of the error, if there is one, unless it is stopped before.
  function attemptOne(socket, address, port, family, done) {
    socket.emit("connectionAttempt", address, port, family);
    // (Whoever heard of it may have closed the socket.)
    if (!socket.connecting) return null;
    return begin(socket, TCP, (tell, native) => later.connect(tell, native, address, port), (number) => errorAt(number, "connect", address, port), done);
  }

  function toPath(socket, path) {
    if (typeof path !== "string") throw invalidType("options.path", "string", path);
    const explain = (number) => errorAt(number, "connect", path, undefined, errors.get(number)?.[0] === "EINVAL" ? "undefined:undefined" : undefined);
    begin(socket, Pipe, (tell, native) => later.connectPath(tell, native, path), explain, (error) => { if (error) socket.destroy(error); });
  }

  // Connects `socket` as `start` does it, with a handle that is a `Handle`.
  function begin(socket, Handle, start, explain, done) {
    let native;
    try {
      native = host.socket();
    } catch (error) {
      nextTick(done, error);
      return null;
    }
    if (typeof native === "number") {
      nextTick(done, explain(native));
      return null;
    }
    const handle = new Handle(native);
    socket._handle = handle;
    start((error, result) => {
      if (socket._handle !== handle || !socket.connecting) return;
      if (typeof result === "number") error = explain(result);
      if (!error) return connected(socket, handle, done);
      host.close(native, false);
      done(error);
    }, native);
    return handle;
  }

  function connected(socket, handle, done) {
    done(null);
    socket.connecting = false;
    attach(socket, handle);
    touch(socket);
    socket.emit("connect");
    socket.emit("ready");
    if (socket.readable && !socket.isPaused()) socket.read(0);
  }

  function one(socket, address, port, family) {
    attemptOne(socket, address, port, family, (error) => {
      if (error) {
        socket.emit("connectionAttemptFailed", address, port, family, error);
        socket.destroy(error);
      }
    });
  }

  // Tries what a name leads to, one after the other, first of one kind and then of the other.
  function choose(socket, found, port, name, attempt) {
    const kinds = [[], []];
    for (const { address, family } of found) {
      socket.emit("lookup", null, address, family, name);
      if (!socket.connecting) return;
      if (isIP(address) && (family === 4 || family === 6)) kinds[family === found[0].family ? 0 : 1].push({ address, family });
    }
    const all = [];
    for (let i = 0; i < Math.max(kinds[0].length, kinds[1].length); i++) all.push(...[kinds[0][i], kinds[1][i]].filter(Boolean));
    if (all.length === 0) {
      nextTick(() => socket.destroy(notAddress(name, found[0]?.address, found[0]?.family)));
      return;
    }
    touch(socket);
    if (all.length === 1) return one(socket, all[0].address, port, all[0].family);
    const failures = [];
    socket.autoSelectFamilyAttemptedAddresses = [];
    const next = (at) => {
      if (!socket.connecting) return;
      if (at === all.length) {
        socket.destroy(Object.assign(new AggregateError(failures), { code: failures[0].code }));
        return;
      }
      const { address, family } = all[at];
      socket.autoSelectFamilyAttemptedAddresses.push(`${address}:${port}`);
      let timer;
      const handle = attemptOne(socket, address, port, family, (error) => {
        clearTimeout(timer);
        if (!error) return;
        socket.emit("connectionAttemptFailed", address, port, family, error);
        failures.push(error);
        next(at + 1);
      });
      if (!handle || at === all.length - 1) return;
      timer = setTimeout(() => {
        if (socket._handle !== handle || !socket.connecting) return;
        socket._handle = null;
        host.close(handle.native, false);
        socket.emit("connectionAttemptTimeout", address, port, family);
        failures.push(errorAt([...errors.keys()].find((number) => errors.get(number)[0] === "ETIMEDOUT"), "connect", address, port));
        next(at + 1);
      }, attempt);
    };
    next(0);
  }

  // ---------- servers ----------
  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    EventEmitter.call(this);
    if (typeof options === "function") [options, listener] = [{}, options];
    else if (options === undefined || options === null) options = {};
    else if (typeof options !== "object") throw invalidType("options", "Object", options);
    if (options.keepAliveInitialDelay !== undefined) wantNumber(options.keepAliveInitialDelay, "options.keepAliveInitialDelay", 0);
    if (options.highWaterMark !== undefined) wantNumber(options.highWaterMark, "options.highWaterMark", 0);
    if (typeof listener === "function") this.on("connection", listener);
    this._connections = 0;
    this._handle = null;
    this._unref = false;
    this.allowHalfOpen = options.allowHalfOpen || false;
    this.pauseOnConnect = Boolean(options.pauseOnConnect);
    this.noDelay = Boolean(options.noDelay);
    this.keepAlive = Boolean(options.keepAlive);
    this.keepAliveInitialDelay = Math.trunc(Number(options.keepAliveInitialDelay) / 1000) || 0;
    this.highWaterMark = options.highWaterMark;
  }
  inherit(Server, EventEmitter);

  // How it listens at a path, for the host.
  const AT_PATH = 2, READABLE = 4, WRITABLE = 8, SHARED = 16;
  // How `cluster` gets the socket, in a program that another one started for that.
  let share = null;
  // (`address` may be a path; `how` is what the host says of it.)
  function serve(server, address, port, backlog, how, exclusive) {
    const isPath = Boolean(how & AT_PATH);
    // (There, nobody can hand on what listens at a path.)
    if (!share || exclusive || (isPath && process.platform === "win32")) return openAt(server, address, port, backlog, how);
    share.ask(address, port, backlog, how, (error, native, key, turns) => {
      if (error) {
        server.emit("error", typeof error === "number" ? errorAt(error, "bind", address ?? null, isPath ? undefined : port || undefined) : error);
        return;
      }
      if (server._handle) return share.refused(key, native);
      if (turns) return openTurns(server, address, port, how, key, turns);
      openAt(server, address, port, backlog, how, native, key);
    });
  }
  function openAt(server, address, port, backlog, how, native, key) {
    const isShared = native !== undefined;
    const tell = (error, accepted) => {
      if (!accepted || !server._handle) return;
      accept(server, accepted);
    };
    let found;
    try {
      const place = isShared ? [native, port, backlog, how | SHARED] : [address, port, backlog, how];
      found = server[kServe] ? server[kServe](...place) : host.listen(tell, ...place);
    } catch (denied) {
      if (key !== undefined) share.closed(key);
      nextTick(() => server.emit("error", denied));
      return;
    }
    if (typeof found === "number") {
      if (key !== undefined) share.closed(key);
      const [, message] = errors.get(found) ?? errors.get(UNKNOWN);
      const error = errorAt(found, "listen", address ?? "::", port);
      error.message = error.message.replace(error.code, `${error.code}: ${message}`);
      nextTick(() => server.emit("error", error));
      return;
    }
    server._handle = { id: found[0], native: found[1], address: found[2], port: found[3], path: how & AT_PATH ? address : undefined, isShared, key };
    if (key !== undefined) share.opened(server, key, Boolean(how & AT_PATH), address, port);
    if (server._unref) server.unref();
    nextTick(() => {
      if (server._handle) server.emit("listening");
    });
  }

  // The program that started this one takes the connections, and gives some to this one.
  function openTurns(server, address, port, how, key, [own, ownPort]) {
    const isPath = Boolean(how & AT_PATH);
    server._handle = {
      address: own, port: ownPort, path: isPath ? address : undefined, key, isHeld: false,
      take(native) { accept(server, [native, ...(host.addresses(native) ?? [])]); },
    };
    holdTurns(server);
    share.opened(server, key, isPath, address, port);
    nextTick(() => {
      if (server._handle) server.emit("listening");
    });
  }
  // The program goes on for such a server.
  function holdTurns(server, handle = server._handle) {
    const holds = handle === server._handle && !server._unref;
    if (!handle?.take || handle.isHeld === holds) return;
    handle.isHeld = holds;
    share.hold(holds);
  }

  function accept(server, [native, localAddress, localPort, remoteAddress, remotePort], { path } = server._handle) {
    const { maxConnections } = server;
    const isPipe = localAddress === undefined && path !== undefined;
    if (typeof maxConnections === "number" && server._connections >= maxConnections) {
      host.close(native, false);
      if (isPipe) return void server.emit("drop");
      server.emit("drop", {
        localAddress, localPort, localFamily: familyOf(localAddress), remoteAddress, remotePort, remoteFamily: familyOf(remoteAddress),
      });
      return;
    }
    const { allowHalfOpen, pauseOnConnect, noDelay, keepAlive, keepAliveInitialDelay, highWaterMark } = server;
    const socket = new Socket({
      handle: isPipe ? new Pipe(native) : new TCP(native), allowHalfOpen, noDelay, keepAlive, keepAliveInitialDelay: keepAliveInitialDelay * 1000,
      readableHighWaterMark: highWaterMark, writableHighWaterMark: highWaterMark,
    });
    server._connections++;
    socket.server = server;
    socket._server = server;
    if (pauseOnConnect) socket.pause();
    server.emit("connection", socket);
    // Its end is noticed though nobody reads.
    if (!pauseOnConnect && !socket.destroyed && !socket.isPaused()) socket.read(0);
  }

  defineProperties(Server.prototype, getOwnPropertyDescriptors({
    get listening() { return Boolean(this._handle); },
    listen(...args) {
      const [options, callback] = normalize(args);
      if (this._handle) throw fail(Error, "ERR_SERVER_ALREADY_LISTEN", "Listen method has been called more than once without closing.");
      if (callback !== null) this.once("listening", callback);
      const given = toPort(args.length > 1 && args[1]) || toPort(args.length > 2 && args[2]);
      const backlog = given || (options.backlog > 0 ? options.backlog : 0) || 511;
      if (options.fd !== undefined || options._handle || options.handle) throw unavailable("net.Server.listen", " with a handle or fd");
      if (options.reusePort) throw unavailable("net.Server.listen", " with reusePort");
      // `listen()`, `listen(callback)` and `listen(undefined, ...)` take any port.
      let { port } = options;
      const first = args[0];
      if (args.length === 0 || typeof first === "function" || (first === undefined && "port" in options) || port === null) port = 0;
      if (typeof port === "number" || typeof port === "string") {
        port = wantPort(port, "options.port");
        if (options.signal) stopWith(this, options.signal);
        if (!options.host) {
          serve(this, undefined, port, backlog, Number(Boolean(options.ipv6Only)), options.exclusive);
          return this;
        }
        const { host: name } = options;
        require("dns").lookup(name, (error, address) => {
          if (error) this.emit("error", error);
          else serve(this, address, port, backlog, Number(Boolean(options.ipv6Only)), options.exclusive);
        });
        return this;
      }
      if (options.path && isPath(options.path)) {
        const { path, readableAll, writableAll } = options;
        if (process.platform === "win32" && (readableAll || writableAll)) throw unavailable("net.Server.listen", " with readableAll or writableAll on Windows");
        if (options.signal) stopWith(this, options.signal);
        this._pipeName = path;
        serve(this, path, -1, backlog, AT_PATH + (readableAll ? READABLE : 0) + (writableAll ? WRITABLE : 0), options.exclusive);
        return this;
      }
      if (!("port" in options || "path" in options)) throw invalidValue("options", options, 'must have the property "port" or "path"');
      throw invalidValue("options", options);
    },
    address() {
      // (As in Node, a path stays after the end.)
      if (!this._handle || this._handle.path !== undefined) return this._pipeName ?? null;
      const { address, port } = this._handle;
      return { address, family: familyOf(address), port };
    },
    getConnections(callback) {
      nextTick(callback, null, this._handle ? this._connections : 0);
      return this;
    },
    close(callback) {
      if (typeof callback === "function") {
        if (this._handle) this.once("close", callback);
        else this.once("close", () => callback(fail(Error, "ERR_SERVER_NOT_RUNNING", "Server is not running.")));
      }
      if (this._handle) {
        const handle = this._handle;
        this._handle = null;
        if (handle.key !== undefined) share.closed(handle.key);
        if (handle.take) holdTurns(this, handle);
        else if (this[kServe]) {
          this._unlisten(handle.isShared);
          // (Then connections may still come that this program took and the others cannot.)
          if (handle.isShared) return this;
        } else {
          const late = host.shut(handle.native);
          host.unlisten(handle.id);
          if (late.length > 0) {
            this[kShutting] = true;
            nextTick(() => {
              this[kShutting] = false;
              for (const one of late) accept(this, one, handle);
              this._emitCloseIfDrained();
            });
            return this;
          }
        }
      }
      this._emitCloseIfDrained();
      return this;
    },
    _emitCloseIfDrained() {
      if (this._handle || this._connections || this[kShutting]) return;
      nextTick(() => this.emit("close"));
    },
    [Symbol.asyncDispose]() {
      if (!this._handle) return Promise.resolve();
      return new Promise((resolve, reject) => { this.close((error) => (error ? reject(error) : resolve())); });
    },
    ref() {
      this._unref = false;
      if (this._handle?.take) holdTurns(this);
      else if (this._handle) host.keepListening(this._handle.id, true);
      return this;
    },
    unref() {
      this._unref = true;
      if (this._handle?.take) holdTurns(this);
      else if (this._handle) host.keepListening(this._handle.id, false);
      return this;
    },
  }));

  function stopWith(server, signal) {
    wantSignal(signal, "options.signal");
    const stop = () => server.close();
    if (signal.aborted) nextTick(stop);
    else {
      signal.addEventListener("abort", stop, { once: true });
      server.once("close", () => signal.removeEventListener("abort", stop));
    }
  }

  function createConnection(...args) {
    const [options, callback] = normalize(args);
    const socket = new Socket(options);
    if (options.timeout) socket.setTimeout(options.timeout);
    return connect(socket, options, callback);
  }

  // ---------- from one program to another ----------
  const isWindows = process.platform === "win32";
  const unsendable = () => fail(TypeError, "ERR_INVALID_HANDLE_TYPE", "This handle type cannot be sent");
  // How a channel calls `one`, or `null` if it is closed, so that there is nothing to send.
  function kindOf(one) {
    const isServer = one instanceof Server;
    if (!isServer && !(one instanceof Socket)) throw unsendable();
    const handle = one._handle;
    if (!handle) {
      // (Those of a server of HTTP have a handle only after an upgrade.)
      if (!isServer && one[kPeer] === undefined && one.remoteAddress !== undefined) throw unavailable("subprocess.send", " with a socket that a server of HTTP reads");
      return null;
    }
    if (!isServer && !(handle instanceof TCP)) throw unsendable();
    if (isWindows && (handle instanceof Pipe || handle.path !== undefined)) throw unavailable("subprocess.send", " with a named pipe");
    return isServer ? "net.Server" : "net.Socket";
  }

  // The bytes that came and that nobody has read here yet.
  function unread(socket) {
    const state = socket._readableState;
    const { decoder } = state;
    const all = state.buffer.slice(state.bufferIndex).map((chunk) => (typeof chunk === "string" ? Buffer.from(chunk, state.encoding) : chunk));
    // Of the last character there may be only a part.
    if (decoder && decoder.lastNeed > 0) {
      all.push(decoder.lastChar.subarray(0, decoder.lastTotal - decoder.lastNeed));
      decoder.text(Buffer.alloc(0), 0);
    }
    state.buffer.length = 0;
    state.bufferIndex = 0;
    state.length = 0;
    return all;
  }

  // Takes `one` out of this program, for another; a server and what `stays` go on here, too. Calls
  // `done(error, native, bytes)` with a copy of the socket and what came before and nobody read,
  // when all that was written before is sent. If the other program does not know of such bytes
  // (`takesBytes`), they are not lost: `one` stays here, and `done` gets the error.
  function move(one, { stays, takesBytes }, done) {
    const copy = (native) => {
      const copied = host.copy(native);
      if (typeof copied === "number") done(systemError(copied, "write"));
      return typeof copied === "number" ? undefined : copied;
    };
    const handle = one._handle;
    if (one instanceof Server || stays) {
      const native = copy(handle.native);
      if (native === undefined) return;
      if (one instanceof Server) handle.isShared = true;
      done(null, native, []);
      return;
    }
    one[kLeave]?.();
    const bytes = unread(one);
    const { _server: server } = one;
    one._handle = null;
    open.delete(one);
    calm(one);
    uncount(one);
    while (one.writableCorked > 0) one.uncork();
    one[kMoving] = {
      handle,
      // What a read that was under way still got.
      came(piece) {
        if (piece && typeof piece !== "number") bytes.push(Buffer.from(piece.buffer, piece.byteOffset, piece.length));
        this.settle();
      },
      settle() {
        if (handle.reading) return;
        const isSending = !one.destroyed && !one.errored && (one.writableLength > 0 || (one.writableEnded && !one.writableFinished));
        if (isSending) return;
        one[kMoving] = undefined;
        if (bytes.length > 0 && !takesBytes && !one.destroyed) {
          one._handle = handle;
          open.add(one);
          if (server) {
            one._server = server;
            server._connections++;
          }
          for (const piece of bytes) one.push(piece);
          done(fail(Error, "ERR_INVALID_HANDLE_TYPE", "This socket cannot be sent: some of what came was read already, and only bmux js can take that along"));
          return;
        }
        const native = copy(handle.native);
        host.close(handle.native, false);
        if (native !== undefined) done(null, native, bytes);
      },
    };
    if (handle.reading) host.stopReading(handle.native);
    one[kMoving].settle();
  }

  // The server or socket for `native`, which came from another program with `bytes` that were
  // read there. Throws if it may not be used, and returns `undefined` if it is over.
  function takeIn(kind, native, bytes) {
    if (kind === "net.Server") {
      const found = host.givenServer(native);
      if (typeof found === "number") return undefined;
      const [shared, path] = found;
      const server = new Server();
      if (path !== undefined) server._pipeName = path;
      openAt(server, path, 0, 0, path === undefined ? 0 : AT_PATH, shared);
      return server;
    }
    const found = host.givenSocket(native);
    if (typeof found === "number") return undefined;
    const [connection, isPath] = found;
    const socket = new Socket({ handle: isPath ? new Pipe(connection) : new TCP(connection) });
    if (bytes.length > 0) {
      socket[kReceived] = bytes.length;
      socket.push(bytes);
    }
    return socket;
  }

  const shareBy = (one) => { share = one; };
  return { kindOf, move, takeIn, TCP, Pipe, Socket, Server, createConnection, normalize, kServe, kShutting, kLeave, attach, calm, shareBy, holdTurns };
})
