// `fs.opendir`: directories that are read name by name.
(function (natives, require, process) {
  "use strict";
  const { fail, wantFunction, wantInteger } = require("internal/errors");
  const { Dirent, checked, constants, isDirectory, named, stepsLater, stepsNow, toOptions, toPath } = require("internal/files");
  const { UV_DIRENT_DIR, UV_DIRENT_LINK } = constants;
  const closed = () => fail(Error, "ERR_DIR_CLOSED", "Directory handle was closed");

  class Dir {
    #path;
    #options;
    // Names and types that were read, and the directories below that were not.
    #list;
    #at = 0;
    #directory;
    #below = [];
    #isClosed = false;
    // What waits for its turn, and what is done now.
    #waiting = [];

    constructor(list, path, options) {
      if (list === undefined) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "handle" argument must be specified');
      this.#list = list;
      this.#path = this.#directory = path;
      this.#options = options ?? {};
    }
    get path() { return this.#path; }

    *#next() {
      const { encoding, recursive } = this.#options;
      while (this.#at >= this.#list.length) {
        const directory = this.#below.shift();
        if (directory === undefined) return null;
        this.#list = checked(yield ["list", directory], "opendir", directory);
        this.#directory = directory;
        this.#at = 0;
      }
      const name = this.#list[this.#at], type = this.#list[this.#at + 1];
      this.#at += 2;
      if (recursive) {
        const whole = require("path").join(`${this.#directory}`, named(name));
        if (type === UV_DIRENT_DIR || (type === UV_DIRENT_LINK && (yield* isDirectory(whole)))) this.#below.push(whole);
      }
      return new Dirent(named(name, encoding), type, this.#directory);
    }

    // One after the other, in the order they were asked for.
    #later(steps, callback) {
      this.#waiting.push([steps, callback]);
      if (this.#waiting.length === 1) this.#go();
    }
    #go() {
      const [steps, callback] = this.#waiting[0];
      stepsLater(steps.call(this), (...results) => {
        this.#waiting.shift();
        if (this.#waiting.length > 0) this.#go();
        callback(...results);
      });
    }
    #start(steps, callback) {
      if (callback === undefined) {
        return new Promise((resolve, reject) => {
          if (this.#isClosed) throw closed();
          this.#later(steps, (error, found) => (error ? reject(error) : resolve(found)));
        });
      }
      if (this.#isClosed) throw closed();
      wantFunction(callback, "callback");
      this.#later(steps, callback);
      return undefined;
    }
    #now() {
      if (this.#isClosed) throw closed();
      if (this.#waiting.length > 0) {
        throw fail(Error, "ERR_DIR_CONCURRENT_OPERATION", "Cannot do synchronous work on directory handle with concurrent asynchronous operations");
      }
    }
    *#nothing() {}

    read(callback) { return this.#start(this.#next, callback); }
    readSync() {
      this.#now();
      return stepsNow(this.#next());
    }
    close(callback) {
      const started = this.#start(this.#nothing, callback);
      this.#isClosed = true;
      return started;
    }
    closeSync() {
      this.#now();
      this.#isClosed = true;
    }
    async *entries() {
      try {
        for (let entry; (entry = await this.read()) !== null;) yield entry;
      } finally {
        if (!this.#isClosed) this.closeSync();
      }
    }
    [Symbol.dispose]() { if (!this.#isClosed) this.closeSync(); }
    async [Symbol.asyncDispose]() { if (!this.#isClosed) await this.close(); }
  }
  Object.defineProperty(Dir.prototype, Symbol.asyncIterator, { value: Dir.prototype.entries, writable: true, configurable: true });

  // Opens a directory: what is in it is read at once.
  function opendir(how, path, options) {
    path = toPath(path);
    options = toOptions(options, { encoding: "utf8" });
    if (options.bufferSize !== undefined) wantInteger(options.bufferSize, "options.bufferSize", 1, 4294967295);
    return how((list) => new Dir(checked(list, "opendir", path), path, options), "list", path);
  }
  return { Dir, opendir };
})
