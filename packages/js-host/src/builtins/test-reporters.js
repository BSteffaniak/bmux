// Node's `node:test/reporters`: what is told about tests, as text.
(function (natives, require, process) {
  "use strict";
  const { Transform } = require("stream");
  const { inspect } = require("internal/inspect");
  const { isError } = require("internal/test/failure");
  const { relative } = require("path");
  const { Date } = globalThis;

  // ---------- For people ----------

  const COLORS = { green: "\x1b[32m", red: "\x1b[31m", yellow: "\x1b[33m", blue: "\x1b[34m", gray: "\x1b[90m" };
  const END = "\x1b[39m";
  const isColored = () => {
    if (process.env.FORCE_COLOR !== undefined) return require("tty").WriteStream.prototype.getColorDepth() > 2;
    return Boolean(process.stdout.isTTY) && process.stdout.getColorDepth() > 2;
  };
  const inColor = (color, text) => (isColored() ? `${COLORS[color]}${text}${END}` : text);
  const indent = (nesting) => "  ".repeat(nesting);

  // The line for a test that ended.
  function line(type, data) {
    let color = "green", sign = "\u2714 ", more = "";
    if (data.skip !== undefined) {
      [color, sign] = ["gray", "\ufe63 "];
      more = ` # ${typeof data.skip === "string" ? data.skip : "SKIP"}`;
    } else if (data.todo !== undefined) {
      if (type === "test:fail") [color, sign] = ["yellow", "\u26a0 "];
      more = ` # ${typeof data.todo === "string" ? data.todo : "TODO"}`;
    } else if (type === "test:fail") [color, sign] = ["red", "\u2716 "];
    if (data.expectFailure !== undefined) more = " # EXPECTED FAILURE";
    const { duration_ms: duration } = data.details;
    const took = duration ? ` ${inColor("gray", `(${duration}ms)`)}` : "";
    return `${inColor(color, `${sign}${data.name}${took}${more}`)}\n`;
  }
  function failed(data) {
    const { error } = data.details;
    const shown = inspect(error?.code === "ERR_TEST_FAILURE" ? error.cause : error, { colors: isColored(), breakLength: Infinity });
    return `${line("test:fail", data)}${shown.replace(/^/gm, "  ")}\n`;
  }
  const near = (file) => relative(process.cwd(), file);

  class SpecReporter extends Transform {
    // Tests that started and did not end, from the innermost, and those that failed.
    #open = [];
    #failed = [];
    constructor() { super({ writableObjectMode: true }); }
    #text(type, data) {
      switch (type) {
        case "test:start":
          this.#open.unshift({ data, isShown: false });
          return "";
        case "test:pass":
        case "test:fail": {
          this.#open.shift();
          let text = "";
          for (const one of this.#open.toReversed()) {
            if (one.isShown) continue;
            one.isShown = true;
            text += `${indent(one.data.nesting)}\u25b6 ${one.data.name}\n`;
          }
          if (type === "test:fail" && data.details?.error?.failureType !== "subtestsFailed") this.#failed.push(data);
          return `${text}${indent(data.nesting)}${line(type, data)}`;
        }
        case "test:diagnostic":
          return `${indent(data.nesting)}${inColor({ warn: "yellow", error: "red" }[data.level] ?? "blue", `\u2139 ${data.message}`)}\n`;
        case "test:stdout":
        case "test:stderr":
          return data.message;
        case "test:watch:drained": return this.#ofFailed();
        case "test:watch:restarted": return `\nRestarted at ${new Date().toLocaleString()}\n`;
        case "test:coverage":
          return table(data.summary, process.stdout.columns, inColor).map((one) => `${indent(data.nesting)}${inColor("blue", "\u2139")} ${one}\n`).join("");
        case "test:interrupted":
          return `\n${inColor("yellow", "Interrupted while running:")}\n\n${data.tests.map((one) => `${indent(one.nesting)}\u26a0 ${one.name} (${near(one.file)}:${one.line}:${one.column})\n`).join("")}`;
        default: return "";
      }
    }
    _transform({ type, data }, encoding, callback) { callback(null, this.#text(type, data)); }
    _flush(callback) { callback(null, this.#ofFailed()); }
    #ofFailed() {
      if (this.#failed.length === 0) return "";
      let text = `\n${inColor("red", "\u2716 failing tests:")}\n`;
      for (const data of this.#failed.splice(0)) {
        text += "\n";
        if (data.file !== undefined) text += `test at ${near(data.file)}:${data.line}:${data.column}\n`;
        text += failed(data);
      }
      return text;
    }
  }
  function spec(...args) { return new SpecReporter(...args); }

  async function* dot(source) {
    let count = 0, width = widthOf();
    const all = [];
    for await (const { type, data } of source) {
      if (type !== "test:pass" && type !== "test:fail") continue;
      const passed = type === "test:pass";
      if (!passed) all.push(data);
      yield isColored() ? `${passed ? COLORS.green : COLORS.red}${passed ? "." : "X"}\x1b[0m` : passed ? "." : "X";
      if (++count < width) continue;
      yield "\n";
      count = 0;
      width = widthOf();
    }
    yield "\n";
    if (all.length === 0) return;
    yield `\n${inColor("red", "Failed tests:")}\n\n`;
    for (const data of all) yield failed(data);
  }
  const widthOf = () => Math.max(process.stdout.columns ?? 20, 20);

  // ---------- TAP ----------

  const deep = (nesting) => "    ".repeat(nesting);
  const CONTROLS = { "\b": "\\b", "\f": "\\f", "\t": "\\t", "\n": "\\n", "\r": "\\r", "\v": "\\v" };
  const escaped = (text) => `${text}`.replace(/[\b\f\t\n\r\v]/g, (c) => CONTROLS[c]).replaceAll("\\", "\\\\").replaceAll("#", "\\#");

  async function* tap(source) {
    yield "TAP version 13\n";
    for await (const { type, data } of source) {
      switch (type) {
        case "test:start":
          yield `${deep(data.nesting)}# Subtest: ${escaped(data.name)}\n`;
          break;
        case "test:pass":
        case "test:fail": {
          let text = `${deep(data.nesting)}${type === "test:pass" ? "ok" : "not ok"} ${data.testNumber} - ${escaped(data.name)}`;
          for (const [word, value] of [["SKIP", data.skip], ["TODO", data.todo], ["EXPECTED FAILURE", data.expectFailure]]) {
            if (value === undefined) continue;
            text += ` # ${word}${typeof value === "string" && value !== "" ? ` ${escaped(value)}` : ""}`;
            break;
          }
          const place = type === "test:fail" && data.file !== undefined ? `${data.file}:${data.line}:${data.column}` : undefined;
          yield `${text}\n${details(data, place)}`;
          break;
        }
        case "test:plan":
          yield `${deep(data.nesting)}1..${data.count}\n`;
          break;
        case "test:diagnostic":
          yield `${deep(data.nesting)}# ${escaped(data.message)}\n`;
          break;
        case "test:stdout":
        case "test:stderr":
          for (const one of data.message.split(/\r?\n/)) if (one !== "") yield `# ${escaped(one)}\n`;
          break;
        case "test:coverage":
          for (const one of table(data.summary)) yield `${deep(data.nesting)}# ${escaped(one)}\n`;
          break;
        case "test:interrupted":
          for (const { name, file, line: row, column } of data.tests) yield `# Interrupted while running: ${escaped(name)} at ${file}:${row}:${column}\n`;
          break;
        default:
      }
    }
  }
  function details({ nesting, details: { duration_ms: duration, type, error } }, place) {
    const start = `${deep(nesting)}  `;
    return `${start}---\n${yaml(start, "duration_ms", duration)}${yaml(start, "type", type)}${place === undefined ? "" : yaml(start, "location", place)}${error === undefined ? "" : errorText(start, error, new Set())}${start}...\n`;
  }
  function yaml(start, name, value, seen = new Set()) {
    if (value === undefined) return "";
    if (value === null) return `${start}${name}: ~\n`;
    if (typeof value === "string" && value.includes("\n")) return `${start}${name}: |-\n${value.split(/\r?\n/).map((one) => `${start}  ${one}\n`).join("")}`;
    if (typeof value !== "object") return `${start}${name}: ${inspect(value)}\n`;
    if (natives.typeOf(value) === "Date") return `${start}${name}: ${Date.prototype.toISOString.call(value)}\n`;
    if (seen.has(value)) return `${start}${name}: <Circular>\n`;
    seen.add(value);
    const inner = isError(value) ? errorText(`${start}  `, value, seen) : Object.entries(value).map(([key, one]) => yaml(`${start}  `, key, one, seen)).join("");
    seen.delete(value);
    return `${start}${name}:\n${inner}`;
  }
  function errorText(start, error, seen) {
    const isWrapped = error.code === "ERR_TEST_FAILURE" && error.failureType !== undefined;
    let text = "";
    if (isWrapped) for (const name of ["failureType", "exitCode", "signal"]) text += yaml(start, name, error[name]);
    else text += yaml(start, "failureType", error.failureType);
    const cause = isWrapped && error.cause !== null && ["object", "function"].includes(typeof error.cause) ? error.cause : error;
    text += yaml(start, "error", error.message ?? cause.message) + yaml(start, "code", cause.code ?? error.code);
    const { name } = cause;
    if (name !== undefined && name !== "Error") text += yaml(start, "name", name);
    if ("operator" in cause && "expected" in cause) for (const part of ["expected", "actual", "operator"]) text += yaml(start, part, cause[part], seen);
    if (typeof cause.stack === "string") {
      const calls = cause.stack.split("\n").filter((one) => /^\s+at /.test(one) && !/[( ]node:/.test(one)).map((one) => one.trim().slice(3));
      if (calls.length > 0) text += `${start}stack: |-\n${calls.map((one) => `${start}  ${one}\n`).join("")}`;
    }
    return text;
  }

  // ---------- JUnit ----------

  const content = (text) => `${text}`.replaceAll("&", "&amp;").replaceAll("<", "&lt;");
  const attribute = (text) => content(`${text}`.replaceAll('"', "&quot;")).replaceAll("\n", "&#10;");
  function element({ tag, attributes, children, text }, depth) {
    const start = "\t".repeat(depth);
    if (tag === "!--") return `${start}<!-- ${content(text).replaceAll("--", "&#45;&#45;")} -->\n`;
    const all = Object.entries(attributes).map(([name, value]) => ` ${name}="${attribute(value)}"`).join("");
    if (children.length === 0 && text === undefined) return `${start}<${tag}${all}/>\n`;
    return `${start}<${tag}${all}>\n${text === undefined ? children.map((one) => element(one, depth + 1)).join("") : `${content(text)}\n`}${start}</${tag}>\n`;
  }
  async function* junit(source) {
    yield '<?xml version="1.0" encoding="utf-8"?>\n<testsuites>\n';
    // Those that others are in, from the outermost.
    const open = [];
    const put = (one) => {
      const parent = open.at(-1);
      if (parent === undefined) return element(one, 1);
      parent.children.push(one);
      return "";
    };
    const start = (data) => { open.push({ tag: "testcase", attributes: { name: data.name }, children: [] }); };
    for await (const { type, data } of source) {
      if (type === "test:start") start(data);
      else if (type === "test:diagnostic") yield put({ tag: "!--", attributes: {}, children: [], text: data.message });
      if (type !== "test:pass" && type !== "test:fail") continue;
      if (open.length <= data.nesting) start(data);
      const one = open.pop();
      const { attributes, children } = one;
      attributes.time = (data.details.duration_ms / 1000).toFixed(6);
      const cases = children.filter(({ tag }) => tag !== "!--");
      if (cases.length > 0) {
        one.tag = "testsuite";
        const having = (test) => cases.filter(test).length;
        Object.assign(attributes, {
          disabled: 0, errors: 0, tests: cases.length, failures: having((each) => each.attributes.failure !== undefined || each.attributes.failures > 0),
          skipped: having((each) => each.children.some(({ tag }) => tag === "skipped")), hostname: require("os").hostname(),
        });
      } else {
        attributes.classname = data.classname ?? "test";
        if (data.file !== undefined) attributes.file = data.file;
        for (const [word, value] of [["skipped", data.skip], ["todo", data.todo]]) {
          if (value !== undefined) children.push({ tag: "skipped", attributes: { type: word, message: value }, children: [] });
        }
        const { error } = data.details;
        if (error !== undefined) {
          attributes.failure = error.message;
          children.push({ tag: "failure", attributes: { type: error.failureType ?? error.code, message: error.message.trim() }, children: [], text: inspect(error, { colors: false, breakLength: Infinity }) });
        }
      }
      yield put(one);
    }
    yield "</testsuites>\n";
  }

  // ---------- Coverage ----------

  // The lines of the table of `summary`, which fits into `columns` if there are so many.
  function table({ workingDirectory, files, totals }, columns, colored = (color, text) => text) {
    // Files and directories by name, in the order of the files.
    const tree = new Map();
    for (const file of files) {
      const parts = relative(workingDirectory, file.path).split(/[/\\]/);
      let at = tree;
      for (const part of parts.slice(0, -1)) {
        if (!(at.get(part) instanceof Map)) at.set(part, new Map());
        at = at.get(part);
      }
      at.set(parts.at(-1), file);
    }
    const rows = [];
    const add = (all, depth) => {
      for (const [name, one] of all) {
        rows.push({ name, depth, one: one instanceof Map ? undefined : one });
        if (one instanceof Map) add(one, depth + 1);
      }
    };
    add(tree, 0);
    const missed = ({ lines }) => {
      const ranges = [];
      for (const { line, count } of lines) {
        if (count > 0) continue;
        if (ranges.at(-1)?.[1] === line - 1) ranges.at(-1)[1] = line;
        else ranges.push([line, line]);
      }
      return ranges.map(([from, to]) => (from === to ? `${from}` : `${from}-${to}`)).join(" ");
    };
    const HEAD = ["line %", "branch %", "funcs %"], LAST = "uncovered lines", ALL = "all files";
    const most = (all) => all.reduce((one, other) => Math.max(one, other), 0);
    for (const row of rows) row.missed = row.one === undefined ? "" : missed(row.one);
    // What is between the name and the last column.
    const between = HEAD.reduce((sum, one) => sum + one.length + 3, 3);
    let last = Math.max(LAST.length, most(rows.map((row) => row.missed.length)));
    let first = Math.max(ALL.length, most(rows.map(({ name }) => name.length)) + most(rows.map(({ depth }) => depth)));
    let width = first + between + last + 1;
    if (columns > 0) {
      const half = Math.floor(columns / 2);
      first = Math.min(first, Math.max(half - 1, Math.min(half, columns - 36 - last)));
      width = Math.min(first + between + last + 1, columns - 2);
      last = Math.max(1, Math.min(last, columns - 2 - first - between - 1));
    }
    const cut = (text, most) => (text.length > most ? `${text.slice(0, most - 1)}\u2026` : text);
    const line = (name, values, rest) => {
      // The name has the color of the lines.
      const cells = [[name.padEnd(first), values[0]], ...values.map((one, i) => [(typeof one === "number" ? one.toFixed(2) : one ?? "").padStart(HEAD[i].length), one])];
      return `${cells.map(([text, one]) => (typeof one === "number" ? colored(shade(one), text) : text)).join(" | ")} | ${cut(rest, last)}`;
    };
    const shade = (percent) => (percent > 90 ? "green" : percent > 50 ? "yellow" : "red");
    const of = (one) => [one?.coveredLinePercent, one?.coveredBranchPercent, one?.coveredFunctionPercent];
    const rule = "-".repeat(Math.max(width, 0));
    const inTree = ({ name, depth }) => `${" ".repeat(depth)}${name.length > first - depth ? `\u2026${name.slice(name.length - Math.max(first - depth - 1, 0))}` : name}`;
    return [
      "start of coverage report", rule, line("file", HEAD, LAST), rule,
      ...rows.map((row) => line(inTree(row), of(row.one), row.missed)),
      rule, line(ALL, of(totals), ""), rule, "end of coverage report",
    ];
  }

  // The format of the tool of that name.
  async function* lcov(source) {
    yield "TN:\n";
    for await (const { type, data } of source) {
      if (type !== "test:coverage") continue;
      const { files, workingDirectory } = data.summary;
      for (const file of files) {
        const { functions, branches, lines } = file, nameOf = ({ name }, i) => name || `anonymous_${i}`;
        yield `${[
          `SF:${relative(workingDirectory, file.path)}`,
          ...functions.map((one, i) => `FN:${one.line},${nameOf(one, i)}`), ...functions.map((one, i) => `FNDA:${one.count},${nameOf(one, i)}`),
          `FNF:${file.totalFunctionCount}`, `FNH:${file.coveredFunctionCount}`,
          ...branches.map((one, i) => `BRDA:${one.line},${i},0,${one.count}`), `BRF:${file.totalBranchCount}`, `BRH:${file.coveredBranchCount}`,
          ...lines.map((one) => `DA:${one.line},${one.count}`), `LH:${file.coveredLineCount}`, `LF:${file.totalLineCount}`,
          "end_of_record",
        ].join("\n")}\n`;
      }
    }
  }
  return { dot, junit, lcov, spec, tap };
})
