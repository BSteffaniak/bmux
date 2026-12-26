// What `fs` and `fs/promises` do, with Node's arguments, results and errors. The host (files.rs)
// does the work.
//
// Each operation is here once, for all its forms. One that needs a single act of the host gets
// `how`: `now` does that act and returns the result, `later(callback)` lets the host do it
// meanwhile. One that needs more is a generator that yields the acts; `stepsNow` and
// `stepsLater` run it. Arguments are checked before the first act, so that throws at once.
(function (natives, require, process) {
  "use strict";
  const { aborted, fail, invalidType, invalidValue, outOfRange, wantBoolean, wantFunction, wantInteger, wantNumber, wantObject, wantOneOf } = require("internal/errors");
  const { errors, files } = require("internal/system");
  const { Buffer } = require("buffer");
  const host = natives.files();
  const { later: started } = host;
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
    // One by one: taking an array apart goes through its iterator.
    const n = numbers;
    return new Stats(n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7], n[8], n[9], n[10], n[11], n[12], n[13]);
  }
  function StatFs(numbers) {
    [this.type, this.bsize, this.blocks, this.bfree, this.bavail, this.files, this.ffree] = numbers;
  }

  // ---------- Now or later ----------

  const now = (finish, act, a, b, c, d, e) => finish(host[act](a, b, c, d, e));

  // Calls `callback(error)` or `callback(null, result)`, from the event loop.
  function later(callback) {
    const how = (finish, act, a, b, c, d, e) => {
      wantFunction(callback, "cb");
      started[act]((error, found) => {
        let result;
        if (error === undefined) {
          try { result = finish(found); } catch (thrown) { error = thrown; }
        }
        tell(callback, error, result);
      }, a, b, c, d, e);
    };
    how.callback = callback;
    return how;
  }
  function tell(callback, error, result) {
    if (error !== undefined) callback(error);
    else if (result === undefined) callback(null);
    else callback(null, result);
  }

  function stepsNow(steps) {
    let step = steps.next();
    while (!step.done) {
      const [act, a, b, c, d, e] = step.value;
      let found, error;
      try { found = host[act](a, b, c, d, e); } catch (thrown) { error = thrown; }
      step = error === undefined ? steps.next(found) : steps.throw(error);
    }
    return step.value;
  }
  function stepsLater(steps, callback) {
    function go(error, found) {
      let step;
      try {
        step = error === undefined ? steps.next(found) : steps.throw(error);
      } catch (thrown) {
        error = thrown;
      }
      if (step === undefined) callback(error);
      else if (step.done) tell(callback, undefined, step.value);
      else follow(step.value);
    }
    function follow([act, a, b, c, d, e]) {
      if (act === "pause") setTimeout(() => go(), a);
      // For a promise of the program's.
      else if (act === "wait") Promise.resolve(a).then((value) => { process.nextTick(go, undefined, value); }, (error) => { process.nextTick(go, error); });
      else started[act](go, a, b, c, d, e);
    }
    let first;
    try {
      first = steps.next();
    } catch (error) {
      if (error?.code !== "ABORT_ERR") throw error;
      callback(error);
      return;
    }
    wantFunction(callback, "cb");
    if (first.done) process.nextTick(tell, callback, undefined, first.value);
    else follow(first.value);
  }
  const found = (syscall, path, dest) => (result) => { checked(result, syscall, path, dest); };

  function statOf(syscall, itself) {
    return function (how, path, options = { bigint: false, throwIfNoEntry: true }) {
      path = toPath(path);
      const { bigint } = options;
      return how((found) => {
        if (found < 0 && options.throwIfNoEntry === false && isMissing(codeOf(found))) return undefined;
        return toStats(checked(found, syscall, path), bigint);
      }, "stat", path, itself, !!bigint);
    };
  }
  const stat = statOf("stat", false), lstat = statOf("lstat", true);
  function fstat(how, fd, options = { bigint: false }) {
    const { bigint } = options;
    return how((found) => toStats(checked(found, "fstat"), bigint), "openStat", toFd(fd), !!bigint);
  }
  function statfs(how, path, options = { bigint: false }) {
    path = toPath(path);
    const { bigint } = options;
    return how((found) => {
      checked(found, "statfs", path);
      return new StatFs(bigint ? found.map(BigInt) : found);
    }, "space", path, !!bigint);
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

  const typeOfMode = (mode) => constants[KINDS.find(([, kind]) => constants[kind] === (mode & S_IFMT))?.[2] ?? "UV_DIRENT_UNKNOWN"];

  // Whether a path leads to a directory, if one may know.
  function* isDirectory(path) {
    try {
      const found = yield ["stat", path, false, false];
      return !(found < 0) && (found[1] & S_IFMT) === constants.S_IFDIR;
    } catch {
      return false;
    }
  }

  // With `lastFirst` the directories found last come first, as with Node's promises.
  function* readdir(path, options, lastFirst = false) {
    options = toOptions(options, {});
    path = toPath(path);
    const { encoding, recursive, withFileTypes } = options;
    if (recursive != null) wantBoolean(recursive, "options.recursive");
    if (recursive && typeof path !== "string") throw invalidType("path", "string", path);
    const { join, relative } = require("path");
    const found = [], waiting = [path];
    for (let i = 0; i < waiting.length;) {
      const directory = lastFirst ? waiting.pop() : waiting[i++];
      const list = checked(yield ["list", directory], "scandir", directory);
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
        if (type === constants.UV_DIRENT_DIR || (type === constants.UV_DIRENT_LINK && (yield* isDirectory(whole)))) waiting.push(whole);
      }
    }
    return found;
  }

  function mkdir(how, path, options) {
    let mode = 0o777, recursive = false;
    if (typeof options === "number" || typeof options === "string") mode = toMode(options, "mode");
    else if (options) {
      if (options.recursive !== undefined) wantBoolean(recursive = options.recursive, "options.recursive");
      if (options.mode !== undefined) mode = toMode(options.mode, "options.mode");
    }
    path = toPath(path);
    return how((made) => (checked(made, "mkdir", path) === undefined ? undefined : named(made)), recursive ? "makeDirectories" : "makeDirectory", path, mode);
  }

  const LETTERS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
  function* mkdtemp(prefix, options) {
    options = toOptions(options, {});
    prefix = toPath(prefix, "prefix");
    const start = Buffer.from(prefix);
    for (let tries = 100; ; tries--) {
      let end = "";
      for (let i = 0; i < 6; i++) end += LETTERS[trunc(Math.random() * LETTERS.length)];
      const path = typeof prefix === "string" ? prefix + end : Buffer.concat([start, Buffer.from(end)]);
      const made = yield ["makeDirectory", path, 0o700];
      if (made === undefined) return named(path, options.encoding);
      if (codeOf(made) !== "EEXIST" || tries === 0) throw systemError(made, "mkdtemp", `${prefix}XXXXXX`);
    }
  }

  const RETRIED = new Set(["EBUSY", "EMFILE", "ENFILE", "ENOTEMPTY", "EPERM"]);
  function* removeAll(path, { maxRetries, retryDelay }, syscall) {
    for (let tries = 1; ; tries++) {
      const done = yield ["removeAll", path];
      if (done === undefined) return;
      if (tries > maxRetries || !RETRIED.has(codeOf(done))) {
        // Another program was faster.
        if (codeOf(done) === "ENOENT") return;
        throw systemError(done, syscall, path);
      }
      yield ["pause", tries * retryDelay];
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
  function* rm(path, options) {
    path = toPath(path);
    options = toRemoval(options, { recursive: false, force: false, retryDelay: 100, maxRetries: 0 });
    const found = yield ["stat", path, true, false];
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
    yield* removeAll(path, options, "rm");
  }
  function* rmdir(path, options) {
    path = toPath(path);
    if (options?.recursive) {
      options = toRemoval(options, { recursive: false, retryDelay: 100, maxRetries: 0 });
      const found = checked(yield ["stat", path, true, false], "lstat", path);
      if ((found[1] & S_IFMT) === constants.S_IFDIR) return yield* removeAll(path, options, "rmdir");
    } else if (options !== undefined) {
      toRemoval(options, { recursive: false, retryDelay: 100, maxRetries: 0 });
    }
    checked(yield ["removeDirectory", path], "rmdir", path);
  }

  // ---------- Names ----------

  function access(how, path, mode) {
    path = toPath(path);
    return how(found("access", path), "access", path, toBits(mode, constants.F_OK));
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
  function exists(path, callback) {
    wantFunction(callback, "cb");
    try {
      path = toPath(path);
    } catch {
      callback(false);
      return;
    }
    started.access((error, found) => { callback(error === undefined && found === undefined); }, path, constants.F_OK);
  }
  function copyFile(how, src, dest, mode) {
    src = toPath(src, "src");
    dest = toPath(dest, "dest");
    mode = toBits(mode, 0);
    const { COPYFILE_EXCL, COPYFILE_FICLONE_FORCE } = constants;
    return how(found("copyfile", src, dest), "copy", src, dest, (mode & COPYFILE_EXCL) !== 0, (mode & COPYFILE_FICLONE_FORCE) !== 0);
  }
  function link(how, existingPath, newPath) {
    existingPath = toPath(existingPath, "existingPath");
    newPath = toPath(newPath, "newPath");
    return how(found("link", existingPath, newPath), "link", existingPath, newPath);
  }
  function* symlink(target, path, type) {
    wantOneOf(type, "type", ["dir", "file", "junction", null, undefined]);
    target = toPath(target, "target");
    path = toPath(path);
    let toDirectory = type === "dir" || type === "junction";
    if (windows) {
      const { resolve } = require("path");
      if (type == null) toDirectory = yield* isDirectory(resolve(`${path}`, "..", `${target}`));
      if (type === "junction") target = resolve(`${path}`, "..", `${target}`);
    }
    checked(yield ["symbolicLink", target, path, toDirectory], "symlink", target, path);
  }
  function readlink(how, path, options) {
    const { encoding } = toOptions(options, {});
    path = toPath(path);
    return how((name) => named(checked(name, "readlink", path), encoding), "readLink", path);
  }
  function rename(how, oldPath, newPath) {
    oldPath = toPath(oldPath, "oldPath");
    newPath = toPath(newPath, "newPath");
    return how(found("rename", oldPath, newPath), "rename", oldPath, newPath);
  }
  function unlink(how, path) {
    path = toPath(path);
    return how(found("unlink", path), "removeFile", path);
  }
  function* realpath(path, options) {
    options = toOptions(options, {});
    // Unlike elsewhere, whatever is no path is made a string.
    path = toPath(path instanceof Uint8Array || path?.href ? path : `${path}`);
    path = require("path").resolve(`${path}`);
    const real = yield ["realPath", path];
    if (!(real < 0)) return named(real, options.encoding);
    // Node goes from the root down, and its error is for the part where that ends.
    const { root } = require("path").parse(path);
    for (let end = root.length; end < path.length;) {
      const next = path.slice(end).search(windows ? /[\\/]/ : /\//);
      const part = next < 0 ? path : path.slice(0, end + next);
      const found = checked(yield ["stat", part, true, false], "lstat", part);
      if ((found[1] & S_IFMT) === constants.S_IFLNK) checked(yield ["stat", part, false, false], "stat", part);
      end = part.length + 1;
    }
    throw systemError(real, "lstat", path);
  }
  function nativeRealpath(how, path, options) {
    const { encoding } = toOptions(options, {});
    path = toPath(path);
    return how((name) => named(checked(name, "realpath", path), encoding), "realPath", path === "" ? "." : path);
  }

  // ---------- Rights, owners and times ----------

  // Checks what it acts on, a path before the other arguments and a number after them and the
  // callback.
  function changing(act, syscall, itself, to, check) {
    return function (how, on, ...values) {
      if (to === toPath) on = to(on);
      const [a, b] = check(...values);
      if (to === toFd) {
        if ("callback" in how) wantFunction(how.callback, "cb");
        on = to(on);
      }
      return how(found(syscall, to === toFd ? undefined : on), act, on, itself, a, b);
    };
  }
  const rights = (mode) => [toMode(mode, "mode")];
  const chmod = changing("setRights", "chmod", false, toPath, rights), fchmod = changing("setRights", "fchmod", false, toFd, rights);
  function owner(uid, gid) {
    wantInteger(uid, "uid", -1, 4294967295);
    wantInteger(gid, "gid", -1, 4294967295);
    return [uid, gid];
  }
  const chown = changing("setOwner", "chown", false, toPath, owner), lchown = changing("setOwner", "lchown", true, toPath, owner);
  const fchown = changing("setOwner", "fchown", false, toFd, owner);

  // Seconds since 1970.
  function toUnixTimestamp(time, name = "time") {
    if (typeof time === "string" && +time == time) return +time;
    if (Number.isFinite(time)) return time < 0 ? Date.now() / 1000 : time;
    if (natives.typeOf(time) === "Date") return time.getTime() / 1000;
    throw invalidType(name, ["Date", "Time in seconds"], time);
  }
  const times = (atime, mtime) => [toUnixTimestamp(atime), toUnixTimestamp(mtime)];
  const utimes = changing("setTimes", "utime", false, toPath, times), lutimes = changing("setTimes", "lutime", true, toPath, times);
  const futimes = changing("setTimes", "futime", false, toFd, (atime, mtime) => [toUnixTimestamp(atime, "atime"), toUnixTimestamp(mtime, "mtime")]);

  // ---------- Open files ----------

  function open(how, path, flags, mode) {
    path = toPath(path);
    return how((fd) => checked(fd, "open", path), "open", path, toFlags(flags), toMode(mode, "mode", 0o666));
  }
  const close = (how, fd) => how(found("close"), "close", toFd(fd));
  const fsync = (how, fd) => how(found("fsync"), "sync", toFd(fd), false);
  const fdatasync = (how, fd) => how(found("fdatasync"), "sync", toFd(fd), true);
  function ftruncate(how, fd, len = 0) {
    fd = toFd(fd);
    wantInteger(len, "len");
    return how(found("ftruncate"), "cut", fd, max(0, len));
  }
  function* truncate(path, len) {
    len ??= 0;
    path = toPath(path);
    const fd = checked(yield ["open", path, O_RDWR, 0o666], "open", path);
    try {
      wantInteger(len, "len");
      checked(yield ["cut", fd, max(0, len)], "ftruncate");
    } finally {
      checked(yield ["close", fd], "close");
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
  // Reads once into `buffer`. Returns `NONE` if there is nothing to ask the host for.
  const NONE = Symbol("none");
  function read(how, fd, buffer, offset, length, position) {
    wantView(buffer);
    if (offset === undefined || offset === null) offset = 0;
    else wantInteger(offset, "offset", 0);
    length |= 0;
    if (length === 0) return NONE;
    if (buffer.byteLength === 0) throw invalidValue("buffer", buffer, "is empty and cannot be written");
    if (length < 0) throw outOfRange("length", ">= 0", length);
    if (offset + length > buffer.byteLength) throw outOfRange("length", `<= ${buffer.byteLength - offset}`, length);
    return how((count) => checked(count, "read"), "read", fd, bytesOf(buffer), offset, length, toPosition(position, length));
  }
  // Writes once: a part of a view, or a text, for which `offset` is the position and `length` the
  // encoding.
  function write(how, fd, buffer, offset, length, position) {
    const finish = (count) => checked(count, "write");
    if (!isView(buffer)) {
      if (typeof buffer !== "string") throw invalidType("buffer", ["string", "Buffer", "TypedArray", "DataView"], buffer);
      const bytes = Buffer.from(buffer, Buffer.isEncoding(length) ? length : "utf8");
      return how(finish, "write", fd, bytes, 0, bytes.length, typeof offset === "number" ? offset : -1);
    }
    if (offset == null) offset = 0;
    else wantInteger(offset, "offset", 0);
    if (typeof length !== "number") length = buffer.byteLength - offset;
    if (offset > buffer.byteLength) throw outOfRange("offset", `<= ${buffer.byteLength}`, offset);
    if (length > buffer.byteLength - offset) throw outOfRange("length", `<= ${buffer.byteLength - offset}`, length);
    wantNumber(length, "length", 0);
    return how(finish, "write", fd, bytesOf(buffer), offset, length, typeof position === "number" ? position : -1);
  }
  // The offset, length and position in an object.
  function placeIn(buffer, options) {
    const { offset = 0, length = buffer?.byteLength - offset, position = null } = options ?? {};
    return [offset, length, position];
  }

  // Small buffers together, to write them at once.
  function gathered(buffers) {
    const parts = [];
    let some = [], size = 0;
    const flush = () => {
      if (some.length > 0) parts.push(some.length === 1 ? some[0] : Buffer.concat(some.map(bytesOf), size));
      some = [];
      size = 0;
    };
    for (const buffer of buffers) {
      if (size + buffer.byteLength > PART) flush();
      some.push(buffer);
      size += buffer.byteLength;
    }
    flush();
    return parts;
  }
  // Several buffers, one after the other: a short one ends it.
  function each(act) {
    return function* (fd, buffers, position) {
      if (!isArray(buffers) || !buffers.every(isView)) throw invalidType("buffers", "ArrayBufferView[]", buffers);
      let place = typeof position === "number" ? position : -1, total = 0;
      for (const buffer of act === "write" && buffers.length > 1 ? gathered(buffers) : buffers) {
        const count = yield [act, fd, bytesOf(buffer), 0, buffer.byteLength, place];
        if (count < 0 && total > 0) break;
        total += checked(count, act);
        if (place >= 0) place += count;
        if (count < buffer.byteLength) break;
      }
      return total;
    };
  }
  const readv = each("read"), writev = each("write");

  // ---------- Whole files ----------

  // `CHUNK` is for files of unknown size. `PART` is the most that is read or written later in one
  // act: between two, others have their turn and a signal can end it.
  const CHUNK = 65536, PART = 524288, MAX_FILE = 2 ** 31 - 1;
  const tooLarge = (size) => fail(RangeError, "ERR_FS_FILE_TOO_LARGE", `File size (${size}) is greater than 2 GiB`);
  function unlessAborted(signal) {
    if (signal?.aborted) throw aborted(signal);
  }
  // All that is left in an open file.
  function* readAll(fd, signal, part) {
    const found = checked(yield ["openStat", fd, false], "fstat");
    const size = (found[1] & S_IFMT) === constants.S_IFREG ? found[8] : 0;
    if (size > MAX_FILE) throw tooLarge(size);
    // One byte more finds the end without another buffer.
    let bytes = Buffer.allocUnsafeSlow(size > 0 ? min(size + 1, MAX_FILE) : CHUNK), length = 0;
    for (;;) {
      unlessAborted(signal);
      const count = checked(yield ["read", fd, bytes, length, min(bytes.length - length, part), -1], "read");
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
  // For small files that are read at once: where they are read to.
  let small;
  // `file` is a path or the number of an open file. With parts of any size it is read at once.
  function* readFile(file, options, part = PART) {
    options = toOptions(options, { flag: "r" });
    const { encoding, signal } = options;
    const own = !isFd(file);
    if (own) file = toPath(file);
    const flags = own ? toFlags(options.flag) : 0;
    unlessAborted(signal);
    let fd = file, bytes;
    if (own && part === Infinity) {
      small ??= Buffer.allocUnsafeSlow(CHUNK);
      const found = checked(yield ["readSmall", file, flags, small], "open", file);
      if (typeof found === "number") {
        if (encoding && encoding !== "buffer") return small.toString(encoding, 0, found);
        bytes = Buffer.allocUnsafeSlow(found);
        small.copy(bytes, 0, 0, found);
        return bytes;
      }
      fd = found[0];
    } else if (own) fd = checked(yield ["open", file, flags, 0o666], "open", file);
    try {
      bytes = yield* readAll(fd, signal, part);
    } finally {
      if (own) checked(yield ["close", fd], "close");
    }
    return encoding && encoding !== "buffer" ? bytes.toString(encoding) : bytes;
  }

  function* writeAll(fd, bytes, signal, part = PART) {
    for (let done = 0; done < bytes.byteLength;) {
      unlessAborted(signal);
      done += checked(yield ["write", fd, bytes, done, min(bytes.byteLength - done, part), -1], "write");
    }
  }
  const writing = { encoding: "utf8", mode: 0o666, flag: "w", flush: false };
  function* writeFile(file, data, options, part = PART) {
    options = toOptions(options, writing);
    const { encoding, signal } = options, flush = options.flush ?? false;
    wantBoolean(flush, "options.flush");
    const bytes = toData(data, encoding);
    const own = !isFd(file);
    if (own) file = toPath(file);
    const flags = own ? toFlags(options.flag || "w") : 0, mode = own ? toMode(options.mode, "mode", 0o666) : 0;
    unlessAborted(signal);
    const fd = own ? checked(yield ["open", file, flags, mode], "open", file) : file;
    try {
      yield* writeAll(fd, bytes, signal, part);
      if (flush) checked(yield ["sync", fd, false], "fsync");
    } finally {
      if (own) checked(yield ["close", fd], "close");
    }
  }
  function toAppending(file, options) {
    options = toOptions(options, { encoding: "utf8", mode: 0o666, flag: "a" });
    return { ...options, flag: !options.flag || isFd(file) ? "a" : options.flag };
  }
  function* appendFile(file, data, options, part = PART) {
    yield* writeFile(file, data, toAppending(file, options), part);
  }

  return {
    // By one act: `(how, ...arguments)`.
    acts: {
      access, chmod, chown, close, copyFile, fchmod, fchown, fdatasync, fstat, fsync, ftruncate, futimes, lchown, link, lstat, lutimes, mkdir, open, readlink,
      rename, stat, statfs, unlink, utimes,
    },
    // By several: `(...arguments)`.
    steps: { appendFile, mkdtemp, readFile, readdir, realpath, rm, rmdir, symlink, truncate, writeFile },
    // Marks a `FileHandle`.
    kHandle: Symbol("kHandle"),
    now, later, stepsNow, stepsLater,
    NONE, read, write, readv, writev, placeIn, writeAll, exists, existsSync, nativeRealpath,
    checked, codeOf, named, systemError, toBits, toStats, typeOfMode, isDirectory, host,
    constants: { __proto__: null, ...files }, isView, toAppending, toData, toFd, toOptions, toPath, unlessAborted, writing,
    Dirent, Stats, toUnixTimestamp,
  };
})
