// `fs` with callbacks and `fs/promises`: arguments, results, errors, and their order among timers,
// immediates and microtasks for one operation at a time.
const fs = require("fs");
const path = require("path");
const { inspect, promisify } = require("util");
const { ENOTEMPTY } = require("os").constants.errno;
const { promises } = fs;

process.umask(0o22);
const d = fs.realpathSync(fs.mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-later-")));
process.chdir(d);
// It is deleted at the end.
if (process.cwd() !== d || !path.basename(d).startsWith("bmux-js-later-")) throw new Error(d);
const show = (value) => {
  if (value instanceof Error) {
    const { name, code, message, syscall, path, dest, errno } = value;
    // This number differs between systems.
    value = { name, code, message, syscall, path, dest, errno: code === "ENOTEMPTY" ? errno === -ENOTEMPTY : errno };
  } else if (value instanceof fs.Stats) {
    // Each file system has its own idea of the size of a directory.
    value = { size: value.isDirectory() ? "any" : value.size, file: value.isFile(), directory: value.isDirectory() };
  }
  return inspect(value, { depth: 3 }).replaceAll(d, "/D");
};
const log = (name, ...values) => console.log(name, ...values.map(show));

// What each says about wrong arguments. All of these are refused before anything starts.
const none = () => {};
for (const name of Object.keys(fs).sort()) {
  if (typeof fs[name] !== "function" || typeof fs[`${name}Sync`] !== "function" || /^(cp|glob|opendir)$/.test(name)) continue;
  const act = fs[name];
  console.log(name, act.name, act.length, fs[`${name}Sync`].length, promises[name]?.name, promises[name]?.length);
  if (name === "rm") continue;
  for (const args of [[], ["zz"], [{}], [{}, none], [{}, 1, none], [{}, 1, 1, none]]) {
    // Without a callback it throws later, and a wrong path does not exist.
    if (name === "exists" && args.at(-1) === none) continue;
    try {
      act(...args);
      console.log("  started");
    } catch (error) {
      console.log(" ", error.code, error.message);
    }
  }
}

const call = (act, ...args) => new Promise((resolve) => {
  act(...args, function (...values) { resolve([this === undefined, ...values]); });
});
async function callbacks() {
  for (const [name, ...args] of [
    ["mkdir", "a/b", { recursive: true }], ["mkdir", "a/b", { recursive: true }], ["mkdir", "a"], ["mkdir", "n/o"],
    ["writeFile", "a/f", "text"], ["appendFile", "a/f", Buffer.from(" more")], ["readFile", "a/f"], ["readFile", "a/f", "utf8"], ["readFile", "none"], ["readFile", "a"],
    ["writeFile", "a", "x"], ["writeFile", "a/f", "x", { flag: "wx" }], ["stat", "a/f"], ["stat", "none"], ["lstat", "a"],
    ["access", "a/f"], ["access", "none", fs.constants.R_OK], ["exists", "a"], ["exists", "none"], ["exists", "a\0b"],
    ["copyFile", "a/f", "a/g"], ["copyFile", "a/f", "a/g", fs.constants.COPYFILE_EXCL], ["rename", "a/g", "a/h"], ["rename", "none", "x"], ["link", "a/h", "a/i"],
    ["symlink", "f", "a/s"], ["symlink", "f", "a/s"], ["readlink", "a/s"], ["readlink", "a/f"], ["realpath", "a/s"], ["realpath", "a/none"],
    ["readdir", "a"], ["readdir", "a", { withFileTypes: true }], ["readdir", ".", { recursive: true }], ["readdir", "none"], ["readdir", "a", "buffer"],
    ["chmod", "a/f", 0o600], ["chmod", "none", 0o600], ["utimes", "a/f", 1, 2], ["lutimes", "none", 1, 2], ["truncate", "a/f", 3], ["truncate", "a/f"], ["truncate", "none"],
    ["unlink", "a/i"], ["unlink", "none"], ["rmdir", "a"], ["rm", "none"], ["rm", "none", { force: true }], ["rm", "a"], ["rm", "a/b", { recursive: true }], ["readdir", "a"],
  ]) log(`${name} ${args.map(show).join()}`, ...await call(fs[name], ...args));
  log("native", ...await call(fs.realpath.native, "a/s"));
  const [, , made] = await call(fs.mkdtemp, "a/t-");
  log("mkdtemp", made.length, ...await call(fs.rmdir, made));

  const [, , fd] = await call(fs.open, "a/f", "w+");
  log("fd", typeof fd, ...await call(fs.write, fd, "0123456789"));
  log("write at", ...await call(fs.write, fd, "ab", 2, "utf8"), ...await call(fs.write, fd, Buffer.from("xyz"), 1, 2, 5), ...await call(fs.write, fd, Buffer.from("."), { position: 0 }));
  log("read", ...await call(fs.read, fd, Buffer.alloc(4), 0, 4, 0), ...await call(fs.read, fd, Buffer.alloc(4), { position: 8 }), ...await call(fs.read, fd, { buffer: Buffer.alloc(3), position: 1 }));
  log("read none", ...await call(fs.read, fd, Buffer.alloc(0), 0, 0, 0), ...await call(fs.read, fd, Buffer.alloc(2), 0, 2, 99));
  const [, error, count, whole] = await call(fs.read, fd);
  log("read all", error, count, whole.length);
  log("readv", ...await call(fs.readv, fd, [Buffer.alloc(3), Buffer.alloc(20)], 0), ...await call(fs.writev, fd, [Buffer.from("p"), Buffer.from("qr")], 0), ...await call(fs.writev, fd, []));
  for (const [name, ...args] of [
    ["fstat"], ["fsync"], ["fdatasync"], ["ftruncate", 4], ["fstat"], ["fchmod", 0o644], ["futimes", 1, 2], ["readFile", "utf8"], ["close"], ["close"], ["fstat"],
    ["read", Buffer.alloc(1), 0, 1, 0], ["write", "x"],
  ]) log(name, ...await call(fs[name], fd, ...args));
  log("promisify", await promisify(fs.stat)("a/f"), await promisify(fs.exists)("none"), await promisify(fs.readFile)("none").catch((e) => e));
  const again = fs.openSync("a/f");
  log("promisify read", await promisify(fs.read)(again, Buffer.alloc(2), 0, 2, 0), await promisify(fs.readv)(again, [Buffer.alloc(1)], 0));
  fs.closeSync(again);
}

const outcome = (promise) => promise.then((value) => value, (error) => error);
async function withPromises() {
  for (const [name, ...args] of [
    ["mkdir", "p/q", { recursive: true }], ["mkdir", "p"], ["writeFile", "p/f", "text"], ["writeFile", "p/f", new Uint8Array([65, 66]), { flag: "a" }], ["readFile", "p/f", "utf8"],
    ["readFile", "none"], ["readFile", 3], ["readFile", {}], ["readFile", "p/f", "no"], ["writeFile", "p/f", 5], ["writeFile", 3, "x"], ["writeFile", "p", "x"], ["appendFile", "p/f", "!"],
    ["appendFile", "p/new", "!"], ["access", "p/f"], ["access", "none"], ["stat", "p/f"], ["stat", "none"], ["lstat", "p"], ["copyFile", "p/f", "p/g"], ["rename", "p/g", "p/h"],
    ["link", "p/h", "p/i"], ["symlink", "f", "p/s"], ["readlink", "p/s"], ["realpath", "p/s"], ["realpath", "p/none"], ["readdir", "p"], ["readdir", "p", { withFileTypes: true }],
    ["readdir", ".", { recursive: true }], ["chmod", "p/f", 0o600], ["chmod", "p/f", "9"], ["utimes", "p/f", 1, 2], ["utimes", "p/f", "x", 2], ["lutimes", "p/s", 1, 2],
    ["truncate", "p/f", 1], ["truncate", "none"], ["unlink", "p/i"], ["unlink"], ["rmdir", "p"], ["rm", "none"], ["rm", "none", { force: true }], ["rm", "p"],
    ["rm", "p/q", { recursive: true }], ["lchmod", "p/f", 0o600], ["open", "none"], ["open", "p/f", "q"],
  ]) log(`promised ${name} ${args.map(show).join()}`, await outcome(promises[name](...args)));
  await promises.writeFile("p/parts", (function* () { yield "a"; yield "b"; })());
  await promises.appendFile("p/parts", (async function* () { yield "c"; })());
  await promises.writeFile("p/array", ["x", "y"], { flush: true });
  log("parts", await promises.readFile("p/parts", "utf8"), await promises.readFile("p/array", "latin1"));
  log("same", promises === require("fs/promises"), promises.constants === fs.constants, Object.keys(promises).length > 25);

  const file = await promises.open("p/f", "w+");
  const { fd } = file;
  log("handle", file instanceof require("events"), typeof fd, file.constructor.name, Object.prototype.toString.call(file));
  log("write", await file.write("0123456789"), await file.write("ab", 2, "utf8"), await file.write(Buffer.from("xyz"), 1, 2, 5), await file.write(Buffer.from("."), { position: 0 }), await file.write(Buffer.alloc(0)));
  log("read", await file.read(Buffer.alloc(4), 0, 4, 0), await file.read(Buffer.alloc(4), { position: 8 }), await file.read({ buffer: Buffer.alloc(3), position: 1 }), (await file.read()).buffer.length);
  log("wrong", await outcome(file.read(Buffer.alloc(2), 0, 3)), await outcome(file.read(Buffer.alloc(2), 3)), await outcome(file.read(5)), await outcome(file.write(5)), await outcome(file.read(Buffer.alloc(0), 0, 1)));
  log("vectors", await file.readv([Buffer.alloc(3), Buffer.alloc(20)], 0), await file.writev([Buffer.from("p"), Buffer.from("qr")], 0));
  await file.truncate(4);
  log("whole", await file.stat(), await file.readFile("utf8"), await file.writeFile("new"), await file.appendFile("er"), await file.sync(), await file.datasync(), await file.chmod(0o644), await file.utimes(1, 2));
  log("after", await promises.readFile("p/f", "utf8"), await promises.readFile(file, "utf8"));
  file.on("close", () => log("close event", file.fd === fd));
  // It stays open until the read is done.
  const reading = file.read(Buffer.alloc(3), 0, 3, 0);
  const closing = file.close();
  log("closing", file.fd === fd, closing === file.close());
  log("read", await reading, await closing, file.fd, await file.close());
  for (const name of ["stat", "read", "write", "readFile", "writeFile", "appendFile", "sync", "datasync", "truncate", "chmod", "chown", "utimes", "readv", "writev"]) {
    log(`closed ${name}`, await outcome(file[name]("x")));
  }
  const last = await promises.open("p/f");
  await last[Symbol.asyncDispose]();
  log("disposed", last.fd);
}

async function signals() {
  const over = AbortSignal.abort();
  const error = await outcome(promises.readFile("p/f", { signal: over }));
  log("aborted", error, error.cause?.name, await outcome(promises.writeFile("p/unwritten", "x", { signal: over })), fs.existsSync("p/unwritten"));
  const control = new AbortController();
  const reading = outcome(promises.readFile("p/f", { signal: control.signal }));
  control.abort();
  log("aborted later", await reading);
  log("callback", ...await call(fs.readFile, "p/f", { signal: over }));
  log("no signal", await outcome(promises.readFile("p/f", { signal: 5 })));
}

const order = (name, start) => new Promise((resolve) => {
  const seen = [];
  const note = (what) => seen.push(what);
  start(note, () => setTimeout(() => { console.log("order", name, seen.join()); resolve(); }, 3));
});
async function orders() {
  const around = (note, end) => {
    setTimeout(() => note("timeout"), 0);
    setImmediate(() => { note("immediate"); end(); });
    process.nextTick(() => note("tick"));
    Promise.resolve().then(() => note("microtask"));
    queueMicrotask(() => note("queued"));
  };
  await order("callback", (note, end) => {
    fs.stat("p", () => { note("done"); around(note, end); });
    note("sync");
    process.nextTick(() => note("tick0"));
    Promise.resolve().then(() => note("microtask0"));
  });
  await order("error", (note, end) => { fs.stat("none", (error) => { note(error.code); around(note, end); }); });
  await order("promise", (note, end) => { promises.stat("p").then(() => { note("done"); around(note, end); }); note("sync"); });
  await order("steps", (note, end) => { fs.readFile("p/f", () => { note("done"); around(note, end); }); note("sync"); });
  await order("handle", (note, end) => {
    promises.open("p/f").then((file) => { note("done"); around(note, async () => { await file.close(); end(); }); });
  });
  // An error that nothing catches ends one callback only.
  await new Promise((resolve) => {
    process.once("uncaughtException", (error, origin) => { log("uncaught", error.message, origin); resolve(); });
    fs.stat("p", () => { throw new Error("thrown in a callback"); });
  });
}

process.on("exit", () => {
  process.chdir(path.dirname(d));
  fs.rmSync(d, { recursive: true });
});
(async () => {
  await callbacks();
  await withPromises();
  await signals();
  await orders();
})();
