// Node's `fs`: the functions that return when they are done, and those that call back. What they
// do is in internal/files.js.
(function (natives, require, process) {
  "use strict";
  const { promisedNames, wantFunction, wantObject } = require("internal/errors");
  const core = require("internal/files");
  const { NONE, acts, steps, now, later, stepsNow, stepsLater, placeIn, isView, toFd } = core;
  const { Buffer } = require("buffer");
  const { defineProperty } = Object;
  const exports = {};
  function add(name, length, value) {
    defineProperty(value, "name", { value: name, configurable: true });
    defineProperty(value, "length", { value: length, configurable: true });
    exports[name] = value;
  }

  // Calls `act(callback, ...arguments)`. The callback comes after `least` to `most` arguments;
  // with `late` they are looked at before it, as in Node.
  function calling(least, most, late, act) {
    return (...args) => {
      let at = least;
      while (at < most && typeof args[at] !== "function") at++;
      const callback = args[at];
      if (!late) wantFunction(callback, "cb");
      act(callback, args[0], at > 1 ? args[1] : undefined, at > 2 ? args[2] : undefined);
    };
  }

  // Name: least and most arguments, whether the callback is looked at last, and the lengths of
  // both functions.
  const FUNCTIONS = {
    access: [1, 2, true, 3, 2], appendFile: [2, 3, false, 4, 3], chmod: [2, 2, true, 3, 2], chown: [3, 3, false, 4, 3], copyFile: [2, 3, true, 4, 3],
    fchmod: [2, 2, true, 3, 2], fchown: [3, 3, true, 4, 3], fdatasync: [1, 1, false, 2, 1], fstat: [1, 2, false, 1, 1], fsync: [1, 1, false, 2, 1],
    ftruncate: [1, 2, false, 1, 1], futimes: [3, 3, true, 4, 3], lchown: [3, 3, false, 4, 3], link: [2, 2, false, 3, 2], lstat: [1, 2, false, 1, 1],
    lutimes: [3, 3, false, 4, 3], mkdir: [1, 2, false, 3, 2], mkdtemp: [1, 2, false, 3, 2], open: [1, 3, true, 4, 3], readFile: [1, 2, false, 3, 2],
    readdir: [1, 2, false, 3, 2], readlink: [1, 2, false, 3, 2], realpath: [1, 2, false, 3, 2], rename: [2, 2, false, 3, 2], rm: [1, 2, true, 3, 2],
    rmdir: [1, 2, false, 3, 2], stat: [1, 2, false, 1, 1], statfs: [1, 2, false, 1, 1], symlink: [2, 3, false, 4, 3], truncate: [1, 2, false, 3, 2],
    unlink: [1, 1, false, 2, 1], utimes: [3, 3, false, 4, 3], writeFile: [2, 3, false, 4, 3],
  };
  for (const [name, [least, most, late, length, lengthSync]] of Object.entries(FUNCTIONS)) {
    const act = acts[name], step = steps[name];
    if (act !== undefined) {
      add(name, length, calling(least, most, late, (callback, a, b, c) => { act(later(callback), a, b, c); }));
      add(`${name}Sync`, lengthSync, (a, b, c) => act(now, a, b, c));
    } else {
      add(name, length, calling(least, most, late, (callback, a, b, c) => { stepsLater(step(a, b, c), callback); }));
      // Whole files are not cut into parts when nothing else can run anyway.
      if (name.endsWith("File")) add(`${name}Sync`, lengthSync, name === "readFile" ? (path, options) => stepsNow(step(path, options, Infinity)) : (path, data, options) => stepsNow(step(path, data, options, Infinity)));
      else add(`${name}Sync`, lengthSync, (a, b, c) => stepsNow(step(a, b, c)));
    }
  }

  const { nativeRealpath } = core;
  exports.realpath.native = calling(1, 2, false, (callback, path, options) => { nativeRealpath(later(callback), path, options); });
  exports.realpathSync.native = (path, options) => nativeRealpath(now, path, options);

  add("closeSync", 1, (fd) => acts.close(now, fd));
  // Without a callback an error is thrown.
  add("close", 1, (fd, callback = (error) => { if (error != null) throw error; }) => {
    wantFunction(callback, "cb");
    acts.close(later(callback), fd);
  });
  add("existsSync", 1, core.existsSync);
  add("exists", 2, core.exists);
  defineProperty(exports.exists, Symbol.for("nodejs.util.promisify.custom"), {
    value: function exists(path) { return new Promise((resolve) => { core.exists(path, resolve); }); },
  });

  // ---------- Reading and writing ----------

  add("readSync", 5, function (fd, buffer, offset, length, position) {
    fd = toFd(fd);
    if (arguments.length <= 3 || (offset !== null && typeof offset === "object")) {
      if (offset != null) wantObject(offset, "options");
      [offset, length, position] = placeIn(buffer, offset);
    }
    const count = core.read(now, fd, buffer, offset, length, position);
    return count === NONE ? 0 : count;
  });
  const isPlace = (buffer, offset) => isView(buffer) && offset !== null && typeof offset === "object";
  add("writeSync", 5, (fd, buffer, offset, length, position) => {
    fd = toFd(fd);
    if (isPlace(buffer, offset)) [offset, length, position] = placeIn(buffer, offset);
    return core.write(now, fd, buffer, offset, length, position);
  });

  // The callback hears how many bytes there were also with an error, and gets the buffer back.
  const withBuffer = (callback, buffer) => (typeof callback === "function" ? (error, count) => { callback(error, count ?? 0, buffer); } : callback);
  add("read", 6, function (fd, buffer, offset, length, position, callback) {
    fd = toFd(fd);
    const count = arguments.length;
    if (count <= 4) {
      let options;
      if (count === 4) {
        callback = length;
        options = offset;
      } else if (count === 3) {
        callback = offset;
        if (!isView(buffer)) {
          options = buffer;
          buffer = options?.buffer ?? Buffer.alloc(16384);
        }
      } else {
        callback = buffer;
        buffer = Buffer.alloc(16384);
      }
      if (options != null) wantObject(options, "options");
      [offset, length, position] = placeIn(buffer, options);
    }
    if (core.read(later(withBuffer(callback, buffer)), fd, buffer, offset, length, position) !== NONE) return;
    wantFunction(callback, "cb");
    process.nextTick(callback, null, 0, buffer);
  });
  add("write", 6, (fd, buffer, ...args) => {
    fd = toFd(fd);
    const at = args.findIndex((arg) => typeof arg === "function");
    const callback = at < 0 ? args[3] : args[at];
    let [offset, length, position] = at < 0 ? args : args.slice(0, at);
    if (isPlace(buffer, offset)) [offset, length, position] = placeIn(buffer, offset);
    core.write(later(withBuffer(callback, buffer)), fd, buffer, offset, length, position);
  });
  for (const name of ["readv", "writev"]) {
    const step = core[name];
    add(`${name}Sync`, 3, (fd, buffers, position) => stepsNow(step(toFd(fd), buffers, position)));
    add(name, 4, (fd, buffers, position, callback = position) => { stepsLater(step(toFd(fd), buffers, position), withBuffer(callback, buffers)); });
  }
  for (const [name, count, what] of [["read", "bytesRead", "buffer"], ["write", "bytesWritten", "buffer"], ["readv", "bytesRead", "buffers"], ["writev", "bytesWritten", "buffers"]]) {
    defineProperty(exports[name], promisedNames, { value: [count, what] });
  }

  Object.assign(exports, { lchmod: undefined, lchmodSync: undefined, Dirent: core.Dirent, Stats: core.Stats, _toUnixTimestamp: core.toUnixTimestamp });
  // ---------- Trees, directories and watching ----------

  // These are compiled when a program calls them.
  add("cpSync", 3, (src, dest, options) => { stepsNow(require("internal/copy").cp(src, dest, options)); });
  add("cp", 4, (src, dest, options, callback) => {
    if (typeof options === "function") [options, callback] = [undefined, options];
    wantFunction(callback, "cb");
    stepsLater(require("internal/copy").cp(src, dest, options, true), callback);
  });
  add("globSync", 2, (pattern, options) => stepsNow(require("internal/glob").glob(pattern, options)));
  add("glob", 3, (pattern, options, callback) => {
    if (typeof options === "function") [options, callback] = [undefined, options];
    wantFunction(callback, "cb");
    stepsLater(require("internal/glob").glob(pattern, options), callback);
  });
  add("opendirSync", 2, (path, options) => require("internal/directory").opendir(now, path, options));
  add("opendir", 3, (path, options, callback) => {
    if (typeof options === "function") [options, callback] = [undefined, options];
    wantFunction(callback, "callback");
    require("internal/directory").opendir(later(callback), path, options);
  });
  defineProperty(exports, "Dir", { get: () => require("internal/directory").Dir, set(value) { defineProperty(exports, "Dir", { value, writable: true }); }, enumerable: true, configurable: true });
  add("mkdtempDisposableSync", 2, (prefix, options) => {
    const path = stepsNow(steps.mkdtemp(prefix, options));
    const whole = require("path").resolve(`${path}`);
    const remove = () => { stepsNow(steps.rm(whole, { recursive: true, force: true })); };
    return { path, remove, [Symbol.dispose]() { remove(); } };
  });
  add("watch", 3, (path, options, listener) => require("internal/watching").watch(path, options, listener));
  add("watchFile", 3, (path, options, listener) => require("internal/watching").watchFile(path, options, listener));
  add("unwatchFile", 2, (path, listener) => { require("internal/watching").unwatchFile(path, listener); });

  // The streams are compiled when a program asks for one. Programs may put others in their place.
  const streams = () => require("internal/file-streams");
  for (const [name, Class] of [["ReadStream", "ReadStream"], ["WriteStream", "WriteStream"], ["FileReadStream", "ReadStream"], ["FileWriteStream", "WriteStream"]]) {
    let other;
    defineProperty(exports, name, { get: () => other ?? streams()[Class], set(value) { other = value; }, enumerable: true, configurable: true });
  }
  // Programs call these with `new` too.
  add("createReadStream", 2, function (path, options) { return new exports.ReadStream(path, options); });
  add("createWriteStream", 2, function (path, options) { return new exports.WriteStream(path, options); });
  const { constants } = core;
  defineProperty(exports, "constants", { value: constants, enumerable: true });
  defineProperty(exports, "promises", { get() { return require("fs/promises"); }, enumerable: true, configurable: true });
  for (const name of ["F_OK", "R_OK", "W_OK", "X_OK"]) defineProperty(exports, name, { value: constants[name] });
  return exports;
})
