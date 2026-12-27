var lines = [];
function show(value) {
  if (typeof value === "function") return `[${/^class\b/.test(Function.prototype.toString.call(value)) ? "class" : "function"} ${String(value.name)}]`;
  if (typeof value === "symbol") return value.toString();
  if (typeof value === "string") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(show).join(", ")}]`;
  if (typeof value === "object" && value !== null) {
    const keys = Reflect.ownKeys(value).filter((key) => Object.getOwnPropertyDescriptor(value, key).enumerable);
    return `{${keys.map((key) => `${typeof key === "symbol" ? key.toString() : key}: ${show(value[key])}`).join(", ")}}`;
  }
  return String(value);
}
function log(...values) {
  lines.push(values.map((value) => (typeof value === "string" ? value : show(value))).join(" "));
}
// Runs something that may throw.
function attempt(run) {
  try {
    const value = run();
    log("ok", value);
  } catch (error) {
    // Engines say it in their own words, functions of decorators do not.
    const own = /^(Function|Object) expected$|^Cannot add initializers/.test(error.message);
    log(own ? `${error.name}: ${error.message}` : error.name);
  }
}
// A decorator that says when it is made and called, and what with.
function trace(name, result) {
  log(`make ${name}`);
  return function (value, context) {
    const { access, metadata, addInitializer, ...rest } = context ?? {};
    log(`call ${name}`, value, rest, access ? Object.keys(access) : "no access", metadata === undefined ? "no metadata" : "metadata", this === undefined);
    addInitializer(function () { log(`initializer of ${name}`, this === undefined ? "none" : typeof this); });
    return typeof result === "function" ? result(value, context) : result;
  };
}
