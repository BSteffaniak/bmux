// The streams of `tty`, and what reads standard input whatever it is.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, outOfRange, wantInteger } = require("internal/errors");
  const { host, systemError } = require("internal/files");
  const { Readable, Writable } = require("internal/streams");
  const { Buffer } = require("buffer");
  const { defineProperty, setPrototypeOf } = Object;

  function checkedFile(fd) {
    if (fd >> 0 !== fd || fd < 0) throw fail(RangeError, "ERR_INVALID_FD", `"fd" must be a positive integer: ${fd}`);
    if (natives.isTerminal(fd)) return;
    const info = { errno: -22, code: "EINVAL", message: "invalid argument", syscall: "uv_tty_init" };
    const error = fail(Error, "ERR_TTY_INIT_FAILED", "TTY initialization failed: uv_tty_init returned EINVAL (invalid argument)");
    error.name = "SystemError";
    throw Object.assign(error, { info, errno: info.errno, syscall: info.syscall });
  }
  const inherit = (Class, Parent) => {
    setPrototypeOf(Class.prototype, Parent.prototype);
    setPrototypeOf(Class, Parent);
  };

  // ---------- Handles ----------

  // What Node has below its streams of terminals. Programs that read keys without waiting for
  // events use it, as `stream._handle` or from `process.binding("tty_wrap")`.
  class TTY {
    constructor(fd, context) {
      defineProperty(this, "fd", { value: fd, enumerable: false });
      if (context && !natives.isTerminal(fd)) Object.assign(context, { errno: -22, code: "EINVAL", message: "invalid argument", syscall: "uv_tty_init" });
    }
    // These return 0, or the number of an error.
    getWindowSize(size) {
      const known = natives.terminalSize(this.fd);
      if (typeof known === "number") return known;
      [size[0], size[1]] = known;
      return 0;
    }
    setRawMode(flag) { return natives.setRaw(this.fd, !!flag); }
    // (All that is written here is written at once.)
    setBlocking() { return 0; }
    ref() {}
    unref() {}
    hasRef() { return true; }
    close(callback) {
      if (this.fd > 2) host.close(this.fd);
      if (typeof callback === "function") process.nextTick(callback);
    }
  }
  const handled = (stream) => defineProperty(stream, "_handle", { value: new TTY(stream.fd), writable: true, enumerable: false, configurable: true });

  // ---------- Reading ----------

  // The read that waits, if there is one: its number, and whether it was told to end.
  const kRead = Symbol("kRead");
  // Whether the stream wants something to read.
  const kWanted = Symbol("kWanted");
  const kKeeps = Symbol("kKeeps");
  const SIZE = 65536;

  // Reads what may wait for a person or another program, and can be told to stop waiting.
  function Input(fd, options) {
    this.fd = fd;
    this[kRead] = undefined;
    this[kWanted] = false;
    this[kKeeps] = true;
    Readable.call(this, { highWaterMark: SIZE, ...options });
  }
  inherit(Input, Readable);
  function start(input) {
    if (input[kRead] || !input[kWanted] || input.destroyed) return;
    const buffer = Buffer.allocUnsafeSlow(SIZE);
    const read = { id: 0, ends: false };
    input[kRead] = read;
    read.id = host.later.read((error, count) => {
      input[kRead] = undefined;
      if (input.destroyed) return;
      // It waited no longer, and somebody may want to read again.
      if (read.ends && (error !== undefined || count <= 0)) {
        start(input);
        return;
      }
      input[kWanted] = false;
      if (error !== undefined || count < 0) input.destroy(error ?? systemError(count, "read"));
      else if (count === 0) input.push(null);
      // What is kept takes no more memory than it has bytes.
      else input.push(count === SIZE ? buffer : Buffer.from(Uint8Array.prototype.slice.call(buffer, 0, count).buffer));
      // It had this already when it was told to end. That makes the stream read on, in the next
      // tick, though nobody listens.
      if (read.ends && input.listenerCount("readable") === 0) process.nextTick(() => { input._rest(); });
    }, input.fd, buffer, 0, SIZE, -1);
    if (!input[kKeeps]) host.keepWork(read.id, false);
  }
  function stop(input) {
    input[kWanted] = false;
    const read = input[kRead];
    if (!read) return;
    read.ends = true;
    host.quitWork(read.id);
    host.keepWork(read.id, false);
  }
  Input.prototype._read = function () {
    this[kWanted] = true;
    if (this[kRead]) host.keepWork(this[kRead].id, this[kKeeps]);
    else start(this);
  };
  // Nobody listens now, so the program does not go on for what may come.
  Input.prototype._rest = function () {
    if (!this[kRead] || this.readableFlowing) return;
    this._readableState.reading = false;
    stop(this);
  };
  const keep = (input, keeps) => {
    input[kKeeps] = keeps;
    if (input[kRead] && !input[kRead].ends) host.keepWork(input[kRead].id, keeps);
    return input;
  };
  Input.prototype.ref = function () { return keep(this, true); };
  Input.prototype.unref = function () { return keep(this, false); };
  Input.prototype._destroy = function (error, callback) {
    stop(this);
    const { fd } = this;
    // The standard ones stay open.
    if (fd > 2) host.close(fd);
    callback(error);
  };

  function ReadStream(fd, options) {
    if (!(this instanceof ReadStream)) return new ReadStream(fd, options);
    checkedFile(fd);
    // Without reading ahead: that would go on after `pause`, and the program with it.
    Input.call(this, fd, { highWaterMark: 0, ...options });
    handled(this);
    this.isRaw = false;
    this.isTTY = true;
  }
  inherit(ReadStream, Input);
  ReadStream.prototype.setRawMode = function (flag) {
    flag = !!flag;
    const failed = natives.setRaw(this.fd, flag);
    if (failed) this.emit("error", require("util")._errnoException(failed, "setRawMode"));
    else this.isRaw = flag;
    return this;
  };

  // ---------- Writing ----------

  const kSize = Symbol("kSize");
  // How often somebody who wants to hear of it looks for another size.
  const LOOKS = 250;
  const sizeOf = (fd) => {
    const size = natives.terminalSize(fd);
    return typeof size === "number" ? undefined : size;
  };

  function WriteStream(fd) {
    if (!(this instanceof WriteStream)) return new WriteStream(fd);
    checkedFile(fd);
    this.fd = fd;
    handled(this);
    Writable.call(this, { decodeStrings: false, emitClose: false });
    this[kSize] = undefined;
    this.on("newListener", watchSize);
  }
  inherit(WriteStream, Writable);
  defineProperty(WriteStream.prototype, "isTTY", { value: true, writable: true, enumerable: true, configurable: true });
  WriteStream.prototype._write = function (chunk, encoding, callback) {
    if (typeof chunk === "string" && encoding !== "utf8" && encoding !== "utf-8") chunk = Buffer.from(chunk, encoding);
    let error = null;
    if (this.fd === 1 || this.fd === 2) {
      natives.print(this.fd, chunk);
    } else {
      if (typeof chunk === "string") chunk = Buffer.from(chunk);
      for (let done = 0; done < chunk.length;) {
        const count = host.write(this.fd, chunk, done, chunk.length - done, -1);
        if (count < 0) {
          error = systemError(count, "write");
          break;
        }
        done += count;
      }
    }
    callback(error);
  };
  WriteStream.prototype._destroy = function (error, callback) {
    if (this.fd > 2) host.close(this.fd);
    callback(error);
  };
  // The size at the time somebody asks, unless a program said another.
  ["columns", "rows"].forEach((name, i) => {
    defineProperty(WriteStream.prototype, name, {
      get() { return typeof this.fd === "number" ? sizeOf(this.fd)?.[i] : undefined; },
      set(value) { defineProperty(this, name, { value, writable: true, enumerable: true, configurable: true }); },
      enumerable: true, configurable: true,
    });
  });
  function watchSize(name) {
    if (name !== "resize" || this[kSize]) return;
    this[kSize] = sizeOf(this.fd);
    const timer = setInterval(() => {
      if (this.destroyed || this.listenerCount("resize") === 0) {
        clearInterval(timer);
        this[kSize] = undefined;
      } else {
        this._refreshSize();
      }
    }, LOOKS);
    timer.unref();
  }
  WriteStream.prototype._refreshSize = function () {
    const before = this[kSize], now = sizeOf(this.fd);
    if (!now || (before && before[0] === now[0] && before[1] === now[1])) return;
    this[kSize] = now;
    if (before) this.emit("resize");
  };
  WriteStream.prototype.getWindowSize = function () { return [this.columns, this.rows]; };
  WriteStream.prototype.getColorDepth = function (env = process.env) { return natives.colorDepth(env); };
  WriteStream.prototype.hasColors = function (count, env) {
    if (env === undefined && (count === undefined || (typeof count === "object" && count !== null))) [count, env] = [16, count];
    else wantInteger(count, "count", 2);
    return count <= 2 ** this.getColorDepth(env);
  };
  for (const name of ["cursorTo", "moveCursor", "clearLine", "clearScreenDown"]) {
    const act = require("internal/cursor")[name];
    const method = { [name](...args) { return act(this, ...args); } }[name];
    defineProperty(method, "length", { value: act.length - 1 });
    WriteStream.prototype[name] = method;
  }
  return { Input, ReadStream, WriteStream, TTY };
})
