// Node's modules from ES modules: by name, whole, and as the default.
import path, { join, posix as slashes } from "node:path";
import * as all from "path";
import EventEmitter, { once, EventEmitter as Named } from "events";
import { createRequire } from "node:module";

console.log(join("a", "b").replace("\\", "/"), slashes === path.posix, all.default === path, all.join === join);
console.log(EventEmitter === Named, typeof once, EventEmitter.once === once);
console.log(Object.keys(all).sort().join(" "));
const again = await import("node:events");
console.log(again.default === EventEmitter);
const require = createRequire(import.meta.url);
console.log(require("events") === EventEmitter);

const emitter = new EventEmitter();
setTimeout(() => emitter.emit("ready", 1, 2), 1);
console.log(await once(emitter, "ready"));
