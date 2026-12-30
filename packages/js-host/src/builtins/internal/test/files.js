// `run` of `node:test`, and `node --test`: runs files of tests, each in a program of its own.
(function (natives, require, process) {
  "use strict";
  const { invalidType, outOfRange, wantBoolean, wantFunction, wantInteger, wantNumber, wantObject, wantOneOf, wantSignal, wantString } = require("internal/errors");
  const { Harness, Test, during } = require("internal/test/runner");
  const { failure } = require("internal/test/failure");
  const { TestsStream, toReporters } = require("internal/test/report");
  const { Reader } = require("internal/test/wire");
  const given = require("internal/test/options");
  const { spawn } = require("child_process");
  const { pathToFileURL } = require("url");
  const path = require("path");
  const { Promise } = globalThis;
  const { isArray } = Array;

  // What names files of tests, as Node does.
  const ENDS = "{js,mjs,cjs,ts,mts,cts}";
  const PATTERNS = [`**/*.test.${ENDS}`, `**/*-test.${ENDS}`, `**/*_test.${ENDS}`, `**/test-*.${ENDS}`, `**/test.${ENDS}`, `**/test/**/*.${ENDS}`];

  function find(patterns, cwd) {
    const isMine = patterns.length > 0;
    const { globSync, statSync } = require("fs");
    const found = new Set();
    for (const pattern of isMine ? patterns : PATTERNS) {
      const isFound = isMine && statSync(path.resolve(cwd, pattern), { throwIfNoEntry: false }) !== undefined;
      const all = isFound ? [pattern] : globSync(pattern, { cwd, exclude: (name) => name === "node_modules" });
      for (const file of all) if (isFound || !statSync(path.resolve(cwd, file), { throwIfNoEntry: false })?.isDirectory()) found.add(path.normalize(file));
    }
    if (isMine && found.size === 0 && !patterns.some((one) => /[*?[\]{}()!+@]/.test(one))) return { missing: patterns.join(", ") };
    return { files: [...found].sort() };
  }

  const watching = () => require("internal/watch-mode");

  // ---------- A file ----------

  // What its program tells is told here, when it is this file's turn.
  class FileTest extends Test {
    #options;
    #child;
    #told = [];
    // The number of its tests, and whether one failed.
    #tests = 0;
    #hasFailed = false;
    #isOpen = false;
    // It gets its number when it is told of, if it is.
    isFile = true;

    constructor(harness, file, options) {
      const whole = path.resolve(options.cwd, file);
      super(harness, harness.root, "test", file, { signal: options.signal }, () => this.#start(whole), { line: 1, column: 1, file: whole });
      this.#options = options;
    }
    #start(file) {
      const { cwd, execArgv, argv, env, passedOn, workers, signal, loaded } = this.#options;
      const { coverage } = this.harness;
      const worker = workers.indexOf(undefined) < 0 ? workers.length : workers.indexOf(undefined);
      workers[worker] = this;
      return new Promise((resolve, reject) => {
        const reader = new Reader((type, data) => this.#take(type, data, file), (message) => this.#put("test:stdout", { file, message }));
        const child = this.#child = spawn(process.execPath, [...execArgv, file, ...argv], {
          cwd, stdio: loaded === undefined ? ["ignore", "pipe", "pipe"] : ["ignore", "pipe", "pipe", "ipc"],
          env: { ...(loaded === undefined ? env : watching().variables(env)), ...coverage?.variables, NODE_TEST_CONTEXT: "child-v8", NODE_TEST_WORKER_ID: `${worker + 1}`, BMUX_JS_TEST: ["--test-file", "", ...passedOn.flat()].join("\x1f") },
        });
        if (loaded !== undefined) child.on("message", (message) => loaded(file, watching().filesIn(message)));
        child.stdout.on("data", (bytes) => reader.take(bytes));
        child.stderr.setEncoding("utf8").on("data", (message) => this.#put("test:stderr", { file, message }));
        child.on("error", reject);
        const kill = () => { child.kill(); };
        signal?.addEventListener("abort", kill, { once: true });
        child.on("close", (exitCode, endedBy) => {
          signal?.removeEventListener("abort", kill);
          workers[worker] = undefined;
          reader.end();
          if (exitCode === 0 && !reader.isWhole) {
            reject(failure("part of what the file told about its tests was lost among its output: a result may be missing", "testCodeFailure"));
            return;
          }
          if (exitCode === 0 || (this.#hasFailed && endedBy === null)) {
            resolve();
            return;
          }
          reject(Object.assign(failure("test failed", "testCodeFailure"), { exitCode, signal: endedBy }));
        });
      });
    }
    get isRunning() { return this.#child !== undefined && !this.settled; }
    stop(...args) {
      this.#child?.kill();
      super.stop(...args);
    }

    #take(type, data, file) {
      if (data.file === undefined) data.file = file;
      if (type === "test:enqueue" || type === "test:dequeue" || type === "test:complete") {
        this.harness.tell(type, data);
        return;
      }
      if (type === "test:plan" && data.nesting === 0) return;
      if (type === "test:pass" || type === "test:fail") {
        this.#tests++;
        if (type === "test:fail" && data.skip === undefined && data.todo === undefined) this.#hasFailed = true;
      }
      this.#put(type, data);
    }
    #put(type, data) {
      this.#told.push([type, data]);
      if (this.#isOpen) this.#tell();
      // Which opens the file whose turn it is.
      else this.parent.flush();
    }
    #tell() {
      const { harness } = this;
      for (const [type, data] of this.#told.splice(0)) {
        if (type === "test:pass" || type === "test:fail") {
          if (data.nesting === 0) data.testNumber = ++this.parent.count;
          harness.countTold(data, type === "test:pass");
        }
        harness.tell(type, data);
      }
    }
    // It is its turn.
    flush() {
      this.#isOpen = true;
      this.#tell();
    }
    report() {
      this.flush();
      // Only a file without tests, or that failed itself, is a test.
      if (this.#tests > 0 && this.error === null) return;
      this.parent.count++;
      // (As Node has it: its number among the files, whatever the tests before it have.)
      this.number = this.parent.subtests.indexOf(this) + 1;
      super.report();
    }
  }

  // ---------- run() ----------

  const toList = (value, name) => {
    if (value === undefined) return [];
    if (!isArray(value)) throw invalidType(name, "Array", value);
    value.forEach((one, i) => { wantString(one, `${name}[${i}]`); });
    return value;
  };
  // One pattern or several; none are as if there was no list.
  function toGlobs(value, name) {
    if (value === undefined || value === null) return undefined;
    const all = toList(isArray(value) ? value : [value], name);
    return all.length > 0 ? all : undefined;
  }
  function wantShard(shard) {
    wantObject(shard, "options.shard");
    wantInteger(shard.total, "options.shard.total", 1);
    wantInteger(shard.index, "options.shard.index");
    if (shard.index < 1 || shard.index > shard.total) throw outOfRange("options.shard.index", `>= 1 && <= ${shard.total}`, shard.index);
  }
  function wantOptions(options) {
    wantObject(options, "options");
    const { files, watch, concurrency, isolation = "process", only, forceExit, setup, signal, timeout, shard, coverage, lineCoverage, branchCoverage, functionCoverage, coverageIncludeGlobs, coverageExcludeGlobs, globalSetupPath, rerunFailuresFilePath, env, cwd } = options;
    if (files !== undefined && !isArray(files)) throw invalidType("options.files", "Array", files);
    if (watch !== undefined) wantBoolean(watch, "options.watch");
    if (concurrency !== undefined && concurrency !== null && typeof concurrency !== "boolean") {
      if (typeof concurrency !== "number") throw invalidType("options.concurrency", ["boolean", "number"], concurrency);
      wantInteger(concurrency, "options.concurrency", 1, 2 ** 32 - 1);
    }
    wantOneOf(isolation, "options.isolation", ["process", "none"]);
    for (const [name, value] of [["only", only], ["forceExit", forceExit], ["coverage", coverage]]) if (value !== undefined) wantBoolean(value, `options.${name}`);
    for (const [name, value] of [["lineCoverage", lineCoverage], ["branchCoverage", branchCoverage], ["functionCoverage", functionCoverage]]) if (value !== undefined) wantNumber(value, `options.${name}`, 0, 100);
    for (const [name, value] of [["coverageIncludeGlobs", coverageIncludeGlobs], ["coverageExcludeGlobs", coverageExcludeGlobs]]) toGlobs(value, `options.${name}`);
    if (setup !== undefined && setup !== null) wantFunction(setup, "options.setup");
    wantSignal(signal, "options.signal");
    if (timeout !== undefined && timeout !== null && timeout !== Infinity) wantNumber(timeout, "options.timeout", 0, 2 ** 31 - 1);
    if (cwd !== undefined) wantString(cwd, "options.cwd");
    if (env !== undefined) wantObject(env, "options.env");
    if (shard !== undefined && shard !== null) wantShard(shard);
    const { unavailable } = require("internal/stand-ins");
    for (const [name, value] of [["watch\" and \"isolation", watch && isolation === "none"], ["rerunFailuresFilePath", rerunFailuresFilePath]]) {
      if (value) throw unavailable("test.run", ` with "${name}"`);
    }
    if (globalSetupPath !== undefined) wantString(globalSetupPath, "options.globalSetupPath");
  }

  function run(options = {}) {
    wantOptions(options);
    const names = given.toPatterns(options.testNamePatterns, "options.testNamePatterns");
    const skipped = given.toPatterns(options.testSkipPatterns, "options.testSkipPatterns");
    const stream = new TestsStream();
    const { only = false, timeout, lineCoverage: line = 0, branchCoverage: branch = 0, functionCoverage = 0 } = options;
    const coverage = options.coverage ? {
      cwd: options.cwd ?? process.cwd(), include: toGlobs(options.coverageIncludeGlobs), exclude: toGlobs(options.coverageExcludeGlobs),
      thresholds: { line, branch, function: functionCoverage },
    } : undefined;
    start({ ...options, coverage, names, skipped, only, timeout: timeout ?? undefined }, {
      tell: (type, data) => stream.tell(type, data),
      ended: () => stream.end(),
      ready: options.setup ? Promise.resolve(stream).then(options.setup) : undefined,
    });
    return stream;
  }
  // Those that are not for the file itself.
  const ownOptions = () => (process.execArgv ?? []).filter((one) => !/^--(?:watch|(?:experimental-)?test)(?:[-=]|$)/.test(one));

  // Runs what `options` say, and tells `report` of it. Returns the function that ends it early.
  function start(options, report) {
    const { names, skipped, only, timeout, signal, isolation = "process", concurrency = true, forceExit = false, shard, globalSetupPath: setup, cwd = process.cwd(), watch = false, coverage } = options;
    const isApart = isolation === "process";
    if (isApart && process.env.NODE_TEST_CONTEXT !== undefined) {
      process.emitWarning("node:test run() is being called recursively within a test file. skipping running files.");
      report.ended(true);
      return undefined;
    }
    function list() {
      let { files } = options;
      if (files === undefined) {
        const found = find(options.globPatterns ?? [], cwd);
        if (found.missing !== undefined) throw Object.assign(new Error(`Could not find '${found.missing}'`), { missing: found.missing });
        ({ files } = found);
      }
      return shard ? files.filter((file, i) => i % shard.total === shard.index - 1) : files;
    }
    const files = list();
    function harnessOf(first, ended) {
      const harness = new Harness({
        ...report, ended, names: isApart ? [] : names, skipped: isApart ? [] : skipped, only: !isApart && only, timeout: isApart ? undefined : timeout,
        file: path.resolve(cwd, first ?? ""), coverage,
      });
      if (isApart) harness.root.concurrency = concurrency === true ? Math.max(natives.parallelism() - 1, 1) : Number(concurrency) || 1;
      return harness;
    }
    const passedOn = [
      ...names.map((one) => ["--test-name-pattern", `${one}`]), ...skipped.map((one) => ["--test-skip-pattern", `${one}`]),
      ...given.passedOn.filter(([name]) => name === "--test-update-snapshots" || name === "--experimental-test-module-mocks"),
    ];
    if (only) passedOn.push(["--test-only", ""]);
    if (forceExit) passedOn.push(["--test-force-exit", ""]);
    if (timeout !== undefined && timeout !== Infinity) passedOn.push(["--test-timeout", `${timeout}`]);
    const all = {
      cwd, signal, passedOn, workers: [],
      execArgv: options.execArgv ?? ownOptions(), argv: toList(options.argv, "options.argv"), env: options.env ?? process.env,
    };
    let teardown;
    const prepare = async () => {
      await report.ready;
      if (setup === undefined) return;
      const module = await natives.importModule(`${pathToFileURL(path.resolve(cwd, setup))}`);
      await module.globalSetup?.();
      teardown = module.globalTeardown;
    };
    const apart = async (harness, those) => {
      const { root } = harness;
      root.subtests = those.map((file) => new FileTest(harness, file, all));
      for (const test of root.subtests) harness.schedule(test);
      await Promise.all(root.subtests.map((test) => test.done));
    };
    const failed = (error) => { process.nextTick(() => { throw error; }); };
    if (watch) return again({ all, apart, cwd, files, harnessOf, list, prepare, report, signal, finish: () => teardown?.(), isFound: options.files === undefined, failed });

    const harness = harnessOf(files[0], report.ended);
    const work = async () => {
      await prepare();
      if (isApart) await apart(harness, files);
      else await during(harness, () => here(harness, files, cwd));
      await harness.end();
      await teardown?.();
      if (forceExit) process.exit();
    };
    work().catch(failed);
    return () => harness.interrupt();
  }

  // Runs all files, and again those that a change concerns, until `signal` or the function it
  // returns ends that.
  function again({ all, apart, cwd, files, harnessOf, list, prepare, report, signal, finish, isFound, failed }) {
    const { Watched } = watching();
    // What each file is made of, as far as it was heard.
    const parts = new Map();
    let harness, isEnding = false, isRunning = false, success = true;
    const news = new Set();
    const whole = (file) => path.resolve(cwd, file);
    const watched = new Watched((changed) => {
      for (const one of changed) news.add(one);
      // It would tell of what is no more.
      if (isRunning) for (const test of harness.root.subtests) if (test.isRunning && isConcerned(test.name)) test.stop(new Error("The file changed while it ran"), "cancelledByParent");
      look().catch(failed);
    });
    const isConcerned = (file) => news.has(whole(file)) || [...parts.get(whole(file)) ?? []].some((one) => news.has(one));
    all.loaded = (file, loaded) => {
      if (!parts.has(file)) parts.set(file, new Set());
      for (const [one, stamp] of loaded) {
        parts.get(file).add(one);
        watched.add(one, stamp);
      }
    };
    async function round(those) {
      harness = harnessOf(those[0], (passed) => { success &&= passed; });
      await apart(harness, those);
      if (isEnding) return;
      await harness.end();
      report.tell("test:watch:drained", {});
    }
    async function look() {
      if (isRunning || isEnding) return;
      isRunning = true;
      while (news.size > 0 && !isEnding) {
        const before = new Set(files);
        if (isFound) {
          // A name that a person gave may be missing for now.
          try { files = list(); } catch { files = []; }
        }
        const isLess = [...before].some((file) => !files.includes(file));
        // As in Node, all run when one is gone.
        const those = files.filter((file) => isLess || !before.has(file) || isConcerned(file));
        news.clear();
        if (those.length === 0) continue;
        report.tell("test:watch:restarted", {});
        await round(those);
      }
      isRunning = false;
    }
    async function end() {
      if (isEnding) return;
      isEnding = true;
      watched.close();
      if (isRunning) await harness.interrupt();
      else await harnessOf(undefined, () => {}).end();
      await finish();
      report.ended(success);
    }
    if (isFound) watched.addTree(cwd);
    for (const file of files) watched.add(whole(file));
    isRunning = true;
    // (It is there before anything runs, for who ends it now.)
    harness = harnessOf(files[0], (passed) => { success &&= passed; });
    prepare().then(() => (isEnding ? undefined : round(files))).then(() => {
      isRunning = false;
      return look();
    }).catch(failed);
    if (signal?.aborted) process.nextTick(() => { end().catch(failed); });
    else signal?.addEventListener("abort", () => { end().catch(failed); }, { once: true });
    return end;
  }

  // Runs all files in this program: first each is loaded, then their tests run.
  async function here(harness, files, cwd) {
    const { root } = harness;
    let begin;
    harness.waitFor(new Promise((resolve) => { begin = resolve; }));
    for (const file of files) {
      const whole = path.resolve(cwd, file), count = root.subtests.length;
      harness.file = whole;
      let failed;
      try { await natives.importModule(`${pathToFileURL(whole)}`); } catch (error) { failed = { error }; }
      if (failed === undefined && root.subtests.length > count) continue;
      harness.add("test", file, {}, () => { if (failed !== undefined) throw failed.error; }, { line: 1, column: 1, file: whole });
      root.subtests.at(-1).isWhole = true;
    }
    begin();
    for (let at = 0; at < root.subtests.length; at++) await root.subtests[at].done;
  }

  // ---------- node --test ----------

  function command(patterns) {
    const shard = given.shard();
    if (shard !== undefined) wantShard(shard);
    const coverage = given.coverage();
    // Reporters are none of what the tests load.
    if (coverage !== undefined) natives.pauseCoverage(true);
    const { ready, tell, ended } = toReporters(), goOn = () => natives.pauseCoverage(false);
    if (coverage !== undefined) ready.then(goOn, goOn);
    let stop;
    try {
      stop = start({
        globPatterns: patterns, names: given.names(), skipped: given.skipped(), only: given.only, timeout: given.timeout, isolation: given.isolation,
        concurrency: given.concurrency ?? true, forceExit: given.forceExit, shard, globalSetupPath: given.setup, watch: given.watch, coverage,
      }, {
        tell, ready,
        ended(success) {
          ended();
          if (!success) process.exitCode = 1;
        },
      });
    } catch (error) {
      if (error.missing === undefined) throw error;
      process.stderr.write(`${error.message}\n`);
      process.exitCode = 1;
      return;
    }
    if (stop === undefined) return;
    for (const signal of ["SIGINT", "SIGTERM"]) {
      process.once(signal, () => {
        // When it watches, that is how it ends.
        if (!given.watch) process.exitCode = 1;
        stop().then(() => setImmediate(() => process.exit()));
      });
    }
  }
  return { PATTERNS, command, run };
})
