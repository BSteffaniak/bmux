// `RecordableHistogram`: how often numbers occurred, in cells that are about as exact as asked for
// (the layout of "HDR" histograms: each doubling of the numbers has as many cells as the next).
(function (natives, require) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange, wantInteger, wantObject } = require("internal/errors");
  const { inspect } = require("internal/inspect");
  const secret = Symbol();
  // What Node tells as the least of none.
  const NONE = 2n ** 63n - 1n;
  const MOST = Number.MAX_SAFE_INTEGER;

  function wantPercentile(value) {
    if (typeof value !== "number") throw invalidType("percentile", "number", value);
    if (!(value > 0 && value <= 100)) throw outOfRange("percentile", "> 0 && <= 100", value);
  }

  class Histogram {
    // By the least number of each cell.
    #cells = new Map();
    #sorted;
    #unit;
    #half;
    #highest;
    #count = 0;
    #exceeds = 0;
    #least = Infinity;
    #most = 0;
    #before;

    constructor(by, lowest, highest, figures) {
      if (by !== secret) throw fail(TypeError, "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor");
      this.#unit = Math.floor(Math.log2(lowest));
      // Half of the cells that a doubling needs, as a power of two.
      this.#half = Math.ceil(Math.log2(2 * 10 ** figures)) - 1;
      this.#highest = highest;
    }

    // How wide the cell of a number is.
    #width(value) {
      return 2 ** Math.max(this.#unit, Math.floor(Math.log2(value)) - this.#half);
    }
    #cell(value) {
      const width = value > 0 ? this.#width(value) : 1;
      return Math.floor(value / width) * width;
    }
    // The greatest number of the cell that starts with `cell`.
    #end(cell) { return cell + this.#width(Math.max(cell, 1)) - 1; }

    _put(value, times = 1) {
      if (value > this.#highest) {
        this.#exceeds += times;
        return;
      }
      const cell = this.#cell(value);
      this.#cells.set(cell, (this.#cells.get(cell) ?? 0) + times);
      this.#sorted = undefined;
      this.#count += times;
      this.#least = Math.min(this.#least, cell);
      this.#most = Math.max(this.#most, value);
    }
    _add(other) {
      for (const [cell, times] of other.#cells) this._put(cell, times);
      this.#exceeds += other.#exceeds;
    }
    _delta() {
      const now = performance.now();
      if (this.#before !== undefined) this._put(Math.max(1, Math.round((now - this.#before) * 1e6)));
      this.#before = now;
    }

    // The cells in order: `[cell, times]`.
    #all() { return this.#sorted ??= [...this.#cells].sort(([a], [b]) => a - b); }

    #percentile(percentile) {
      const wanted = Math.max(1, Math.floor(percentile / 100 * this.#count + 0.5));
      let seen = 0;
      for (const [cell, times] of this.#all()) {
        seen += times;
        if (seen >= wanted) return this.#end(cell);
      }
      return 0;
    }
    // From 0 on, each half as far from 100 as the one before.
    get percentiles() {
      const found = new Map();
      let next = 0, seen = 0, last = 0;
      for (const [cell, times] of this.#all()) {
        const isLast = (seen += times) >= this.#count;
        last = cell;
        while (next <= 100 * seen / this.#count) {
          found.set(next, cell);
          next += 100 / 2 ** (Math.floor(Math.log2(100 / (100 - next))) + 1);
          if (isLast) break;
        }
      }
      return found.set(100, last);
    }

    get count() { return this.#count; }
    get countBigInt() { return BigInt(this.#count); }
    get min() { return this.#count === 0 ? Number(NONE) : this.#least; }
    get minBigInt() { return this.#count === 0 ? NONE : BigInt(this.#least); }
    get max() { return this.#count === 0 ? 0 : this.#end(this.#cell(this.#most)); }
    get maxBigInt() { return BigInt(this.max); }
    // A cell counts as its middle.
    #middle(cell) { return cell + Math.floor(this.#width(Math.max(cell, 1)) / 2); }
    get mean() {
      let sum = 0;
      for (const [cell, times] of this.#all()) sum += this.#middle(cell) * times;
      return sum / this.#count;
    }
    get exceeds() { return this.#exceeds; }
    get exceedsBigInt() { return BigInt(this.#exceeds); }
    get stddev() {
      const { mean } = this;
      let sum = 0;
      for (const [cell, times] of this.#all()) sum += (this.#middle(cell) - mean) ** 2 * times;
      return Math.sqrt(sum / this.#count);
    }
    percentile(percentile) {
      wantPercentile(percentile);
      return this.#percentile(percentile);
    }
    percentileBigInt(percentile) {
      wantPercentile(percentile);
      return BigInt(this.#percentile(percentile));
    }
    // (Numbers, too, as in Node.)
    get percentilesBigInt() { return this.percentiles; }
    reset() {
      this.#cells.clear();
      this.#sorted = this.#before = undefined;
      this.#count = this.#exceeds = this.#most = 0;
      this.#least = Infinity;
    }
    toJSON() {
      const { count, min, max, mean, exceeds, stddev, percentiles } = this;
      return { count, min, max, mean, exceeds, stddev, percentiles: Object.fromEntries(percentiles) };
    }
    [inspect.custom](depth, options) {
      if (depth < 0) return `[${this.constructor.name}]`;
      const { min, max, mean, exceeds, stddev, count, percentiles } = this;
      const shown = { min, max, mean, exceeds, stddev, count, percentiles };
      return `Histogram ${inspect(shown, { ...options, depth: options.depth == null ? null : options.depth - 1 })}`;
    }
  }

  class RecordableHistogram extends Histogram {
    record(val) {
      if (typeof val === "bigint") {
        if (val < 1n || val > NONE) throw fail(RangeError, "ERR_OUT_OF_RANGE", "value is out of range");
      } else wantInteger(val, "val", 1, MOST);
      this._put(Number(val));
    }
    recordDelta() { this._delta(); }
    add(other) {
      if (!(#own in Object(other))) throw invalidType("other", "RecordableHistogram", other);
      this._add(other);
    }
    #own = true;
  }

  function createHistogram(options = {}) {
    wantObject(options, "options");
    const { lowest = 1, highest = NONE, figures = 3 } = options;
    if (typeof lowest !== "bigint" || lowest < 1n) wantInteger(lowest, "options.lowest", 1, MOST);
    if (typeof highest !== "bigint") wantInteger(highest, "options.highest", 2 * Number(lowest), MOST);
    else if (highest < 2n * BigInt(lowest)) throw invalidValue("options.highest", highest, "is invalid", RangeError);
    wantInteger(figures, "options.figures", 1, 5);
    return new RecordableHistogram(secret, Number(lowest), Number(highest), figures);
  }

  // Of the times between the calls of a timer: whatever they are above its own is delay.
  class ELDHistogram extends Histogram {
    #resolution;
    #timer;
    constructor(by, resolution) {
      super(by, 1, 3.6e12, 3);
      this.#resolution = resolution;
    }
    enable() {
      if (this.#timer !== undefined) return false;
      this.reset();
      this.#timer = setInterval(() => this._delta(), this.#resolution).unref();
      return true;
    }
    disable() {
      if (this.#timer === undefined) return false;
      clearInterval(this.#timer);
      this.#timer = undefined;
      return true;
    }
    [Symbol.dispose]() { this.disable(); }
  }

  function monitorEventLoopDelay(options = {}) {
    wantObject(options, "options");
    const { resolution = 10 } = options;
    wantInteger(resolution, "options.resolution", 1);
    return new ELDHistogram(secret, resolution);
  }

  return { createHistogram, monitorEventLoopDelay, RecordableHistogram };
})
