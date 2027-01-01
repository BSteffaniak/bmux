// The options of Node's test runner, from the command line and from the program that runs this
// file (see files.js).
(function (natives, require, process) {
  "use strict";
  const { invalidValue, outOfRange } = require("internal/errors");
  const { isArray } = Array;

  // A pattern for names: `/text/flags`, or the text of an expression.
  function toPattern(text, name) {
    if (natives.typeOf(text) === "RegExp") return text;
    const [, source, flags] = /^\/(.*)\/([a-z]*)$/s.exec(text) ?? [undefined, text, ""];
    try { return new RegExp(source, flags); } catch (error) {
      const wrong = invalidValue(name, text, `is an invalid regular expression. ${error.message}`);
      throw wrong;
    }
  }
  const toPatterns = (all, name) => (all === undefined ? [] : isArray(all) ? all : [all]).map((one) => toPattern(one, name));

  function toShard(text) {
    const found = /^(\d+)\/(\d+)$/.exec(text);
    if (!found) throw invalidValue("--test-shard", text, "must be in the form of <index>/<total>");
    return { index: +found[1], total: +found[2] };
  }

  // Names and values in turn.
  const given = natives.testOptions();
  const pairs = [];
  for (let i = 0; i < given.length; i += 2) pairs.push([given[i], given[i + 1]]);
  const all = (name) => pairs.filter(([one]) => one === name).map(([, value]) => value);
  const last = (name) => all(name).at(-1);
  // What is no number counts as not given, as in Node.
  const number = (name) => {
    const value = Math.trunc(Number(last(name)));
    return value > 0 ? value : undefined;
  };

  const orNone = (values) => (values.length > 0 ? values : undefined);
  const limit = (name) => {
    const value = Math.trunc(Number(last(name) ?? 0)) || 0;
    if (value < 0 || value > 100) throw outOfRange(name, ">= 0 && <= 100", value);
    return value;
  };

  return {
    toPatterns,
    // What is to be told of which parts of the scripts ran, if it is.
    coverage: () => (last("--experimental-test-coverage") === undefined ? undefined : {
      maps: natives.sourceMapsSupport()[0],
      cwd: process.cwd(), include: orNone(all("--test-coverage-include")), exclude: orNone(all("--test-coverage-exclude")),
      thresholds: { line: limit("--test-coverage-lines"), branch: limit("--test-coverage-branches"), function: limit("--test-coverage-functions") },
    }),
    // Those that the files of a run get, too.
    passedOn: pairs.filter(([name]) => ["--test-name-pattern", "--test-skip-pattern", "--test-only", "--test-timeout", "--test-update-snapshots", "--test-force-exit", "--experimental-test-module-mocks"].includes(name)),
    // Whether a run started this program for one of its files.
    isFile: last("--test-file") !== undefined,
    names: () => toPatterns(all("--test-name-pattern"), "--test-name-pattern"),
    skipped: () => toPatterns(all("--test-skip-pattern"), "--test-skip-pattern"),
    only: last("--test-only") !== undefined,
    timeout: number("--test-timeout"),
    concurrency: number("--test-concurrency"),
    isolation: last("--test-isolation") ?? "process",
    forceExit: last("--test-force-exit") !== undefined,
    updateSnapshots: last("--test-update-snapshots") !== undefined,
    mocksModules: last("--experimental-test-module-mocks") !== undefined,
    setup: last("--test-global-setup"),
    watch: last("--watch") !== undefined,
    shard: () => (last("--test-shard") === undefined ? undefined : toShard(last("--test-shard"))),
    reporters: all("--test-reporter"),
    destinations: all("--test-reporter-destination"),
  };
})
