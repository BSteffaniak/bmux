// `fs.cp`, `fs.opendir`, `fs.glob` and what is made for a while. Every link leads to a place in the
// directory of the test.
const fs = require("fs");
const path = require("path");
const { inspect } = require("util");

process.umask(0o22);
const d = fs.realpathSync(fs.mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-trees-")));
process.chdir(d);
// It is deleted at the end.
if (process.cwd() !== d || !path.basename(d).startsWith("bmux-js-trees-")) throw new Error(d);
const show = (value) => {
  if (value instanceof Error) {
    const { name, code, message, syscall, path, dest, errno, info } = value;
    value = { name, code, message, syscall, path, dest, errno, info };
  }
  return inspect(value, { depth: 3, breakLength: Infinity }).replaceAll(d, "/D");
};
const log = (name, ...values) => console.log(name, ...values.map(show));
const attempt = async (name, act) => {
  try { log(name, await act()); } catch (error) { log(`${name} failed`, error); }
};
// What is in a directory, with rights and where links lead.
function tree(top) {
  const found = [];
  const look = (directory) => {
    for (const name of fs.readdirSync(directory).sort()) {
      const file = path.join(directory, name), stats = fs.lstatSync(file);
      const what = stats.isSymbolicLink() ? `-> ${fs.readlinkSync(file)}`.replace(d, "/D") : (stats.mode & 0o777).toString(8);
      found.push(`${path.relative(top, file)} ${what}`);
      if (stats.isDirectory()) look(file);
    }
  };
  look(top);
  log(`  ${top}:`, found);
}

const tests = {
  async copyOptions() {
    fs.writeFileSync("x", "x", { mode: 0o700 });
    fs.utimesSync("x", 1, 2);
    const wrong = [1, null, "a", { force: 1 }, { filter: 1 }, { mode: 9 }, { mode: "x" }, { recursive: "x" }, { errorOnExist: 0 }, { preserveTimestamps: 0 }, { dereference: true, verbatimSymlinks: true }];
    for (const args of [[], [1, "a"], ["x"], ["x", 1], ["x\0", "a"], ...wrong.map((options) => ["x", "n", options])]) {
      await attempt(`cp ${show(args)}`, () => fs.promises.cp(...args));
    }
    for (const args of [["x", "z"], ["x", "z", {}], ["x", 1, () => {}]]) {
      try { fs.cp(...args); } catch (error) { log("cp", error); }
    }
    log("lengths", fs.cp.length, fs.cpSync.length, fs.promises.cp.length, fs.promises.cp.name);
    await new Promise((resolve) => { fs.cp("x", "called", (error) => { log("called", error, fs.readFileSync("called", "utf8")); resolve(); }); });
    await new Promise((resolve) => { fs.cp("none", "z", { force: false }, (...args) => { log("called", ...args); resolve(); }); });
  },

  async copyFiles() {
    const cp = (...args) => attempt(`cp ${show(args)}`, () => fs.promises.cp(...args));
    fs.mkdirSync("dir");
    fs.writeFileSync("y", "y");
    await cp("none", "a");
    await cp("x", "new/deep/x");
    await cp("x", "kept", { preserveTimestamps: true });
    log("time", fs.statSync("kept").mtimeMs);
    await cp("x", "y", { force: false });
    log("y", fs.readFileSync("y", "utf8"));
    await cp("x", "y", { force: false, errorOnExist: true });
    await cp("x", "y", { mode: fs.constants.COPYFILE_EXCL });
    log("y", fs.readFileSync("y", "utf8"), (fs.statSync("y").mode & 0o777).toString(8));
    await cp("x", "x");
    await cp("x", "dir");
    await cp("x", "y/z");
    fs.writeFileSync("locked", "l", { mode: 0o444 });
    await cp("locked", "locked2", { preserveTimestamps: true });
    await cp("locked", "locked2");
    log("rights", (fs.statSync("locked2").mode & 0o777).toString(8));
    await cp("x", "filtered", { filter: async () => 0 });
    await cp("x", "filtered", { filter: () => { throw new Error("mine"); } });
    await cp("x", "filtered", { filter: async () => { throw new Error("mine later"); } });
    log("filtered", fs.existsSync("filtered"));
  },

  async copyTrees() {
    const cp = (...args) => attempt(`cp ${show(args)}`, () => fs.promises.cp(...args));
    fs.mkdirSync("s/in/deep", { recursive: true });
    fs.writeFileSync("s/f", "f");
    fs.writeFileSync("s/in/g", "g");
    fs.symlinkSync("f", "s/rel");
    fs.symlinkSync("gone", "s/lost");
    fs.symlinkSync("in", "s/ld");
    await cp("s", "s2");
    await cp("s", "dir");
    await cp("s", "x", { recursive: true });
    await cp("s", "s", { recursive: true });
    await cp("s", "s/sub/more", { recursive: true });
    await cp("s", "s2", { recursive: true });
    tree("s2");
    await cp("s", "s3", { recursive: true, verbatimSymlinks: true });
    tree("s3");
    fs.unlinkSync("s/lost");
    await cp("s", "s4", { recursive: true, dereference: true });
    tree("s4");
    await cp("s", "s2", { recursive: true });
    await cp("s", "s2", { recursive: true, force: false, errorOnExist: true });
    const seen = [];
    await cp("s", "s5", { recursive: true, filter: (from, to) => { seen.push(`${from} ${to}`); return !from.endsWith("in"); } });
    log("asked", seen.sort());
    tree("s5");
    await cp("s", "s6", { recursive: true, filter: () => false });
    log("nothing", fs.existsSync("s6"));
    fs.mkdirSync("into/f", { recursive: true });
    await cp("s", "into", { recursive: true });
    fs.mkdirSync("onto");
    fs.writeFileSync("onto/in", "");
    await cp("s", "onto", { recursive: true });
    fs.mkdirSync("closed");
    fs.writeFileSync("closed/a", "");
    fs.chmodSync("closed", 0o500);
    await cp("closed", "closed2", { recursive: true });
    log("rights", (fs.statSync("closed2").mode & 0o777).toString(8));
    for (const name of ["closed", "closed2"]) fs.chmodSync(name, 0o700);
  },

  async copyLinks() {
    const cp = (...args) => attempt(`cp ${show(args)}`, () => fs.promises.cp(...args));
    fs.symlinkSync("x", "lx");
    fs.symlinkSync("s", "ls");
    await cp("lx", "lx2");
    log("lx2", fs.readlinkSync("lx2"));
    await cp("lx", "y");
    await cp("lx", "lx2");
    await cp("y", "lx2");
    log("lx2", fs.lstatSync("lx2").isFile(), fs.readFileSync("x", "utf8"));
    await cp("ls", "ls2");
    log("ls2", fs.readlinkSync("ls2"));
    await cp("ls", "ls3", { dereference: true });
    await cp("ls", "s/in/back", { recursive: true, dereference: true });
    // A tree with a link to itself.
    fs.mkdirSync("round/a", { recursive: true });
    fs.symlinkSync(path.resolve("round"), "round/a/up");
    await cp("round", "round2", { recursive: true });
    tree("round2");
    fs.mkdirSync("k");
    fs.symlinkSync("../s/in", "k/l");
    fs.mkdirSync("m");
    fs.symlinkSync("../s", "m/l");
    await cp("k", "m", { recursive: true });
    await cp("m", "k", { recursive: true });
    log("links", fs.readlinkSync("k/l"), fs.readlinkSync("m/l"));
  },

  async copySync() {
    const cp = (...args) => { log("cpSync", fs.cpSync(...args)); };
    cp("x", "sync/x");
    cp("s", "sync/s", { recursive: true });
    tree("sync");
    cp("x", "sync/x", { force: false });
    for (const args of [[], ["x"], ["x", "n", 1], ["x", "n", { mode: 9 }], ["none", "n"], ["x", "n", { filter: async () => true }]]) {
      await attempt(`cpSync ${show(args)}`, () => fs.cpSync(...args));
    }
  },

  async directories() {
    fs.mkdirSync("o/b/c", { recursive: true });
    for (const name of ["o/.dot", "o/f", "o/b/g", "o/b/c/h"]) fs.writeFileSync(name, "");
    for (const [name, ...args] of [["f"], ["options", "o", { bufferSize: 0 }], ["options", "o", { bufferSize: "1" }], ["options", "o", { encoding: "x" }], ["path", 1]]) {
      if (args.length > 0) await attempt(`opendir ${name}`, () => fs.opendirSync(...args));
    }
    await attempt("missing", () => fs.promises.opendir("none"));
    await attempt("no directory", () => fs.promises.opendir("o/f"));
    await attempt("no callback", () => fs.opendir("o"));
    await attempt("made", () => new fs.Dir());
    log("Dir", fs.Dir.name, fs.opendir.length, fs.opendirSync.length, fs.promises.opendir.length);
    const now = fs.opendirSync("o");
    const names = [];
    for (let entry; (entry = now.readSync()) !== null;) names.push([entry.name, entry.parentPath, entry.isFile(), entry.isDirectory()]);
    log("names", now.path, names.sort(), now.readSync());
    log("closed", now.closeSync());
    for (const act of ["readSync", "closeSync"]) await attempt(act, () => now[act]());
    await attempt("read", () => now.read(() => {}));
    await attempt("read", () => now.read());
    await attempt("close", () => now.close());
    const all = [];
    for await (const { name, parentPath } of await fs.promises.opendir("o", { recursive: true, bufferSize: 2 })) all.push(`${parentPath} ${name}`);
    log("recursive", all.sort());
    const left = await fs.promises.opendir("o");
    for await (const entry of left) if (entry) break;
    await attempt("left", () => left.close());
    const busy = await fs.promises.opendir("o");
    const reading = busy.read();
    await attempt("busy", () => busy.readSync());
    await attempt("busy", () => busy.closeSync());
    log("read", typeof (await reading).name);
    log("both", (await Promise.all([busy.read(), busy.read(), busy.read()])).map((entry) => entry === null));
    await new Promise((resolve) => { busy.read((...args) => { log("callback", ...args); busy.close((...args) => { log("callback", ...args); resolve(); }); }); });
    const bytes = fs.opendirSync(Buffer.from("o"), { encoding: "buffer" });
    log("bytes", bytes.path, Buffer.isBuffer(bytes.readSync().name));
    bytes[Symbol.dispose]();
    bytes[Symbol.dispose]();
    await bytes[Symbol.asyncDispose]();
  },

  async forAWhile() {
    const now = fs.mkdtempDisposableSync("while-");
    log("now", Reflect.ownKeys(now), now.path.length, now.remove.length);
    fs.writeFileSync(path.join(now.path, "a"), "");
    log("removed", now.remove(), fs.existsSync(now.path), now.remove(), now[Symbol.dispose]());
    const later = await fs.promises.mkdtempDisposable("./while-");
    log("later", Reflect.ownKeys(later), later.path.length, fs.statSync(later.path).isDirectory());
    process.chdir("o");
    await later[Symbol.asyncDispose]();
    process.chdir(d);
    log("removed", fs.existsSync(later.path), await later.remove());
    await attempt("wrong", () => fs.mkdtempDisposableSync(1));
    await attempt("missing", () => fs.mkdtempDisposableSync("no/such/a"));
  },

  async patterns() {
    fs.mkdirSync("g");
    process.chdir("g");
    for (const name of ["a/b/c", ".hid/x", "e"]) fs.mkdirSync(name, { recursive: true });
    for (const name of ["f.js", "g.ts", ".dot", "a/f.js", "a/.dot", "a/b/h.js", "a/b/c/i.js", ".hid/x/j.js", "a/[x].js", "e/one", "n01", "n02", "n3"]) fs.writeFileSync(name, "");
    fs.symlinkSync("../a", "e/to-a");
    fs.symlinkSync("nowhere", "lost");
    fs.symlinkSync("a", "la");
    for (const pattern of [
      "*", "**", "**/", "*/", "a/**", "**/*.js", ".*", "**/.*", "*.{js,ts}", "a/{b,b/c}/*", "a/[[]x].js", "a/\\[x].js", "a/[f-g].js", "a/[!f]*", "a/[^f]*", "?.js",
      "+(f|g).*", "!(f).js", "!(f)*", "@(f|g).js", "*(f|a)", "?(f).js", "a/!(f|F).*", "a/*(f|[[]x]).js", "./*.js", "././a/*", "a/../*.js", "../g/*.js", "a//f.js", "a/b/", "a/f.js/", "", ".", "..", "a/.", "a/*/.",
      "a/**/b/**", "**/b", "**/b/**/*.js", "e/**", "e/to-a/*", "e/*/f.js", "**/to-a/**", "la/*", "lost", "lo*", "none", "none/*", "a/**b", "a/**.js", "n{01..03}", "n{1..3}", "{a,e}/*", "a/b/..", "#f", "!f.js", "[a]",
      "[]", "[", "a/[x].js", "a/[[:alpha:]].js", "{a", "{a}", "{a,}", "a/{,b/}*.js", "**/**/f.js", ".//f.js", "a/**/", "**/c/", "*/*/*", "a/b/../*", "**/**", ".hid/**", "*/x", ".*/x/*",
    ]) log(pattern, fs.globSync(pattern).sort());
    log("several", fs.globSync(["*.js", "f.*", "e/*"]).sort());
    log("whole", fs.globSync(`${process.cwd()}/*.js`));
    for (const options of [{ cwd: "a" }, { cwd: "none" }, { cwd: require("url").pathToFileURL(path.resolve("a")) }, { exclude: ["a"] }, { exclude: ["a/**"] }, { exclude: ["**/b"] }, { exclude: ["*.js"] }, { exclude: (name) => name === "a" }, { exclude: () => true }, { followSymlinks: true }]) {
      log("options", options.exclude ?? Object.keys(options), fs.globSync("**/*.js", options).sort());
    }
    for (const options of [undefined, { cwd: "a" }, { cwd: path.resolve("a") }]) {
      const entries = fs.globSync("**/f*", { ...options, withFileTypes: true });
      log("entries", entries.map((entry) => [entry.name, entry.parentPath, entry.isFile()]).sort());
    }
    for (const args of [[], [1], [[1]], ["*", { exclude: "x" }], ["*", { exclude: [1] }]]) await attempt(`glob ${show(args)}`, () => fs.globSync(...args));
    await attempt("no callback", () => fs.glob("*"));
    await new Promise((resolve) => { fs.glob("*.js", (...args) => { log("callback", ...args); resolve(); }); });
    const later = [];
    for await (const file of fs.promises.glob("**/*.js")) later.push(file);
    log("later", later.sort());
    process.chdir(d);
  },

  async matching() {
    for (const [file, pattern] of [
      [".dot", "*"], ["a/b", "a/*"], ["a/b/", "a/*"], ["a/b", "a/**"], ["a", "a/**"], ["a/.x/b", "**/b"], ["a/x/y/b", "**/b"], ["a", "**"], ["./a", "a"], ["a", "./a"], ["/a", "a"], ["/a/b", "/*/b"], ["/a/b", "**/b"], ["/", "**"], ["/a", "**/*"], ["/", "**/*"], ["/a/b", "a/b"], ["/a/b", "*/b"], ["/a/.x/b", "**/b"],
      ["a/b", "*"], ["a\\b", "a/b"], ["a/b", "a\\b"], ["x", "{x,y}"], ["a/../b", "b"], ["", ""], ["a", "!b"], ["a//b", "a/b"], ["..", "**"], ["a/b/c", "a/**/c"], ["a/c", "a/**/c"],
      ["foo.test.js", "*.@(test|spec).js"], ["foo.js", "!(*.test).js"], ["foo.test.js", "!(*.test).js"], ["é", "?"], ["a.b", "a?b"], ["a+b", "a+b"], ["ab", "a[b-a]"],
      ["a-b", "a-*"], ["a-b", "a[-x]b"], ["a-b", "a[x-]*"], ["a^b", "?[x^]b"], ["a$b", "*$b"], ["a|b", "*|b"], ["a}b)", "?}b)"], ["a#b&c,d e~f", "?#b&c,d e~f"], ["a]b", "?]b"], ["a]b", "?[]]b"],
    ]) log("match", file, pattern, path.matchesGlob(file, pattern), path.posix.matchesGlob(file, pattern), path.win32.matchesGlob(file, pattern));
    await attempt("match", () => path.matchesGlob(1, "a"));
    await attempt("match", () => path.matchesGlob("a", 1));
  },
};
(async () => {
  for (const [name, test] of Object.entries(tests)) {
    console.log(`-- ${name}`);
    await test();
  }
})().finally(() => { process.chdir("/"); fs.rmSync(d, { recursive: true, force: true }); });
