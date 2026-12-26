// Deep equality, by the rules in the documentation of Node's `assert`: `strict` as
// `deepStrictEqual`, `loose` as `deepEqual`, `partial` as `partialDeepStrictEqual`.
(function (natives) {
  "use strict";
  const { typeOf } = natives;
  const { is, getPrototypeOf, keys, getOwnPropertySymbols } = Object;
  const { propertyIsEnumerable, toString } = Object.prototype;
  const enumerable = (object, key) => propertyIsEnumerable.call(object, key);
  const symbols = (object) => getOwnPropertySymbols(object).filter((key) => enumerable(object, key));
  const isIndex = (key) => /^(?:0|[1-9]\d{0,9})$/.test(key) && +key < 4294967295;
  const isView = (type) => type === "DataView" || /^(?:Uint8Clamped|(?:Big)?(?:Ui|I)nt\d+|Float\d+)Array$/.test(type);
  const bytesOf = (value, type) => (type.endsWith("ArrayBuffer") ? new Uint8Array(value) : new Uint8Array(value.buffer, value.byteOffset, value.byteLength));

  const LOOSE = 0, STRICT = 1, PARTIAL = 2;

  function same(a, b, mode, seen) {
    if (a === b) return a !== 0 || mode === LOOSE || is(a, b);
    if (a === null || typeof a !== "object") {
      if (mode !== LOOSE) return typeof a === "number" && is(a, b);
      if (b !== null && (typeof b === "object" || typeof b === "function") && a !== null && a !== undefined && typeof a !== "function") return false;
      // eslint-disable-next-line eqeqeq
      return typeof a !== "function" && typeof b !== "function" && (a == b || (a !== a && b !== b));
    }
    if (b === null || typeof b !== "object") return false;
    if (mode === STRICT && !seen.anyPrototype && getPrototypeOf(a) !== getPrototypeOf(b)) return false;
    if (toString.call(a) !== toString.call(b)) return false;
    const type = typeOf(a);
    const other = typeOf(b);
    if (type === "Array") {
      if (other !== "Array" || (mode === PARTIAL ? a.length < b.length : a.length !== b.length)) return false;
      return shared(a, b, mode, seen, type);
    }
    if (type !== other && !(type === "Object" && other === "Generator")) return false;
    switch (type) {
      case "Date": {
        const time = Date.prototype.getTime;
        if (!is(time.call(a), time.call(b))) return false;
        break;
      }
      case "RegExp":
        if (a.source !== b.source || a.flags !== b.flags || a.lastIndex !== b.lastIndex) return false;
        break;
      case "Error": {
        if (a.message !== b.message || a.name !== b.name) return false;
        for (const key of ["cause", "errors"]) {
          if (enumerable(a, key) || enumerable(b, key)) continue;
          const has = Object.hasOwn(a, key);
          if (has !== Object.hasOwn(b, key) || (has && !same(a[key], b[key], mode, seen))) return false;
        }
        break;
      }
      case "Number": case "String": case "Boolean": case "BigInt": case "Symbol": {
        const { valueOf } = { Number, String, Boolean, BigInt, Symbol }[type].prototype;
        if (!is(valueOf.call(a), valueOf.call(b))) return false;
        break;
      }
      case "ArrayBuffer": case "SharedArrayBuffer":
        if (!sameBytes(bytesOf(a, type), bytesOf(b, type), mode)) return false;
        break;
      case "Promise": case "WeakMap": case "WeakSet":
        return false;
      default:
        if (isView(type)) {
          if (mode === LOOSE && type.startsWith("Float")) {
            if (a.length !== b.length) return false;
            for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
          } else if (!sameBytes(bytesOf(a, type), bytesOf(b, type), mode)) return false;
        } else if (a instanceof URL && b instanceof URL && a.href !== b.href) return false;
    }
    return shared(a, b, mode, seen, type);
  }

  function sameBytes(a, b, mode) {
    if (mode === PARTIAL && a.length > b.length) {
      let at = 0;
      for (let i = 0; i < a.length && at < b.length; i++) if (a[i] === b[at]) at++;
      return at === b.length;
    }
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
    return true;
  }

  // The rest: properties, and what collections hold.
  function shared(a, b, mode, seen, type) {
    const indexed = type === "Array" || type === "String" || (isView(type) && type !== "DataView");
    const names = (object) => {
      const all = keys(object);
      if (indexed) return all.filter((key) => !isIndex(key));
      return all;
    };
    const wanted = names(b);
    if (mode !== PARTIAL && names(a).length !== wanted.length) return false;
    for (const key of wanted) if (!enumerable(a, key)) return false;
    if (mode !== LOOSE) {
      const all = symbols(b);
      if (mode === STRICT && symbols(a).length !== all.length) return false;
      for (const key of all) if (!enumerable(a, key)) return false;
      wanted.push(...all);
    }
    // Objects that contain themselves are equal if they do so in the same way.
    if (seen.has(a)) return seen.get(a) === b;
    const taken = seen.right.has(b);
    if (taken) return false;
    seen.set(a, b);
    seen.right.add(b);
    const equal = contents(a, b, mode, seen, type) && wanted.every((key) => same(a[key], b[key], mode, seen));
    seen.delete(a);
    seen.right.delete(b);
    return equal;
  }

  function contents(a, b, mode, seen, type) {
    if (type === "Array") {
      if (mode === PARTIAL) return part(a, b, seen);
      for (let i = 0; i < a.length; i++) {
        if (mode !== LOOSE && Object.hasOwn(a, i) !== Object.hasOwn(b, i)) return false;
        if (!same(a[i], b[i], mode, seen)) return false;
      }
      return true;
    }
    if (type === "Set") {
      if (mode === PARTIAL ? a.size < b.size : a.size !== b.size) return false;
      return members(a, b, mode, seen);
    }
    if (type === "Map") {
      if (mode === PARTIAL ? a.size < b.size : a.size !== b.size) return false;
      return pairs(a, b, mode, seen);
    }
    return true;
  }

  // Whether the elements of `b` are in `a`, in their order.
  function part(a, b, seen) {
    let at = 0;
    for (let i = 0; i < b.length; i++) {
      while (at < a.length && !same(a[at], b[i], PARTIAL, seen)) at++;
      if (at++ >= a.length) return false;
    }
    return true;
  }

  const isObject = (value) => value !== null && typeof value === "object";

  function members(a, b, mode, seen) {
    const left = [];
    for (const value of b) {
      if (a.has(value)) continue;
      if (!isObject(value) && mode !== LOOSE) return false;
      left.push(value);
    }
    if (left.length === 0) return true;
    const rest = [...a].filter((value) => !b.has(value) && (isObject(value) || mode === LOOSE));
    return left.every((value) => {
      const at = rest.findIndex((one) => same(one, value, mode, seen));
      if (at < 0) return false;
      rest.splice(at, 1);
      return true;
    });
  }

  function pairs(a, b, mode, seen) {
    const left = [];
    for (const [key, value] of b) {
      if (a.has(key)) {
        if (same(a.get(key), value, mode, seen)) continue;
        if (mode !== LOOSE || isObject(key)) return false;
      } else if (!isObject(key) && mode !== LOOSE) return false;
      left.push([key, value]);
    }
    if (left.length === 0) return true;
    const rest = [...a].filter(([key]) => (!b.has(key) || left.some((pair) => pair[0] === key)) && (isObject(key) || mode === LOOSE));
    return left.every(([key, value]) => {
      const at = rest.findIndex((one) => same(one[0], key, mode, seen) && same(one[1], value, mode, seen));
      if (at < 0) return false;
      rest.splice(at, 1);
      return true;
    });
  }

  const start = (mode) => (a, b, anyPrototype = false) => {
    const seen = new Map();
    seen.anyPrototype = anyPrototype;
    seen.right = new Set();
    return same(a, b, mode, seen);
  };
  return { loose: start(LOOSE), strict: start(STRICT), partial: start(PARTIAL) };
})
