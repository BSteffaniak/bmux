// What `process` has beyond what every script gets, and its events.
const attempt = (f) => {
  try { return f(); } catch (error) { return `${error.name} ${error.code}: ${error.message}`; }
};
const events = require("events");
console.log(require("process") === process, process instanceof events, Object.prototype.toString.call(process), process.constructor.name);
console.log(process.version, process.versions.node, process.release.name, typeof process.versions.modules, "nothing" in process, process.nothing);
console.log(typeof process.title, process.argv0 !== undefined, typeof process.execPath, Array.isArray(process.execArgv), process.features.require_module);

const [seconds, nanoseconds] = process.hrtime();
const passed = process.hrtime([seconds, nanoseconds]);
console.log(passed[0] >= 0, passed[1] >= 0 && passed[1] < 1e9, typeof process.hrtime.bigint(), process.uptime() >= 0);
const memory = process.memoryUsage();
console.log(memory.rss > 1e6, memory.heapUsed > 0, memory.heapTotal >= memory.heapUsed, process.memoryUsage.rss() > 1e6, process.cpuUsage().user >= 0);
const mask = process.umask();
console.log(process.umask("22") === mask, process.umask(mask), process.umask() === mask, process.getuid() === process.geteuid(), process.getgroups().every(Number.isInteger));
console.log(process.ppid > 0, process.kill(process.pid, 0), process.getBuiltinModule("node:path") === require("path"), process.getBuiltinModule("nope"));
const start = process.cwd();
process.chdir("..");
console.log(require("path").resolve("x") === require("path").join(start, "../x"), process.cwd() === require("path").dirname(start));
process.chdir(start);

for (const wrong of [
  () => process.hrtime(1), () => process.hrtime([1]), () => process.kill("x"), () => process.kill(process.pid, "x"), () => process.umask("9"),
  () => process.emitWarning(1), () => process.emitWarning("x", 1), () => process.emitWarning("x", "T", 1), () => process.chdir(1),
]) console.log(attempt(wrong));
console.log(attempt(() => process.chdir("/not/there")).replace(start, "START"));

process.on("warning", (warning) => console.log("warning:", warning.name, warning.code, warning.message, warning.detail));
process.emitWarning("careful", { type: "Custom", code: "C1", detail: "more" });
process.emitWarning("old", "DeprecationWarning", "D1");
require("util").deprecate(() => {}, "do not", "D2")();

// Errors that nothing caught, and what comes after them.
process.on("uncaughtException", (error, origin) => console.log("uncaught:", error.message, origin));
process.on("unhandledRejection", (reason, promise) => console.log("unhandled:", reason, promise instanceof Promise));
setTimeout(() => { throw new Error("in a timer"); }, 20);
setTimeout(() => console.log("a later timer"), 30);
process.nextTick(() => { throw new Error("in a tick"); });
process.nextTick(() => console.log("a later tick"));
queueMicrotask(() => { throw new Error("in a microtask"); });
queueMicrotask(() => console.log("a later microtask"));
Promise.reject("a reason");

let rounds = 0;
process.on("beforeExit", (code) => {
  console.log("before the end", code);
  if (rounds++ < 1) setTimeout(() => console.log("once more"), 1);
});
process.on("exit", (code) => {
  console.log("exit", code, process.exitCode);
  process.exitCode = 0;
  setTimeout(() => console.log("never"), 0);
});
process.exitCode = 3;
throw new Error("in the script");
