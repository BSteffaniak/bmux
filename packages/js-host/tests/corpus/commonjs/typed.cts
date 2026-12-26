// CommonJS in TypeScript.
import type { Part } from "./lib/typed-part.cts";
const { part }: { part: Part } = require("./lib/typed-part.cts");
console.log(part, typeof module, require.main === module);
const unsaid: unknown = require("./lib/typed-unsaid.ts");
console.log(unsaid);
