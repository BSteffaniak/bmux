// Writes into cases.txt what TypeScript makes of each case.
//
//     node record.mjs /path/to/node_modules/typescript
//
// A case is a line `=== ` with settings, the source, a line `---` and the JavaScript.
// `differs` among the settings says that bmux_ts makes something else, as its README explains.
// `␍` stands for a carriage return.

import { readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const ts = require(process.argv[2]);
const file = new URL("cases.txt", import.meta.url);

const text = readFileSync(file, "utf8");
const [head, ...cases] = text.split(/^=== ?/m);
const recorded = cases.map((text) => {
  const line = text.slice(0, text.indexOf("\n"));
  const source = text.slice(line.length + 1).split(/^---$/m)[0];
  const settings = Object.fromEntries(
    line.split(" ").filter((word) => word.includes("=")).map((word) => word.split("=")),
  );
  const { jsx = "react", factory, fragment, source: importSource, file = "a.tsx" } = settings;
  const { outputText, diagnostics } = ts.transpileModule(source.replaceAll("␍", "\r"), {
    fileName: file,
    reportDiagnostics: true,
    compilerOptions: {
      target: ts.ScriptTarget.ESNext,
      module: ts.ModuleKind.ESNext,
      moduleDetection: ts.ModuleDetectionKind.Force,
      jsx: {
        react: ts.JsxEmit.React,
        "react-jsx": ts.JsxEmit.ReactJSX,
        "react-jsxdev": ts.JsxEmit.ReactJSXDev,
      }[jsx],
      ...(factory && { jsxFactory: factory }),
      ...(fragment && { jsxFragmentFactory: fragment }),
      ...(importSource && { jsxImportSource: importSource }),
    },
  });
  const output = diagnostics.length > 0
    ? "error\n"
    : outputText.replace(/^export \{\};\n/m, "");
  return `=== ${line}\n${source}---\n${output}`;
});
writeFileSync(file, head.replace(/TypeScript [\d.]+$/m, `TypeScript ${ts.version}`) + recorded.join(""));
