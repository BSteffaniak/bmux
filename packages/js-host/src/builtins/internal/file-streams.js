// The streams of `fs`: `ReadStream` and `WriteStream`.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, outOfRange, wantBoolean, wantFunction, wantInteger } = require("internal/errors");
  const { kHandle, toFd, toOptions, toPath } = require("internal/files");
  const { Readable, Writable, finished, errorOrDestroy } = require("internal/streams");
  const { Buffer } = require("buffer");
  const deprecate = require("internal/deprecate");
  const { defineProperty, setPrototypeOf } = Object;
  const { min } = Math;

  // What opens, reads, writes and closes: `fs`, what the options have in its place, or a FileHandle.
  const kFs = Symbol("kFs");
  // Whether something reads or writes. What closes the file waits for the end of that.
  const kBusy = Symbol("kIsPerformingIO");
  const kIdle = Symbol("kIoDone");
  // How often in a row nothing may be written.
  const TRIES = 5;

  function ofHandle(handle) {
    const calling = (promise, callback, name) => {
      promise.then((result) => { callback(null, name && result[name]); }, callback);
    };
    return {
      read(fd, buffer, offset, length, position, callback) { calling(handle.read(buffer, offset, length, position), callback, "bytesRead"); },
      write(fd, buffer, offset, length, position, callback) { calling(handle.write(buffer, offset, length, position), callback, "bytesWritten"); },
      writev(fd, buffers, position, callback) { calling(handle.writev(buffers, position), callback, "bytesWritten"); },
      fsync(fd, callback) { calling(handle.sync(), callback); },
      close(fd, callback) { calling(handle.close(), callback); },
    };
  }

  // The own options and those that are inherited.
  function copied(options) {
    const copy = {};
    for (const name in toOptions(options, {})) copy[name] = options[name];
    if (typeof options === "string") copy.encoding = options;
    return copy;
  }
  function checkedPlace(stream, options, name) {
    stream.start = options.start;
    if (name) stream.end = options.end;
    stream.pos = undefined;
    stream[name ? "bytesRead" : "bytesWritten"] = 0;
    stream[kBusy] = false;
    if (stream.start === undefined) return;
    wantInteger(stream.start, "start", 0);
    stream.pos = stream.start;
  }
  function takeFile(stream, path, options, flags) {
    const { fd } = options;
    if (fd == null) {
      stream.fd = null;
      stream[kFs] = options.fs || require("fs");
      wantFunction(stream[kFs].open, "options.fs.open");
      stream.path = toPath(path);
      stream.flags = options.flags === undefined ? flags : options.flags;
      stream.mode = options.mode === undefined ? 0o666 : options.mode;
    } else if (typeof fd === "object" && fd[kHandle]) {
      if (options.fs) throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "The FileHandle with fs method is not implemented");
      stream[kFs] = ofHandle(fd);
      stream.fd = toFd(fd.fd);
      fd.on("close", () => { stream.close(); });
    } else {
      stream[kFs] = options.fs || require("fs");
      if (typeof fd !== "number") throw invalidType("options.fd", ["number", "FileHandle"], fd);
      stream.fd = toFd(fd);
    }
    options.autoDestroy = options.autoClose === undefined ? true : options.autoClose;
  }

  // ---------- What both do ----------

  function construct(callback) {
    if (typeof this.fd === "number") {
      callback();
      return;
    }
    if (!OPENS.has(this.open)) {
      constructByOpen(this, callback);
      return;
    }
    this[kFs].open(this.path, this.flags, this.mode, (error, fd) => {
      if (error) {
        callback(error);
        return;
      }
      this.fd = fd;
      callback();
      this.emit("open", fd);
      this.emit("ready");
    });
  }
  // For programs that put their own `open` there: it tells by an event.
  function constructByOpen(stream, callback) {
    const { emit } = stream;
    stream.emit = function (name, ...args) {
      if (name !== "open" && name !== "error") return Reflect.apply(emit, this, [name, ...args]);
      this.emit = emit;
      if (name === "error") {
        callback(args[0]);
        return undefined;
      }
      callback();
      return Reflect.apply(emit, this, [name, ...args]);
    };
    stream.open();
  }
  function close(stream, error, callback) {
    const { fd } = stream;
    if (fd == null) {
      callback(error);
      return;
    }
    stream.fd = null;
    stream[kFs].close(fd, (failed) => { callback(failed || error); });
  }
  // Whether the stream goes on after it read or wrote.
  function idle(stream, error) {
    stream[kBusy] = false;
    if (!stream.destroyed) return true;
    stream.emit(kIdle, error);
    return false;
  }
  function whenIdle(stream, then) {
    if (stream[kBusy]) stream.once(kIdle, then);
    else then();
  }
  const OPENS = new Set();
  function shared(Class, Parent, name, state) {
    setPrototypeOf(Class.prototype, Parent.prototype);
    setPrototypeOf(Class, Parent);
    defineProperty(Class.prototype, "autoClose", {
      get() { return this[state].autoDestroy; },
      set(value) { this[state].autoDestroy = value; },
    });
    Class.prototype.open = deprecate(() => {}, `${name}.prototype.open() is deprecated`, "DEP0135");
    OPENS.add(Class.prototype.open);
    Class.prototype._construct = construct;
  }
  const addPending = (Class) => { defineProperty(Class.prototype, "pending", { get() { return this.fd === null; }, configurable: true }); };

  // ---------- Reading ----------

  function ReadStream(path, options) {
    if (!(this instanceof ReadStream)) return new ReadStream(path, options);
    options = copied(options);
    options.highWaterMark ??= 65536;
    takeFile(this, path, options, "r");
    wantFunction(this[kFs].read, "options.fs.read");
    if (options.autoDestroy) wantFunction(this[kFs].close, "options.fs.close");
    checkedPlace(this, options, "end");
    if (this.end === undefined) {
      this.end = Infinity;
    } else if (this.end !== Infinity) {
      wantInteger(this.end, "end", 0);
      if (this.start !== undefined && this.start > this.end) throw outOfRange("start", `<= "end" (here: ${this.end})`, this.start);
    }
    Readable.call(this, options);
  }
  shared(ReadStream, Readable, "ReadStream", "_readableState");
  ReadStream.prototype._read = function (size) {
    const { pos } = this;
    // `end` counts from where the file stood without a `start`.
    const length = min(this.end - (pos ?? this.bytesRead) + 1, size);
    if (length <= 0) {
      this.push(null);
      return;
    }
    const buffer = Buffer.allocUnsafeSlow(length);
    this[kBusy] = true;
    this[kFs].read(this.fd, buffer, 0, length, pos, (error, count) => {
      if (!idle(this, error)) return;
      if (error) {
        errorOrDestroy(this, error);
      } else if (count > 0) {
        if (pos !== undefined) this.pos += count;
        this.bytesRead += count;
        // What is kept takes no more memory than it has bytes.
        this.push(count === length ? buffer : Buffer.from(Uint8Array.prototype.slice.call(buffer, 0, count).buffer));
      } else {
        this.push(null);
      }
    });
  };
  ReadStream.prototype._destroy = function (error, callback) {
    whenIdle(this, (failed) => { close(this, error || failed, callback); });
  };
  ReadStream.prototype.close = function (callback) {
    if (typeof callback === "function") finished(this, callback);
    this.destroy();
  };

  addPending(ReadStream);

  // ---------- Writing ----------

  function WriteStream(path, options) {
    if (!(this instanceof WriteStream)) return new WriteStream(path, options);
    options = copied(options);
    options.decodeStrings = true;
    takeFile(this, path, options, "w");
    const { write, writev, close, fsync } = this[kFs];
    if (!write && !writev) throw invalidType("options.fs.write", "function", write);
    if (write) wantFunction(write, "options.fs.write");
    else this._write = null;
    if (writev) wantFunction(writev, "options.fs.writev");
    else this._writev = null;
    if (options.autoDestroy) wantFunction(close, "options.fs.close");
    this.flush = options.flush ?? false;
    if (options.flush != null) {
      wantBoolean(this.flush, "options.flush");
      wantFunction(fsync, "options.fs.fsync");
    }
    checkedPlace(this, options);
    Writable.call(this, options);
    if (options.encoding) this.setDefaultEncoding(options.encoding);
  }
  shared(WriteStream, Writable, "WriteStream", "_writableState");

  // Writes `size` bytes: `start(done, position, callback)` those after the first `done`.
  function writeWhole(stream, size, start, callback) {
    const from = stream.pos;
    if (from !== undefined) stream.pos += size;
    let done = 0, tries = 0;
    const end = (error) => {
      if (idle(stream, error)) callback(error);
      else callback(error || fail(Error, "ERR_STREAM_DESTROYED", "Cannot call write after a stream was destroyed"));
    };
    const next = () => {
      start(done, from === undefined ? undefined : from + done, (error, count) => {
        // Something that does not wait, such as a pipe, is full.
        if (error?.code === "EAGAIN") count = 0;
        else if (error) return end(error);
        done += count;
        stream.bytesWritten += count;
        tries = count > 0 ? 0 : tries + 1;
        if (done >= size) end(null);
        else if (stream.destroyed) end();
        else if (tries > TRIES) end(new Error("write failed"));
        else if (count > 0) next();
        else setTimeout(next, tries);
      });
    };
    stream[kBusy] = true;
    next();
  }
  WriteStream.prototype._write = function (data, encoding, callback) {
    writeWhole(this, data.length, (done, position, then) => {
      this[kFs].write(this.fd, data, done, data.length - done, position, then);
    }, callback);
  };
  WriteStream.prototype._writev = function (parts, callback) {
    const chunks = parts.map(({ chunk }) => chunk);
    const size = chunks.reduce((sum, { length }) => sum + length, 0);
    writeWhole(this, size, (done, position, then) => {
      this[kFs].writev(this.fd, done === 0 ? chunks : after(chunks, done), position, then);
    }, callback);
  };
  function after(chunks, done) {
    const left = [];
    for (const chunk of chunks) {
      if (done < chunk.length) left.push(done > 0 ? chunk.subarray(done) : chunk);
      done -= min(done, chunk.length);
    }
    return left;
  }
  WriteStream.prototype._destroy = function (error, callback) {
    whenIdle(this, (failed) => {
      if (!this.flush || this.fd == null) {
        close(this, error || failed, callback);
        return;
      }
      this[kFs].fsync(this.fd, (unsaved) => { close(this, error || failed || unsaved, callback); });
    });
  };
  WriteStream.prototype.close = function (callback) {
    if (callback) {
      if (this.closed) {
        process.nextTick(callback);
        return;
      }
      this.on("close", callback);
    }
    // Without `autoClose` nothing else closes it.
    if (!this.autoClose) this.on("finish", this.destroy);
    this.end();
  };
  WriteStream.prototype.destroySoon = WriteStream.prototype.end;
  addPending(WriteStream);

  return { ReadStream, WriteStream };
})
