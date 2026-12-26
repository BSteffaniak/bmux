// Node's `net`: what tells addresses apart, and sockets and servers that cannot connect or listen.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, wantBoolean, wantInteger } = require("internal/errors");
  const { unavailable, inherit, lacking, closed, lazily } = require("internal/stand-ins");
  const EventEmitter = require("events");

  const isIPv4 = (address) => /^(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?!$)|$)){4}$/.test(`${address}`);
  function isIPv6(address) {
    // Without the zone.
    const text = `${address}`.replace(/%[\da-z.:-]+$/i, "");
    const halves = text.split("::");
    if (halves.length > 2) return false;
    let groups = 0;
    for (let i = 0; i < halves.length; i++) {
      if (halves[i] === "") continue;
      const parts = halves[i].split(":");
      groups += parts.length;
      if (parts.at(-1).includes(".") && i === halves.length - 1) {
        if (!isIPv4(parts.pop())) return false;
        groups++;
      }
      if (!parts.every((part) => /^[\da-f]{1,4}$/i.test(part))) return false;
    }
    return halves.length === 2 ? groups < 8 : groups === 8;
  }
  const isIP = (address) => (isIPv4(address) ? 4 : isIPv6(address) ? 6 : 0);

  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    EventEmitter.call(this);
    if (typeof options === "function") [options, listener] = [{}, options];
    else if (options === undefined || options === null) options = {};
    else if (typeof options !== "object") throw invalidType("options", "Object", options);
    if (typeof listener === "function") this.on("connection", listener);
    this._connections = 0;
    this._handle = null;
    this.allowHalfOpen = options.allowHalfOpen || false;
    this.pauseOnConnect = Boolean(options.pauseOnConnect);
    this.noDelay = Boolean(options.noDelay);
    this.keepAlive = Boolean(options.keepAlive);
  }
  inherit(Server, EventEmitter);
  Object.defineProperties(Server.prototype, Object.getOwnPropertyDescriptors({
    get listening() { return false; },
    address() { return null; },
    getConnections(callback) {
      process.nextTick(callback, null, 0);
      return this;
    },
    close(callback) {
      if (typeof callback === "function") this.once("close", () => callback(fail(Error, "ERR_SERVER_NOT_RUNNING", "Server is not running.")));
      process.nextTick(() => this.emit("close"));
      return this;
    },
    ref() { return this; },
    unref() { return this; },
  }));
  lacking(Server, "net.Server", "listen");

  let Socket;
  function socket() {
    if (Socket) return Socket;
    const { Duplex } = require("internal/streams");
    Socket = function Socket(options) {
      if (!(this instanceof Socket)) return new Socket(options);
      if (typeof options === "number" || options?.fd !== undefined || options?.handle) throw unavailable("net.Socket");
      this.connecting = false;
      Duplex.call(this, { ...options, allowHalfOpen: Boolean(options?.allowHalfOpen), decodeStrings: false });
      this.server = null;
    };
    inherit(Socket, Duplex);
    Object.defineProperties(Socket.prototype, Object.getOwnPropertyDescriptors({
      get pending() { return !this._handle || this.connecting; },
      get readyState() {
        if (this.connecting) return "opening";
        if (this.readable) return this.writable ? "open" : "readOnly";
        return this.writable ? "writeOnly" : "closed";
      },
      get bytesRead() { return 0; },
      address() { return {}; },
      setNoDelay() { return this; },
      setKeepAlive() { return this; },
      ref() { return this; },
      unref() { return this; },
      destroySoon() {
        if (this.writable) this.end();
        if (this.writableFinished) this.destroy();
        else this.once("finish", this.destroy);
      },
      _read() {},
      _write(chunk, encoding, callback) { callback(unavailable("net.Socket.write")); },
    }));
    lacking(Socket, "net.Socket", "connect setTimeout setTypeOfService getTypeOfService resetAndDestroy");
    return Socket;
  }

  let chooses = true, attempt = 250;
  return lazily({
    isIP, isIPv4, isIPv6, Server,
    createServer(options, listener) { return new Server(options, listener); },
    getDefaultAutoSelectFamily() { return chooses; },
    setDefaultAutoSelectFamily(value) {
      wantBoolean(value, "value");
      chooses = value;
    },
    getDefaultAutoSelectFamilyAttemptTimeout() { return attempt; },
    setDefaultAutoSelectFamilyAttemptTimeout(value) {
      wantInteger(value, "value", 1, 2 ** 31 - 1);
      attempt = Math.max(value, 10);
    },
  }, {
    Socket: socket,
    Stream: socket,
    BlockList: () => closed("net.BlockList", undefined, "addAddress addRange addSubnet check toJSON fromJSON"),
    SocketAddress: () => closed("net.SocketAddress", undefined, "toJSON"),
  });
})
