// CommonJS modules as `import` sees them.
import plain, { first } from "plain";
import * as babel from "babel";
import * as ts from "ts";
import dual, { which } from "dual";
import * as own from "./lib/own.js";
import * as value from "./lib/value.cjs";
import * as odd from "./lib/odd-names.cjs";
import "./lib/uses-esm.cjs";
console.log(plain, first);
console.log(babel, babel.default.__esModule);
console.log(ts);
console.log(dual, which);
console.log(own, value, odd);
for (const name of ["./lib/throws.cjs", "./lib/throws.cjs", "./lib/broken.js", "./lib/imports-itself.cjs", "./lib/needs-missing.js", "fs-none"]) {
  await import(name).then((m) => console.log(name, m), (e) => console.log(name, e.name, e.code));
}
console.log(globalThis.cjsThrown);
