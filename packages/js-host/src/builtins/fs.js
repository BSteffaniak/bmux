// Node's `fs`: the functions that return when they are done. The host (files.rs) does the work;
// here are Node's arguments, results and errors.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange, wantBoolean, wantInteger, wantNumber, wantObject, wantOneOf } = require("internal/errors");
  const { errors, files } = require("internal/system");
  const { Buffer } = require("buffer");
  const host = natives.files();
  const { defineProperty, assign } = Object;
  const { isArray } = Array;
  const { isView } = ArrayBuffer;
  const { min, max, trunc } = Math;
  const windows = process.platform === "win32";
  const constants = Object.freeze({ __proto__: null, ...files });
  const { O_RDONLY, O_WRONLY, O_RDWR, O_CREAT, O_EXCL, O_TRUNC, O_APPEND, O_SYNC = 0, S_IFMT } = constants;

  // ---------- Errors ----------

  // The exception for `number`, an error of the system, as libuv calls it.
  function systemError(number, syscall, path, dest) {
    const [code, message] = errors.get(number) ?? ["UNKNOWN", "unknown error"];
    let text = `${code}: ${message}, ${syscall}`;
    if (path !== undefined) text += ` '${path}'`;
    if (dest !== undefined) text += ` -> '${dest}'`;
    const error = new Error(text);
    error.errno = number;
    error.code = code;
    error.syscall = syscall;
    if (path !== undefined) error.path = `${path}`;
    if (dest !== undefined) error.dest = `${dest}`;
    return error;
  }
  // What the host returned, unless that is an error.
  function checked(result, syscall, path, dest) {
    if (typeof result === "number" && result < 0) throw systemError(result, syscall, path, dest);
    return result;
  }
  const codeOf = (number) => errors.get(number)?.[0];
  const isMissing = (code) => code === "ENOENT" || code === "ENOTDIR";

  // ---------- Arguments ----------

  function toPath(value, name = "path") {
    if (value !== null && typeof value === "object" && value.href && value.protocol && value.auth === undefined && value.path === undefined) {
      value = require("url").fileURLToPath(value);
    }
    if (typeof value === "string" ? value.includes("\0") : value instanceof Uint8Array && value.includes(0)) {
      throw invalidValue(name, value, "must be a string, Uint8Array, or URL without null bytes");
    }
    if (typeof value !== "string" && !(value instanceof Uint8Array)) throw invalidType(name, ["string", "Buffer", "URL"], value);
    return value;
  }
  const isFd = (value) => typeof value === "number" && value >= 0 && value <= 2147483647 && value === trunc(value);
  function toFd(value) {
    if (typeof value !== "number") throw invalidType("fd", "number", value);
    wantInteger(value, "fd", 0, 2147483647);
    return value;
  }
  function toMode(value, name, otherwise) {
    value ??= otherwise;
    if (typeof value === "string") {
      if (!/^[0-7]+$/.test(value)) throw invalidValue(name, value, "must be a 32-bit unsigned integer or an octal string");
      value = parseInt(value, 8);
    }
    wantInteger(value, name, 0, 4294967295);
    return value;
  }
  const FLAGS = {
    __proto__: null, "r": O_RDONLY, "rs": O_RDONLY | O_SYNC, "r+": O_RDWR, "rs+": O_RDWR | O_SYNC,
    "w": O_TRUNC | O_CREAT | O_WRONLY, "wx": O_TRUNC | O_CREAT | O_WRONLY | O_EXCL, "w+": O_TRUNC | O_CREAT | O_RDWR, "wx+": O_TRUNC | O_CREAT | O_RDWR | O_EXCL,
    "a": O_APPEND | O_CREAT | O_WRONLY, "ax": O_APPEND | O_CREAT | O_WRONLY | O_EXCL, "as": O_APPEND | O_CREAT | O_WRONLY | O_SYNC,
    "a+": O_APPEND | O_CREAT | O_RDWR, "ax+": O_APPEND | O_CREAT | O_RDWR | O_EXCL, "as+": O_APPEND | O_CREAT | O_RDWR | O_SYNC,
  };
  for (const [name, other] of [["rs", "sr"], ["rs+", "sr+"], ["wx", "xw"], ["wx+", "xw+"], ["ax", "xa"], ["ax+", "xa+"], ["as", "sa"], ["as+", "sa+"]]) FLAGS[other] = FLAGS[name];
  function toFlags(value, name = "flags") {
    if (typeof value === "number") {
      wantInteger(value, name, -2147483648, 2147483647);
      return value;
    }
    if (value == null) return O_RDONLY;
    const flags = typeof value === "string" ? FLAGS[value] : undefined;
    if (flags === undefined) throw invalidValue("flags", value);
    return flags;
  }

  function wantEncoding(encoding) {
    if (encoding && encoding !== "buffer" && !Buffer.isEncoding(encoding)) throw invalidValue("encoding", encoding, "is invalid encoding");
  }
  // Options, or an encoding in their place.
  function toOptions(options, defaults) {
    if (options == null || typeof options === "function") return defaults;
    if (typeof options === "string") options = { ...defaults, encoding: options };
    else if (typeof options !== "object") throw invalidType("options", ["string", "Object"], options);
    wantEncoding(options.encoding);
    if (options.signal !== undefined) require("internal/errors").wantSignal(options.signal, "options.signal");
    return options;
  }

  // A name the host gave, which is bytes if they are no text, in the encoding that was asked for.
  function named(name, encoding) {
    if (!encoding || encoding === "utf8" || encoding === "utf-8") return typeof name === "string" ? name : Buffer.from(name).toString();
    const bytes = Buffer.from(name);
    return encoding === "buffer" ? bytes : bytes.toString(encoding);
  }
  const bytesOf = (view) => (view instanceof Uint8Array ? view : new Uint8Array(view.buffer, view.byteOffset, view.byteLength));
  function toData(data, encoding) {
    if (typeof data === "string") return Buffer.from(data, encoding || "utf8");
    if (!isView(data)) throw invalidType("data", ["string", "Buffer", "TypedArray", "DataView"], data);
    return bytesOf(data);
  }

  // ---------- Stats ----------

  const NUMBERS = ["dev", "mode", "nlink", "uid", "gid", "rdev", "blksize", "ino", "size", "blocks"];
  const TIMES = ["atime", "mtime", "ctime", "birthtime"];
  const KINDS = [
    ["isDirectory", "S_IFDIR", "UV_DIRENT_DIR"], ["isFile", "S_IFREG", "UV_DIRENT_FILE"], ["isBlockDevice", "S_IFBLK", "UV_DIRENT_BLOCK"],
    ["isCharacterDevice", "S_IFCHR", "UV_DIRENT_CHAR"], ["isSymbolicLink", "S_IFLNK", "UV_DIRENT_LINK"], ["isFIFO", "S_IFIFO", "UV_DIRENT_FIFO"],
    ["isSocket", "S_IFSOCK", "UV_DIRENT_SOCKET"],
  ];
  function addMethods(prototype, make) {
    for (const [name, mode, type] of KINDS) {
      defineProperty(prototype, name, { value: { [name]() { return make(this, constants[mode], constants[type]); } }[name], writable: true, configurable: true });
    }
  }
  function StatsBase() {}
  addMethods(StatsBase.prototype, (stats, mode) => stats._checkModeProperty(mode));
  function addTimes(Class) {
    Class.prototype = Object.create(StatsBase.prototype, { constructor: { value: Class, writable: true, configurable: true } });
    // Dates are made when somebody looks.
    for (const name of TIMES) {
      const set = function (value) { defineProperty(this, name, { value, enumerable: true, writable: true, configurable: true }); };
      const get = function () {
        const date = new Date(Math.round(Number(this[`${name}Ms`])));
        set.call(this, date);
        return date;
      };
      defineProperty(Class.prototype, name, { get, set, enumerable: true, configurable: true });
    }
    defineProperty(Class.prototype, "_checkModeProperty", { value: check[Class.name], writable: true, configurable: true });
  }
  const check = {
    Stats: { _checkModeProperty(kind) { return kind !== undefined && (this.mode & S_IFMT) === kind; } }._checkModeProperty,
    BigIntStats: { _checkModeProperty(kind) { return kind !== undefined && (this.mode & BigInt(S_IFMT)) === BigInt(kind); } }._checkModeProperty,
  };
  function Stats(dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks, atimeMs, mtimeMs, ctimeMs, birthtimeMs) {
    this.dev = dev;
    this.mode = mode;
    this.nlink = nlink;
    this.uid = uid;
    this.gid = gid;
    this.rdev = rdev;
    this.blksize = blksize;
    this.ino = ino;
    this.size = size;
    this.blocks = blocks;
    this.atimeMs = atimeMs;
    this.mtimeMs = mtimeMs;
    this.ctimeMs = ctimeMs;
    this.birthtimeMs = birthtimeMs;
  }
  addTimes(Stats);
  function BigIntStats(numbers) {
    for (let i = 0; i < NUMBERS.length; i++) this[NUMBERS[i]] = BigInt(numbers[i]);
    const times = TIMES.map((_, i) => BigInt(numbers[10 + 2 * i]) * 1000000000n + BigInt(numbers[11 + 2 * i]));
    TIMES.forEach((name, i) => { this[`${name}Ms`] = times[i] / 1000000n; });
    TIMES.forEach((name, i) => { this[`${name}Ns`] = times[i]; });
  }
  addTimes(BigIntStats);
  function toStats(numbers, exact) {
    if (exact) return new BigIntStats(numbers);
    const time = (at) => numbers[at] * 1000 + numbers[at + 1] / 1000000;
    return new Stats(...numbers.slice(0, 10), time(10), time(12), time(14), time(16));
  }
  function StatFs(numbers) {
    [this.type, this.bsize, this.blocks, this.bfree, this.bavail, this.files, this.ffree] = numbers;
  }

  function stat(syscall, itself) {
    return function (path, options = { bigint: false, throwIfNoEntry: true }) {
      path = toPath(path);
      const { bigint } = options;
      const found = host.stat(path, itself, !!bigint);
      if (found < 0 && options.throwIfNoEntry === false && isMissing(codeOf(found))) return undefined;
      return toStats(checked(found, syscall, path), bigint);
    };
  }
  const statSync = stat("stat", false), lstatSync = stat("lstat", true);
  function fstatSync(fd, options = { bigint: false }) {
    fd = toFd(fd);
    return toStats(checked(host.openStat(fd, !!options.bigint), "fstat"), options.bigint);
  }
  function statfsSync(path, options = { bigint: false }) {
    path = toPath(path);
    const numbers = checked(host.space(path, !!options.bigint), "statfs", path);
    return new StatFs(options.bigint ? numbers.map(BigInt) : numbers);
  }

  // ---------- Directories ----------

  const kType = Symbol("type");
  class Dirent {
    constructor(name, type, path) {
      this.name = name;
      this.parentPath = path;
      this[kType] = type;
    }
  }
  addMethods(Dirent.prototype, (entry, mode, type) => entry[kType] === type);

  function readdirSync(path, options) {
    options = toOptions(options, {});
    path = toPath(path);
    const { encoding, recursive, withFileTypes } = options;
    if (recursive != null) wantBoolean(recursive, "options.recursive");
    if (recursive && typeof path !== "string") throw invalidType("path", "string", path);
    const { join, relative } = require("path");
    const found = [], waiting = [path];
    for (let i = 0; i < waiting.length; i++) {
      const directory = waiting[i];
      const list = checked(host.list(directory), "scandir", directory);
      for (let j = 0; j < list.length; j += 2) {
        const name = list[j], type = list[j + 1];
        if (withFileTypes) found.push(new Dirent(named(name, encoding), type, directory));
        if (!recursive) {
          if (!withFileTypes) found.push(named(name, encoding));
          continue;
        }
        const whole = join(directory, named(name));
        if (!withFileTypes) found.push(named(relative(path, whole), encoding));
        // Links to directories count, as in Node.
        if (type === constants.UV_DIRENT_DIR || (type === constants.UV_DIRENT_LINK && host.isDirectory(whole))) waiting.push(whole);
      }
    }
    return found;
  }

  function mkdirSync(path, options) {
    let mode = 0o777, recursive = false;
    if (typeof options === "number" || typeof options === "string") mode = toMode(options, "mode");
    else if (options) {
      if (options.recursive !== undefined) wantBoolean(recursive = options.recursive, "options.recursive");
      if (options.mode !== undefined) mode = toMode(options.mode, "options.mode");
    }
    path = toPath(path);
    const made = checked(recursive ? host.makeDirectories(path, mode) : host.makeDirectory(path, mode), "mkdir", path);
    return made === undefined ? undefined : named(made);
  }

  const LETTERS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
  function mkdtempSync(prefix, options) {
    options = toOptions(options, {});
    prefix = toPath(prefix, "prefix");
    const start = Buffer.from(prefix);
    for (let tries = 100; ; tries--) {
      let end = "";
      for (let i = 0; i < 6; i++) end += LETTERS[trunc(Math.random() * LETTERS.length)];
      const path = typeof prefix === "string" ? prefix + end : Buffer.concat([start, Buffer.from(end)]);
      const made = host.makeDirectory(path, 0o700);
      if (made === undefined) return named(path, options.encoding);
      if (codeOf(made) !== "EEXIST" || tries === 0) throw systemError(made, "mkdtemp", `${prefix}XXXXXX`);
    }
  }

  const RETRIED = new Set(["EBUSY", "EMFILE", "ENFILE", "ENOTEMPTY", "EPERM"]);
  function removeAll(path, { maxRetries, retryDelay }, syscall) {
    for (let tries = 1; ; tries++) {
      const done = host.removeAll(path);
      if (done === undefined) return;
      if (tries > maxRetries || !RETRIED.has(codeOf(done))) {
        // Another program was faster.
        if (codeOf(done) === "ENOENT") return;
        throw systemError(done, syscall, path);
      }
      host.pause(tries * retryDelay);
    }
  }
  function toRemoval(options, defaults) {
    if (options === undefined) return defaults;
    wantObject(options, "options");
    options = { ...defaults, ...options };
    if ("force" in defaults) wantBoolean(options.force, "options.force");
    wantBoolean(options.recursive, "options.recursive");
    wantInteger(options.retryDelay, "options.retryDelay", 0, 2147483647);
    wantInteger(options.maxRetries, "options.maxRetries", 0, 4294967295);
    return options;
  }
  function rmSync(path, options) {
    path = toPath(path);
    options = toRemoval(options, { recursive: false, force: false, retryDelay: 100, maxRetries: 0 });
    const found = host.stat(path, true, false);
    if (found < 0) {
      if (options.force && codeOf(found) === "ENOENT") return;
      throw systemError(found, "lstat", path);
    }
    if ((found[1] & S_IFMT) === constants.S_IFDIR && !options.recursive) {
      const info = { code: "EISDIR", message: "is a directory", path, syscall: "rm", errno: 21 };
      const error = fail(Error, "ERR_FS_EISDIR", `Path is a directory: rm returned EISDIR (is a directory) ${path}`);
      error.name = "SystemError";
      throw assign(error, { info, errno: 21, syscall: "rm", path });
    }
    removeAll(path, options, "rm");
  }
  function rmdirSync(path, options) {
    path = toPath(path);
    if (options?.recursive) {
      options = toRemoval(options, { recursive: false, retryDelay: 100, maxRetries: 0 });
      const found = checked(host.stat(path, true, false), "lstat", path);
      if ((found[1] & S_IFMT) === constants.S_IFDIR) return removeAll(path, options, "rmdir");
    } else if (options !== undefined) {
      toRemoval(options, { recursive: false, retryDelay: 100, maxRetries: 0 });
    }
    checked(host.removeDirectory(path), "rmdir", path);
  }

  // ---------- Names ----------

  function accessSync(path, mode) {
    path = toPath(path);
    mode = toBits(mode, constants.F_OK);
    checked(host.access(path, mode), "access", path);
  }
  // A mode of `access` or `copyFile`.
  function toBits(mode, otherwise) {
    mode ??= otherwise;
    if (typeof mode !== "number") throw invalidType("mode", "integer", mode);
    if (!(mode >= 0 && mode <= 7 && mode === trunc(mode))) throw fail(RangeError, "ERR_OUT_OF_RANGE", "mode is out of range: >= 0 && <= 7");
    return mode;
  }
  function existsSync(path) {
    try {
      path = toPath(path);
    } catch {
      return false;
    }
    return host.access(path, constants.F_OK) === undefined;
  }
  function copyFileSync(src, dest, mode) {
    src = toPath(src, "src");
    dest = toPath(dest, "dest");
    mode = toBits(mode, 0);
    const { COPYFILE_EXCL, COPYFILE_FICLONE_FORCE } = constants;
    checked(host.copy(src, dest, (mode & COPYFILE_EXCL) !== 0, (mode & COPYFILE_FICLONE_FORCE) !== 0), "copyfile", src, dest);
  }
  function linkSync(existingPath, newPath) {
    existingPath = toPath(existingPath, "existingPath");
    newPath = toPath(newPath, "newPath");
    checked(host.link(existingPath, newPath), "link", existingPath, newPath);
  }
  function symlinkSync(target, path, type) {
    wantOneOf(type, "type", ["dir", "file", "junction", null, undefined]);
    target = toPath(target, "target");
    path = toPath(path);
    let toDirectory = type === "dir" || type === "junction";
    if (windows) {
      const { resolve } = require("path");
      if (type == null) toDirectory = host.isDirectory(resolve(`${path}`, "..", `${target}`));
      if (type === "junction") target = resolve(`${path}`, "..", `${target}`);
    }
    checked(host.symbolicLink(target, path, toDirectory), "symlink", target, path);
  }
  function readlinkSync(path, options) {
    options = toOptions(options, {});
    path = toPath(path);
    return named(checked(host.readLink(path), "readlink", path), options.encoding);
  }
  function renameSync(oldPath, newPath) {
    oldPath = toPath(oldPath, "oldPath");
    newPath = toPath(newPath, "newPath");
    checked(host.rename(oldPath, newPath), "rename", oldPath, newPath);
  }
  function unlinkSync(path) {
    path = toPath(path);
    checked(host.removeFile(path), "unlink", path);
  }
  function realpathSync(path, options) {
    options = toOptions(options, {});
    path = require("path").resolve(`${toPath(path)}`);
    const real = host.realPath(path);
    if (!(real < 0)) return named(real, options.encoding);
    // Node goes from the root down, and its error is for the part where that ends.
    const { root } = require("path").parse(path);
    for (let end = root.length; end < path.length;) {
      const next = path.slice(end).search(windows ? /[\\/]/ : /\//);
      const part = next < 0 ? path : path.slice(0, end + next);
      const found = checked(host.stat(part, true, false), "lstat", part);
      if ((found[1] & S_IFMT) === constants.S_IFLNK) checked(host.stat(part, false, false), "stat", part);
      end = part.length + 1;
    }
    throw systemError(real, "lstat", path);
  }
  defineProperty(realpathSync, "native", {
    value(path, options) {
      options = toOptions(options, {});
      path = toPath(path);
      return named(checked(host.realPath(path === "" ? "." : path), "realpath", path), options.encoding);
    },
    writable: true, enumerable: true, configurable: true,
  });

  // ---------- Rights, owners and times ----------

  // `on` is a path or a number; `itself` is for links.
  function setRights(on, itself, mode, syscall) {
    checked(host.setRights(on, itself, mode), syscall, typeof on === "number" ? undefined : on);
  }
  function chmodSync(path, mode) {
    path = toPath(path);
    setRights(path, false, toMode(mode, "mode"), "chmod");
  }
  function fchmodSync(fd, mode) {
    setRights(toFd(fd), false, toMode(mode, "mode"), "fchmod");
  }
  function setOwner(on, itself, uid, gid, syscall) {
    wantInteger(uid, "uid", -1, 4294967295);
    wantInteger(gid, "gid", -1, 4294967295);
    checked(host.setOwner(on, itself, uid, gid), syscall, typeof on === "number" ? undefined : on);
  }
  function chownSync(path, uid, gid) { setOwner(toPath(path), false, uid, gid, "chown"); }
  function lchownSync(path, uid, gid) { setOwner(toPath(path), true, uid, gid, "lchown"); }
  function fchownSync(fd, uid, gid) { setOwner(toFd(fd), false, uid, gid, "fchown"); }

  // Seconds since 1970.
  function toUnixTimestamp(time, name = "time") {
    if (typeof time === "string" && +time == time) return +time;
    if (Number.isFinite(time)) return time < 0 ? Date.now() / 1000 : time;
    if (natives.typeOf(time) === "Date") return time.getTime() / 1000;
    throw invalidType(name, ["Date", "Time in seconds"], time);
  }
  function setTimes(on, itself, atime, mtime, syscall) {
    checked(host.setTimes(on, itself, toUnixTimestamp(atime), toUnixTimestamp(mtime)), syscall, typeof on === "number" ? undefined : on);
  }
  function utimesSync(path, atime, mtime) { setTimes(toPath(path), false, atime, mtime, "utime"); }
  function lutimesSync(path, atime, mtime) { setTimes(toPath(path), true, atime, mtime, "lutime"); }
  function futimesSync(fd, atime, mtime) { setTimes(toFd(fd), false, atime, mtime, "futime"); }

  // ---------- Open files ----------

  function openSync(path, flags, mode) {
    path = toPath(path);
    return checked(host.open(path, toFlags(flags), toMode(mode, "mode", 0o666)), "open", path);
  }
  function closeSync(fd) { checked(host.close(toFd(fd)), "close"); }
  function fsyncSync(fd) { checked(host.sync(toFd(fd), false), "fsync"); }
  function fdatasyncSync(fd) { checked(host.sync(toFd(fd), true), "fdatasync"); }
  function ftruncateSync(fd, len = 0) {
    fd = toFd(fd);
    wantInteger(len, "len");
    checked(host.cut(fd, max(0, len)), "ftruncate");
  }
  function truncateSync(path, len) {
    len ??= 0;
    const fd = openSync(path, "r+");
    try {
      ftruncateSync(fd, len);
    } finally {
      closeSync(fd);
    }
  }

  // Where to read or write; -1 is where the file stands.
  function toPosition(position, length) {
    if (position == null) return -1;
    if (typeof position === "bigint") {
      const last = 2n ** 63n - 1n - BigInt(length);
      if (position < -1n || position > last) throw outOfRange("position", `>= -1 && <= ${last}`, position);
      return Number(position);
    }
    if (typeof position !== "number") throw invalidType("position", ["bigint", "integer"], position);
    wantInteger(position, "position", -1);
    return position;
  }
  function wantView(buffer) {
    if (!isView(buffer)) throw invalidType("buffer", ["Buffer", "TypedArray", "DataView"], buffer);
  }
  function readSync(fd, buffer, offsetOrOptions, length, position) {
    fd = toFd(fd);
    wantView(buffer);
    let offset = offsetOrOptions;
    if (arguments.length <= 3 || (offset !== null && typeof offset === "object")) {
      if (offsetOrOptions != null) wantObject(offsetOrOptions, "options");
      ({ offset = 0, length = buffer.byteLength - offset, position = null } = offsetOrOptions ?? {});
    }
    if (offset === undefined || offset === null) offset = 0;
    else wantInteger(offset, "offset", 0);
    length |= 0;
    if (length === 0) return 0;
    if (buffer.byteLength === 0) throw invalidValue("buffer", buffer, "is empty and cannot be written");
    if (length < 0) throw outOfRange("length", ">= 0", length);
    if (offset + length > buffer.byteLength) throw outOfRange("length", `<= ${buffer.byteLength - offset}`, length);
    return checked(host.read(fd, bytesOf(buffer), offset, length, toPosition(position, length)), "read");
  }
  function writeSync(fd, buffer, offsetOrOptions, length, position) {
    fd = toFd(fd);
    let written, offset = offsetOrOptions;
    if (isView(buffer)) {
      if (position === undefined) position = null;
      if (offset !== null && typeof offset === "object") ({ offset = 0, length = buffer.byteLength - offset, position = null } = offsetOrOptions);
      if (offset == null) offset = 0;
      else wantInteger(offset, "offset", 0);
      if (typeof length !== "number") length = buffer.byteLength - offset;
      if (offset > buffer.byteLength) throw outOfRange("offset", `<= ${buffer.byteLength}`, offset);
      if (length > buffer.byteLength - offset) throw outOfRange("length", `<= ${buffer.byteLength - offset}`, length);
      wantNumber(length, "length", 0);
      written = host.write(fd, bytesOf(buffer), offset, length, typeof position === "number" ? position : -1);
    } else {
      if (typeof buffer !== "string") throw invalidType("buffer", ["string", "Buffer", "TypedArray", "DataView"], buffer);
      // `(fd, text, position, encoding)`
      const bytes = Buffer.from(buffer, Buffer.isEncoding(length) ? length : "utf8");
      written = host.write(fd, bytes, 0, bytes.length, typeof offset === "number" ? offset : -1);
    }
    return checked(written, "write");
  }
  function wantViews(buffers) {
    if (!isArray(buffers) || !buffers.every(isView)) throw invalidType("buffers", "ArrayBufferView[]", buffers);
  }
  // One after the other: a short one ends it.
  function each(act, syscall) {
    return function (fd, buffers, position) {
      fd = toFd(fd);
      wantViews(buffers);
      let place = typeof position === "number" ? position : -1, total = 0;
      for (const buffer of buffers) {
        const count = act(fd, bytesOf(buffer), 0, buffer.byteLength, place);
        if (count < 0 && total > 0) break;
        total += checked(count, syscall);
        if (place >= 0) place += count;
        if (count < buffer.byteLength) break;
      }
      return total;
    };
  }
  const readvSync = each(host.read, "read"), writevSync = each(host.write, "write");

  // ---------- Whole files ----------

  const CHUNK = 65536, MAX_FILE = 2 ** 31 - 1;
  // All that is left in an open file.
  function readAll(fd) {
    const found = checked(host.openStat(fd, false), "fstat");
    const size = (found[1] & S_IFMT) === constants.S_IFREG ? found[8] : 0;
    if (size > MAX_FILE) throw tooLarge(size);
    // One byte more finds the end without another buffer.
    let bytes = Buffer.allocUnsafeSlow(size > 0 ? min(size + 1, MAX_FILE) : CHUNK), length = 0;
    for (;;) {
      const count = checked(host.read(fd, bytes, length, bytes.length - length, -1), "read");
      if (count === 0) break;
      length += count;
      if (length < bytes.length) continue;
      if (length >= MAX_FILE) throw tooLarge(length);
      const longer = Buffer.allocUnsafeSlow(min(2 * length, MAX_FILE));
      bytes.copy(longer);
      bytes = longer;
    }
    return bytes.subarray(0, length);
  }
  const tooLarge = (size) => fail(RangeError, "ERR_FS_FILE_TOO_LARGE", `File size (${size}) is greater than 2 GiB`);
  function readFileSync(path, options) {
    options = toOptions(options, { flag: "r" });
    const own = !isFd(path);
    const fd = own ? openSync(path, options.flag, 0o666) : path;
    let bytes;
    try {
      bytes = readAll(fd);
    } finally {
      if (own) closeSync(fd);
    }
    return options.encoding && options.encoding !== "buffer" ? bytes.toString(options.encoding) : bytes;
  }

  function writeAll(fd, bytes) {
    for (let done = 0; done < bytes.byteLength;) done += checked(host.write(fd, bytes, done, bytes.byteLength - done, -1), "write");
  }
  function writeFileSync(path, data, options) {
    options = toOptions(options, { encoding: "utf8", mode: 0o666, flag: "w", flush: false });
    const flush = options.flush ?? false;
    wantBoolean(flush, "options.flush");
    const bytes = toData(data, options.encoding);
    const own = !isFd(path);
    const fd = own ? openSync(path, options.flag || "w", options.mode) : path;
    try {
      writeAll(fd, bytes);
      if (flush) fsyncSync(fd);
    } finally {
      if (own) closeSync(fd);
    }
  }
  function appendFileSync(path, data, options) {
    options = toOptions(options, { encoding: "utf8", mode: 0o666, flag: "a" });
    writeFileSync(path, data, { ...options, flag: !options.flag || isFd(path) ? "a" : options.flag });
  }

  const exports = {
    appendFileSync, accessSync, chownSync, chmodSync, closeSync, copyFileSync, existsSync, fchownSync, fchmodSync, fdatasyncSync, fstatSync, fsyncSync,
    ftruncateSync, futimesSync, lchownSync, lchmod: undefined, lchmodSync: undefined, linkSync, lstatSync, lutimesSync, mkdirSync, mkdtempSync, openSync, readdirSync, readSync,
    readvSync, readFileSync, readlinkSync, realpathSync, renameSync, rmSync, rmdirSync, statSync, statfsSync, symlinkSync, truncateSync, unlinkSync, utimesSync,
    writeFileSync, writeSync, writevSync, Dirent, Stats, _toUnixTimestamp: toUnixTimestamp,
  };
  defineProperty(exports, "constants", { value: { __proto__: null, ...files }, enumerable: true });
  for (const name of ["F_OK", "R_OK", "W_OK", "X_OK"]) defineProperty(exports, name, { value: constants[name] });
  return exports;
})
