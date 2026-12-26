// The streams of the web as Node shows them: names, errors, text, and compression.
const web = require("stream/web");
const { inspect } = require("util");
const say = (...all) => console.log(...all);
const attempt = (what, act) => {
  try { say(what, act()); } catch (error) { say(what, error.name, error.code, error.message); }
};
const failed = (what, promise) => promise.then((value) => say(what, value), (error) => say(what, error?.name, error?.code, error?.message ?? error));

say(Object.keys(web).sort().join());
for (const name of Object.keys(web).sort()) {
  const own = Object.getOwnPropertyDescriptor(globalThis, name);
  const members = Object.getOwnPropertyDescriptors(web[name].prototype);
  say(name, web[name] === globalThis[name], own.enumerable, web[name].length, web[name].prototype[Symbol.toStringTag] ?? name,
    Object.entries(members).sort(([a], [b]) => (a < b ? -1 : 1)).map(([key, { enumerable, get, set, value }]) => `${key}${enumerable ? "" : "(hidden)"}${get ? ` ${get.name}` : ""}${set ? " set" : ""}${typeof value === "function" ? `/${value.length}` : ""}`).join(" "));
}
say(ReadableStream.prototype.values === ReadableStream.prototype[Symbol.asyncIterator], ReadableStream.from.length);

(async () => {
  // ---------- errors ----------
  attempt("source null", () => new ReadableStream(null));
  attempt("source number", () => new ReadableStream(1));
  attempt("type", () => new ReadableStream({ type: "x" }));
  attempt("mark", () => new ReadableStream({}, { highWaterMark: -1 }));
  attempt("size", () => new ReadableStream({ type: "bytes" }, { size() {} }));
  attempt("sink type", () => new WritableStream({ type: "x" }));
  attempt("strategy", () => new CountQueuingStrategy());
  attempt("strategy without", () => new CountQueuingStrategy({}));
  attempt("mode", () => new ReadableStream().getReader({ mode: "x" }));
  attempt("byob of plain", () => new ReadableStream().getReader({ mode: "byob" }));
  attempt("reader of nothing", () => new ReadableStreamDefaultReader({}));
  attempt("controller", () => new ReadableStreamDefaultController());
  attempt("request", () => new ReadableStreamBYOBRequest());
  attempt("getter", () => Object.getOwnPropertyDescriptor(ReadableStream.prototype, "locked").get.call({}));
  attempt("from", () => ReadableStream.from(1));
  const locked = new ReadableStream();
  const reader = locked.getReader();
  attempt("locked", () => locked.getReader());
  attempt("tee", () => locked.tee());
  await failed("cancel", locked.cancel());
  const waiting = failed("read", reader.read());
  reader.releaseLock();
  await waiting;
  await failed("released", reader.read());
  await failed("closed", reader.closed);
  await failed("foreign", ReadableStreamDefaultReader.prototype.read.call({}));
  const writable = new WritableStream();
  const writer = writable.getWriter();
  attempt("locked writer", () => writable.getWriter());
  await failed("abort", writable.abort());
  await writer.close();
  await failed("write", writer.write(1));
  await failed("close", writer.close());
  writer.releaseLock();
  attempt("desired", () => writer.desiredSize);
  let controller;
  new ReadableStream({ start(c) { controller = c; } });
  controller.close();
  attempt("enqueue", () => controller.enqueue(1));
  attempt("close twice", () => controller.close());
  await failed("cloned", (async () => structuredClone({ a: new WritableStream() }))());

  // ---------- how they are shown ----------
  const bytes = new ReadableStream({ type: "bytes", start(c) { controller = c; } });
  say(bytes, controller);
  const byob = bytes.getReader({ mode: "byob" });
  say(byob);
  const read = byob.read(new Uint8Array(4), { min: 2 });
  say(controller.byobRequest);
  controller.byobRequest.view.set([1, 2, 3]);
  controller.byobRequest.respond(3);
  say(await read);
  say(inspect({ a: { b: new TransformStream() } }), inspect(new TransformStream(), { depth: 0 }));
  say(new ByteLengthQueuingStrategy({ highWaterMark: 5 }), new CountQueuingStrategy({ highWaterMark: 5 }).size("abc"), new ByteLengthQueuingStrategy({ highWaterMark: 5 }).size({ byteLength: 7 }));
  say(new TextEncoderStream(), new TextDecoderStream("latin1", { fatal: true }));

  // ---------- text and compression ----------
  const collect = async (stream) => { const all = []; for await (const part of stream) all.push(part); return all; };
  const text = "gr\u00fc\u00df \u{1F600} ".repeat(2000);
  for (const format of ["gzip", "deflate", "deflate-raw", "brotli"]) {
    const packed = await collect(ReadableStream.from([text.slice(0, 7), text.slice(7)]).pipeThrough(new TextEncoderStream()).pipeThrough(new CompressionStream(format)));
    const size = packed.reduce((n, { length }) => n + length, 0);
    const back = await collect(ReadableStream.from(packed).pipeThrough(new DecompressionStream(format)).pipeThrough(new TextDecoderStream()));
    say(format, size < 200, back.join("") === text);
  }
  attempt("format", () => new CompressionStream("zip"));
  say(await collect(ReadableStream.from([new Uint8Array([0xe2, 0x82]), new Uint8Array([0xac, 0xf0])]).pipeThrough(new TextDecoderStream())));
  await failed("fatal", collect(ReadableStream.from([new Uint8Array([0xff])]).pipeThrough(new TextDecoderStream("utf-8", { fatal: true }))));

  // ---------- the order of things ----------
  const order = [];
  const pipe = new ReadableStream({
    start(c) { order.push("start"); c.enqueue("a"); },
    pull(c) { order.push("pull"); c.enqueue("b"); c.close(); },
  }).pipeTo(new WritableStream({
    start() { order.push("sink"); },
    write(chunk) { order.push(`write ${chunk}`); },
    close() { order.push("close"); },
  }));
  let turns = 0;
  const count = () => { if (turns++ < 30) queueMicrotask(count); };
  count();
  await pipe.then(() => order.push("piped"));
  say(order.join());
  const stop = new AbortController();
  const halted = new ReadableStream({ cancel(why) { say("source", why.name); } }).pipeTo(new WritableStream({ abort(why) { say("sink", why.name); } }), { signal: stop.signal });
  stop.abort();
  await failed("halted", halted);
  const [one, two] = ReadableStream.from([{ n: 1 }]).tee();
  say((await collect(one))[0] === (await collect(two))[0]);
  for await (const value of ReadableStream.from([1, 2, 3]).values({ preventCancel: true })) { say(value); break; }
})();
