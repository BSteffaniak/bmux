// What `register` does; `thread.out` is what Node 24 prints.
import { register } from "node:module";
import { MessageChannel, receiveMessageOnPort } from "node:worker_threads";
// Paths on Windows look like others.
const slashes = (text) => (process.platform === "win32" ? `${text}`.replaceAll(/\\+(?!")/g, "/") : `${text}`);
const short = (text) => slashes(text).replaceAll(new URL("./", import.meta.url).href, "F/").replaceAll(slashes(import.meta.dirname), "D");
async function show(name, run) {
  try {
    console.log(`${name} => ${short(JSON.stringify(await run()))}`);
  } catch (error) {
    console.log(`${name} !! ${error?.constructor?.name} ${error?.code} ${short(error?.message ?? error).split("\n")[0]}${error?.more ? ` ${error.more}` : ""}`);
  }
}
const { port1, port2 } = new MessageChannel();
await show("none", () => register("./nowhere.mjs", import.meta.url));
await show("throws", () => register("data:text/javascript,throw new RangeError('at once')"));
await show("initialize throws", () => register("data:text/javascript,export function initialize() { throw new RangeError('later') }"));
await show("a URL", () => register(new URL("data:text/javascript,1"), new URL(import.meta.url)) === undefined);
await show("register second", () => register("./thread_second.mjs", import.meta.url) === undefined);
await show("register", () => register("./thread_hooks.mjs", { parentURL: import.meta.url, data: { words: ["a", 1], port: port2 }, transferList: [port2] }) === undefined);
for (const name of ["./m.mjs", "./deep.mjs", "./t.mts", "./plainm.js", "node:path", "our:module", "our:commonjs", "our:bytes", "our:typed", "./nowhere.mjs"]) await show(name, async () => (await import(name)).default !== undefined);
await show("our:json", async () => (await import("our:json", { with: { type: "json" } })).default);
await show("./j.json", async () => (await import("./j.json", { with: { type: "json" } })).default);
await show("again", async () => (await import("./m.mjs")).default);
await show("import.meta.resolve", async () => [import.meta.resolve("our:x"), import.meta.resolve("./m.mjs"), import.meta.resolve("./nowhere.mjs")]);
for (const name of ["nothing", "5", "empty", "no-url", "url-5", "no-circuit", "throws", "null", "not-url", "format-5"]) await show(`aa:${name}`, () => import(`aa:${name}`));
for (const name of ["nothing", "empty", "no-source", "source-5", "no-circuit", "format-5", "unknown", "no-format"]) await show(`bb:${name}`, () => import(`bb:${name}`));
await show("both", async () => (await import("./parting.cjs")).default);
const heard = [];
for (let one; (one = receiveMessageOnPort(port1)); ) heard.push(one.message);
console.log(heard.join());
port1.close();
