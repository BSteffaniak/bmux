// `assert.AssertionError` and its messages, which show how two values differ line by line. The
// words and the layout are those of Node (lib/internal/assert, MIT licensed, © Node.js
// contributors), since test runners and their users know them.
(function (natives, require) {
  "use strict";
  const { wantObject } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const { defineProperty } = Object;

  const EXPECTATIONS = {
    __proto__: null,
    deepStrictEqual: "Expected values to be strictly deep-equal:",
    partialDeepStrictEqual: "Expected values to be partially and strictly deep-equal:",
    strictEqual: "Expected values to be strictly equal:",
    deepEqual: "Expected values to be loosely deep-equal:",
    notDeepStrictEqual: 'Expected "actual" not to be strictly deep-equal to:',
    notStrictEqual: 'Expected "actual" to be strictly unequal to:',
    notDeepEqual: 'Expected "actual" not to be loosely deep-equal to:',
  };
  const isDiffed = (operator) => operator === "deepStrictEqual" || operator === "strictEqual" || operator === "partialDeepStrictEqual";
  const isObject = (value) => typeof value === "object" && value !== null;

  const show = (value) => inspect(value, {
    compact: false, customInspect: false, depth: 1000, maxArrayLength: Infinity, showHidden: false, showProxy: false, sorted: true, getters: true,
  });
  const cut = (text, length) => (text.length > length ? `${text.slice(0, length - 3)}...` : text);

  // The shortest way from the lines `before` to `after` (Myers' algorithm), as pairs of a mark
  // and a line. Lines of objects may differ in the comma at their end.
  function difference(actual, expected, commas) {
    const equal = (a, b) => a === b || (commas && (`${a},` === b || a === `${b},`));
    // How far each diagonal got: `reached[k]` for diagonal `k - edits - 1`, after so many edits.
    const steps = [];
    let reached = [0, 0, 0];
    for (let edits = 0; ; edits++) {
      steps.push(reached);
      const next = new Array(2 * edits + 5).fill(0);
      for (let k = -edits; k <= edits; k += 2) {
        let x = goesDown(reached, k, edits) ? reached[k + edits + 2] : reached[k + edits] + 1;
        while (x < actual.length && x - k < expected.length && equal(actual[x], expected[x - k])) x++;
        next[k + edits + 2] = x;
        if (x >= actual.length && x - k >= expected.length) return walkBack(steps, actual, expected, commas);
      }
      reached = next;
    }
  }
  const goesDown = (reached, k, edits) => k === -edits || (k !== edits && reached[k + edits] < reached[k + edits + 2]);

  function walkBack(steps, actual, expected, commas) {
    const lines = [];
    let x = actual.length;
    let y = expected.length;
    for (let edits = steps.length - 1; edits >= 0; edits--) {
      const k = x - y;
      const down = goesDown(steps[edits], k, edits);
      const fromX = edits === 0 ? 0 : steps[edits][down ? k + edits + 2 : k + edits];
      const fromY = edits === 0 ? 0 : fromX - (down ? k + 1 : k - 1);
      for (; x > fromX && y > fromY; x--, y--) {
        const line = actual[x - 1];
        lines.push([" ", commas && !line.endsWith(",") ? expected[y - 1] : line]);
      }
      if (edits === 0) break;
      if (x > fromX) lines.push(["+", actual[--x]]);
      else lines.push(["-", expected[--y]]);
    }
    return lines.reverse();
  }

  // The marked lines, without the middle of long equal parts.
  function layOut(lines) {
    const shown = [];
    let skipped = false;
    for (let i = 0; i < lines.length;) {
      if (lines[i][0] !== " ") {
        shown.push(lines[i++].join(" "));
        continue;
      }
      let end = i;
      while (end < lines.length && lines[end][0] === " ") end++;
      const part = lines.slice(i, end).map((line) => line.join(" "));
      if (end === lines.length) part.length = Math.min(part.length, 5);
      else if (part.length > 7) {
        part.splice(5, part.length - 6, "...");
        skipped = true;
      }
      shown.push(...part);
      i = end;
    }
    return { text: `\n${shown.join("\n").trimEnd()}`, skipped };
  }

  // Two values of one line each.
  function sideBySide(actual, first, expected, second) {
    const strings = typeof actual === "string" && typeof expected === "string";
    const length = first.length + second.length - (typeof actual === "string" ? 2 : 0) - (typeof expected === "string" ? 2 : 0);
    if (length <= 12 && (actual !== 0 || expected !== 0)) return { text: `${first} !== ${second}`, header: "" };
    let text = `\n+ ${first}\n- ${second}`;
    if (strings && first.length + second.length <= 80) {
      let at = 0;
      while (at < first.length && first[at] === second[at]) at++;
      // The start is seen at once (and has a quote).
      if (at >= 3 && at < first.length) text += `\n${" ".repeat(at + 2)}^`;
    }
    return { text };
  }

  function compared(actual, expected, operator, message, diff) {
    let title = EXPECTATIONS[operator];
    if (operator === "strictEqual" && ((isObject(actual) && isObject(expected)) || (typeof actual === "function" && typeof expected === "function"))) {
      title = 'Expected "actual" to be reference-equal to "expected":';
    }
    const [first, second] = [show(actual), show(expected)];
    const [before, after] = [first.split("\n"), second.split("\n")];
    let header = "+ actual - expected";
    let text;
    let skipped = false;
    if (before.length === 1 && after.length === 1 && !(isObject(actual) && isObject(expected))) {
      ({ text, header = header } = sideBySide(actual, first, expected, second));
    } else if (first === second) {
      title = "Values have same structure but are not reference-equal:";
      header = "";
      skipped = before.length > 50 && diff !== "full";
      text = skipped ? `${before.slice(0, 50).join("\n")}\n...}` : first;
    } else ({ text, skipped } = layOut(difference(before, after, isObject(actual))));
    return `${message || title}\n${header}${skipped ? "\n... Skipped lines" : ""}\n${text}\n`;
  }

  function described(actual, expected, operator, diff) {
    const title = EXPECTATIONS[operator];
    if (operator === "notDeepStrictEqual" || operator === "notStrictEqual") {
      const isReference = operator === "notStrictEqual" && (isObject(actual) || typeof actual === "function");
      const start = isReference ? 'Expected "actual" not to be reference-equal to "expected":' : title;
      const lines = show(actual).split("\n");
      if (lines.length > 50 && diff !== "full") lines.splice(46, lines.length, "...");
      if (lines.length === 1) return `${start}${lines[0].length > 5 ? "\n\n" : " "}${lines[0]}`;
      return `${start}\n\n${lines.join("\n")}\n`;
    }
    let [first, second] = [show(actual), show(expected)];
    if (operator === "notDeepEqual" && first === second) {
      first = `${title}\n\n${first}`;
      return diff === "full" ? first : cut(first, 1024);
    }
    if (diff !== "full") [first, second] = [cut(first, 512), cut(second, 512)];
    if (operator === "deepEqual") return `${title}\n\n${first}\n\nshould loosely deep-equal\n\n${second}`;
    if (operator === "notDeepEqual") return `Expected values not to be loosely deep-equal:\n\n${first}\n\nshould not loosely deep-equal\n\n${second}`;
    return `${first} ${operator} ${second}`;
  }

  // An error without its stack, which would only be in the way.
  function plain(error) {
    const copy = Object.assign({ __proto__: Object.getPrototypeOf(error) }, error);
    defineProperty(copy, "message", { value: error.message });
    if (Object.hasOwn(error, "cause")) {
      const { cause } = error;
      defineProperty(copy, "cause", { value: natives.typeOf(cause) === "Error" || cause instanceof Error ? plain(cause) : cause });
    }
    return copy;
  }

  // Long strings are not repeated in full.
  function shortened(text) {
    const lines = text.split("\n", 11);
    if (lines.length > 10) return `${lines.slice(0, 10).join("\n")}\n...`;
    return text.length > 512 ? `${text.slice(512)}...` : text;
  }

  class AssertionError extends Error {
    constructor(options) {
      wantObject(options, "options");
      const { message, operator, stackStartFn, stackStartFunction, details, diff = "simple" } = options;
      let { actual, expected } = options;
      if (message == null && isObject(actual) && isObject(expected) && actual instanceof Error && expected instanceof Error && "stack" in actual && "stack" in expected) {
        actual = plain(actual);
        expected = plain(expected);
      }
      if (isDiffed(operator)) super(compared(actual, expected, operator, message, diff));
      else super(message != null ? String(message) : described(actual, expected, operator, diff));

      this.generatedMessage = !message;
      defineProperty(this, "name", { value: "AssertionError [ERR_ASSERTION]", enumerable: false, writable: true, configurable: true });
      this.code = "ERR_ASSERTION";
      this.actual = details ? undefined : actual;
      this.expected = details ? undefined : expected;
      this.operator = details ? undefined : operator;
      for (let i = 0; i < (details?.length ?? 0); i++) {
        for (const [name, key] of [["message", "message"], ["actual", "actual"], ["expected", "expected"], ["operator", "operator"], ["stack trace", "stack"]]) {
          this[`${name} ${i}`] = details[i][key];
        }
      }
      Error.captureStackTrace(this, stackStartFn || stackStartFunction);
      // The stack begins with the name it has when it is first looked at.
      void this.stack;
      this.name = "AssertionError";
      this.diff = diff;
    }

    toString() { return `${this.name} [${this.code}]: ${this.message}`; }

    [inspect.custom](depth, options) {
      const { actual, expected } = this;
      if (typeof actual === "string") this.actual = shortened(actual);
      if (typeof expected === "string") this.expected = shortened(expected);
      try {
        // The message shows the values already.
        return inspect(this, { ...options, customInspect: false, depth: 0 });
      } finally {
        this.actual = actual;
        this.expected = expected;
      }
    }
  }
  return AssertionError;
})
