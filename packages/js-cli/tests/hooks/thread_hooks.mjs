// Hooks for `register`: they run in a thread of their own.
import { writeSync } from "node:fs";
import { isMainThread, threadId } from "node:worker_threads";
const print = (...words) => writeSync(1, `  ${words.join(" ").replaceAll(new URL("./", import.meta.url).href, "F/")}\n`);
let port;
export async function initialize(data) {
  print("initialize", JSON.stringify(data?.words), isMainThread, threadId);
  port = data?.port;
  await 1;
  return "nobody sees this";
}
const answers = {
  "aa:nothing": () => undefined, "aa:5": () => 5, "aa:empty": () => ({}), "aa:no-url": () => ({ shortCircuit: true }), "aa:url-5": () => ({ shortCircuit: true, url: 5 }),
  "aa:no-circuit": () => ({ url: "aa:x" }), "aa:throws": () => { throw Object.assign(new RangeError("mine"), { code: "OWN", more: [1] }); }, "aa:null": () => { throw null; },
  "aa:not-url": () => ({ shortCircuit: true, url: "no url" }), "aa:format-5": () => ({ shortCircuit: true, url: "aa:x", format: 5 }),
};
export async function resolve(name, context, next) {
  await new Promise((done) => setTimeout(done, 2));
  if (name in answers) return answers[name]();
  if (/^(?:bb|cc|our):/.test(name)) return { url: name, shortCircuit: true, format: "module" };
  const result = await next(name, context);
  port?.postMessage(name);
  print("resolve", name, Object.keys(context).sort(), context.conditions, JSON.stringify(context.importAttributes), result.url, result.format);
  return result;
}
const sources = {
  "bb:nothing": undefined, "bb:empty": {}, "bb:no-source": { format: "module", shortCircuit: true }, "bb:source-5": { format: "module", source: 5, shortCircuit: true }, "bb:no-circuit": { format: "module", source: "" },
  "bb:format-5": { format: 5, source: "", shortCircuit: true }, "bb:unknown": { format: "nonsense", source: "", shortCircuit: true }, "bb:no-format": { source: "", shortCircuit: true },
  "our:module": { format: "module", source: "export default import.meta.url", shortCircuit: true }, "our:json": { format: "json", source: "[1]", shortCircuit: true },
  "our:commonjs": { format: "commonjs", source: "module.exports = [__filename]", shortCircuit: true }, "our:bytes": { format: "module", source: new TextEncoder().encode("export default 'bytes'"), shortCircuit: true },
  "our:typed": { format: "module-typescript", source: "const a: number = 1; export default a", shortCircuit: true },
};
export async function load(url, context, next) {
  if (url in sources) return sources[url];
  const result = await next(url, context);
  print("load", url, context.format, JSON.stringify(context.importAttributes), result.format, result.source?.constructor.name);
  return result;
}
