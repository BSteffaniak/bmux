// Records what the programs in standard.txt and legacy.txt log when TypeScript compiles them and
// Node runs them: node record.mjs <folder of the typescript package>
//
// A program starts with "=== name", maybe with settings after a "|". What it logs is after "---".
import fs from "node:fs";
import { createRequire } from "node:module";
import vm from "node:vm";

const ts = createRequire(import.meta.url)(process.argv[2]);
const folder = new URL(".", import.meta.url);
const prelude = fs.readFileSync(new URL("prelude.js", folder), "utf8");

for (const file of ["standard.txt", "legacy.txt"]) {
  const path = new URL(file, folder);
  const cases = fs.readFileSync(path, "utf8").split(/^=== /m).slice(1);
  const recorded = cases.map((text) => {
    const [head, ...rest] = text.split("\n");
    const source = rest.join("\n").split(/^---\n/m)[0];
    const settings = (head.split("|")[1] ?? "").trim().split(/\s+/);
    const compilerOptions = {
      target: ts.ScriptTarget.ES2022,
      module: ts.ModuleKind.ESNext,
      experimentalDecorators: file === "legacy.txt",
      emitDecoratorMetadata: settings.includes("metadata"),
      strictNullChecks: settings.includes("strict"),
      useDefineForClassFields: !settings.includes("assign"),
    };
    const { outputText, diagnostics } = ts.transpileModule(source, { compilerOptions, reportDiagnostics: true });
    for (const { messageText } of diagnostics) console.log(`${file}: ${head}: ${messageText}`);
    const context = vm.createContext({});
    vm.runInContext(prelude, context);
    try {
      vm.runInContext(outputText, context);
    } catch (error) {
      context.log(`uncaught ${error}`);
    }
    return `=== ${head}\n${source}---\n${vm.runInContext("lines.join('\\n')", context)}\n`;
  });
  fs.writeFileSync(path, recorded.join(""));
  console.log(file, cases.length);
}
