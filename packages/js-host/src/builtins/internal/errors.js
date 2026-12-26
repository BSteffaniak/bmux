// The errors Node's modules throw, with its codes and messages, and the checks of arguments that
// lead to them. Messages follow Node's lib/internal/errors.js (MIT licensed, © Node.js
// contributors), since packages and their tests look at them.
(function (natives) {
  "use strict";
  const { inspect } = natives;
  const { isArray } = Array;

  function fail(Class, code, message) {
    const error = new Class(message);
    error.code = code;
    return error;
  }

  function described(value) {
    if (value == null) return `${value}`;
    switch (typeof value) {
      case "function": return `function ${value.name}`;
      case "object": return value.constructor && "name" in value.constructor ? `an instance of ${value.constructor.name}` : inspect(value, { depth: -1 });
      case "string": {
        if (value.length > 28) value = `${value.slice(0, 25)}...`;
        return `type string (${value.includes("'") ? JSON.stringify(value) : `'${value}'`})`;
      }
      case "bigint": return `type bigint (${value}n)`;
      case "number": return `type number (${Object.is(value, -0) ? "-0" : value})`;
      default: return `type ${typeof value} (${String(value)})`;
    }
  }

  const PRIMITIVES = ["string", "function", "number", "object", "Function", "Object", "boolean", "bigint", "symbol"];
  const list = (words) => {
    if (words.length < 3) return words.join(" or ");
    return `${words.slice(0, -1).join(", ")}, or ${words[words.length - 1]}`;
  };

  function argument(name) {
    if (name.endsWith(" argument")) return `The ${name}`;
    return `The "${name}" ${name.includes(".") ? "property" : "argument"}`;
  }

  function invalidType(name, expected, value) {
    if (!isArray(expected)) expected = [expected];
    const types = expected.filter((e) => PRIMITIVES.includes(e)).map((e) => e.toLowerCase());
    const classes = expected.filter((e) => !PRIMITIVES.includes(e) && /^([A-Z][a-z0-9]*)+$/.test(e));
    const others = expected.filter((e) => !PRIMITIVES.includes(e) && !classes.includes(e));
    // An object is as good as an instance of a class.
    const object = types.indexOf("object");
    if (classes.length > 0 && object !== -1) {
      types.splice(object, 1);
      classes.push("Object");
    }
    const parts = [];
    if (types.length > 0) parts.push(`${types.length > 1 ? "one of type" : "of type"} ${list(types)}`);
    if (classes.length > 0) parts.push(`an instance of ${list(classes)}`);
    if (others.length > 0) parts.push(others.length > 1 ? `one of ${list(others)}` : `${others[0].toLowerCase() === others[0] ? "" : "an "}${others[0]}`);
    return fail(TypeError, "ERR_INVALID_ARG_TYPE", `${argument(name)} must be ${parts.join(" or ")}. Received ${described(value)}`);
  }

  function invalidValue(name, value, reason = "is invalid", Class = TypeError) {
    let shown = inspect(value);
    if (shown.length > 128) shown = `${shown.slice(0, 128)}...`;
    return fail(Class, "ERR_INVALID_ARG_VALUE", `The ${name.includes(".") ? "property" : "argument"} '${name}' ${reason}. Received ${shown}`);
  }

  function separated(digits) {
    let end = digits.length, text = "";
    for (const first = digits[0] === "-" ? 5 : 4; end >= first; end -= 3) text = `_${digits.slice(end - 3, end)}${text}`;
    return `${digits.slice(0, end)}${text}`;
  }
  function outOfRange(name, range, value) {
    let shown;
    if (Number.isInteger(value) && Math.abs(value) > 2 ** 32) shown = separated(String(value));
    else if (typeof value === "bigint") shown = `${value > 2n ** 32n || value < -(2n ** 32n) ? separated(String(value)) : value}n`;
    else shown = inspect(value);
    return fail(RangeError, "ERR_OUT_OF_RANGE", `The value of "${name}" is out of range. It must be ${range}. Received ${shown}`);
  }

  const checked = (type) => function (value, name) {
    if (typeof value !== type) throw invalidType(name, type, value);
  };

  function wantInteger(value, name, min = Number.MIN_SAFE_INTEGER, max = Number.MAX_SAFE_INTEGER) {
    if (typeof value !== "number") throw invalidType(name, "number", value);
    if (!Number.isInteger(value)) throw outOfRange(name, "an integer", value);
    if (value < min || value > max) throw outOfRange(name, `>= ${min} && <= ${max}`, value);
  }

  function wantNumber(value, name, min = undefined, max = undefined) {
    if (typeof value !== "number") throw invalidType(name, "number", value);
    if ((min != null && value < min) || (max != null && value > max) || ((min != null || max != null) && Number.isNaN(value))) {
      throw outOfRange(name, `${min != null ? `>= ${min}` : ""}${min != null && max != null ? " && " : ""}${max != null ? `<= ${max}` : ""}`, value);
    }
  }

  function wantObject(value, name) {
    if (value === null || isArray(value) || typeof value !== "object") throw invalidType(name, "Object", value);
  }

  function wantOneOf(value, name, allowed) {
    if (allowed.includes(value)) return;
    throw invalidValue(name, value, `must be one of: ${allowed.map((v) => (typeof v === "string" ? `'${v}'` : String(v))).join(", ")}`);
  }

  function wantSignal(value, name) {
    if (value !== undefined && (value === null || typeof value !== "object" || !("aborted" in value))) throw invalidType(name, "AbortSignal", value);
  }

  // The error for what a signal's owner called off.
  function aborted(signal) {
    const error = new Error("The operation was aborted", signal?.reason === undefined ? undefined : { cause: signal.reason });
    error.name = "AbortError";
    error.code = "ABORT_ERR";
    return error;
  }

  // Where functions have the names of their callback's values, for `util.promisify`.
  const promisedNames = Symbol("customPromisifyArgs");

  return {
    promisedNames, fail, described, invalidType, invalidValue, outOfRange, aborted,
    wantString: checked("string"), wantFunction: checked("function"), wantBoolean: checked("boolean"),
    wantInteger, wantNumber, wantObject, wantOneOf, wantSignal,
  };
})
