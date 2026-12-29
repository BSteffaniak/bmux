// `node --watch`: runs a program, and again whenever a file changes that counts. Also what
// `node --test --watch` hears of changes with.
(function (natives, require, process) {
  "use strict";
  const { fail } = require("internal/errors");
  const { spawn } = require("child_process");
  const { existsSync, readdirSync, statSync, watch } = require("fs");
  const { basename, dirname, join, resolve } = require("path");
  const { fileURLToPath } = require("url");
  const { inspect } = require("util");
  const { randomUUID } = require("crypto");
  const { setInterval, setTimeout, clearTimeout } = require("timers");
  const { isArray } = Array;

  // Changes that come this soon after each other are one, in milliseconds. (As in Node.)
  const TOGETHER = 200;
  const LONGEST = 2 ** 31 - 1;

  const isDirectory = (path) => Boolean(statSync(path, { throwIfNoEntry: false })?.isDirectory());

  // As `watching.rs` has it.
  function stampOf(path) {
    const found = statSync(path, { throwIfNoEntry: false, bigint: true });
    if (found === undefined) return "";
    return `${found.mtimeNs / 1000000000n}.${`${found.mtimeNs % 1000000000n}`.padStart(9, "0")} ${found.size}`;
  }

  // Calls `changed(paths)` with the files that changed, among those it is told of. Directories are
  // watched, not files: what replaces a file is another one.
  class Watched {
    #changed;
    #files = new Set();
    #watchers = new Map();
    // Directories where all counts, also in those below.
    #trees = new Set();
    #news = new Set();
    #timer;
    #isClosed = false;

    constructor(changed) { this.#changed = changed; }
    // With `stamp`, it may have changed since.
    add(file, stamp) {
      file = resolve(file);
      this.#files.add(file);
      this.#hold(dirname(file));
      if (stamp !== undefined && stamp !== stampOf(file)) this.#tell(file);
    }
    // Only these files count from now on.
    keep(files) {
      this.#files = new Set([...files].map((file) => resolve(file)));
      const wanted = new Set([...this.#files].map((file) => dirname(file)));
      for (const directory of this.#watchers.keys()) if (!wanted.has(directory) && !this.#trees.has(directory)) this.#drop(directory);
      for (const directory of wanted) this.#hold(directory);
    }
    // All in `directory` counts, but nothing of packages.
    addTree(directory) {
      const waiting = [resolve(directory)];
      while (waiting.length > 0) {
        const next = waiting.pop();
        if (this.#trees.has(next)) continue;
        this.#trees.add(next);
        this.#hold(next);
        let all = [];
        try { all = readdirSync(next, { withFileTypes: true }); } catch { /* It is gone, or closed to us. */ }
        for (const one of all) if (one.isDirectory() && one.name !== "node_modules" && one.name !== ".git") waiting.push(join(next, one.name));
      }
    }
    // The same with all there is, for a path that a person named.
    addAll(path) {
      path = resolve(path);
      if (isDirectory(path)) this.#watchers.set(path, this.#listen(path, true, (name) => this.#tell(join(path, name))));
      else this.add(path);
    }
    #listen(path, recursive, heard) {
      const watcher = watch(path, { recursive }, (type, name) => { if (name !== null) heard(name, type); });
      watcher.on("error", () => { this.#drop(path); });
      return watcher;
    }
    #hold(directory) {
      if (this.#isClosed || this.#watchers.has(directory)) return;
      try {
        this.#watchers.set(directory, this.#listen(directory, false, (name, type) => this.#heard(directory, name, type)));
      } catch (error) {
        if (error.code !== "ENOENT" && error.code !== "ENOTDIR" && error.code !== "EACCES") throw error;
      }
    }
    #drop(directory) {
      this.#watchers.get(directory)?.close();
      this.#watchers.delete(directory);
      this.#trees.delete(directory);
    }
    #heard(directory, name, type) {
      const path = join(directory, name);
      if (type === "rename") {
        // The directory itself is gone: another may take its place.
        if (name === basename(directory) && !existsSync(directory)) this.#drop(directory);
        else if (this.#trees.has(directory) && name !== "node_modules" && name !== ".git" && isDirectory(path)) this.addTree(path);
      }
      if (this.#files.has(path) || this.#trees.has(directory)) this.#tell(path);
    }
    #tell(path) {
      this.#news.add(path);
      this.#timer ??= setTimeout(() => {
        this.#timer = undefined;
        const news = this.#news;
        this.#news = new Set();
        this.#changed(news);
      }, TOGETHER);
    }
    close() {
      this.#isClosed = true;
      clearTimeout(this.#timer);
      for (const directory of [...this.#watchers.keys()]) this.#drop(directory);
    }
  }

  // The files that a message of a program says it is made of. (Node sends those, too, and so do
  // programs that load files in ways of their own.) Each comes with its stamp, if there is one.
  function filesIn(message, trustsScript = true) {
    if (!trustsScript && message?.word !== WORD) return [];
    const files = [];
    const list = (name) => (isArray(message?.[name]) ? message[name].filter((one) => typeof one === "string") : []);
    files.push(...list("watch:require"));
    for (const url of list("watch:import")) {
      try { files.push(fileURLToPath(url)); } catch { /* It is no file. */ }
    }
    return files.map((file) => [file, message.stamp]);
  }
  // What a program finds in NODE_OPTIONS is not that it should watch, too.
  const OPTION = /(^|\s)--watch(?:(?:-path|-kill-signal)(?:=|\s+)(?:"(?:[^"\\]|\\.)*"|\S)+|-preserve-output)?(?=\s|$)/g;
  // Only the program itself knows it, not its script.
  const WORD = randomUUID();
  // The variables for a program, which is to tell of its files if `isOfModules`.
  function variables(env, isOfModules = true) {
    env = { ...env, WATCH_REPORT_DEPENDENCIES: "1" };
    if (isOfModules) env.BMUX_JS_WATCHED = WORD;
    if (env.NODE_OPTIONS !== undefined) env.NODE_OPTIONS = env.NODE_OPTIONS.replace(OPTION, "$1").trim();
    return env;
  }

  function command(args, paths, files, options, keepsOutput, trustsScript, signal = "SIGTERM") {
    const { stdout } = process;
    const isOfModules = paths.length === 0;
    if (require("os").constants.signals[signal] === undefined) throw fail(TypeError, "ERR_UNKNOWN_SIGNAL", `Unknown signal: ${signal}`);
    const env = variables(process.env, isOfModules);
    const name = inspect(args.slice(options).join(" "));
    const say = (color, text) => {
      const isColored = stdout.isTTY && stdout.getColorDepth() > 2;
      stdout.write(isColored ? `\x1b[${color}m${text}\x1b[39m\n` : `${text}\n`);
    };

    // Those that count whatever the program loads.
    const always = files.map((file) => resolve(file));
    if (isOfModules && args.length > options && args[options] !== "-") always.push(resolve(args[options]));

    // The program that runs, and a promise of its exit code.
    let child, over;
    function start() {
      const own = child = spawn(process.execPath, args, { stdio: isOfModules ? ["inherit", "inherit", "inherit", "ipc"] : "inherit", env });
      const loaded = new Set(always);
      let isDone = false;
      own.on("message", (message) => {
        for (const [file, stamp] of filesIn(message, trustsScript)) {
          loaded.add(file);
          watched.add(file, stamp);
        }
      });
      over = new Promise((done) => {
        const end = (code) => {
          if (isDone) return;
          isDone = true;
          if (!isStopping) {
            const [color, word] = code === 0 ? [34, "Completed"] : [31, "Failed"];
            say(color, `${word} running ${name}. Waiting for file changes before restarting...`);
          }
          // Its files are those of the last run that worked, and what later ones loaded.
          if (code === 0 && isOfModules) watched.keep(loaded);
          own.isOver = true;
          done(code ?? 0);
        };
        // All that it told is heard by then.
        own.on("close", end);
        own.on("error", (error) => {
          process.stderr.write(`${error}\n`);
          end(1);
        });
      });
    }
    let isStopping = false;
    async function stop(by) {
      if (child.isOver) return 0;
      isStopping = true;
      child.kill(by);
      const timer = setTimeout(() => { say(34, "Waiting for graceful termination..."); }, 1000);
      const code = await over;
      clearTimeout(timer);
      isStopping = false;
      return code;
    }

    let isRestarting = false, isOutdated = false;
    async function restart() {
      isOutdated = true;
      if (isRestarting) return;
      isRestarting = true;
      while (isOutdated && !isEnding) {
        isOutdated = false;
        if (!keepsOutput && stdout.isTTY) stdout.write("\x1bc");
        say(32, `Restarting ${name}`);
        await stop(signal);
        if (!isEnding) start();
      }
      isRestarting = false;
    }

    let isEnding = false;
    for (const by of ["SIGINT", "SIGTERM"]) {
      process.on(by, async () => {
        if (isEnding) {
          // Somebody insists.
          child.kill("SIGKILL");
          return;
        }
        isEnding = true;
        const code = await stop(by);
        process.exit(code);
      });
    }

    const watched = new Watched(restart);
    for (const path of paths) watched.addAll(path);
    for (const file of always) watched.add(file);
    // It goes on also when there is nothing to watch yet.
    setInterval(() => {}, LONGEST);
    start();
  }
  return { Watched, command, filesIn, variables };
})
