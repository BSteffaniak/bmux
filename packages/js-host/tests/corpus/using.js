// `using` in a CommonJS module, and what Node's own modules give to dispose of.
"use strict";
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const util = require("node:util");
const events = require("node:events");

const resource = (name) => ({ name, [Symbol.dispose]() { console.log("dispose", name); } });

using first = resource("the module's");
process.on("exit", () => console.log("exit"));

{
  using directory = fs.mkdtempDisposableSync(path.join(os.tmpdir(), "using-"));
  fs.writeFileSync(path.join(directory.path, "a"), "text");
  using _ = { [Symbol.dispose]() { console.log("still there", fs.existsSync(directory.path)); } };
  globalThis.kept = directory.path;
}
console.log("gone", !fs.existsSync(globalThis.kept));

{
  const emitter = new events.EventEmitter(), stops = new AbortController();
  using _ = events.addAbortListener(stops.signal, () => console.log("never"));
  using timer = setTimeout(() => console.log("never"), 1);
  console.log(timer.hasRef(), emitter.listenerCount("x"));
}

(async () => {
  {
    await using handle = await fs.promises.open(__filename);
    console.log((await handle.read(Buffer.alloc(8), 0, 8, 0)).buffer.toString());
    globalThis.kept = handle;
  }
  console.log("closed", globalThis.kept.fd);
  const stack = new AsyncDisposableStack();
  stack.defer(() => { throw new Error("one"); });
  stack.defer(async () => { throw new Error("two"); });
  try { await stack.disposeAsync(); } catch (e) {
    console.log(e.name, e.message, e.error.message, e.suppressed.message, util.types.isNativeError(e));
  }
  console.log(new DisposableStack(), stack, Symbol.dispose);
})();
console.log("end");
