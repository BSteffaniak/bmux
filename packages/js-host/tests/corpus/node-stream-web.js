// Node's streams as streams of the web and back, and the functions that take both.
const { Readable, Writable, Duplex, Transform, PassThrough, pipeline, finished, compose, addAbortSignal, isReadable, isErrored, isDisturbed, isWritable } = require("stream");
const { pipeline: piped, finished: over } = require("stream/promises");
const { text, json, arrayBuffer } = require("stream/consumers");
const say = (...all) => console.log(...all);
const attempt = (what, act) => {
  try { say(what, act()); } catch (error) { say(what, error.name, error.code, error.message); }
};
const failed = (what, promise) => promise.then((value) => say(what, value), (error) => say(what, error?.name, error?.code, error?.message ?? error, error?.cause?.code));
const collect = async (stream) => { const all = []; for await (const part of stream) all.push(part); return all; };
const sink = (all, options) => new Writable({ write(chunk, encoding, done) { all.push(chunk); setImmediate(done); }, ...options });

(async () => {
  // ---------- there ----------
  say(await collect(Readable.toWeb(Readable.from(["a", "b", { c: 1 }]))));
  say(await collect(Readable.toWeb(Readable.from([Buffer.from("xy")], { objectMode: false }))));
  const bytes = Readable.toWeb(Readable.from([Buffer.from("bytes"), Buffer.from("more")], { objectMode: false }), { type: "bytes" });
  const byob = bytes.getReader({ mode: "byob" });
  say(await byob.read(new Uint8Array(3)), await byob.read(new Uint8Array(20)));
  let result = await byob.read(new Uint8Array(20));
  if (!result.done) { say(result); result = await byob.read(new Uint8Array(20)); }
  say(result);
  const written = [];
  const to = Writable.toWeb(sink(written, { highWaterMark: 3 }));
  const writer = to.getWriter();
  say(writer.desiredSize);
  await Promise.all([writer.write(Buffer.from("one")), writer.write(new Uint8Array([65])), writer.write("two"), writer.close()]);
  say(written);
  const pair = Duplex.toWeb(new Transform({ transform(chunk, encoding, done) { done(null, String(chunk).toUpperCase()); } }));
  say(Object.keys(pair).sort());
  say((await collect(ReadableStream.from([Buffer.from("up")]).pipeThrough(pair))).map((part) => Buffer.from(part).toString()));

  // ---------- and back ----------
  say(await collect(Readable.fromWeb(ReadableStream.from(["a", "b"]))));
  say(await collect(Readable.fromWeb(ReadableStream.from([1, { a: 1 }]), { objectMode: true })));
  const got = [];
  await piped(Readable.from(["x", "y"]), Writable.fromWeb(new WritableStream({ write(chunk) { got.push(chunk); }, close() { got.push("closed"); } })));
  say(got);
  const upper = () => new TransformStream({ transform(chunk, c) { c.enqueue(String(Buffer.from(chunk)).toUpperCase()); } });
  const duplex = Duplex.fromWeb(upper(), { encoding: "utf8" });
  duplex.end("through");
  say(await collect(duplex));
  say(await text(ReadableStream.from(["te", "xt"])), await json(ReadableStream.from(['{"a":', "1}"])), await arrayBuffer(ReadableStream.from([new Uint8Array([1, 2])])));

  // ---------- what goes wrong ----------
  attempt("toWeb", () => Readable.toWeb({}));
  attempt("writable toWeb", () => Writable.toWeb({}));
  attempt("duplex toWeb", () => Duplex.toWeb(1));
  attempt("fromWeb", () => Readable.fromWeb(new WritableStream()));
  attempt("writable fromWeb", () => Writable.fromWeb({}));
  attempt("duplex fromWeb", () => Duplex.fromWeb({ readable: new ReadableStream() }));
  attempt("options", () => Readable.fromWeb(new ReadableStream(), 1));
  attempt("objectMode", () => Readable.fromWeb(new ReadableStream(), { objectMode: 1 }));
  attempt("encoding", () => Readable.fromWeb(new ReadableStream(), { encoding: "x" }));
  const broken = new Readable({ read() {} });
  const reader = Readable.toWeb(broken).getReader();
  broken.destroy(new RangeError("broken"));
  await failed("broken", reader.read());
  const left = new Readable({ read() {} });
  const waiting = Readable.toWeb(left).getReader();
  left.destroy();
  await failed("left", waiting.read());
  const cancelled = new Readable({ read() {}, destroy(error, done) { say("destroy", error?.message); done(error); } });
  cancelled.on("error", (error) => say("error", error.message));
  await Readable.toWeb(cancelled).cancel(new Error("enough"));
  say(cancelled.destroyed);
  const gone = new Readable();
  gone.destroy();
  say(Readable.toWeb(gone), Writable.toWeb(new Writable().destroy()));
  await failed("source fails", collect(Readable.fromWeb(new ReadableStream({ start(c) { c.error(new RangeError("inside")); } }))));
  const refused = Writable.fromWeb(new WritableStream({ write() { throw new RangeError("full"); } }));
  refused.write("x");
  await failed("sink fails", over(refused));
  const stopped = Readable.fromWeb(new ReadableStream({ cancel(why) { say("cancel", why?.message); } }));
  stopped.destroy(new Error("stop"));
  await failed("stopped", over(stopped));

  // ---------- both kinds together ----------
  const mixed = [];
  await piped(ReadableStream.from(["p", "q"]), upper0(), async function* (source) { for await (const part of source) yield `${part}!`; }, new WritableStream({ write(chunk) { mixed.push(chunk); } }));
  say(mixed);
  await failed("pipeline fails", piped(new ReadableStream({ start(c) { c.error(new RangeError("first")); } }), new WritableStream({ abort(why) { say("aborted", why.message); } })));
  await failed("to node", piped(ReadableStream.from(["n"]), sink(mixed, { objectMode: true })));
  say(mixed);
  say(await collect(compose(new PassThrough({ objectMode: true }), upper0()).end("composed")));
  say(await collect(Duplex.from(ReadableStream.from(["d"]))));
  await over(ReadableStream.from([]).pipeThrough(new TransformStream())).catch((error) => say(error.code));
  const closing = new WritableStream();
  const closed = over(closing);
  await closing.close();
  say("finished", await closed);
  finished(new ReadableStream({ start(c) { c.error(new Error("late")); } }), (error) => say("finished", error.message));
  const signalled = addAbortSignal(AbortSignal.abort(), new ReadableStream());
  await failed("signal", signalled.getReader().read());
  const fresh = new ReadableStream();
  say(isReadable(fresh), isDisturbed(fresh), isErrored(fresh), isWritable(new WritableStream()));
  await fresh.cancel();
  say(isReadable(fresh), isDisturbed(fresh), isErrored(signalled));
  pipeline(ReadableStream.from(["cb"]), sink([], { objectMode: true }), (error) => say("callback", error));
  function upper0() { return new TransformStream({ transform(chunk, c) { c.enqueue(String(chunk).toUpperCase()); } }); }
})().catch((error) => say("broke", error));
