// Where what is told about tests goes: to a stream, to reporters, or to the program that runs
// this file.
(function (natives, require, process) {
  "use strict";
  const { invalidValue } = require("internal/errors");
  const { Readable } = require("stream");
  const given = require("internal/test/options");

  // What `run` returns: all that is told, which is also emitted under its name.
  class TestsStream extends Readable {
    constructor() { super({ objectMode: true, highWaterMark: Number.MAX_SAFE_INTEGER }); }
    _read() {}
    tell(type, data) {
      this.emit(type, data);
      this.push({ __proto__: null, type, data });
    }
    end() { this.push(null); }
  }

  const BUILT_IN = ["spec", "tap", "dot", "junit", "lcov"];
  async function load(name) {
    if (BUILT_IN.includes(name)) return require("test/reporters")[name];
    let reporter = await natives.importModule(name);
    reporter = reporter.default ?? reporter;
    // A class.
    if (typeof reporter === "function" && Object.getOwnPropertyDescriptor(reporter.prototype ?? {}, "constructor") !== undefined) return new reporter();
    return reporter;
  }
  function open(destination) {
    if (destination === "stdout") return process.stdout;
    if (destination === "stderr") return process.stderr;
    const fs = require("fs"), { dirname, resolve } = require("path");
    const path = resolve(destination);
    fs.mkdirSync(dirname(path), { recursive: true });
    return fs.createWriteStream(path);
  }

  // Tells the reporters that the options name: `ready` is resolved when they are loaded.
  function toReporters() {
    const reporters = given.reporters.length > 0 ? given.reporters : given.destinations.length > 0 ? [] : ["spec"];
    const destinations = given.destinations.length === 0 && reporters.length === 1 ? ["stdout"] : given.destinations;
    if (reporters.length !== destinations.length) throw invalidValue("--test-reporter", given.reporters, "must match the number of specified '--test-reporter-destination'");
    const streams = reporters.map(() => new TestsStream());
    const ready = Promise.all(reporters.map(async (name, i) => {
      const reporter = await load(name);
      const to = open(destinations[i]);
      const isOwn = to === process.stdout || to === process.stderr;
      const text = streams[i].compose(reporter);
      text.on("error", (error) => { setImmediate(() => { throw error; }); });
      text.pipe(to, { end: !isOwn });
    }));
    return {
      ready,
      tell(type, data) { for (const stream of streams) stream.tell(type, data); },
      ended() { for (const stream of streams) stream.end(); },
    };
  }

  // The harness for the program that uses `node:test`.
  function ofProgram(Harness) {
    const options = { names: given.names(), skipped: given.skipped(), only: given.only, timeout: given.timeout };
    const coverage = given.isFile ? undefined : given.coverage();
    if (given.isFile) {
      const { close, toParent } = require("internal/test/wire");
      process.on("exit", close);
      return new Harness({ ...options, isFile: true, tell: toParent, ended(success) { if (!success) process.exitCode = 1; } });
    }
    const { ready, tell, ended } = toReporters();
    const harness = new Harness({
      ...options, tell, coverage,
      ended(success) {
        ended();
        if (!success) process.exitCode = 1;
      },
    });
    harness.waitFor(ready);
    return harness;
  }
  return { TestsStream, ofProgram, toReporters };
})
