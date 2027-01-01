// Calls in code that a tool made: their places in the source, if there is a map.
const { mkdtempSync, writeFileSync, rmSync } = require("fs"), { join, basename } = require("path"), { getCallSites } = require("util");
const code = "var E = /*#__PURE__*/ function(E) {\n    E[E[\"A\"] = 0] = \"A\";\n    E[E[\"B\"] = 1] = \"B\";\n    return E;\n}(E || {});\nfunction outer(options, count) {\n    return inner(options, count);\n}\nconst inner = (options, count = 2)=>require(\"util\").getCallSites(count, options);\nmodule.exports = {\n    outer\n};";
const map = "{\"version\":3,\"sources\":[\"src.ts\"],\"names\":[],\"mappings\":\"AAAA,IAAA,AAAK,2BAAA;;;WAAA;EAAA;AACL,SAAS,MAAM,OAAgB,EAAE,KAAc;IAC7C,OAAO,MAAM,SAAS;AACxB;AACA,MAAM,QAAQ,CAAC,SAAc,QAAQ,CAAC,GACpC,QAAQ,QAAQ,YAAY,CAAC,OAAO;AACtC,OAAO,OAAO,GAAG;IAAE;AAAM\"}";
const directory = mkdtempSync(join(require("os").tmpdir(), "calls-"));
const load = (name) => {
  const file = join(directory, name);
  writeFileSync(file, `${code}\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(map).toString("base64")}\n`);
  return require(file);
};
const told = (what, sites) => {
  for (const site of sites) console.log(what, Object.keys(site).join(), site.functionName, basename(site.scriptName), site.lineNumber, site.columnNumber, site.column);
};
try {
  const before = load("before.cjs");
  told("before", before.outer({ sourceMap: true }));
  process.setSourceMapsEnabled(true);
  told("loaded before", before.outer({ sourceMap: true }));
  const { outer } = load("after.cjs");
  told("nothing said", outer());
  told("true", outer({ sourceMap: true }));
  told("false", outer({ sourceMap: false }));
  told("three", outer({ sourceMap: true }, 3));
  told("here", getCallSites(1, { sourceMap: true }));
} finally {
  rmSync(directory, { recursive: true });
}
