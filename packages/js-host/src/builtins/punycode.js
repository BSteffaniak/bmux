// Node's old `punycode`: RFC 3492, and names of hosts with it.
(function (natives, require) {
  "use strict";
  const BASE = 36, TMIN = 1, TMAX = 26, SKEW = 38, DAMP = 700, INITIAL_BIAS = 72, INITIAL_N = 128;
  const MAX = 0x7fffffff;
  const overflow = () => new RangeError("Overflow: input needs wider integers to process");

  function adapt(delta, points, first) {
    let k = 0;
    delta = first ? Math.floor(delta / DAMP) : delta >> 1;
    delta += Math.floor(delta / points);
    for (; delta > ((BASE - TMIN) * TMAX) >> 1; k += BASE) delta = Math.floor(delta / (BASE - TMIN));
    return Math.floor(k + ((BASE - TMIN + 1) * delta) / (delta + SKEW));
  }
  const threshold = (k, bias) => (k <= bias ? TMIN : k >= bias + TMAX ? TMAX : k - bias);

  const ucs2 = {
    decode: (string) => Array.from(string, (c) => c.codePointAt(0)),
    encode: (points) => points.map((point) => String.fromCodePoint(point)).join(""),
  };

  function decode(input) {
    const output = [];
    const last = Math.max(input.lastIndexOf("-"), 0);
    for (let i = 0; i < last; i++) {
      if (input.charCodeAt(i) >= 0x80) throw new RangeError("Illegal input >= 0x80 (not a basic code point)");
      output.push(input.charCodeAt(i));
    }
    let n = INITIAL_N;
    let bias = INITIAL_BIAS;
    let at = last > 0 ? last + 1 : 0;
    for (let i = 0; at < input.length; i++) {
      const before = i;
      for (let w = 1, k = BASE; ; k += BASE) {
        if (at >= input.length) throw new RangeError("Invalid input");
        const c = input.charCodeAt(at++);
        const digit = c >= 0x30 && c < 0x3a ? c - 22 : c >= 0x41 && c < 0x5b ? c - 0x41 : c >= 0x61 && c < 0x7b ? c - 0x61 : BASE;
        if (digit >= BASE) throw new RangeError("Invalid input");
        if (digit > Math.floor((MAX - i) / w)) throw overflow();
        i += digit * w;
        const t = threshold(k, bias);
        if (digit < t) break;
        if (w > Math.floor(MAX / (BASE - t))) throw overflow();
        w *= BASE - t;
      }
      const length = output.length + 1;
      bias = adapt(i - before, length, before === 0);
      if (Math.floor(i / length) > MAX - n) throw overflow();
      n += Math.floor(i / length);
      i %= length;
      output.splice(i, 0, n);
    }
    return ucs2.encode(output);
  }

  function encode(input) {
    const points = ucs2.decode(input);
    const digit = (d) => String.fromCharCode(d < 26 ? d + 97 : d + 22);
    let output = points.filter((point) => point < 0x80).map((point) => String.fromCharCode(point)).join("");
    const basic = output.length;
    let handled = basic;
    if (basic > 0) output += "-";
    let n = INITIAL_N;
    let bias = INITIAL_BIAS;
    let delta = 0;
    while (handled < points.length) {
      const next = points.reduce((least, point) => (point >= n && point < least ? point : least), MAX);
      if (next - n > Math.floor((MAX - delta) / (handled + 1))) throw overflow();
      delta += (next - n) * (handled + 1);
      n = next;
      for (const point of points) {
        if (point < n && ++delta > MAX) throw overflow();
        if (point !== n) continue;
        let q = delta;
        for (let k = BASE; ; k += BASE) {
          const t = threshold(k, bias);
          if (q < t) break;
          output += digit(t + ((q - t) % (BASE - t)));
          q = Math.floor((q - t) / (BASE - t));
        }
        output += digit(q);
        bias = adapt(delta, handled + 1, handled === basic);
        delta = 0;
        handled++;
      }
      delta++;
      n++;
    }
    return output;
  }

  // The labels of a name, or of what follows the `@` of an address.
  function labels(name, change) {
    const parts = name.split("@");
    const start = parts.length > 1 ? `${parts[0]}@` : "";
    const host = parts.length > 1 ? parts[1] : name;
    return start + host.replace(/[\u002E\u3002\uFF0E\uFF61]/g, ".").split(".").map(change).join(".");
  }

  return {
    version: "2.1.0",
    ucs2,
    decode,
    encode,
    toASCII: (input) => labels(input, (label) => (/[^\0-\x7F]/.test(label) ? `xn--${encode(label)}` : label)),
    toUnicode: (input) => labels(input, (label) => (label.startsWith("xn--") ? decode(label.slice(4).toLowerCase()) : label)),
  };
})
