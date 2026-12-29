// Node's `fs/promises`, over internal/files.js.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, wantObject } = require("internal/errors");
  const { NONE, acts, steps, later, stepsLater, ...core } = require("internal/files");
  const { constants, isView, placeIn, toAppending, toData, toOptions, unlessAborted } = core;
  const { Buffer } = require("buffer");
  const EventEmitter = require("events");
  const { defineProperty } = Object;

  // A promise of what `start` calls back with.
  const promised = (start) => new Promise((resolve, reject) => {
    start((error, value) => {
      if (error != null) reject(error);
      else resolve(value);
    });
  });
  const act = (function_, ...args) => promised((callback) => { function_(later(callback), ...args); });
  const run = (steps) => promised((callback) => { stepsLater(steps, callback); });

  // ---------- Open files ----------

  const lost = new FinalizationRegistry((fd) => {
    acts.close(later(() => {}), fd);
    process.emitWarning(`Closing file descriptor ${fd} on garbage collection`);
    warnOnce();
  });
  let warned = false;
  function warnOnce() {
    if (warned) return;
    warned = true;
    process.emitWarning(
      "Closing a FileHandle object on garbage collection is deprecated. Please close FileHandle objects explicitly using FileHandle.prototype.close(). In the future, an error will be thrown if a file descriptor is closed during garbage collection.",
      "DeprecationWarning", "DEP0137",
    );
  }

  class FileHandle extends EventEmitter {
    #fd;
    // It is closed once nothing uses it.
    #uses = 1;
    #closing;
    #closed;

    constructor(fd) {
      super();
      this.#fd = fd;
      lost.register(this, fd, this);
    }
    get fd() { return this.#fd; }
    getAsyncId() { return -1; }

    // What `start` promises for the number of the open file, which stays open until then.
    async #use(syscall, start) {
      if (this.#fd === -1) {
        const error = new Error("file closed");
        error.code = "EBADF";
        error.syscall = syscall;
        throw error;
      }
      this.#uses++;
      try {
        return await start(this.#fd);
      } finally {
        this.#uses--;
        if (this.#uses === 0) this.#end().then(this.#closed.resolve, this.#closed.reject);
      }
    }
    #end() {
      const fd = this.#fd;
      this.#fd = -1;
      lost.unregister(this);
      return act(acts.close, fd);
    }

    close() {
      if (this.#fd === -1) return Promise.resolve();
      if (this.#closing) return this.#closing;
      this.#uses--;
      let closing;
      if (this.#uses === 0) {
        closing = this.#end();
      } else {
        this.#closed = Promise.withResolvers();
        closing = this.#closed.promise;
      }
      this.#closing = closing.finally(() => { this.#closing = undefined; });
      this.emit("close");
      return this.#closing;
    }
    async [Symbol.asyncDispose]() { await this.close(); }

    // `{ [count]: how many, [what]: the buffer }`
    #counted(syscall, count, what, buffer, start) {
      return this.#use(syscall, async (fd) => ({ __proto__: null, [count]: await start(fd), [what]: buffer }));
    }
    read(buffer, offset, length, position) {
      return this.#use("read", async (fd) => {
        if (!isView(buffer)) {
          if (buffer != null) wantObject(buffer, "options");
          const options = buffer;
          buffer = options?.buffer ?? Buffer.alloc(16384);
          [offset, length, position] = placeIn(buffer, options);
        } else if (offset !== null && typeof offset === "object") {
          [offset, length, position] = placeIn(buffer, offset);
        }
        length ??= buffer.byteLength - (offset ?? 0);
        const bytesRead = await promised((callback) => {
          if (core.read(later(callback), fd, buffer, offset, length, position) === NONE) callback(null, 0);
        });
        return { __proto__: null, bytesRead, buffer };
      });
    }
    write(buffer, offset, length, position) {
      if (isView(buffer) && offset !== null && typeof offset === "object") [offset, length, position] = placeIn(buffer, offset);
      return this.#counted("write", "bytesWritten", "buffer", buffer, (fd) => (buffer?.byteLength === 0 ? 0 : act(core.write, fd, buffer, offset, length, position)));
    }
    readv(buffers, position) { return this.#counted("readv", "bytesRead", "buffers", buffers, (fd) => run(core.readv(fd, buffers, position))); }
    writev(buffers, position) { return this.#counted("writev", "bytesWritten", "buffers", buffers, (fd) => run(core.writev(fd, buffers, position))); }

    readFile(options) { return this.#use("readFile", (fd) => run(steps.readFile(fd, options))); }
    writeFile(data, options) { return this.#use("writeFile", (fd) => write(fd, data, toOptions(options, core.writing))); }
    appendFile(data, options) { return this.#use("writeFile", (fd) => write(fd, data, toAppending(fd, options))); }

    chmod(mode) { return this.#use("fchmod", (fd) => act(acts.fchmod, fd, mode)); }
    chown(uid, gid) { return this.#use("fchown", (fd) => act(acts.fchown, fd, uid, gid)); }
    datasync() { return this.#use("fdatasync", (fd) => act(acts.fdatasync, fd)); }
    sync() { return this.#use("fsync", (fd) => act(acts.fsync, fd)); }
    stat(options) { return this.#use("fstat", (fd) => act(acts.fstat, fd, options)); }
    truncate(len = 0) { return this.#use("ftruncate", (fd) => act(acts.ftruncate, fd, len)); }
    createReadStream(options) { return new (require("internal/file-streams").ReadStream)(undefined, { ...options, fd: this }); }
    createWriteStream(options) { return new (require("internal/file-streams").WriteStream)(undefined, { ...options, fd: this }); }
    readLines(options) { return require("readline").createInterface({ input: this.createReadStream(options), crlfDelay: Infinity }); }
    utimes(atime, mtime) { return this.#use("futimes", (fd) => act(acts.futimes, fd, atime, mtime)); }
  }
  defineProperty(FileHandle.prototype, core.kHandle, { value: true });
  defineProperty(FileHandle.prototype, "readableWebStream", {
    value: () => { throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "Node's FileHandle.readableWebStream() is not available in bmux js"); },
    writable: true, configurable: true,
  });

  // ---------- Whole files ----------

  // Writes `data` to an open file: also the parts of what is iterable, as they come.
  async function write(fd, data, { encoding, signal, flush }) {
    const parts = typeof data === "string" || isView(data) ? undefined : data?.[Symbol.asyncIterator] ?? data?.[Symbol.iterator];
    const one = (bytes) => run(core.writeAll(fd, bytes, signal));
    if (parts === undefined) {
      await one(toData(data, encoding));
    } else {
      for await (const part of data) {
        unlessAborted(signal);
        if (typeof part !== "string" && !isView(part)) throw invalidType("data", ["string", "Buffer", "TypedArray", "DataView"], part);
        await one(toData(part, encoding));
      }
    }
    if (flush) await act(acts.fsync, fd);
  }
  const isIterable = (data) => data !== null && typeof data === "object" && !isView(data) && (data[Symbol.asyncIterator] !== undefined || data[Symbol.iterator] !== undefined);
  // A path, not the number of an open file.
  const toPath = (path) => {
    if (typeof path === "number") core.toPath(path);
    return path;
  };

  async function readFile(path, options) {
    if (path instanceof FileHandle) return path.readFile(options);
    return run(steps.readFile(toPath(path), options));
  }
  async function writeFile(path, data, options) {
    if (path instanceof FileHandle) return path.writeFile(data, options);
    toPath(path);
    if (!isIterable(data)) return run(steps.writeFile(path, data, options));
    options = toOptions(options, core.writing);
    unlessAborted(options.signal);
    const fd = await act(acts.open, path, options.flag || "w", options.mode);
    try {
      await write(fd, data, options);
    } finally {
      await act(acts.close, fd);
    }
  }
  async function appendFile(path, data, options) {
    if (path instanceof FileHandle) return path.appendFile(data, options);
    return writeFile(path, data, toAppending(path, options));
  }

  const exports = {
    async open(path, flags, mode) { return new FileHandle(await act(acts.open, path, flags, mode)); },
    appendFile, readFile, writeFile,
    async readdir(path, options) { return run(steps.readdir(path, options, true)); },
    realpath: async (path, options) => act(core.nativeRealpath, path, options),
    async lchmod() { throw fail(Error, "ERR_METHOD_NOT_IMPLEMENTED", "The lchmod() method is not implemented"); },
  };
  const add = (name, length, function_) => {
    defineProperty(function_, "name", { value: name, configurable: true });
    defineProperty(function_, "length", { value: length, configurable: true });
    exports[name] = function_;
  };
  add("cp", 3, async (src, dest, options) => run(require("internal/copy").cp(src, dest, options, true)));
  add("glob", 2, async function* (pattern, options) {
    const { Walk } = require("internal/glob");
    const walk = new Walk(pattern, options);
    while (!walk.isOver) yield* await run(walk.next());
  });
  add("opendir", 3, async (path, options) => act(require("internal/directory").opendir, path, options));
  add("mkdtempDisposable", 2, async (prefix, options) => {
    const path = await run(steps.mkdtemp(prefix, options));
    const whole = require("path").resolve(`${path}`);
    const remove = async () => { await run(steps.rm(whole, { recursive: true, force: true })); };
    return { path, remove, async [Symbol.asyncDispose]() { await remove(); } };
  });
  add("watch", 1, async function* (path, options) { yield* require("internal/watching").changes(path, options); });
  defineProperty(exports.watch, "name", { value: "_watch", configurable: true });
  const LENGTHS = {
    access: 1, chmod: 2, chown: 3, copyFile: 3, lchown: 3, link: 2, lstat: 1, lutimes: 3, mkdir: 2, mkdtemp: 2, readlink: 2, rename: 2, rm: 2,
    rmdir: 2, stat: 1, statfs: 1, symlink: 3, truncate: 1, unlink: 1, utimes: 3,
  };
  for (const [name, length] of Object.entries(LENGTHS)) {
    const one = acts[name], several = steps[name];
    const function_ = one ? async (a, b, c) => act(one, a, b, c) : async (a, b, c) => run(several(a, b, c));
    add(name, length, function_);
  }
  defineProperty(exports, "constants", { value: constants, enumerable: true, configurable: true, writable: true });
  return exports;
})
