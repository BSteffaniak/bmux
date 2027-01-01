// Source maps: Node's `SourceMap` and what uses it. The maps are read by source_maps.rs.
(function (natives, require) {
  "use strict";
  const { invalidType } = require("internal/errors");

  // The fields of an entry in the list of numbers; -1 stands for none.
  const FIELDS = 6;
  const SOURCE = 2, LINE = 3, COLUMN = 4, NAME = 5;

  // The entries of the map `payload`, in the order of the code.
  function read({ sections, sources, names, mappings }) {
    const [entries, allSources, allNames] = natives.readSourceMap(JSON.stringify({ sections, sources, names, mappings }));
    return { entries, sources: allSources, names: allNames, count: entries.length / FIELDS };
  }

  // The number of the last entry of `map` that is not behind that place, or -1.
  function last({ entries, count }, line, column) {
    let first = 0, left = count;
    while (left > 1) {
      const step = left >> 1, at = (first + step) * FIELDS;
      if (line < entries[at] || (line === entries[at] && column < entries[at + 1])) left = step;
      else { first += step; left -= step; }
    }
    const at = first * FIELDS;
    return count === 0 || (first === 0 && (line < entries[0] || (line === entries[0] && column < entries[at + 1]))) ? -1 : first;
  }

  class SourceMap {
    #payload;
    #lineLengths;
    #map;
    constructor(payload, { lineLengths } = { __proto__: null }) {
      if (payload === null || typeof payload !== "object") throw invalidType("payload", "object", payload);
      this.#map = read(payload);
      this.#payload = structuredClone(payload);
      this.#lineLengths = lineLengths === undefined ? undefined : [...lineLengths];
    }
    get payload() { return structuredClone(this.#payload); }
    get lineLengths() { return this.#lineLengths === undefined ? undefined : [...this.#lineLengths]; }
    findEntry(line, column) {
      const number = last(this.#map, line, column);
      if (number < 0) return {};
      const { entries, sources, names } = this.#map;
      const fields = entries.slice(number * FIELDS, (number + 1) * FIELDS);
      const has = fields[SOURCE] >= 0;
      return {
        generatedLine: fields[0], generatedColumn: fields[1],
        originalSource: has ? sources[fields[SOURCE]] : undefined,
        originalLine: has ? fields[LINE] : undefined, originalColumn: has ? fields[COLUMN] : undefined,
        name: fields[NAME] < 0 ? undefined : names[fields[NAME]],
      };
    }
    // These count from 1, and what is behind the start of an entry is as far behind its origin.
    findOrigin(lineNumber, columnNumber) {
      const entry = this.findEntry(lineNumber - 1, columnNumber - 1);
      if (entry.originalSource === undefined) return {};
      return {
        name: entry.name, fileName: entry.originalSource,
        lineNumber: lineNumber - 1 - entry.generatedLine + entry.originalLine + 1,
        columnNumber: columnNumber - 1 - entry.generatedColumn + entry.originalColumn + 1,
      };
    }
  }

  const found = new Map();
  function findSourceMap(path) {
    if (typeof path !== "string") return undefined;
    if (!path.startsWith("file:")) path = require("path").resolve(path);
    const known = natives.foundSourceMap(path);
    if (known === undefined) return undefined;
    const [text, lineLengths] = known;
    const last = found.get(path);
    if (last?.text === text) return last.map;
    const map = new SourceMap(JSON.parse(text), { lineLengths });
    found.set(path, { text, map });
    return map;
  }

  // ---------- Coverage ----------

  // What `functions` of a script, which has the map `data`, say of its sources: for each one that
  // `textOf(url)` has, its URL, its text and its functions, of which the first is the source itself.
  // As Node, a range goes from the entry it starts in to that of its last character.
  function inSources(functions, { data, lineLengths }, textOf) {
    const map = read(data), { entries, sources, count } = map;
    const starts = startsOf(lineLengths.map((length) => length + 1));
    // (Of a script with a byte order mark, that counts in the ranges.)
    const mark = functions[0].ranges[0].endOffset >= starts.at(-1) + 1 ? 1 : 0;
    const placed = (offset) => {
      const at = Math.max(offset - mark, 0), line = before(starts, at);
      return last(map, line, at - starts[line]);
    };
    const field = (number, which) => entries[number * FIELDS + which];
    const all = sources.map((url, source) => {
      const text = url === null ? undefined : data.sourcesContent?.[source] ?? textOf(url);
      let first = Infinity, end = -1;
      for (let i = 0; i < count; i++) {
        if (field(i, SOURCE) !== source) continue;
        first = Math.min(first, field(i, LINE));
        end = Math.max(end, field(i, LINE));
      }
      if (typeof text !== "string" || end < 0) return undefined;
      const lines = startsOf([...text.matchAll(/[^\n]*(?:\n|$)/g)].map(([line]) => line.length));
      const offset = (number) => (field(number, LINE) < lines.length - 1 ? lines[field(number, LINE)] + field(number, COLUMN) : undefined);
      const whole = { ...functions[0].ranges[0], startOffset: lines[first] ?? 0, endOffset: lines[end + 1] ?? text.length };
      return { url, text, offset, functions: [{ ...functions[0], ranges: [whole] }] };
    });
    functions.forEach((one, i) => {
      const own = new Map();
      for (const range of i === 0 ? one.ranges.slice(1) : one.ranges) {
        const start = placed(range.startOffset);
        const source = start < 0 ? -1 : field(start, SOURCE);
        let end = placed(range.endOffset - 1);
        // (It may end in what comes from elsewhere.)
        while (end > start && field(end, SOURCE) !== source) end--;
        const startOffset = all[source]?.offset(start), endOffset = all[source]?.offset(end);
        if (startOffset === undefined || endOffset === undefined) continue;
        if (!own.has(source)) own.set(source, []);
        own.get(source).push({ startOffset, endOffset: endOffset + 1, count: range.count });
      }
      for (const [source, ranges] of own) {
        if (i === 0) all[source].functions[0].ranges.push(...ranges);
        else all[source].functions.push({ ...one, ranges });
      }
    });
    return all.filter((one) => one !== undefined);
  }
  // Where parts of these lengths start, and where the last one ends.
  function startsOf(lengths) {
    let at = 0;
    return [0, ...lengths.map((length) => (at += length))];
  }
  // The number of the last of `starts` that is not behind `at`.
  function before(starts, at) {
    let first = 0, left = starts.length;
    while (left > 1) {
      const step = left >> 1;
      if (at < starts[first + step]) left = step;
      else { first += step; left -= step; }
    }
    return first;
  }

  return { SourceMap, findSourceMap, inSources };
})
