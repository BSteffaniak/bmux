// Node's `path`, on both kinds of paths, on any system.
const path = require("path");
console.log(path === path[process.platform === "win32" ? "win32" : "posix"], require("node:path/win32") === path.win32, require("path/posix") === path.posix);

const paths = ["", ".", "/", "a", "/a/b.c", "a/../b/", "//a//b", "./.x.y", "../..", "a/b/..", "C:\\a\\b.txt", "c:", "c:x", "\\\\srv\\share\\d\\e", "\\\\.\\COM1", "a\\..\\..\\b", "x.", ".b.", "a b/ü.js"];
// Without a drive, the one of the working directory counts, which only Windows has.
const isWhole = (p, one) => p.isAbsolute(one) && (p === path.posix || p.parse(one).root.length > 1);
for (const kind of ["posix", "win32"]) {
  const p = path[kind];
  console.log(kind, JSON.stringify([p.sep, p.delimiter]));
  for (const one of paths) {
    console.log(one, [p.normalize(one), p.dirname(one), p.basename(one), p.extname(one), p.isAbsolute(one)]);
    console.log(" ", JSON.stringify(p.parse(one)), p.format(p.parse(one)), isWhole(p, one) ? p.toNamespacedPath(one) : "");
  }
  console.log(p.join("a", "..", "/b", "", "c/"), p.join(), p.join("\\\\x", "y"), p.basename("a/b.html", ".html"), p.basename("b.js", "b.js"));
  console.log(p.relative("/a/b/c", "/a/d"), p.relative("/a", "/a"), p.relative("/a/b", "/a/bc/d"), p.relative("C:\\a\\B", "c:\\A\\x"));
}
console.log(path.posix.resolve("/a", "b", "../c"), path.posix.resolve("/a", "/b", ""), path.win32.resolve("C:\\a", "..\\b", "D:c", "C:x"));
console.log(path.resolve() === process.cwd(), path.resolve("x") === path.join(process.cwd(), "x"));
console.log(path.posix.format({ root: "/", name: "a", ext: "b" }), path.posix.format({ dir: "/x", base: "y" }));

for (const wrong of [() => path.join(1), () => path.resolve({}), () => path.basename("a", 2), () => path.format(null), () => path.dirname(undefined)]) {
  try { wrong(); } catch (error) { console.log(error.name, error.code, error.message); }
}
