// `fs.watch` and `fs.watchFile`: hearing of what changes in files and directories.
(function (natives, require, process) {
  "use strict";
  const { aborted, fail, invalidType, wantBoolean, wantFunction, wantInteger, wantNumber, wantOneOf, wantSignal } = require("internal/errors");
  const core = require("internal/files");
  const { constants, named, systemError, toPath } = core;
  const EventEmitter = require("events");
  const { basename, join, resolve } = require("path");
  const { isArray } = Array;
  const { min } = Math;

  // ---------- watch ----------

  // Whether a name is one of those that `ignore` stands for.
  function toIgnored(ignore) {
    if (ignore == null) return () => false;
    const all = (isArray(ignore) ? ignore : [ignore]).map((one, i) => {
      if (typeof one === "function") return one;
      if (natives.typeOf(one) === "RegExp") return (name) => one.test(name);
      if (typeof one !== "string") throw invalidType(isArray(ignore) ? `options.ignore[${i}]` : "options.ignore", ["string", "RegExp", "Function"], one);
      const isMatch = require("internal/glob").matcher([one]);
      return one.includes("/") ? isMatch : (name) => isMatch(basename(name));
    });
    return (name) => all.some((is) => is(name));
  }

  class FSWatcher extends EventEmitter {
    #root;
    #encoding;
    #isIgnored;
    #keeps;
    // What the host watches, by the path below the root: its number there and that of the
    // directory.
    #held = new Map();
    // All below the root is watched, one directory at a time.
    #isTree;
    #isClosed = false;

    constructor(path, { encoding, persistent, recursive, ignore }) {
      super();
      this.#root = path;
      this.#encoding = encoding;
      this.#keeps = persistent;
      this.#isIgnored = toIgnored(ignore);
      const whole = recursive && core.host.watchesTrees();
      this.#isTree = recursive && !whole;
      try {
        this.#hold("", whole, undefined);
        if (this.#isTree) this.#holdBelow("", false);
      } catch (error) {
        // What is watched already would keep the program.
        this.#dropAll();
        throw error;
      }
    }

    // Watches one directory or file.
    #hold(below, whole, ino) {
      const path = below === "" ? this.#root : join(`${this.#root}`, below);
      const id = core.host.watch(path, whole, (_, changes) => {
        for (let i = 0; i < changes.length && !this.#isClosed; i += 2) this.#heard(below, changes[i], changes[i + 1]);
      });
      if (id < 0) {
        const error = systemError(id, "watch", path);
        error.filename = path;
        throw error;
      }
      if (!this.#keeps) core.host.keepWatching(id, false);
      this.#held.set(below, { id, ino });
    }
    #drop(below) {
      const held = this.#held.get(below);
      if (!held) return;
      core.host.unwatch(held.id);
      this.#held.delete(below);
    }
    #dropAll() { for (const below of [...this.#held.keys()]) this.#drop(below); }
    #dropTree(below) {
      if (!this.#held.has(below)) return;
      this.#drop(below);
      const start = join(below, "x").slice(0, -1);
      for (const path of [...this.#held.keys()]) if (path.startsWith(start)) this.#drop(path);
    }
    #numbersOf(below) {
      const found = core.host.stat(join(`${this.#root}`, below), true, false);
      return found < 0 || (found[1] & constants.S_IFMT) !== constants.S_IFDIR ? undefined : found;
    }
    // Watches the directories in one too, but does not follow links. What is new is told.
    #holdBelow(first, isNew) {
      const waiting = [first];
      while (waiting.length > 0) {
        const directory = waiting.pop();
        const list = core.host.list(join(`${this.#root}`, directory));
        // It is no directory, or gone.
        if (list < 0) continue;
        for (let i = 0; i < list.length; i += 2) {
          const below = join(directory, named(list[i]));
          if (isNew) this.#tell("rename", below);
          if (this.#isClosed) return;
          if (list[i + 1] === constants.UV_DIRENT_DIR && this.#holdDirectory(below)) waiting.push(below);
        }
      }
    }
    // Whether it is one, and is watched now but was not before.
    #holdDirectory(below) {
      const found = this.#numbersOf(below);
      if (found === undefined || this.#held.get(below)?.ino === found[7] && found[7] !== 0) return false;
      this.#dropTree(below);
      try {
        this.#hold(below, false, found[7]);
        return true;
      } catch (error) {
        if (error.code === "ENOENT" || error.code === "ENOTDIR") return false;
        process.nextTick(() => { this.emit("error", error); });
        return false;
      }
    }

    #heard(below, isContent, name) {
      const type = isContent ? "change" : "rename";
      if (name === null) {
        // What happens to a directory below, the one it is in tells.
        if (below === "") this.#tell(type, basename(`${this.#root}`));
        return;
      }
      if (!this.#isTree) {
        this.#tell(type, name);
        return;
      }
      const path = join(below, named(name));
      this.#tell(type, path);
      if (isContent || this.#isClosed) return;
      try {
        if (this.#numbersOf(path) === undefined) this.#dropTree(path);
        else if (this.#holdDirectory(path)) this.#holdBelow(path, true);
      } catch (error) {
        // It may not be looked at.
        this.close();
        this.emit("error", error);
      }
    }
    #tell(type, name) {
      if (this.#isIgnored(named(name))) return;
      this.emit("change", type, named(name, this.#encoding));
    }

    // Everything is watched when this is made.
    start() {}
    close() {
      if (this.#isClosed) return;
      this.#isClosed = true;
      this.#dropAll();
      process.nextTick(() => { this.emit("close"); });
    }
    #keep(keeps) {
      this.#keeps = keeps;
      for (const { id } of this.#held.values()) core.host.keepWatching(id, keeps);
      return this;
    }
    ref() { return this.#keep(true); }
    unref() { return this.#keep(false); }
  }

  function watch(path, options, listener) {
    if (typeof options === "function") listener = options;
    if (listener !== undefined) wantFunction(listener, "listener");
    path = toPath(path);
    options = core.toOptions(options, {});
    const { persistent = true, recursive = false, signal } = options;
    if (options.recursive !== undefined) wantBoolean(recursive, "options.recursive");
    const watcher = new FSWatcher(path, { ...options, persistent: !!persistent, recursive });
    if (listener) watcher.on("change", listener);
    if (signal) {
      if (signal.aborted) {
        process.nextTick(() => { watcher.close(); });
      } else {
        const end = () => { watcher.close(); };
        signal.addEventListener("abort", end, { once: true });
        watcher.once("close", () => { signal.removeEventListener("abort", end); });
      }
    }
    return watcher;
  }

  // `watch` of `fs/promises`: the changes one after the other.
  async function* changes(path, options = {}) {
    if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
    const { persistent = true, recursive = false, encoding = "utf8", maxQueue = 2048, overflow = "ignore", ignore, signal } = options;
    wantBoolean(persistent, "options.persistent");
    wantBoolean(recursive, "options.recursive");
    wantInteger(maxQueue, "options.maxQueue");
    wantOneOf(overflow, "options.overflow", ["ignore", "error"]);
    wantSignal(signal, "options.signal");
    core.toOptions({ encoding }, {});
    if (signal?.aborted) throw aborted(signal);
    const waiting = [];
    let error, wake = () => {};
    const watcher = watch(path, { persistent, recursive, encoding, ignore }, (eventType, filename) => {
      if (waiting.length < maxQueue) waiting.push({ __proto__: null, eventType, filename });
      else if (overflow === "error") error = fail(Error, "ERR_FS_WATCH_QUEUE_OVERFLOW", `fs.watch() queued more than ${maxQueue} events`);
      else process.emitWarning("fs.watch maxQueue exceeded");
      wake();
    });
    watcher.on("error", (failed) => {
      error = failed;
      wake();
    });
    const abort = () => {
      error = aborted(signal);
      wake();
    };
    signal?.addEventListener("abort", abort, { once: true });
    try {
      for (;;) {
        if (error) throw error;
        if (waiting.length > 0) yield waiting.shift();
        else await new Promise((resolve) => { wake = resolve; });
      }
    } finally {
      signal?.removeEventListener("abort", abort);
      watcher.close();
    }
  }

  // ---------- watchFile ----------

  // Looks at a file again and again. Of one that is not there, all numbers are 0.
  class StatWatcher extends EventEmitter {
    #path;
    #bigint;
    #interval;
    #timer;
    #last;
    #keeps;

    constructor(path, bigint, interval, persistent) {
      super();
      this.#path = path;
      this.#bigint = bigint;
      this.#interval = interval;
      this.#keeps = persistent;
      this.#last = this.#numbers(core.host.stat(path, false, bigint));
      // That is told once.
      if (this.#isMissing(this.#last)) process.nextTick(() => { if (this.#timer) this.#tell(this.#last, this.#last); });
      this.#wait();
    }
    #numbers(found) { return found < 0 ? new Array(this.#bigint ? 18 : 14).fill(0) : found; }
    #isMissing(numbers) { return numbers.every((number) => !number); }
    #tell(now, before) { this.emit("change", core.toStats(now, this.#bigint), core.toStats(before, this.#bigint)); }
    #wait() {
      this.#timer = setTimeout(() => {
        core.host.later.stat((error, found) => {
          if (this.#timer === undefined) return;
          this.#wait();
          const now = this.#numbers(error === undefined ? found : -1), before = this.#last;
          // Not the time of the last access.
          const skipped = this.#bigint ? [10, 11] : [10];
          if (now.every((number, i) => number === before[i] || skipped.includes(i))) return;
          this.#last = now;
          this.#tell(now, before);
        }, this.#path, false, this.#bigint);
      }, this.#interval);
      if (!this.#keeps) this.#timer.unref();
    }
    stop() {
      if (this.#timer === undefined) return;
      clearTimeout(this.#timer);
      this.#timer = undefined;
      process.nextTick(() => { this.emit("stop"); });
    }
    #keep(keeps) {
      this.#keeps = keeps;
      this.#timer?.[keeps ? "ref" : "unref"]();
      return this;
    }
    ref() { return this.#keep(true); }
    unref() { return this.#keep(false); }
  }
  const watched = new Map();

  function watchFile(path, options, listener) {
    path = resolve(`${toPath(path)}`);
    if (options === null || typeof options !== "object") {
      listener = options;
      options = {};
    }
    wantFunction(listener, "listener");
    const { persistent = true, interval = 5007, bigint = false } = options;
    let watcher = watched.get(path);
    if (!watcher) {
      wantNumber(interval, "interval");
      watcher = new StatWatcher(path, !!bigint, min(interval, 2 ** 31 - 1), !!persistent);
      watched.set(path, watcher);
    }
    watcher.on("change", listener);
    return watcher;
  }
  function unwatchFile(path, listener) {
    path = resolve(`${toPath(path)}`);
    const watcher = watched.get(path);
    if (!watcher) return;
    if (typeof listener === "function") watcher.removeListener("change", listener);
    else watcher.removeAllListeners("change");
    if (watcher.listenerCount("change") > 0) return;
    watcher.stop();
    watched.delete(path);
  }
  return { changes, unwatchFile, watch, watchFile };
})
