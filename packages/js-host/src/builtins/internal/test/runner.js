// Node's test runner: tests, suites and their hooks, and what is told about them. What Node does
// is known from its documentation and from what it prints.
//
// Tests are told of in the order they were made in, whatever order they end in: `reported` is the
// number of those below a test that were. Only those of a test whose own turn it is are.
(function (natives, require, process) {
  "use strict";
  const { invalidType, wantFunction, wantInteger, wantNumber, wantObject, wantSignal } = require("internal/errors");
  const { current, within } = require("internal/async-context");
  const { failure, isFailure } = require("internal/test/failure");
  const given = require("internal/test/options");
  // Tests may replace the global ones.
  const { setTimeout, clearTimeout, setInterval, clearInterval, setImmediate, AbortController, Promise, Error } = globalThis;
  const { relative } = require("path");

  const LONGEST = 2 ** 31 - 1;
  const CANCELLED = "test did not finish before its parent and was cancelled";
  const NEVER = "Promise resolution is still pending but the event loop has already resolved";
  const kTest = Symbol("test");
  const nothing = () => {};

  function now() {
    const [seconds, nanoseconds] = natives.elapsed();
    return seconds * 1000 + nanoseconds / 1e6;
  }
  const isPromise = (value) => value !== null && (typeof value === "object" || typeof value === "function") && typeof value.then === "function";
  const isGiven = (value) => value !== undefined && value !== false;

  // Where the call of `start` is in the program.
  function placeOf(start) {
    const holder = {};
    const { stackTraceLimit, prepareStackTrace } = Error;
    try {
      Error.stackTraceLimit = 10;
      Error.prepareStackTrace = undefined;
      Error.captureStackTrace(holder, start);
    } finally {
      Error.stackTraceLimit = stackTraceLimit;
      Error.prepareStackTrace = prepareStackTrace;
    }
    for (let line of holder.stack.split("\n").slice(1)) {
      line = line.trim().slice(3);
      if (line.endsWith(")")) line = line.slice(line.indexOf(" (") + 2, -1);
      const [, file, row, column] = /^(?:async )?(.+):(\d+):(\d+)$/.exec(line) ?? [];
      if (file === undefined || file.startsWith("node:")) continue;
      return { line: +row, column: +column, file: file.startsWith("file:") ? natives.urlToPath(file) ?? file : file };
    }
    return undefined;
  }
  // The start of a file, for what has no other place.
  const startOf = (file) => ({ line: 1, column: 1, file });

  // ---------- What stops a test ----------

  // `promise` never resolves: it is rejected when the test has to end.
  class Limit {
    #timer;
    #signal;
    #onAbort;
    constructor(timeout, signal) {
      this.promise = new Promise((resolve, reject) => { this.stop = reject; });
      this.promise.catch(nothing);
      if (timeout !== undefined && timeout !== Infinity) {
        this.#timer = setTimeout(() => this.stop(failure(`test timed out after ${timeout}ms`, "testTimeoutFailure")), timeout);
      }
      if (signal !== undefined) {
        this.#signal = signal;
        this.#onAbort = () => this.stop(aborted(signal));
        if (signal.aborted) this.#onAbort();
        else signal.addEventListener("abort", this.#onAbort);
      }
    }
    end() {
      if (this.#timer !== undefined) clearTimeout(this.#timer);
      this.#signal?.removeEventListener("abort", this.#onAbort);
    }
  }
  function aborted(signal) {
    const { reason } = signal;
    try { if (reason !== null && typeof reason === "object") reason.failureType = "testAborted"; } catch { /* It is frozen. */ }
    return failure(reason, "testAborted");
  }

  // Calls a function of a test in its context. Those that take one argument more than there are
  // get a callback.
  function call(test, run, self, args) {
    const context = new Map(current()).set(kTest, test);
    if (run.length !== args.length + 1) return within(context, run, self, args);
    return new Promise((resolve, reject) => {
      let calls = 0;
      let end;
      const called = new Promise((...both) => { end = both; });
      const done = (error) => {
        if (++calls === 2) test.fail("callback invoked multiple times", "multipleCallbackInvocations");
        end[error ? 1 : 0](error);
      };
      const result = within(context, run, self, [...args, done]);
      if (isPromise(result)) {
        result.then(nothing, nothing);
        called.catch(nothing);
        reject(failure("passed a callback but also returned a Promise", "callbackAndPromisePresent"));
      } else called.then(resolve, reject);
    });
  }

  // ---------- Options ----------

  function wantTimeout(timeout) {
    if (timeout !== undefined && timeout !== null && timeout !== Infinity) wantNumber(timeout, "options.timeout", 0, LONGEST);
    return timeout ?? undefined;
  }
  function toConcurrency(value, inherited, isSuite) {
    if (value === undefined || value === null) return inherited;
    if (typeof value === "boolean") return !value ? 1 : isSuite ? Infinity : Math.max(natives.parallelism() - 1, 1);
    if (typeof value !== "number") throw invalidType("options.concurrency", ["boolean", "number"], value);
    wantInteger(value, "options.concurrency", 1, 2 ** 32 - 1);
    return value;
  }

  // `expectFailure`: whether, why, and what the error has to be like.
  function toExpected(value) {
    if (!isGiven(value)) return undefined;
    if (value === true) return {};
    if (typeof value === "string") return value === "" ? {} : { label: value };
    if (typeof value === "object" && value !== null && natives.typeOf(value) !== "RegExp") {
      const keys = Object.keys(value);
      if (keys.length > 0 && keys.every((key) => key === "label" || key === "match")) return { label: value.label, match: value.match };
    }
    return { match: value };
  }

  // ---------- Tests ----------

  class Test {
    parent;
    subtests = [];
    reported = 0;
    settled = false;
    passed = false;
    error = null;
    hooks = { before: [], after: [], beforeEach: [], afterEach: [] };
    // Those that wait for others to end, and how many run.
    #waiting = [];
    #running = 0;
    #isStarting = false;
    #isLaunched = false;
    #isTold = false;
    #diagnostics = [];
    #before;
    #limit;
    #controller;
    #finish;
    #fn;
    #body;
    #timeout;
    #signal;

    constructor(harness, parent, kind, name, options, fn, place) {
      this.harness = harness;
      this.parent = parent;
      this.kind = kind;
      this.id = harness.nextId++;
      this.nesting = parent === undefined ? -1 : parent.nesting + 1;
      this.name = name;
      this.place = place ?? startOf(harness.file);
      this.#fn = fn;
      const { timeout, concurrency, signal, skip, todo, only, plan } = options;
      this.#timeout = wantTimeout(timeout) ?? (kind === "test" ? harness.timeout : undefined);
      this.concurrency = toConcurrency(concurrency, parent?.concurrency ?? 1, kind === "suite");
      wantSignal(signal, "options.signal");
      this.#signal = signal;
      this.isSkipped = isGiven(skip);
      this.isTodo = isGiven(todo) || parent?.isTodo === true;
      this.reason = typeof skip === "string" ? skip : typeof todo === "string" ? todo : "";
      this.expected = toExpected(options.expectFailure) ?? (parent?.expected && {});
      this.only = Boolean(only);
      if (only) harness.wantsOnly();
      this.planned = plan;
      this.done = new Promise((resolve) => { this.#finish = resolve; });
      this.startTime = undefined;
      this.endTime = undefined;
    }

    // ---------- What tests see ----------

    get isSuite() { return this.kind === "suite"; }
    get isRunning() { return this.#isLaunched && !this.settled; }
    get context() {
      const { SuiteContext, TestContext } = require("internal/test/contexts");
      return this.made ??= this.isSuite ? new SuiteContext(this) : new TestContext(this);
    }
    get signal() {
      if (this.#controller === undefined) {
        this.#controller = new AbortController();
        if (this.settled) this.#controller.abort();
      }
      return this.#controller.signal;
    }
    names() { return this.nesting < 0 ? [] : [...this.parent.names(), this.name]; }
    get duration() { return this.startTime === undefined ? 0 : (this.endTime ?? now()) - this.startTime; }

    // ---------- Below it ----------

    // Makes one below this one: `kind` is "test" or "suite".
    add(kind, name, options, fn, place) {
      // The program did not wait for its parent, or that would not end.
      if (this.settled) return this.harness.addLate(kind, name, options, fn, place);
      const test = new Test(this.harness, this, kind, name, options, fn, place);
      this.subtests.push(test);
      this.plan?.count();
      if (test.isSuite) test.build();
      return test;
    }
    // The body of a suite runs when it is made.
    build() {
      if (this.isSkipped) return;
      try {
        const result = call(this, this.#fn, this.context, [this.context]);
        if (isPromise(result)) {
          this.#body = result;
          result.then(nothing, nothing);
        }
      } catch (error) { this.#body = { error }; }
    }
    start() {
      if (!this.isFile) this.number = ++this.parent.count;
      this.harness.tell("test:enqueue", { ...this.#told(), type: this.kind, testId: this.id, ...this.place });
      this.parent.#waiting.push(this);
      this.parent.#startMore();
      return this.done;
    }
    count = 0;
    #startMore() {
      if (this.#isStarting) return;
      this.#isStarting = true;
      while (this.#waiting.length > 0 && this.#running < this.concurrency) {
        const next = this.#waiting.shift();
        if (next.settled) continue;
        this.#running++;
        next.#isLaunched = true;
        next.harness.tell("test:dequeue", { ...next.#told(), type: "test", testId: next.id, ...next.place });
        next.run().then(nothing, (error) => next.harness.broken(error));
      }
      this.#isStarting = false;
    }

    // ---------- Running ----------

    async run() {
      this.startTime = now();
      if (this.isSkipped) {
        this.pass();
        this.settle();
        return;
      }
      const limit = this.#limit = new Limit(this.#timeout, this.#signal);
      try {
        if (this.#signal?.aborted) throw aborted(this.#signal);
        const before = this.parent.ready();
        if (before !== undefined) await this.#orStop(before);
        if (this.isSuite) await this.#runSuite();
        else await this.#runTest();
        this.pass();
      } catch (error) { this.fail(error, "testCodeFailure"); }
      limit.end();
      if (!this.isSuite) {
        for (let test = this.parent; test !== undefined; test = test.parent) {
          for (const hook of test.hooks.afterEach) await this.#clean("afterEach", hook);
        }
      }
      for (const hook of this.hooks.after) await this.#clean("after", hook);
      this.made?.release?.();
      this.settle();
    }
    #orStop(promise) { return Promise.race([this.#limit.promise, promise]); }

    async #runTest() {
      const above = [];
      for (let test = this.parent; test !== undefined; test = test.parent) above.unshift(...test.hooks.beforeEach);
      for (const hook of above) await this.#orStop(this.#hook("beforeEach", hook));
      if (this.planned !== undefined && this.planned !== null) this.context.plan(this.planned);
      // Hooks of a test that it asks for from now on run at once.
      this.#before = null;
      const result = call(this, this.#fn, this.context, [this.context]);
      if (isPromise(result)) await this.#orStop(result);
      if (this.#before !== null) {
        try { await this.#orStop(this.#before); } catch (error) { throw isFailure(error) && error.failureType === "hookFailed" ? error.cause : error; }
      }
      await this.#orStop(this.#allBelow());
      await this.plan?.check(this.#limit.promise);
    }
    async #runSuite() {
      const body = this.#body;
      if (isPromise(body)) await this.#orStop(body);
      else if (body !== undefined) throw body.error;
      const before = this.ready();
      if (before !== undefined) await this.#orStop(before);
      this.subtests = this.subtests.filter((test) => this.harness.isWanted(test));
      for (const test of this.subtests) test.start();
      await this.#orStop(this.#allBelow());
    }
    async #allBelow() {
      for (let at = 0; at < this.subtests.length; at++) if (!this.subtests[at].settled) await this.subtests[at].done;
    }

    // ---------- Hooks ----------

    // Runs what comes before those below, once: a promise until that is done.
    ready() {
      if (this.#before === undefined) {
        this.#before = null;
        for (const hook of this.hooks.before) this.#runBefore(hook);
      }
      return this.#before ?? undefined;
    }
    #runBefore(hook) {
      const former = this.#before;
      const promise = former === null ? this.#hook("before", hook) : former.then(() => this.#hook("before", hook));
      this.#before = promise;
      promise.then(() => { if (this.#before === promise) this.#before = null; }, nothing);
    }
    addHook(kind, fn, options, start) {
      if (fn === null || typeof fn !== "function") wantFunction(fn, "fn");
      wantObject(options, "options");
      const hook = { fn, timeout: wantTimeout(options.timeout), signal: options.signal, place: placeOf(start) };
      wantSignal(options.signal, "options.signal");
      this.hooks[kind].push(hook);
      if (kind === "before" && this.#before !== undefined) this.#runBefore(hook);
    }
    async #hook(kind, { fn, timeout, signal }) {
      const limit = new Limit(timeout, signal);
      try {
        const result = call(this, fn, this.context, [this.context]);
        if (isPromise(result)) await Promise.race([limit.promise, result]);
      } catch (error) {
        if (!isFailure(error)) throw failure(error, "hookFailed");
        throw kind === "before" ? error : failure(`failed running ${kind} hook`, "hookFailed");
      } finally { limit.end(); }
    }
    async #clean(kind, hook) {
      try { await this.#hook(kind, hook); } catch (error) { this.fail(error, "hookFailed"); }
    }

    // ---------- The end ----------

    pass() {
      if (this.settled || this.error !== null) return;
      if (this.expected !== undefined && !this.isSkipped) this.fail("test was expected to fail but passed", "expectedFailure", true);
      else this.passed = true;
    }
    fail(error, type, isFinal = false) {
      if (this.settled || this.error !== null) return;
      if (!isFailure(error)) error = failure(error, type);
      this.passed = false;
      const { expected } = this;
      if (expected !== undefined && !isFinal && error.failureType === "testCodeFailure") {
        const wrong = expected.match === undefined ? undefined : require("internal/test/contexts").mismatch(error.cause, expected.match);
        if (wrong === undefined) {
          this.passed = true;
          return;
        }
        error = failure(wrong, "testCodeFailure");
      }
      this.error = error;
    }
    // It is not to run.
    drop() {
      this.isUnwanted = this.settled = true;
      this.#finish();
    }
    // Ends it from outside.
    stop(error, type) {
      this.fail(error, type, true);
      this.#limit?.stop(this.error);
    }
    get isCancelled() { return ["cancelledByParent", "testAborted", "testTimeoutFailure"].includes(this.error?.failureType); }
    get counts() { return !this.passed && !this.isTodo && !this.isSkipped; }

    settle(why = CANCELLED) {
      if (this.settled) return;
      // None of them starts any more.
      this.#waiting.length = 0;
      for (const test of this.subtests) {
        if (test.settled) continue;
        test.stop(why, "cancelledByParent");
        if (test.number === undefined && !test.isFile) test.number = ++this.count;
        test.settle(why);
      }
      if (this.passed) {
        const failed = this.subtests.filter((test) => test.counts).length;
        if (failed > 0) {
          this.passed = false;
          this.error = failure(`${failed} subtest${failed > 1 ? "s" : ""} failed`, "subtestsFailed");
        }
      }
      this.settled = true;
      this.endTime = this.startTime === undefined ? undefined : now();
      this.#controller?.abort();
      this.harness.tell("test:complete", this.#result(true));
      const { parent } = this;
      if (this.#isLaunched) parent.#running--;
      parent.flush();
      this.#finish();
      parent.#startMore();
    }

    // ---------- What is told ----------

    #told() { return { name: this.name, nesting: this.nesting }; }
    #result(isEarly) {
      const details = { __proto__: null, duration_ms: this.duration, type: this.kind };
      if (this.error !== null) details.error = this.error;
      if (isEarly) details.passed = this.passed;
      const all = { ...this.#told(), testNumber: this.number, testId: this.id, details, ...this.place };
      if (this.isSkipped) all.skip = this.reason || true;
      else if (this.isTodo) all.todo = this.reason || true;
      else if (this.expected !== undefined) all.expectFailure = this.expected.label ?? true;
      return all;
    }
    diagnostic(message) { this.#diagnostics.push(message); }

    get #isNext() { return this.parent === undefined || (this.parent.subtests[this.parent.reported] === this && this.parent.#isNext); }
    // Tells of those below that are done, if it is their turn.
    flush() {
      if (!this.#isNext) return;
      while (this.reported < this.subtests.length) {
        const next = this.subtests[this.reported];
        next.flush();
        if (!next.settled) return;
        if (!next.isUnwanted) next.report();
        this.reported++;
      }
    }
    #reportStart() {
      if (this.#isTold || this.parent === undefined) return;
      this.#isTold = true;
      this.parent.#reportStart();
      this.harness.tell("test:start", { ...this.#told(), testId: this.id, ...this.place });
    }
    report() {
      const { harness, nesting, place } = this;
      this.#reportStart();
      if (this.count > 0) harness.tell("test:plan", { nesting: nesting + 1, count: this.count, ...place });
      harness.countOf(this);
      harness.tell(this.passed ? "test:pass" : "test:fail", this.#result(false));
      for (const message of this.#diagnostics) harness.tell("test:diagnostic", { nesting, message, level: "info", ...place });
      // It may be one of very many.
      this.subtests = [];
      this.reported = 0;
      this.#fn = undefined;
    }

    // Those that run now and have none below them that do.
    *running() {
      let found = false;
      for (const test of this.subtests) {
        if (!test.isRunning) continue;
        found = true;
        yield* test.running();
      }
      if (!found && this.parent !== undefined) yield this;
    }
  }

  // ---------- All of a program ----------

  class Harness {
    nextId = 0;
    counts = { __proto__: null, tests: 0, failed: 0, passed: 0, cancelled: 0, skipped: 0, todo: 0, topLevel: 0, suites: 0 };
    success = true;
    #tell;
    #ended;
    #begun = false;
    #isEnding = false;
    #held = 0;
    #alive;
    #messages = [];
    #saidOnly = false;
    #only = false;
    #ready = Promise.resolve();
    #atEnd = [];

    // `tell(type, data)` gets what is told, and `ended()` is called after that.
    constructor({ tell, ended = nothing, file = process.argv[1], names, skipped, only = false, timeout, concurrency = 1, isFile = false }) {
      this.#tell = tell;
      this.#ended = ended;
      this.names = names;
      this.skipped = skipped;
      this.isFile = isFile;
      this.timeout = timeout;
      this.file = file;
      this.#only = only;
      this.onlyIsAsked = only;
      this.root = new Test(this, undefined, "root", "<root>", { concurrency }, nothing);
      this.start = now();
    }
    get hasBegun() { return this.#begun; }
    get hasEnded() { return this.#isEnding; }
    get isIdle() { return this.#held === 0; }
    tell(type, data) { this.#tell(type, { __proto__: null, ...data }); }
    // Nothing starts before `promise` is resolved.
    waitFor(promise) { this.#ready = Promise.all([this.#ready, promise]); }
    atEnd(run) { this.#atEnd.push(run); }
    broken(error) { setImmediate(() => { throw error; }); }

    // Keeps the program going while tests run: they may wait for nothing the program knows of.
    #hold(by) {
      this.#held += by;
      if (this.#held > 0) this.#alive ??= setInterval(nothing, LONGEST);
      else if (this.#alive !== undefined) {
        clearInterval(this.#alive);
        this.#alive = undefined;
        this.idle?.();
      }
    }
    // Adds one to the root, which starts when the script or what else runs now is done.
    add(kind, name, options, fn, place) {
      const test = this.root.add(kind, name, options, fn, place);
      this.schedule(test);
      return test.done.then(nothing);
    }
    schedule(test) {
      this.#hold(1);
      const start = () => {
        this.#begun = true;
        // It was cancelled.
        if (test.settled) return;
        if (this.isWanted(test)) {
          test.start();
          return;
        }
        test.drop();
        this.root.flush();
      };
      // Later ones start at once.
      if (this.#begun) start();
      else this.#ready.then(start);
      test.done.then(() => this.#hold(-1));
    }
    addLate(kind, name, options, fn, place) {
      const test = new Test(this, this.root, kind, name, options, fn, place);
      test.fail("test could not be started because its parent finished", "parentAlreadyFinished", true);
      this.root.subtests.push(test);
      this.schedule(test);
      return test;
    }

    // ---------- Which run ----------

    wantsOnly() {
      if (this.onlyIsAsked) return;
      if (!this.isFile) this.#only = true;
    }
    #sayOnly() {
      if (this.onlyIsAsked || !this.isFile || this.#saidOnly) return;
      this.#saidOnly = true;
      this.#messages.push("'only' and 'runOnly' require the --test-only command-line option.");
    }
    runsOnly() {
      this.wantsOnly();
      this.#sayOnly();
    }
    isWanted(test) {
      // It stands for a file without tests.
      if (test.isWhole) return true;
      if (this.#only && !this.#isOnly(test)) return false;
      const names = test.names();
      if (this.skipped.some((pattern) => isNamed(pattern, names))) return false;
      const isWanted = this.names.length === 0 || this.#hasNamed(test, names);
      if (isWanted && test.only) this.#sayOnly();
      return isWanted;
    }
    #hasNamed(test, names) {
      return this.names.some((pattern) => isNamed(pattern, names)) || (test.isSuite && test.subtests.some((one) => this.#hasNamed(one, [...names, one.name])));
    }
    #isOnly(test) {
      if (test.only || hasOnly(test)) return true;
      for (let above = test.parent; above.parent !== undefined; above = above.parent) {
        if (!above.isSuite) return !above.runsOnly;
        if (hasOnly(above)) return false;
        if (above.only) return true;
      }
      return false;
    }

    // ---------- The end ----------

    countOf(test) {
      this.#count(test.isSuite, test.passed, test.isSkipped, test.isTodo, test.isCancelled, test.nesting === 0);
    }
    // The same, from what another program told.
    countTold(data, passed) {
      this.#count(data.details.type === "suite", passed, data.skip !== undefined, data.todo !== undefined, ["cancelledByParent", "testAborted", "testTimeoutFailure"].includes(data.details.error?.failureType), data.nesting === 0);
    }
    #count(isSuite, passed, isSkipped, isTodo, isCancelled, isTop) {
      const { counts } = this;
      if (isTop) counts.topLevel++;
      if (!passed && !isSkipped && !isTodo) this.success = false;
      if (isSuite) {
        counts.suites++;
        return;
      }
      counts.tests++;
      counts[isSkipped ? "skipped" : isTodo ? "todo" : isCancelled ? "cancelled" : passed ? "passed" : "failed"]++;
    }

    say(message) { this.#messages.push(message); }
    async end() {
      if (this.#isEnding) return;
      this.#isEnding = true;
      const { root, counts } = this;
      const place = startOf(this.file);
      let failed, where;
      for (const { fn, timeout, signal, place: at } of root.hooks.after) {
        const limit = new Limit(timeout, signal);
        try { await Promise.race([limit.promise, call(root, fn, root.context, [root.context])]); } catch (error) {
          failed ??= isFailure(error) ? failure("failed running after hook", "hookFailed") : failure(error, "hookFailed");
          where ??= at;
        } finally { limit.end(); }
      }
      for (const run of this.#atEnd) {
        try { await run(); } catch (error) { failed ??= failure(error, "hookFailed"); }
      }
      if (failed !== undefined) {
        this.success = false;
        root.count++;
        const about = { name: this.file, nesting: 0, testId: this.nextId++, ...place, ...where };
        this.tell("test:start", about);
        this.tell("test:fail", { ...about, testNumber: root.count, details: { __proto__: null, duration_ms: now() - this.start, type: "test", error: failed } });
      }
      const diagnostic = (message) => this.tell("test:diagnostic", { nesting: 0, message, level: "info", ...place });
      const duration = now() - this.start;
      this.tell("test:plan", { nesting: 0, count: root.count, ...place });
      this.#messages.forEach(diagnostic);
      if (!this.isFile) {
        for (const [word, count] of [["tests", counts.tests], ["suites", counts.suites], ["pass", counts.passed], ["fail", counts.failed], ["cancelled", counts.cancelled], ["skipped", counts.skipped], ["todo", counts.todo], ["duration_ms", duration]]) diagnostic(`${word} ${count}`);
      }
      this.tell("test:summary", { success: this.success, counts, duration_ms: duration, file: this.file });
      await this.#ended(this.success);
    }
    // Somebody ends the program: tells what ran, and that nothing more does.
    interrupt() {
      const tests = [...this.root.running()].map(({ name, nesting, place }) => ({ __proto__: null, name, nesting, ...place }));
      this.tell("test:interrupted", { tests });
      for (const test of this.root.subtests) {
        if (test.settled) continue;
        test.stop(NEVER, "cancelledByParent");
        if (!test.isFile) test.number ??= ++this.root.count;
        test.settle(NEVER);
      }
      return this.end();
    }
  }
  const isNamed = (pattern, names) => {
    for (let count = names.length; count > 0; count--) {
      for (const name of [names[count - 1], names.slice(0, count).join(" ")]) {
        pattern.lastIndex = 0;
        if (pattern.test(name)) return true;
      }
    }
    return false;
  };
  const hasOnly = (test) => test.isSuite && test.subtests.some((one) => one.only || hasOnly(one));

  // ---------- The program's own ----------

  let main;
  // The harness that the functions of `node:test` add to. It is made when one first does.
  function harness() {
    if (main === undefined) {
      main = require("internal/test/report").ofProgram(Harness);
      watch();
      process.on("beforeExit", () => { main.end(); });
      if (given.forceExit) {
        main.idle = () => setImmediate(() => {
          if (main.isIdle) main.end().then(() => setImmediate(() => process.exit()));
        });
      }
    }
    return main;
  }
  // While `run` runs and what it waits for, another one is.
  async function during(other, run) {
    const former = main;
    main = other;
    watch();
    try { return await run(); } finally { main = former; }
  }

  const running = () => current()?.get(kTest);
  let isWatching = false;
  // Errors that nothing catches are those of the test that started what threw them.
  function watch() {
    if (isWatching) return;
    isWatching = true;
    for (const type of ["uncaughtException", "unhandledRejection"]) process.on(type, (error) => { uncaught(error, type); });
  }
  function uncaught(error, type) {
    const test = running();
    if (main === undefined || main.hasEnded || (test === undefined && !main.hasBegun)) throw error;
    if (test !== undefined && test.parent !== undefined && !test.settled && test.error === null) {
      test.stop(error, type);
      return;
    }
    process.exitCode = 1;
    if (test !== undefined && test.parent !== undefined) {
      const { file, line, column } = test.place;
      main.say(`Error: Test "${test.name}" at ${relative(process.cwd(), file)}:${line}:${column} generated asynchronous activity after the test ended. This activity created the error "${error}" and would have caused the test to fail, but instead triggered an ${type} event.`);
    } else {
      main.say(`Error: A resource generated asynchronous activity after the test ended. This activity created the error "${error}" which triggered an ${type} event, caught by the test runner.`);
    }
  }

  // ---------- The functions ----------

  // The arguments of `test` and `describe`: each may be missing.
  function toArguments(name, options, fn) {
    if (typeof name === "function") fn = name;
    else if (name !== null && typeof name === "object") {
      fn = options;
      options = name;
      ({ name } = options);
    } else if (typeof options === "function") fn = options;
    if (options === null || typeof options !== "object") options = {};
    if (typeof fn !== "function") fn = nothing;
    if (typeof name !== "string" || name === "") name = fn === nothing ? "<anonymous>" : fn.name || "<anonymous>";
    return [name, options, fn];
  }
  function add(kind, start, args, more) {
    let [name, options, fn] = toArguments(...args);
    if (more !== undefined) options = { ...options, ...more };
    return addTo(running(), kind, name, options, fn, placeOf(start));
  }
  function addTo(parent, kind, name, options, fn, place) {
    if (parent === undefined || parent.parent === undefined) return (parent?.harness ?? harness()).add(kind, name, options, fn, place);
    if (!parent.isSuite && parent.runsOnly && !options.only) return Promise.resolve();
    const test = parent.add(kind, name, options, fn, place);
    // Those of a suite start with it.
    if (!parent.isSuite && !test.settled && test.parent === parent) {
      if (parent.harness.isWanted(test)) test.start();
      else {
        parent.subtests.pop();
        return Promise.resolve();
      }
    }
    return test.done.then(nothing);
  }
  const functions = { test: undefined, describe: undefined };
  for (const [name, kind] of [["test", "test"], ["describe", "suite"]]) {
    const make = functions[name] = { [name](...args) { return add(kind, make, args); } }[name];
    for (const word of ["expectFailure", "skip", "todo", "only"]) {
      const own = make[word] = { [word](...args) { return add(kind, own, args, { [word]: true }); } }[word];
    }
  }
  for (const kind of ["before", "after", "beforeEach", "afterEach"]) {
    const own = functions[kind] = { [kind](fn, options = {}) { (running() ?? harness().root).addHook(kind, fn, options, own); } }[kind];
  }

  return { Harness, Test, addTo, during, functions, isPromise, now, placeOf, running, toArguments };
})
