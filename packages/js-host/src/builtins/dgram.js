// Node's `dgram`: sockets for datagrams.
(function (natives, require, process) {
  "use strict";
  const { described, fail, invalidType, outOfRange, wantFunction, wantNumber, wantSignal, wantString } = require("internal/errors");
  const { inherit, refusing, unavailable } = require("internal/stand-ins");
  const { _errnoException: systemError, _exceptionWithHostPort: errorAt } = require("util");
  const { errors } = require("internal/system");
  const EventEmitter = require("events");
  const shared = require("internal/leaving");
  const { nextTick } = process;
  const host = natives.sockets();
  const { later } = host;

  // What is kept here of each socket.
  const kState = Symbol("state");
  const UNBOUND = 0, BINDING = 1, BOUND = 2;
  const DISCONNECTED = 0, CONNECTING = 1, CONNECTED = 2;
  // How a socket is opened, for the host.
  const V6 = 1, V6_ONLY = 2, REUSE_ADDRESS = 4, REUSE_PORT = 8;
  // What a number sets.
  const HOPS = 0, GROUP_HOPS = 1, LOOPBACK = 2, BROADCAST = 3;

  const numberOf = (name) => [...errors].find(([, [code]]) => code === name)[0];
  const notRunning = () => fail(Error, "ERR_SOCKET_DGRAM_NOT_RUNNING", "Not running");
  const notConnected = () => fail(Error, "ERR_SOCKET_DGRAM_NOT_CONNECTED", "Not connected");
  const alreadyConnected = () => fail(Error, "ERR_SOCKET_DGRAM_IS_CONNECTED", "Already connected");
  const familyOf = (address) => (address.includes(":") ? "IPv6" : "IPv4");
  const isView = ArrayBuffer.isView;

  function wantPort(port) {
    const number = typeof port === "string" && port.trim() === "" ? NaN : +port;
    if ((typeof port !== "number" && typeof port !== "string") || number !== number >>> 0 || number > 65535 || number === 0) {
      throw fail(RangeError, "ERR_SOCKET_BAD_PORT", `Port should be > 0 and < 65536. Received ${described(port)}.`);
    }
    return number;
  }

  function wantSize(size, name) {
    if (size === undefined) return;
    if (typeof size !== "number") throw invalidType(name, "number", size);
    if (!Number.isInteger(size)) throw outOfRange(name, "an integer", size);
    if (size < 0 || size > 0xffff_ffff) throw outOfRange(name, ">= 0 && <= 4294967295", size);
  }

  function Socket(type, listener) {
    if (!(this instanceof Socket)) return new Socket(type, listener);
    EventEmitter.call(this);
    let options = {};
    if (type !== null && typeof type === "object") {
      options = type;
      type = options.type;
    }
    if (type !== "udp4" && type !== "udp6") throw fail(TypeError, "ERR_SOCKET_BAD_TYPE", "Bad socket type specified. Valid types are: udp4, udp6");
    const { lookup, signal, recvBufferSize, sendBufferSize } = options;
    if (lookup !== undefined) wantFunction(lookup, "lookup");
    wantSize(recvBufferSize, "options.recvBufferSize");
    wantSize(sendBufferSize, "options.sendBufferSize");
    // (No objects of that class can be made yet.)
    for (const name of ["receiveBlockList", "sendBlockList"]) {
      if (options[name]) throw fail(TypeError, "ERR_INVALID_ARG_TYPE", `The "options.${name}" property must be an net.BlockList. Received ${described(options[name])}`);
    }
    this.type = type;
    Object.defineProperty(this, kState, {
      value: {
        // `{ id, native }` while it is open.
        handle: null, isClosed: false, bound: UNBOUND, connected: DISCONNECTED, waiting: null, keeps: true,
        lookup: lookup ?? require("dns").lookup, family: type === "udp6" ? 6 : 4, receive: recvBufferSize || undefined, send: sendBufferSize || undefined,
        how: (type === "udp6" ? V6 : 0) | (options.ipv6Only ? V6_ONLY : 0) | (options.reuseAddr ? REUSE_ADDRESS : 0) | (options.reusePort ? REUSE_PORT : 0),
      },
    });
    if (typeof listener === "function") this.on("message", listener);
    if (signal !== undefined) {
      wantSignal(signal, "options.signal");
      const stop = () => {
        if (!this[kState].isClosed) this.close();
      };
      if (signal.aborted) nextTick(stop);
      else {
        signal.addEventListener("abort", stop, { once: true });
        this.once("close", () => signal.removeEventListener("abort", stop));
      }
    }
  }
  inherit(Socket, EventEmitter);

  const running = (socket) => {
    const state = socket[kState];
    if (state.isClosed) throw notRunning();
    return state;
  };

  // Opens it: at a place, or at one that the system picks as the script only sends.
  // A negative number says why not.
  function open(socket, state, address, port) {
    const opened = host.openDatagrams((error, came) => {
      if (error) throw error;
      if (came === undefined || state.isClosed || state.bound !== BOUND) return;
      if (typeof came === "number") return void socket.emit("error", systemError(came, "recvmsg"));
      const [bytes, from, port] = came;
      const message = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      socket.emit("message", message, { address: from, family: familyOf(from), port, size: message.length });
    }, address, port, state.how, state.receive, state.send);
    if (typeof opened === "number") return opened;
    state.handle = { id: opened[0], native: opened[1] };
    if (!state.keeps) host.keepListening(opened[0], false);
    return 0;
  }

  // `done(error, address)` for a name or an address; without one it is that of this computer.
  function find(state, name, done) {
    const own = state.family === 6 ? "::1" : "127.0.0.1";
    state.lookup.call(undefined, name || own, state.family, (error, address) => {
      if (!state.isClosed) done(error, address);
    });
  }

  function failBinding(socket, state, error) {
    state.bound = UNBOUND;
    const { waiting } = state;
    state.waiting = null;
    socket.emit("error", error);
    // What waited for it cannot be done.
    for (const { failed } of waiting ?? []) failed?.(error);
  }

  function nowBound(socket, state) {
    state.bound = BOUND;
    const { waiting } = state;
    state.waiting = null;
    socket.emit("listening");
    for (const { act } of waiting ?? []) {
      if (!state.isClosed) act();
    }
  }

  // Opens it as the script only sends.
  function bindToSend(socket, state) {
    state.bound = BINDING;
    nextTick(() => {
      if (state.isClosed) return;
      let failed;
      try {
        // (Joining a group opened it.)
        failed = state.handle ? 0 : open(socket, state, undefined, 0);
      } catch (denied) {
        return failBinding(socket, state, denied);
      }
      if (failed) return failBinding(socket, state, errorAt(failed, "bind", state.family === 6 ? "::" : "0.0.0.0"));
      shared.datagrams?.add(socket);
      nowBound(socket, state);
    });
  }

  // Does it when the socket is open.
  function whenBound(socket, state, act, failed) {
    if (state.bound === UNBOUND) bindToSend(socket, state);
    if (state.bound === BOUND) act();
    else (state.waiting ??= []).push({ act, failed });
  }

  function bind(first, second /* , callback */) {
    const state = running(this);
    if (state.bound !== UNBOUND) throw fail(Error, "ERR_SOCKET_ALREADY_BOUND", "Socket is already bound");
    const callback = arguments[arguments.length - 1];
    let port = first, address = second;
    if (first !== null && typeof first === "object") {
      if (Number.isInteger(first.fd) && first.fd >= 0) throw unavailable("dgram.Socket.bind", " with fd");
      ({ port, address } = first);
    }
    else if (typeof second === "function") address = "";
    if (typeof first === "function") port = 0;
    if (address && typeof address !== "string") throw invalidType("hostname", "string", address);
    state.bound = BINDING;
    if (typeof callback === "function") {
      const forget = () => {
        this.removeListener("error", forget);
        this.removeListener("listening", listening);
      };
      const listening = () => {
        forget();
        callback.call(this);
      };
      this.on("error", forget);
      this.on("listening", listening);
    }
    find(state, address || (state.family === 6 ? "::" : "0.0.0.0"), (error, found) => {
      if (error) return failBinding(this, state, error);
      let failed;
      try {
        failed = state.handle ? numberOf("EINVAL") : open(this, state, found, port & 0xffff);
      } catch (denied) {
        return failBinding(this, state, denied);
      }
      if (failed) return failBinding(this, state, errorAt(failed, "bind", found, port));
      if (!first?.exclusive) shared.datagrams?.add(this);
      nowBound(this, state);
    });
    return this;
  }

  function connect(port, address, callback) {
    port = wantPort(port);
    if (typeof address === "function") [callback, address] = [address, ""];
    else if (address === undefined) address = "";
    wantString(address, "address");
    const state = running(this);
    if (state.connected !== DISCONNECTED) throw alreadyConnected();
    state.connected = CONNECTING;
    const failed = (error) => {
      state.connected = DISCONNECTED;
      nextTick(() => {
        if (typeof callback === "function") callback(error);
        else this.emit("error", error);
      });
    };
    whenBound(this, state, () => find(state, address, (error, found) => {
      if (error) return failed(error);
      let number;
      try {
        number = host.connectDatagrams(state.handle.native, found, port);
      } catch (denied) {
        return failed(denied);
      }
      if (number) return failed(errorAt(number, "connect", found, port));
      state.connected = CONNECTED;
      if (typeof callback === "function") this.once("connect", callback);
      nextTick(() => this.emit("connect"));
    }), () => { state.connected = DISCONNECTED; });
  }

  function disconnect() {
    const state = this[kState];
    if (state.connected !== CONNECTED) throw notConnected();
    const failed = host.disconnectDatagrams(state.handle.native);
    if (failed) throw systemError(failed, "connect");
    state.connected = DISCONNECTED;
  }

  // The part of a text or of bytes from `offset` on.
  function cut(buffer, offset, length) {
    if (typeof buffer === "string") buffer = Buffer.from(buffer);
    else if (!isView(buffer)) throw invalidType("buffer", ["string", "Buffer", "TypedArray", "DataView"], buffer);
    offset = offset >>> 0;
    length = length >>> 0;
    if (offset > buffer.byteLength) throw fail(RangeError, "ERR_BUFFER_OUT_OF_BOUNDS", '"offset" is outside of buffer bounds');
    if (offset + length > buffer.byteLength) throw fail(RangeError, "ERR_BUFFER_OUT_OF_BOUNDS", '"length" is outside of buffer bounds');
    return Buffer.from(buffer.buffer, buffer.byteOffset + offset, length);
  }

  function whole(buffer) {
    if (typeof buffer === "string") return Buffer.from(buffer);
    if (isView(buffer)) return Buffer.from(buffer.buffer, buffer.byteOffset, buffer.byteLength);
    if (!Array.isArray(buffer)) throw invalidType("buffer", ["string", "Buffer", "TypedArray", "DataView"], buffer);
    return Buffer.concat(buffer.map((one) => {
      if (typeof one !== "string" && !isView(one)) throw invalidType("buffer list arguments", ["string", "Buffer", "TypedArray", "DataView"], buffer);
      return whole(one);
    }));
  }

  // `(message[, offset, length][, port][, address][, callback])`
  function send(buffer, offset, length, port, address, callback) {
    const state = this[kState];
    const isConnected = state.connected === CONNECTED;
    if (!isConnected) {
      if (address || (port && typeof port !== "function")) buffer = cut(buffer, offset, length);
      else [port, address, callback] = [offset, length, port];
    }
    else {
      if (typeof length === "number") {
        buffer = cut(buffer, offset, length);
        if (typeof port === "function") [callback, port] = [port, null];
      }
      else callback = offset;
      if (port || address) throw alreadyConnected();
    }
    const bytes = whole(buffer);
    if (!isConnected) port = wantPort(port);
    if (typeof callback !== "function") callback = undefined;
    if (typeof address === "function") [callback, address] = [address, undefined];
    else if (address != null) wantString(address, "address");
    running(this);
    const tell = (error) => {
      if (callback) callback(error);
      else this.emit("error", error);
    };
    const leave = (to) => {
      const sent = (error, number) => {
        if (state.isClosed && !callback) return;
        if (error) return tell(error);
        // (As in Node, nobody hears of this without a callback.)
        if (number) callback?.(errorAt(number, "send", to, to === undefined ? undefined : port));
        else callback?.(null, bytes.length);
      };
      if (to === undefined) later.sendDatagram(sent, state.handle.native, bytes);
      else later.sendDatagram(sent, state.handle.native, bytes, to, port);
    };
    whenBound(this, state, () => {
      if (isConnected) return leave(undefined);
      find(state, address, (error, found) => (error ? tell(error) : leave(found)));
    }, callback);
  }

  function close(callback) {
    if (typeof callback === "function") this.on("close", callback);
    const state = running(this);
    state.isClosed = true;
    state.waiting = null;
    shared.datagrams?.delete(this);
    if (state.handle) host.closeDatagrams(state.handle.id, state.handle.native);
    state.handle = null;
    nextTick(() => this.emit("close"));
    return this;
  }

  const placed = ([address, port]) => ({ address, family: familyOf(address), port });
  function address() {
    const { handle } = running(this);
    const found = handle ? host.datagramsAddress(handle.native, false) : numberOf("EBADF");
    if (typeof found === "number") throw systemError(found, "getsockname");
    return placed(found);
  }
  function remoteAddress() {
    const state = running(this);
    if (state.connected !== CONNECTED) throw notConnected();
    const found = host.datagramsAddress(state.handle.native, true);
    if (typeof found === "number") throw systemError(found, "getpeername");
    return placed(found);
  }

  // Does something with an open socket.
  function act(socket, syscall, what) {
    const { handle } = running(socket);
    const failed = handle ? what(handle.native) : numberOf("EBADF");
    if (failed) throw systemError(failed, syscall);
  }
  const set = (socket, syscall, what, value) => act(socket, syscall, (native) => host.setDatagrams(native, what, value));
  const hops = (value) => (value >= 0 && value < 256 ? Math.trunc(value) : 256);

  function group(socket, syscall, joins, address, network, source) {
    const state = running(socket);
    if (joins && !state.handle) {
      // As it hears the group's datagrams, it is opened as if the script had asked for any port.
      const failed = open(socket, state, state.family === 6 ? "::" : "0.0.0.0", 0);
      if (failed) throw systemError(failed, syscall);
    }
    const text = (value) => (value === undefined || value === null ? undefined : `${value}`);
    act(socket, syscall, (native) => host.joinGroup(native, joins, text(address), text(network), source));
  }

  function buffer(socket, isReceive, size) {
    if (size !== undefined && (size >>> 0) !== size) throw fail(TypeError, "ERR_SOCKET_BAD_BUFFER_SIZE", "Buffer size must be a positive integer");
    const { handle } = running(socket);
    const found = handle ? host.datagramsBuffer(handle.native, isReceive, size) : numberOf("EBADF");
    if (found >= 0) return found;
    const [code, message] = errors.get(found);
    const syscall = isReceive ? "uv_recv_buffer_size" : "uv_send_buffer_size";
    const error = fail(Error, "ERR_SOCKET_BUFFER_SIZE", `Could not get or set buffer size: ${syscall} returned ${code} (${message})`);
    Object.defineProperty(error, "name", { value: "SystemError", configurable: true, writable: true });
    throw Object.assign(error, { info: { errno: found, code, message, syscall }, errno: found, syscall });
  }

  function keep(socket, keeps) {
    const state = socket[kState];
    state.keeps = keeps;
    if (state.handle) host.keepListening(state.handle.id, keeps);
    return socket;
  }

  const methods = {
    bind, connect, disconnect, send, close, address, remoteAddress,
    sendto(buffer, offset, length, port, address, callback) {
      wantNumber(offset, "offset");
      wantNumber(length, "length");
      wantNumber(port, "port");
      wantString(address, "address");
      this.send(buffer, offset, length, port, address, callback);
    },
    setBroadcast(on) { set(this, "setBroadcast", BROADCAST, on ? 1 : 0); },
    setTTL(ttl) {
      wantNumber(ttl, "ttl");
      set(this, "setTTL", HOPS, hops(ttl));
      return ttl;
    },
    setMulticastTTL(ttl) {
      wantNumber(ttl, "ttl");
      set(this, "setMulticastTTL", GROUP_HOPS, hops(ttl));
      return ttl;
    },
    setMulticastLoopback(on) {
      set(this, "setMulticastLoopback", LOOPBACK, on ? 1 : 0);
      return on;
    },
    setMulticastInterface(address) {
      running(this);
      wantString(address, "interfaceAddress");
      act(this, "setMulticastInterface", (native) => host.setGroupNetwork(native, address));
    },
    addMembership(address, network) {
      if (!address) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "multicastAddress" argument must be specified');
      group(this, "addMembership", true, address, network);
    },
    dropMembership(address, network) {
      if (!address) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "multicastAddress" argument must be specified');
      group(this, "dropMembership", false, address, network);
    },
    addSourceSpecificMembership(source, address, network) {
      wantString(source, "sourceAddress");
      wantString(address, "groupAddress");
      group(this, "addSourceSpecificMembership", true, address, network, source);
    },
    dropSourceSpecificMembership(source, address, network) {
      wantString(source, "sourceAddress");
      wantString(address, "groupAddress");
      group(this, "dropSourceSpecificMembership", false, address, network, source);
    },
    ref() { return keep(this, true); },
    unref() { return keep(this, false); },
    setRecvBufferSize(size) { buffer(this, true, size ?? NaN); },
    setSendBufferSize(size) { buffer(this, false, size ?? NaN); },
    getRecvBufferSize() { return buffer(this, true); },
    getSendBufferSize() { return buffer(this, false); },
    getSendQueueSize() { return leaving(this)[0]; },
    getSendQueueCount() { return leaving(this)[1]; },
  };
  function leaving(socket) {
    const { handle } = running(socket);
    return handle ? host.datagramsLeaving(handle.native) : [0, 0];
  }
  for (const name of Object.keys(methods)) Socket.prototype[name] = methods[name];
  Socket.prototype[Symbol.asyncDispose] = async function () {
    if (!this[kState].isClosed) await new Promise((done) => this.close(done));
  };

  return { Socket, createSocket(type, listener) { return new Socket(type, listener); }, _createSocketHandle: refusing("dgram._createSocketHandle") };
})
