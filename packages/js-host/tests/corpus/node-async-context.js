// What `AsyncLocalStorage` gives in all that one thing leads to another by.
"use strict";
const { AsyncLocalStorage, AsyncResource } = require("async_hooks");
const { EventEmitter, EventEmitterAsyncResource } = require("events");
const fs = require("fs"), stream = require("stream"), zlib = require("zlib"), crypto = require("crypto"), diagnostics = require("diagnostics_channel");
const { setTimeout: wait, setImmediate: soon, setInterval: every } = require("timers/promises");
const one = new AsyncLocalStorage(), two = new AsyncLocalStorage({ defaultValue: "none", name: "two" });
const both = () => `${one.getStore()}/${two.getStore()}`;
const lines = [];
const note = (name, ...rest) => lines.push([name, both(), ...rest].join(" "));
const parts = [];
// Each part runs alone, in a store of its own name, and ends when its promise does.
const part = (name, run) => parts.push([name, run]);
const called = (start) => new Promise((resolve, reject) => start((error, value) => (error ? reject(error) : resolve(value))));

part("run", () => {
  note("in");
  one.run("inner", () => note("inner"));
  note("after");
  try { one.run("fails", () => { throw new Error("x"); }); } catch { note("caught"); }
  one.run("a", () => two.run("b", () => { note("two"); one.exit(() => note("exit")); note("back"); }));
  console.log(one.run("args", (...args) => args.join(), 1, 2), one.run("run", function () { return this; }) === globalThis || "own this");
  one.run("a", () => { two.enterWith("entered"); });
  note("entered");
  one.enterWith("replaced");
  note("replaced");
  one.disable();
  note("disabled");
  one.enterWith(undefined);
  note("undefined");
});
part("promises", async () => {
  await null; note("await");
  await Promise.reject(1).catch(() => note("catch")).finally(() => note("finally"));
  const settled = Promise.resolve(), pending = Promise.withResolvers();
  const all = [];
  one.run("then", () => { all.push(settled.then(() => note("settled")), pending.promise.then(() => note("pending")), pending.promise.then(undefined, () => {})); });
  one.run("resolver", () => pending.resolve());
  await Promise.all(all);
  note("all");
  await one.run("inner", async () => { note("start"); await 1; note("inner await"); await wait(1); note("inner wait"); });
  note("outer");
  const race = await one.run("race", () => Promise.race([wait(1).then(() => both()), wait(50, undefined, { ref: false })]));
  note("race", race);
  await Promise.any([Promise.reject(1), wait(1)]).then(() => note("any"));
  await Promise.allSettled([1]).then(() => note("allSettled"));
});
part("thenables", async () => {
  const thenable = { then(resolve) { note("then"); resolve(5); } };
  note("got", await thenable);
  await one.run("inner", () => Promise.resolve(thenable)).then(() => note("resolved"));
  const { promise, resolve } = Promise.withResolvers();
  one.run("resolver", () => resolve(thenable));
  await promise;
  note("end");
  class Own extends Promise { then(ok, not) { note("own then"); return super.then(ok, not); } }
  await new Own((ok) => ok(1));
  note("own");
});
part("enterWith", async () => {
  const enters = async () => { one.enterWith("early"); await 1; note("in it"); one.enterWith("late"); };
  const promise = enters();
  note("after the call");
  await promise;
  note("after it");
  await (async () => { await 1; one.enterWith("deep"); })();
  note("after deep");
});
part("generators", async () => {
  function* numbers() { note("g1"); yield 1; note("g2"); yield 2; note("g3"); }
  const it = one.run("maker", numbers);
  it.next();
  one.run("caller", () => it.next());
  it.next();
  async function* later() { note("a1"); yield 1; note("a2"); await 1; note("a3"); yield 2; note("a4"); }
  const iterator = one.run("maker", later);
  await iterator.next();
  await one.run("caller", () => iterator.next());
  const [third, fourth] = [one.run("queued", () => iterator.next()), iterator.next()];
  await third; await fourth;
  for await (const _ of later()) note("loop");
  for await (const _ of [wait(1), 2]) note("list");
});
part("timers", async () => {
  await new Promise((done) => setTimeout(() => { note("timeout"); done(); }, 1));
  await new Promise((done) => setImmediate(() => { note("immediate"); done(); }));
  await new Promise((done) => { let n = 0; const timer = setInterval(() => { note("interval"); if (++n === 2) { clearInterval(timer); done(); } }, 1); });
  await new Promise((done) => {
    let again = false;
    const timer = one.run("setter", () => setTimeout(() => { note("refreshed"); if (again) return done(); again = true; one.run("refresher", () => timer.refresh()); }, 1));
  });
  const slow = one.run("setter", () => setTimeout(() => note("moved"), 5));
  one.run("refresher", () => slow.refresh());
  await wait(20); note("wait");
  await soon(); note("soon");
  for await (const _ of every(1)) { note("every"); break; }
  await new Promise((done) => setTimeout(() => { one.enterWith("left behind"); done(); }, 1));
  await new Promise((done) => setTimeout(() => { note("next timer"); done(); }, 1));
});
part("ticks", async () => {
  await new Promise((done) => process.nextTick(() => { note("tick"); process.nextTick((a) => { note("nested", a); done(); }, 7); }));
  await new Promise((done) => queueMicrotask(() => { note("microtask"); done(); }));
  await new Promise((done) => { one.run("inner", () => { process.nextTick(() => note("tick")); queueMicrotask(() => note("microtask")); }); setImmediate(done); });
});
part("events", async () => {
  const emitter = new EventEmitter();
  one.run("listener", () => emitter.on("x", () => note("listener")));
  one.run("emitter", () => emitter.emit("x"));
  const once = EventEmitter.once(emitter, "y");
  one.run("emitter", () => emitter.emit("y"));
  await once; note("once");
  const bound = one.run("made", () => new EventEmitterAsyncResource({ name: "R" }));
  bound.on("x", () => note("resource"));
  one.run("emitter", () => bound.emit("x"));
  const target = new EventTarget();
  one.run("listener", () => target.addEventListener("x", () => note("target")));
  one.run("sender", () => target.dispatchEvent(new Event("x")));
  const stop = new AbortController();
  one.run("listener", () => stop.signal.addEventListener("abort", () => note("abort")));
  one.run("aborter", () => stop.abort());
  await new Promise((done) => { const signal = one.run("maker", () => AbortSignal.timeout(1)); const kept = setTimeout(() => {}, 1000); signal.onabort = () => { note("timeout signal"); clearTimeout(kept); done(); }; });
});
part("work", async () => {
  await called((done) => fs.stat("/", (error) => { note("stat"); done(error); }));
  await fs.promises.stat("/"); note("promises");
  await called((done) => crypto.pbkdf2("a", "b", 1, 8, "sha1", (error) => { note("pbkdf2"); done(error); }));
  await called((done) => crypto.randomBytes(1, (error) => { note("randomBytes"); done(error); }));
  await called((done) => zlib.gzip("a", (error) => { note("gzip"); done(error); }));
  const other = one.run("other", () => called((done) => fs.stat("/", (error) => { note("stat"); done(error); })));
  await other; note("other");
  await require("util").promisify(fs.stat)("/"); note("promisified");
});
part("streams", async () => {
  const made = (name) => new stream.PassThrough().on("data", () => note(`${name} data`)).on("end", () => note(`${name} end`)).on("finish", () => note(`${name} finish`));
  const pass = one.run("maker", () => made("pass"));
  await new Promise((done) => { one.run("finisher", () => stream.finished(pass, () => { note("finished"); done(); })); one.run("writer", () => pass.end("x")); });
  await stream.promises.pipeline(stream.Readable.from(["a"]), new stream.Transform({ transform(chunk, _, next) { note("transform"); next(null, chunk); } }), new stream.Writable({ write(chunk, _, next) { note("write"); next(); } }));
  note("pipeline");
  const file = new stream.Writable({ write(chunk, _, next) { note("slow write"); setTimeout(next, 1); } });
  one.run("first", () => file.write("a", () => note("first written")));
  one.run("second", () => file.write("b", () => note("second written")));
  await new Promise((done) => file.end(done)); note("file");
  for await (const _ of stream.Readable.from([1])) note("iterated");
  await new Promise((done) => fs.createReadStream(__filename, { end: 3 }).on("data", () => note("file data")).on("close", () => { note("file close"); done(); }));
});
part("resources", async () => {
  const resource = one.run("made", () => new AsyncResource("R"));
  one.run("caller", () => { resource.runInAsyncScope(() => note("scope")); note("after scope"); });
  const bound = one.run("made", () => AsyncResource.bind(() => note("bound")));
  bound();
  const snapshot = one.run("made", () => AsyncLocalStorage.snapshot());
  one.run("caller", () => snapshot(() => note("snapshot")));
  one.run("made", () => AsyncLocalStorage.bind(() => note("static bind")))();
  resource.runInAsyncScope(() => { one.enterWith("inside"); });
  note("after inside");
  resource.runInAsyncScope(() => note("again"));
  setTimeout(resource.bind(() => note("bound timer")), 1);
  await wait(3);
});
part("modules", async () => {
  const module = await import("path");
  note("import", typeof module.default);
  const functions = diagnostics.channel("c");
  functions.bindStore(one, (data) => data.name);
  functions.runStores({ name: "channel" }, () => note("runStores"));
  await functions.runStores({ name: "channel" }, async () => { await 1; note("later"); });
  functions.unbindStore(one);
});

async function main() {
  note("start");
  for (const [name, run] of parts) {
    await one.run(name, async () => run());
    console.log(`## ${name}\n${lines.splice(0).join("\n")}`);
  }
  note("end");
  console.log(lines.splice(0).join("\n"));
  process.on("unhandledRejection", (reason) => { note("unhandled", reason); });
  let rejected;
  one.run("rejecter", () => { rejected = Promise.reject("why"); });
  await wait(2);
  one.run("handler", () => rejected.catch(() => note("caught late")));
  await wait(2);
  process.on("uncaughtException", (error) => { note("uncaught", error); });
  one.run("thrower", () => setTimeout(() => { throw "timer"; }, 1));
  await wait(5);
  one.run("thrower", () => queueMicrotask(() => { throw "microtask"; }));
  await wait(5);
  one.run("thrower", () => process.nextTick(() => { throw "tick"; }));
  await wait(5);
  one.run("ending", () => process.on("exit", () => { note("exit"); console.log(lines.join("\n")); }));
  let more = true;
  process.on("beforeExit", () => { note("beforeExit"); if (more) setTimeout(() => note("last"), 1); more = false; });
}
main();
