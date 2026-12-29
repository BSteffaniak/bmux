// A subset of `Intl` for engines that have none, and what uses it (see the prelude).
(function (G) {
  "use strict";
  function groupDigits(int, sep) { return int.replace(/\B(?=(\d{3})+(?!\d))/g, sep); }
  class NumberFormat {
    constructor(locales, options) {
      const o = Object.assign({}, options || {});
      this._style = o.style || "decimal";
      this._currency = o.currency || "USD";
      this._grouping = o.useGrouping !== false && o.useGrouping !== "false";
      this._notation = o.notation || "standard";
      this._sign = o.signDisplay || "auto";
      const percent = this._style === "percent";
      const currency = this._style === "currency";
      this._min = o.minimumFractionDigits !== undefined ? +o.minimumFractionDigits : currency ? 2 : 0;
      this._max = o.maximumFractionDigits !== undefined ? Math.max(+o.maximumFractionDigits, this._min) : Math.max(this._min, currency ? 2 : percent ? 0 : 3);
      this._minInt = o.minimumIntegerDigits || 1;
      this._sig = o.maximumSignificantDigits;
      this._minSig = o.minimumSignificantDigits;
      this._locale = Array.isArray(locales) ? locales[0] || "en-US" : locales || "en-US";
      this._options = o;
    }
    format(n) {
      n = Number(n);
      if (isNaN(n)) return "NaN";
      if (!isFinite(n)) return (n < 0 ? "-" : "") + "∞";
      let value = this._style === "percent" ? n * 100 : n;
      let suffix = "";
      if (this._notation === "compact") {
        const abs = Math.abs(value);
        for (const [limit, s] of [[1e12, "T"], [1e9, "B"], [1e6, "M"], [1e3, "K"]]) if (abs >= limit) { value /= limit; suffix = s; break; }
      }
      const neg = value < 0 || Object.is(value, -0);
      let abs = Math.abs(value);
      let text;
      if (this._sig !== undefined) {
        text = abs === 0 ? "0" : String(Number(abs.toPrecision(Math.min(21, Math.max(1, this._sig)))));
        if (this._minSig && text.replace(/\D/g, "").length < this._minSig) text = abs.toPrecision(this._minSig);
      } else {
        const max = this._notation === "compact" && suffix && this._options.maximumFractionDigits === undefined ? (abs < 10 ? 1 : 0) : this._max;
        text = abs.toFixed(Math.min(20, max));
        if (text.includes(".")) {
          let [i, f] = text.split(".");
          while (f.length > this._min && f.endsWith("0")) f = f.slice(0, -1);
          text = f ? i + "." + f : i;
        }
      }
      let [int, frac] = text.split(".");
      while (int.length < this._minInt) int = "0" + int;
      if (this._grouping) int = groupDigits(int, ",");
      let out = frac ? int + "." + frac : int;
      out += suffix;
      if (this._style === "percent") out += "%";
      if (this._style === "currency") out = ({ USD: "$", EUR: "€", GBP: "£", JPY: "¥" }[this._currency] || this._currency + " ") + out;
      const zero = Number(out.replace(/[^\d.]/g, "")) === 0;
      if (neg && !(zero && this._sign === "auto")) out = "-" + out;
      else if ((this._sign === "always" || (this._sign === "exceptZero" && !zero)) && !neg) out = "+" + out;
      return out;
    }
    formatToParts(n) { return [{ type: "literal", value: this.format(n) }]; }
    resolvedOptions() {
      return Object.assign({ locale: this._locale, numberingSystem: "latn", style: this._style, minimumIntegerDigits: this._minInt, minimumFractionDigits: this._min, maximumFractionDigits: this._max, useGrouping: this._grouping, notation: this._notation, signDisplay: this._sign }, this._options);
    }
    static supportedLocalesOf(l) { return Array.isArray(l) ? l : l ? [l] : []; }
  }
  const MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
  const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
  class DateTimeFormat {
    constructor(locales, options) { this._o = Object.assign({}, options || {}); this._locale = Array.isArray(locales) ? locales[0] || "en-US" : locales || "en-US"; }
    format(d) {
      d = d === undefined ? new Date() : new Date(d);
      const o = this._o;
      const utc = o.timeZone === "UTC";
      const get = (f) => (utc ? d["getUTC" + f]() : d["get" + f]());
      const pad = (n) => String(n).padStart(2, "0");
      const parts = [];
      const anyDate = o.year || o.month || o.day || o.weekday;
      const anyTime = o.hour || o.minute || o.second;
      if (o.dateStyle || o.timeStyle) {
        if (o.dateStyle) parts.push(o.dateStyle === "short" ? `${get("Month") + 1}/${get("Date")}/${String(get("FullYear")).slice(-2)}` : `${MONTHS[get("Month")]} ${get("Date")}, ${get("FullYear")}`);
        if (o.timeStyle) parts.push(`${(get("Hours") % 12) || 12}:${pad(get("Minutes"))} ${get("Hours") < 12 ? "AM" : "PM"}`);
        return parts.join(", ");
      }
      if (!anyDate && !anyTime) return `${get("Month") + 1}/${get("Date")}/${get("FullYear")}`;
      const date = [];
      if (o.weekday) date.push(o.weekday === "long" ? DAYS[get("Day")] : DAYS[get("Day")].slice(0, 3));
      if (o.month === "long" || o.month === "short") {
        const m = o.month === "long" ? MONTHS[get("Month")] : MONTHS[get("Month")].slice(0, 3);
        date.push(o.day ? `${m} ${get("Date")}` : m);
        if (o.year) date.push(String(o.year === "2-digit" ? String(get("FullYear")).slice(-2) : get("FullYear")));
        parts.push(date.join(", ").replace(/, (\d{4})$/, ", $1"));
      } else if (anyDate) {
        const nums = [];
        if (o.month) nums.push(o.month === "2-digit" ? pad(get("Month") + 1) : get("Month") + 1);
        if (o.day) nums.push(o.day === "2-digit" ? pad(get("Date")) : get("Date"));
        if (o.year) nums.push(o.year === "2-digit" ? String(get("FullYear")).slice(-2) : get("FullYear"));
        if (date.length) parts.push(date.join(" "));
        parts.push(nums.join("/"));
      }
      if (anyTime) {
        const h12 = o.hour12 !== false && o.hourCycle !== "h23";
        const h = get("Hours");
        let t = o.hour ? String(h12 ? (h % 12) || 12 : o.hour === "2-digit" ? pad(h) : h) : "";
        if (o.minute) t += (t ? ":" : "") + pad(get("Minutes"));
        if (o.second) t += ":" + pad(get("Seconds"));
        if (o.hour && h12) t += h < 12 ? " AM" : " PM";
        parts.push(t);
      }
      return parts.join(", ");
    }
    formatToParts(d) { return [{ type: "literal", value: this.format(d) }]; }
    formatRange(a, b) { return this.format(a) + " – " + this.format(b); }
    resolvedOptions() { return Object.assign({ locale: this._locale, calendar: "gregory", numberingSystem: "latn", timeZone: this._o.timeZone || "UTC" }, this._o); }
    static supportedLocalesOf(l) { return Array.isArray(l) ? l : l ? [l] : []; }
  }
  class Collator {
    constructor(l, o) { this._o = o || {}; }
    compare(a, b) {
      a = String(a); b = String(b);
      if (this._o.sensitivity === "base" || this._o.sensitivity === "accent") { a = a.toLowerCase(); b = b.toLowerCase(); }
      if (this._o.numeric) {
        const re = /(\d+)|(\D+)/g;
        const pa = a.match(re) || [], pb = b.match(re) || [];
        for (let i = 0; i < Math.min(pa.length, pb.length); i++) {
          const x = pa[i], y = pb[i];
          if (/^\d/.test(x) && /^\d/.test(y)) { const d = Number(x) - Number(y); if (d) return d < 0 ? -1 : 1; }
          else if (x !== y) return x < y ? -1 : 1;
        }
        return pa.length - pb.length;
      }
      return a < b ? -1 : a > b ? 1 : 0;
    }
    resolvedOptions() { return Object.assign({ locale: "en-US", usage: "sort", sensitivity: "variant" }, this._o); }
  }
  class PluralRules {
    constructor(l, o) { this._o = o || {}; }
    select(n) {
      if (this._o.type === "ordinal") {
        const m10 = n % 10, m100 = n % 100;
        if (m10 === 1 && m100 !== 11) return "one";
        if (m10 === 2 && m100 !== 12) return "two";
        if (m10 === 3 && m100 !== 13) return "few";
        return "other";
      }
      return n === 1 ? "one" : "other";
    }
    resolvedOptions() { return { locale: "en-US", type: this._o.type || "cardinal", pluralCategories: ["one", "other"] }; }
  }
  class RelativeTimeFormat {
    constructor(l, o) { this._o = o || {}; }
    format(v, unit) { unit = String(unit).replace(/s$/, ""); const n = Math.abs(v); const u = n === 1 ? unit : unit + "s"; return v < 0 ? `${n} ${u} ago` : `in ${n} ${u}`; }
  }
  class ListFormat {
    constructor(l, o) { this._o = o || {}; }
    format(list) { const a = Array.from(list, String); const w = this._o.type === "disjunction" ? "or" : "and"; if (a.length < 3) return a.join(` ${w} `); return a.slice(0, -1).join(", ") + `, ${w} ` + a[a.length - 1]; }
  }
  class Segmenter {
    segment(s) { const out = Array.from(String(s), (segment, index) => ({ segment, index, input: s })); return { [Symbol.iterator]: () => out[Symbol.iterator](), containing: (i) => out[i] }; }
  }
  G.Intl = {
    NumberFormat, DateTimeFormat, Collator, PluralRules, RelativeTimeFormat, ListFormat, Segmenter,
    getCanonicalLocales: (l) => (Array.isArray(l) ? l : l ? [l] : []),
    supportedValuesOf: () => [],
  };
  const nf = new NumberFormat();
  const toLocale = Number.prototype.toLocaleString;
  Number.prototype.toLocaleString = function (l, o) { return o || l ? new NumberFormat(l, o).format(this) : nf.format(this); };
  void toLocale;
  Date.prototype.toLocaleDateString = function (l, o) { return new DateTimeFormat(l, Object.assign({ year: "numeric", month: "numeric", day: "numeric" }, o)).format(this); };
  Date.prototype.toLocaleTimeString = function (l, o) { return new DateTimeFormat(l, Object.assign({ hour: "numeric", minute: "2-digit", second: "2-digit" }, o)).format(this); };
  Date.prototype.toLocaleString = function (l, o) { return new DateTimeFormat(l, o || { year: "numeric", month: "numeric", day: "numeric", hour: "numeric", minute: "2-digit", second: "2-digit" }).format(this); };
  String.prototype.localeCompare = function (other, l, o) { return new Collator(l, o).compare(this, other); };
})
