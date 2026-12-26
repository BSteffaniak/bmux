// `fs.cp`: copies files and trees.
(function (natives, require, process) {
  "use strict";
  const { fail, wantBoolean, wantFunction, wantInteger, invalidType } = require("internal/errors");
  const { checked, codeOf, constants, toPath } = require("internal/files");
  const { dirname, isAbsolute, join, parse, resolve, sep } = require("path");
  const { S_IFMT, S_IFDIR, S_IFLNK, S_IFREG, S_IFCHR, S_IFBLK, S_IFIFO, S_IFSOCK } = constants;
  const windows = process.platform === "win32";

  // ---------- Errors ----------

  const ERRORS = {
    ERR_FS_CP_DIR_TO_NON_DIR: ["Cannot overwrite non-directory with directory", "EISDIR", 21],
    ERR_FS_CP_EEXIST: ["Target already exists", "EEXIST", 17],
    ERR_FS_CP_EINVAL: ["Invalid src or dest", "EINVAL", 22],
    ERR_FS_CP_FIFO_PIPE: ["Cannot copy a FIFO pipe", "EINVAL", 22],
    ERR_FS_CP_NON_DIR_TO_DIR: ["Cannot overwrite directory with non-directory", "ENOTDIR", 20],
    ERR_FS_CP_SOCKET: ["Cannot copy a socket file", "EINVAL", 22],
    ERR_FS_CP_SYMLINK_TO_SUBDIRECTORY: ["Cannot overwrite symlink in subdirectory of self", "EINVAL", 22],
    ERR_FS_CP_UNKNOWN: ["Cannot copy an unknown file type", "EINVAL", 22],
    ERR_FS_EISDIR: ["Path is a directory", "EISDIR", 21],
  };
  function refused(code, path, message) {
    const [start, name, errno] = ERRORS[code];
    const error = fail(Error, code, `${start}: cp returned ${name} (${message}) ${path}`);
    error.name = "SystemError";
    return Object.assign(error, { info: { message, path, syscall: "cp", errno, code: name }, errno, syscall: "cp", path });
  }

  // ---------- What is there ----------

  // `[numbers of the stat, path]`, or nothing if there is no file.
  function* look(path, dereference, isWanted) {
    const found = yield ["stat", path, !dereference, false];
    if (found < 0 && !isWanted && codeOf(found) === "ENOENT") return undefined;
    return { path, numbers: checked(found, dereference ? "stat" : "lstat", path) };
  }
  const kindOf = (file) => file.numbers[1] & S_IFMT;
  const isDirectory = (file) => kindOf(file) === S_IFDIR;
  function* isSame(one, other) {
    if (windows) {
      // There, files have no numbers here.
      const [a, b] = [yield ["realPath", one.path], yield ["realPath", other.path]];
      return typeof a === "string" && a === b;
    }
    return one.numbers[7] === other.numbers[7] && one.numbers[0] === other.numbers[0];
  }
  // Whether `path` is `directory` or in it, by their names.
  function isWithin(path, directory) {
    const names = resolve(path).split(sep).filter(Boolean);
    return resolve(directory).split(sep).filter(Boolean).every((name, i) => names[i] === name);
  }

  function* checkPair(src, dest, { dereference }) {
    const from = yield* look(src, dereference, true), to = yield* look(dest, dereference, false);
    if (to) {
      if (yield* isSame(from, to)) throw refused("ERR_FS_CP_EINVAL", dest, "src and dest cannot be the same");
      if (isDirectory(from) && !isDirectory(to)) throw refused("ERR_FS_CP_DIR_TO_NON_DIR", dest, `cannot overwrite non-directory ${dest} with directory ${src}`);
      if (!isDirectory(from) && isDirectory(to)) throw refused("ERR_FS_CP_NON_DIR_TO_DIR", dest, `cannot overwrite directory ${dest} with non-directory ${src}`);
    }
    if (isDirectory(from) && isWithin(dest, src)) throw intoItself(src, dest, dest);
    return { from, to };
  }
  const intoItself = (src, dest, path) => refused("ERR_FS_CP_EINVAL", path, `cannot copy ${src} to a subdirectory of self ${dest}`);
  // No directory above `dest` may be `src`, by whatever name.
  function* checkAbove(from, dest) {
    const { root } = parse(resolve(dest));
    const start = dirname(resolve(from.path));
    // The error names the one in it.
    let below = dest;
    for (let path = dirname(resolve(dest)); path !== start && path !== root; below = path, path = dirname(path)) {
      const above = yield* look(path, true, false);
      if (above && (yield* isSame(from, above))) throw intoItself(from.path, below, below);
    }
  }

  // ---------- Copying ----------

  function toOptions(options) {
    const all = { dereference: false, errorOnExist: false, force: true, preserveTimestamps: false, recursive: false, verbatimSymlinks: false, filter: undefined, mode: 0 };
    if (options === undefined) return all;
    if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
    for (const name in all) if (options[name] !== undefined) all[name] = options[name];
    for (const name of ["dereference", "errorOnExist", "force", "preserveTimestamps", "recursive", "verbatimSymlinks"]) wantBoolean(all[name], `options.${name}`);
    wantInteger(all.mode, "mode", 0, 7);
    if (all.dereference && all.verbatimSymlinks) {
      throw fail(TypeError, "ERR_INCOMPATIBLE_OPTION_PAIR", 'Option "dereference" cannot be used in combination with option "verbatimSymlinks"');
    }
    if (all.filter !== undefined) wantFunction(all.filter, "options.filter");
    return all;
  }
  function* isWanted(src, dest, { filter, waits }) {
    if (!filter) return true;
    const found = filter(src, dest);
    if (typeof found?.then !== "function") return !!found;
    if (waits) return !!(yield ["wait", found]);
    throw fail(TypeError, "ERR_INVALID_RETURN_VALUE", `Expected boolean to be returned from the "filter" function but got an instance of ${found.constructor?.name ?? "Promise"}.`);
  }

  // With `waits` the filter may return promises.
  function cp(src, dest, options, waits = false) {
    options = { ...toOptions(options), waits };
    src = `${toPath(src, "src")}`;
    dest = `${toPath(dest, "dest")}`;
    return copyPath(src, dest, options);
  }
  function* copyPath(src, dest, options) {
    const { from, to } = yield* checkPair(src, dest, options);
    yield* checkAbove(from, dest);
    if (!(yield* isWanted(src, dest, options))) return;
    const above = dirname(dest);
    if (!to && !(yield* look(above, true, false))) checked(yield ["makeDirectories", above, 0o777], "mkdir", above);
    yield* copy(from, to, dest, options);
  }
  function* copy(from, to, dest, options) {
    const { path: src } = from;
    switch (kindOf(from)) {
      case S_IFDIR:
        if (!options.recursive) throw refused("ERR_FS_EISDIR", src, `${src} is a directory (not copied)`);
        yield* copyDirectory(from, to, dest, options);
        return;
      case S_IFREG: case S_IFCHR: case S_IFBLK:
        yield* copyFile(from, to, dest, options);
        return;
      case S_IFLNK:
        yield* copyLink(src, to, dest, options);
        return;
      case S_IFSOCK: throw refused("ERR_FS_CP_SOCKET", dest, `cannot copy a socket file: ${dest}`);
      case S_IFIFO: throw refused("ERR_FS_CP_FIFO_PIPE", dest, `cannot copy a FIFO pipe: ${dest}`);
      default: throw refused("ERR_FS_CP_UNKNOWN", dest, `cannot copy an unknown file type: ${dest}`);
    }
  }

  function* copyFile(from, to, dest, { force, errorOnExist, mode, preserveTimestamps }) {
    if (to) {
      if (!force) {
        if (errorOnExist) throw refused("ERR_FS_CP_EEXIST", dest, `${dest} already exists`);
        return;
      }
      checked(yield ["removeFile", dest], "unlink", dest);
    }
    const { COPYFILE_EXCL, COPYFILE_FICLONE_FORCE } = constants;
    checked(yield ["copy", from.path, dest, (mode & COPYFILE_EXCL) !== 0, (mode & COPYFILE_FICLONE_FORCE) !== 0], "copyfile", from.path, dest);
    const rights = from.numbers[1] & 0o7777;
    if (preserveTimestamps) {
      // A file nobody may write to has times nobody may set.
      if ((rights & 0o200) === 0) checked(yield ["setRights", dest, false, rights | 0o200], "chmod", dest);
      // Reading it may have changed the time of the last access.
      const { numbers } = yield* look(from.path, true, true);
      checked(yield ["setTimes", dest, false, numbers[10] / 1000, numbers[11] / 1000], "utime", dest);
    }
    if (preserveTimestamps || !windows) checked(yield ["setRights", dest, false, rights], "chmod", dest);
  }

  function* copyDirectory(from, to, dest, options) {
    const { path: src } = from;
    if (to) {
      if (options.errorOnExist && !options.force) throw refused("ERR_FS_CP_EEXIST", dest, `${dest} already exists`);
    } else {
      checked(yield ["makeDirectory", dest, 0o777], "mkdir", dest);
    }
    const list = checked(yield ["list", src], "opendir", src);
    for (let i = 0; i < list.length; i += 2) {
      const name = `${typeof list[i] === "string" ? list[i] : require("buffer").Buffer.from(list[i])}`;
      const child = join(src, name), there = join(dest, name);
      if (!(yield* isWanted(child, there, options))) continue;
      const found = yield* checkPair(child, there, options);
      yield* copy(found.from, found.to, there, options);
    }
    if (!to && !windows) checked(yield ["setRights", dest, false, from.numbers[1] & 0o7777], "chmod", dest);
  }

  function* copyLink(src, to, dest, { verbatimSymlinks }) {
    const targetOf = function* (path) {
      const target = `${checked(yield ["readLink", path], "readlink", path)}`;
      return verbatimSymlinks || isAbsolute(target) ? target : resolve(dirname(path), target);
    };
    const target = yield* targetOf(src);
    if (to && kindOf(to) === S_IFLNK) {
      const old = resolve(dirname(dest), yield* targetOf(dest)), wanted = resolve(dirname(src), target);
      if (isDirectory(yield* look(src, true, true))) {
        if (isWithin(old, wanted)) throw intoItself(wanted, old, dest);
        // Otherwise the target would be deleted.
        if (isWithin(wanted, old)) throw refused("ERR_FS_CP_SYMLINK_TO_SUBDIRECTORY", dest, `cannot overwrite ${old} with ${wanted}`);
      }
      checked(yield ["removeFile", dest], "unlink", dest);
    }
    let toDirectory = false;
    if (windows) {
      const found = yield ["stat", resolve(dirname(dest), target), false, false];
      toDirectory = !(found < 0) && (found[1] & S_IFMT) === S_IFDIR;
    }
    checked(yield ["symbolicLink", target, dest, toDirectory], "symlink", target, dest);
  }
  return { cp };
})
