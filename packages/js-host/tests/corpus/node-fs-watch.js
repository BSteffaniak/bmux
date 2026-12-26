// `fs.watch`, `watch` of `fs/promises` and `fs.watchFile`: arguments, and what is told of changes
// one at a time, as inotify says it.
const EventEmitter = require("events");
const fs = require("fs");
const path = require("path");
const { inspect } = require("util");

const d = fs.realpathSync(fs.mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-watch-")));
process.chdir(d);
// It is deleted at the end.
if (process.cwd() !== d || !path.basename(d).startsWith("bmux-js-watch-")) throw new Error(d);
const show = (value) => {
  if (value instanceof Error) {
    const { name, code, message, syscall, path, filename, errno } = value;
    value = { name, code, message, syscall, path, filename, errno };
  }
  return inspect(value, { depth: 3, breakLength: Infinity }).replaceAll(d, "/D");
};
const log = (name, ...values) => console.log(name, ...values.map(show));
const attempt = async (name, act) => {
  try { log(name, await act()); } catch (error) { log(`${name} failed`, error); }
};
const pause = (ms = 60) => new Promise((resolve) => { setTimeout(resolve, ms); });
// Does something and tells all that is heard of it. How often one is told in a row is up to how
// fast somebody looks.
const heard = [];
const hear = (name) => (type, file) => {
  const text = `${name} ${type} ${Buffer.isBuffer(file) ? inspect(file) : file}`;
  if (heard.at(-1) !== text) heard.push(text);
};
async function step(name, act) {
  act();
  await pause();
  log(name, heard.splice(0));
}

const tests = {
  async wrong() {
    const none = () => {};
    for (const args of [["none"], [1], [".", 1], [".", "x"], [".", {}, 1], [".", { recursive: 1 }], [".", { signal: 1 }], [".", { ignore: 1 }], [".", { ignore: [1] }]]) await attempt(`watch ${show(args)}`, () => fs.watch(...args));
    for (const args of [["none"], [".", 1], [".", { persistent: 1 }], [".", { maxQueue: "x" }], [".", { overflow: "x" }], [".", { encoding: "x" }], [".", { signal: 1 }], [".", { signal: AbortSignal.abort() }]]) {
      await attempt(`promises.watch ${show(args)}`, () => fs.promises.watch(...args).next());
    }
    for (const args of [["x"], ["x", {}, 1], [1, none], ["x", { interval: "x" }, none]]) await attempt(`watchFile ${show(args)}`, () => fs.watchFile(...args));
    for (const args of [["x"], [1]]) await attempt("unwatchFile", () => fs.unwatchFile(...args));
    log("lengths", fs.watch.length, fs.watchFile.length, fs.unwatchFile.length, fs.promises.watch.length);
  },

  async names() {
    fs.mkdirSync("d");
    fs.writeFileSync("f", "1");
    const directory = fs.watch("d", hear("d"));
    const same = fs.watch(path.resolve("d"), { encoding: "buffer" });
    let count = 0;
    same.on("change", (type, file) => { if (Buffer.isBuffer(file)) count++; });
    const file = fs.watch("f", hear("f"));
    log("watcher", directory.constructor.name, directory instanceof EventEmitter, directory.ref() === directory, directory.unref() === directory);
    directory.on("close", () => { heard.push("closed"); });
    await step("new", () => fs.writeFileSync("d/a", "x"));
    await step("empty", () => fs.closeSync(fs.openSync("d/b", "w")));
    await step("append", () => fs.appendFileSync("d/a", "y"));
    await step("rights", () => fs.chmodSync("d/a", 0o600));
    await step("rename", () => fs.renameSync("d/a", "d/c"));
    await step("move away", () => fs.renameSync("d/c", "c"));
    await step("directory", () => fs.mkdirSync("d/m"));
    await step("below", () => fs.writeFileSync("d/m/x", ""));
    await step("delete", () => fs.unlinkSync("d/b"));
    await step("file", () => fs.appendFileSync("f", "2"));
    await step("file moved", () => fs.renameSync("f", "g"));
    await step("file written", () => fs.writeFileSync("g", "3"));
    await step("file deleted", () => fs.unlinkSync("g"));
    await step("another", () => fs.writeFileSync("f", ""));
    await step("own rights", () => fs.chmodSync("d", 0o700));
    await step("own move", () => fs.renameSync("d", "e"));
    log("same", count > 10);
    same.close();
    await step("closed", () => { directory.close(); directory.close(); });
    await step("silent", () => fs.writeFileSync("e/z", ""));
    file.close();
  },

  async below() {
    fs.mkdirSync("r/s/t", { recursive: true });
    fs.writeFileSync("r/s/t/f", "");
    fs.mkdirSync("o");
    fs.symlinkSync("../o", "r/l");
    const tree = fs.watch("r", { recursive: true }, hear("r"));
    await pause();
    await step("write", () => fs.writeFileSync("r/s/t/f", "1"));
    await step("new", () => fs.closeSync(fs.openSync("r/s/t/n", "w")));
    await step("directory", () => fs.mkdirSync("r/q"));
    await step("in it", () => fs.closeSync(fs.openSync("r/q/z", "w")));
    await step("several", () => fs.mkdirSync("r/a/b/c", { recursive: true }));
    await step("in them", () => fs.closeSync(fs.openSync("r/a/b/c/y", "w")));
    tree.close();
    const some = fs.watch("r", { recursive: true, ignore: ["*.log", /skip/, (name) => name === "fn", "q/**"] }, hear("some"));
    await pause();
    await step("ignored", () => { for (const name of ["a.log", "xskip", "fn", "q/a.txt", "a/b.log", "yes"]) fs.closeSync(fs.openSync(`r/${name}`, "w")); });
    some.close();
  },

  async signals() {
    const controller = new AbortController();
    const watcher = fs.watch("r", { signal: controller.signal });
    watcher.on("close", () => log("aborted"));
    controller.abort();
    await pause();
    setTimeout(() => fs.closeSync(fs.openSync("r/P", "w")), 20);
    for await (const event of fs.promises.watch("r")) {
      log("event", event);
      break;
    }
    const other = new AbortController();
    setTimeout(() => other.abort(), 30);
    try {
      for await (const event of fs.promises.watch("r", { signal: other.signal })) log("event", event);
    } catch (error) {
      log("ended", error);
    }
  },

  async files() {
    const numbers = [];
    const listen = (now, before) => { numbers.push([now, before].map((stats) => [stats.size, stats.mtimeMs > 0, stats.isFile(), stats.constructor.name])); };
    const told = async (name, act) => {
      act();
      for (let i = 0; i < 100 && numbers.length === 0; i++) await pause(20);
      log(name, ...numbers.splice(0));
    };
    fs.writeFileSync("w", "1");
    const watcher = fs.watchFile("w", { interval: 20 }, listen);
    log("watcher", watcher.constructor.name, watcher instanceof EventEmitter, fs.watchFile("w", () => {}) === watcher);
    await pause(100);
    await told("write", () => fs.appendFileSync("w", "23"));
    await told("delete", () => fs.unlinkSync("w"));
    watcher.on("stop", () => log("stop"));
    fs.unwatchFile("w", listen);
    await pause();
    fs.unwatchFile("w");
    await pause();
    await told("missing", () => { fs.watchFile("none", { interval: 20, bigint: true }, listen); });
    fs.unwatchFile("none");
  },
};
(async () => {
  for (const [name, test] of Object.entries(tests)) {
    console.log(`-- ${name}`);
    await test();
  }
})().finally(() => { process.chdir("/"); fs.rmSync(d, { recursive: true, force: true }); process.exit(); });
