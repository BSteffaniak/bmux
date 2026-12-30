// `node --watch`: runs a program, and again whenever a file changes that counts. Also what
// `node --test --watch` hears of changes with.
(function (natives, require, process) {
  "use strict";
  const host = natives.children();
  const { fail } = require("internal/errors");
  const { spawn } = require("child_process");
  const { existsSync, mkdtempSync, openSync, closeSync, readdirSync, readSync, rmSync, statSync, watch } = require("fs");
  const { tmpdir } = require("os");
  const { basename, dirname, join, resolve } = require("path");
  const { fileURLToPath } = require("url");
  const { inspect } = require("util");
  const { randomUUID } = require("crypto");
  const { setInterval, setTimeout, clearTimeout } = require("timers");
  const { isArray } = Array;

  // Changes that come this soon after each other are one, in milliseconds. (As in Node.)
  const TOGETHER = 200;
  const LONGEST = 2 ** 31 - 1;
  const isWindows = process.platform === "win32";

  const isDirectory = (path) => Boolean(statSync(path, { throwIfNoEntry: false })?.isDirectory());

  // As `watching.rs` has it.
  function stampOf(path) {
    const found = statSync(path, { throwIfNoEntry: false, bigint: true });
    if (found === undefined) return "";
    return `${found.mtimeNs / 1000000000n}.${`${found.mtimeNs % 1000000000n}`.padStart(9, "0")} ${found.size}`;
  }

  // Names there are the same however they are written.
  const keyOf = isWindows ? (path) => path.toLowerCase() : (path) => path;

  // Calls `changed(paths)` with the files that changed, among those it is told of. Directories are
  // watched, not files: what replaces a file is another one.
  class Watched {
    #changed;
    // By their keys.
    #files = new Map();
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
      this.#files.set(keyOf(file), file);
      this.#hold(dirname(file));
      if (stamp !== undefined && stamp !== stampOf(file)) this.#tell(file);
    }
    // Only these files count from now on.
    keep(files) {
      this.#files = new Map([...files].map((file) => resolve(file)).map((file) => [keyOf(file), file]));
      const wanted = new Set([...this.#files.values()].map((file) => dirname(file)));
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
      const file = this.#files.get(keyOf(path));
      if (file !== undefined || this.#trees.has(directory)) this.#tell(file ?? path);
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
  // What the programs of a script tell of their files. They have no channel to this one: each adds
  // lines to a file whose name is in a variable. Every run has another file.
  class Reports {
    #directory = mkdtempSync(join(tmpdir(), "bmux-js-watch-"));
    #count = 0;
    #now;

    constructor() {
      process.on("exit", () => rmSync(this.#directory, { recursive: true, force: true }));
      watch(this.#directory, () => this.read());
    }
    // `heard` gets the messages in the next file, whose name this is.
    next(heard) {
      if (this.#now !== undefined) closeSync(this.#now.file);
      const path = join(this.#directory, `${++this.#count}`);
      this.#now = { file: openSync(path, "wx+", 0o600), at: 0, rest: Buffer.alloc(0), heard };
      return path;
    }
    read() {
      const now = this.#now;
      if (now === undefined) return;
      const piece = Buffer.allocUnsafe(65536);
      for (let count; (count = readSync(now.file, piece, 0, piece.length, now.at)) > 0;) {
        now.at += count;
        const bytes = Buffer.concat([now.rest, piece.subarray(0, count)]);
        // A line may not be all there yet.
        const end = bytes.lastIndexOf("\n") + 1;
        now.rest = bytes.subarray(end);
        for (const line of bytes.toString("utf8", 0, end).split("\n")) {
          let message;
          try { message = JSON.parse(line); } catch { continue; }
          now.heard(message);
        }
      }
    }
  }

  // What a program finds in NODE_OPTIONS is not that it should watch, too.
  const OPTION = /(^|\s)--watch(?:(?:-path|-kill-signal)(?:=|\s+)(?:"(?:[^"\\]|\\.)*"|\S)+|-preserve-output)?(?=\s|$)/g;
  // Only the program itself knows it, not its script.
  const WORD = randomUUID();
  // The variables for a program, which is to tell of its files if `isOfModules`.
  function variables(env, isOfModules = true) {
    env = { ...env, WATCH_REPORT_DEPENDENCIES: "1" };
    if (isOfModules) env.BMUX_JS_WATCHED = WORD;
    // A script around this one leaves its files to this one.
    delete env.BMUX_JS_WATCHED_IN;
    if (env.NODE_OPTIONS !== undefined) env.NODE_OPTIONS = env.NODE_OPTIONS.replace(OPTION, "$1").trim();
    return env;
  }

  // How long what a script started may take to end after it, in milliseconds, and how often that is
  // looked at.
  const PATIENCE = 5000, PAUSE = 20;
  const pause = (time) => new Promise((done) => { setTimeout(done, time); });
  // On Windows a script is a job of the system, and nothing can be asked to end.

  // The arguments are those of `Watch`. A script of a package is a group of programs, or a job, that
  // begins with the one that is started here (`job.rs`).
  function command(args, paths, files, options, keepsOutput, trustsScript, isPackageScript, signal = "SIGTERM") {
    const { stdout } = process;
    const isOfModules = paths.length === 0;
    if (require("os").constants.signals[signal] === undefined) throw fail(TypeError, "ERR_UNKNOWN_SIGNAL", `Unknown signal: ${signal}`);
    const env = isPackageScript ? { ...process.env, BMUX_JS_WATCHED_JOB: "1" } : variables(process.env, isOfModules);
    const reports = isPackageScript && isOfModules ? new Reports() : undefined;
    const name = inspect(args.slice(options).join(" "));
    const say = (color, text) => {
      const isColored = stdout.isTTY && stdout.getColorDepth() > 2;
      stdout.write(isColored ? `\x1b[${color}m${text}\x1b[39m\n` : `${text}\n`);
    };

    // Those that count whatever the program loads.
    const always = files.map((file) => resolve(file));
    if (isOfModules && !isPackageScript && args.length > options && args[options] !== "-") always.push(resolve(args[options]));

    // The program that runs, and a promise of its exit code.
    let child, over;
    function start() {
      const loaded = new Set(always);
      const heard = (message) => {
        for (const [file, stamp] of filesIn(message, trustsScript)) {
          loaded.add(file);
          watched.add(file, stamp);
        }
      };
      if (reports !== undefined) env.BMUX_JS_WATCHED_IN = reports.next(heard);
      let job;
      if (isPackageScript && isWindows) {
        // The program joins it by that name.
        env.BMUX_JS_WATCHED_JOB = `Local\\bmux-js-${randomUUID()}`;
        job = host.makeJob(env.BMUX_JS_WATCHED_JOB);
        if (typeof job === "number" && job < 0) throw require("util")._errnoException(job, "makeJob");
      }
      const hasChannel = isOfModules && !isPackageScript;
      const own = child = spawn(process.execPath, args, { stdio: hasChannel ? ["inherit", "inherit", "inherit", "ipc"] : "inherit", env });
      own.job = job;
      let isDone = false;
      own.on("message", heard);
      over = new Promise((done) => {
        const end = (code, by) => {
          if (isDone) return;
          isDone = true;
          reports?.read();
          if (isPackageScript) forgetLater(own);
          if (isPackageScript && by === "SIGINT" && !isEnding) {
            // Ctrl-C came to the script, which had the terminal.
            isEnding = true;
            own.isOver = true;
            endRest(own).then(() => process.exit(130));
            return;
          }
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
    // Whether something of the script `own` still runs.
    function hasRest(own) {
      if (own.isGone || own.pid === undefined) return false;
      if (isWindows) return host.askJob(own.job, false) > 0;
      try {
        process.kill(-own.pid, 0);
        return true;
      } catch {
        return false;
      }
    }
    // The system may give the number of the group to others once all of it ended.
    function forgetLater(own) {
      const timer = setInterval(() => {
        if (hasRest(own)) return;
        own.isGone = true;
        if (isWindows) host.closeJob(own.job);
        clearInterval(timer);
      }, 500);
    }
    // Ends what a script left running when it ended.
    async function endRest(own) {
      const kill = (by) => {
        if (isWindows) return void host.askJob(own.job, true);
        try { process.kill(-own.pid, by); } catch { /* It ended just now. */ }
      };
      if (hasRest(own)) kill("SIGTERM");
      for (let left = PATIENCE / PAUSE; hasRest(own) && left > -PATIENCE / PAUSE; left--) {
        if (left <= 0 || isWindows) kill("SIGKILL");
        await pause(PAUSE);
      }
      // (The system has not ended what waits for a broken disk, say.)
      if (hasRest(own)) say(33, "What the script started does not end. Going on without it.");
    }
    let isStopping = false;
    async function stop(by) {
      if (isPackageScript) {
        const own = child;
        if (isWindows && by === "SIGINT" && !own.isOver) {
          // Ctrl-C came to all programs of the console, so also to the script.
          isStopping = true;
          await Promise.race([over, pause(PATIENCE)]);
          await stopFirst("SIGTERM");
          await endRest(own);
          return 130;
        }
        const code = await stopFirst("SIGTERM");
        await endRest(own);
        return code;
      }
      return stopFirst(by);
    }
    async function stopFirst(by) {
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
    if (isPackageScript) {
      // After Ctrl-Z.
      process.on("SIGCONT", () => { if (!child.isOver) child.kill("SIGCONT"); });
    }
    for (const by of isPackageScript ? ["SIGINT", "SIGTERM", "SIGHUP"] : ["SIGINT", "SIGTERM"]) {
      process.on(by, async () => {
        if (isEnding) {
          // Somebody insists.
          if (isPackageScript && isWindows) host.askJob(child.job, true);
          else if (isPackageScript && hasRest(child)) process.kill(-child.pid, "SIGKILL");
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
