// What `--experimental-test-coverage` tells: which lines, branches and functions of the files ran.
// It is made of the files that `NODE_V8_COVERAGE` has the programs write, as Node makes it.
(function (natives, require) {
  "use strict";
  const { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync } = require("fs");
  const { fileURLToPath } = require("url");
  const path = require("path");

  const isFile = /^coverage-\d+-\d+-\d+\.json$/;

  // The functions of each script, by its path, in every run that a file of `directory` tells of
  // and that is not among `known`, and the map of it.
  function read(directory, known, wants) {
    const scripts = new Map();
    const names = existsSync(directory) ? readdirSync(directory) : [];
    for (const name of names.filter((one) => isFile.test(one) && !known.has(one)).sort()) {
      known.add(name);
      let told;
      // One that is no JSON is of a program that was ended just then.
      try { told = JSON.parse(readFileSync(path.join(directory, name), "utf8")); } catch { continue; }
      for (const { url, functions } of told.result) {
        if (!url.startsWith("file:")) continue;
        const file = fileURLToPath(url);
        if (!scripts.has(file)) scripts.set(file, wants(file) ? { runs: [], map: undefined } : undefined);
        const script = scripts.get(file);
        script?.runs.push(functions);
        if (script) script.map ??= told["source-map-cache"]?.[url];
      }
    }
    return scripts;
  }
  // The functions of a run by their places. Two may have the same: a script, and a function that is
  // all of it.
  function byPlace(functions) {
    const all = new Map();
    for (const one of functions) {
      const [{ startOffset, endOffset }] = one.ranges;
      let place = `${startOffset}-${endOffset}`;
      while (all.has(place)) place += "+";
      all.set(place, one);
    }
    return all;
  }

  // Several runs of a script as one. (Node takes the first only of those that differ in what is
  // behind a `?`.)
  function merged([first, ...others]) {
    const all = byPlace(first);
    for (const functions of others) {
      for (const [place, one] of byPlace(functions)) {
        const other = all.get(place);
        all.set(place, other === undefined ? one : both(other, one));
      }
    }
    const start = (one) => one.ranges[0].startOffset, end = (one) => one.ranges[0].endOffset;
    return [...all.values()].sort((a, b) => start(a) - start(b) || end(b) - end(a));
  }
  // Two runs of a function. Of its parts, those stay that neither ran, and those that ran at a
  // count of their own.
  function both(one, other) {
    const isBlockCoverage = one.isBlockCoverage || other.isBlockCoverage;
    if (!other.isBlockCoverage) return { ...one, isBlockCoverage };
    if (!one.isBlockCoverage) return other;
    const [whole, ...parts] = one.ranges, [otherWhole, ...otherParts] = other.ranges;
    const counted = parts.filter(({ count }) => count > 0).map((range) => ({ ...range }));
    for (const range of otherParts) {
      if (range.count === 0) continue;
      const same = counted.find((each) => each.startOffset === range.startOffset && each.endOffset === range.endOffset);
      if (same === undefined) counted.push({ ...range });
      else same.count += range.count;
    }
    const missed = [];
    for (const range of parts) {
      for (const with_ of otherParts) {
        if (range.count > 0 || with_.count > 0) continue;
        const startOffset = Math.max(range.startOffset, with_.startOffset), endOffset = Math.min(range.endOffset, with_.endOffset);
        if (startOffset < endOffset) missed.push({ startOffset, endOffset, count: 0 });
      }
    }
    return { ...one, isBlockCoverage, ranges: [{ ...whole, count: whole.count + otherWhole.count }, ...counted, ...missed] };
  }

  // The lines of a text, and which of them comments leave out.
  function linesOf(text, ofEmpty) {
    const lines = [];
    let start = 0, isOff = false, left = 0;
    for (const { 0: end, index } of [...text.matchAll(/\r?\n/g), { 0: "", index: text.length }]) {
      if (end === "" && start === index && start > 0) break;
      const line = text.slice(start, index);
      const one = { line: lines.length + 1, start, end: index, count: start === index ? ofEmpty : 0, isIgnored: isOff || left > 0 };
      lines.push(one);
      start = index + end.length;
      const next = left > 0 || isOff ? null : /\/\* node:coverage ignore next(?: (\d+))? \*\//.exec(line);
      left = next ? Number(next[1] ?? 1) : Math.max(left - 1, 0);
      isOff = isOff ? !line.includes("/* node:coverage enable */") : line.includes("/* node:coverage disable */");
    }
    return lines;
  }

  const percent = (covered, total) => (total === 0 ? 100 : covered / total * 100);
  const words = ["Line", "Branch", "Function"];
  const withPercents = (sums) => {
    for (const word of words) sums[`covered${word}Percent`] = percent(sums[`covered${word}Count`], sums[`total${word}Count`]);
    return sums;
  };

  // `ofEmpty` is the count of empty lines that are in no range: as in Node, those of a source that
  // a map tells of count as covered.
  function toFile(file, text, all, ofEmpty = 0) {
    const lines = linesOf(text, ofEmpty), functions = [], branches = [];
    let coveredFunctionCount = 0, coveredBranchCount = 0;
    all.forEach(({ functionName, ranges, isBlockCoverage }, i) => {
      ranges.forEach((range, j) => {
        const { startOffset, endOffset, count } = range;
        let first, isIgnored = true;
        for (const line of lines) {
          if (line.end < startOffset || line.start >= endOffset) continue;
          first ??= line;
          isIgnored &&= line.isIgnored;
          if (startOffset <= line.start && endOffset >= line.end) line.count = count;
        }
        if (isBlockCoverage) {
          branches.push({ line: first?.line, count });
          if (count > 0 || isIgnored) coveredBranchCount++;
        }
        // (The first is the script itself.)
        if (j > 0 || i === 0) return;
        // (As Node counts them: a loop in it says more.)
        functions.push({ name: functionName, count: Math.max(...ranges.map((one) => one.count)), line: first?.line });
        if (count > 0 || isIgnored) coveredFunctionCount++;
      });
    });
    const told = lines.filter((line) => !line.isIgnored).map(({ line, count }) => ({ line, count }));
    return withPercents({
      path: file,
      totalLineCount: lines.length, totalBranchCount: branches.length, totalFunctionCount: functions.length,
      coveredLineCount: lines.filter(({ count, isIgnored }) => count > 0 || isIgnored).length, coveredBranchCount, coveredFunctionCount,
      coveredLinePercent: 0, coveredBranchPercent: 0, coveredFunctionPercent: 0,
      functions, branches, lines: told,
    });
  }

  // `summary` of the event `test:coverage`. Lists of patterns that are `undefined` were not given.
  function summary({ directory, known = new Set(), cwd, include, exclude, thresholds, maps }) {
    const matches = (file, patterns) => patterns.some((one) => path.matchesGlob(path.relative(cwd, file), one) || path.matchesGlob(file, one));
    const wants = (file) => {
      if (include !== undefined && !matches(file, include)) return false;
      if (exclude !== undefined) { if (matches(file, exclude)) return false; }
      else if (matches(file, require("internal/test/files").PATTERNS)) return false;
      return include !== undefined || !file.split(path.sep).includes("node_modules");
    };
    const textOf = (file) => { try { return readFileSync(file, "utf8"); } catch { return undefined; } };
    const files = [], sources = new Map();
    for (const [file, script] of read(directory, known, wants)) {
      const functions = script === undefined ? [] : merged(script.runs);
      if (functions.length === 0) continue;
      if (maps && script.map !== undefined) {
        const { inSources } = require("internal/source-maps");
        const pathOf = (url) => (url.startsWith("file:") ? fileURLToPath(url) : undefined);
        let isMissing = false;
        const wanted = (url) => {
          const source = pathOf(url);
          if (source !== undefined && !wants(source)) return undefined;
          const text = source === undefined ? undefined : textOf(source);
          isMissing ||= text === undefined;
          return text;
        };
        const found = inSources(functions, script.map, wanted);
        for (const { url, text, functions: own } of found) {
          const source = pathOf(url) ?? url;
          if (!wants(source)) continue;
          // (Several files may come from one.)
          if (!sources.has(source)) sources.set(source, { text, runs: [] });
          sources.get(source).runs.push(own);
        }
        // (Where there is no source to show, the file itself is.)
        if (found.length > 0 || !isMissing) continue;
      }
      const text = textOf(file);
      if (text === undefined) continue;
      // (A byte order mark counts only in what `require` ran.)
      const isCounted = functions[0].ranges[0].endOffset >= text.length;
      files.push(toFile(file, isCounted ? text : text.replace(/^\ufeff/, ""), functions));
    }
    for (const [source, { text, runs }] of sources) files.push(toFile(source, text, merged(runs), 1));
    files.sort((a, b) => a.path.localeCompare(b.path));
    const totals = { totalLineCount: 0, totalBranchCount: 0, totalFunctionCount: 0, coveredLineCount: 0, coveredBranchCount: 0, coveredFunctionCount: 0 };
    for (const one of files) for (const key of Object.keys(totals)) totals[key] += one[key];
    return { workingDirectory: cwd, files, totals: withPercents(totals), thresholds };
  }

  // ---------- For a harness ----------

  // Counts for what `options` say (see options.js), in this program and those that it starts with
  // `variables`.
  class Coverage {
    #options;
    #directory;
    #isOwn = false;
    #known = new Set();
    constructor(options) {
      this.#options = options;
      this.#directory = natives.coverageDirectory();
      if (this.#directory !== undefined) return;
      this.#directory = mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-coverage-"));
      this.#isOwn = true;
      natives.startCoverage(this.#directory);
    }
    get variables() { return { NODE_V8_COVERAGE: this.#directory }; }
    // The summary, and what is to be said of numbers that are too low.
    end() {
      natives.takeCoverage();
      const told = summary({ ...this.#options, directory: this.#directory, known: this.#known });
      const errors = words.filter((word) => told.totals[`covered${word}Percent`] < told.thresholds[word.toLowerCase()])
        .map((word) => `Error: ${told.totals[`covered${word}Percent`].toFixed(2)}% ${word.toLowerCase()} coverage does not meet threshold of ${told.thresholds[word.toLowerCase()]}%.`);
      return { summary: told, errors };
    }
    close() {
      if (!this.#isOwn) return;
      natives.stopCoverage();
      rmSync(this.#directory, { recursive: true, force: true });
    }
  }
  return { Coverage };
})
