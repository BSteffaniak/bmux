// Node's `os`, `constants` and `module`: what is the same on every machine.
const os = require("os");
const constants = require("constants");
console.log(os.EOL === "\n", os.devNull, os.endianness(), os.platform() === process.platform, os.arch() === process.arch, `${os.platform}` === os.platform());
console.log(["hostname", "type", "release", "version", "machine", "homedir", "tmpdir"].map((name) => typeof os[name]() === "string" && os[name]().length > 0));
console.log(os.totalmem() > os.freemem(), os.uptime() > 0, os.loadavg().length, os.availableParallelism() >= 1);
const cpu = os.cpus()[0];
console.log(Object.keys(cpu), Object.keys(cpu.times), Object.values(os.networkInterfaces()).flat().filter((one) => one.address === "127.0.0.1"));
const user = os.userInfo();
console.log(Object.keys(user).sort(), user.uid === process.getuid(), user.username.length > 0);
console.log(Number.isInteger(os.getPriority()), os.constants.signals.SIGINT, os.constants.errno.ENOENT, Object.isFrozen(os.constants.signals));
try { os.getPriority(2 ** 31); } catch (error) { console.log(error.code, error.message); }
try { os.getPriority(2 ** 31 - 1); } catch (error) { console.log(error.name, error.code, error.message, error.info); }
console.log(constants.SIGTERM, constants.EACCES, constants.O_RDONLY, constants.S_IFMT, Object.isFrozen(constants));

const Module = require("module");
console.log(Module === module.constructor, Module.Module === Module, Module.builtinModules.includes("fs"), Module.isBuiltin("node:fs"), Module.isBuiltin("nope"), Module.isBuiltin("node:test"));
const other = Module.createRequire(__filename);
console.log(other("path") === require("path"), other.resolve("./node-os.js") === __filename, Module.createRequire(`file://${__filename}`)("os") === os);
console.log(Module.wrap("x"), Module.findPackageJSON("./packages/main.mjs", __filename).endsWith("corpus/packages/package.json"), Module._nodeModulePaths("/a/b"));
for (const wrong of [() => Module.createRequire("relative"), () => Module.createRequire(1)]) {
  try { wrong(); } catch (error) { console.log(error.code, error.message); }
}
