// What file systems of Linux have and others mostly do not: names that differ only in case. Also an
// empty link, which not every system refuses.
const fs = require("fs");
const path = require("path");

const d = fs.realpathSync(fs.mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-linux-")));
for (const name of ["a.js", "A.JS", "b"]) fs.writeFileSync(path.join(d, name), name);
console.log(fs.readdirSync(d), fs.readFileSync(path.join(d, "a.js"), "utf8"));
for (const pattern of ["*.js", "[[:upper:]]*", "B", "[A-Z]*", "{A,B}*"]) console.log(pattern, fs.globSync(pattern, { cwd: d }).sort());
console.log(path.matchesGlob("A", "a"), path.posix.matchesGlob("A", "[a]"), path.win32.matchesGlob("A", "a"));
try { fs.symlinkSync("", path.join(d, "empty")); } catch (error) { console.log(error.code, error.message.replaceAll(d, "/D")); }
fs.rmSync(d, { recursive: true });
