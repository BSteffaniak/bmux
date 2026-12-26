// `pipeline`, `finished`, `compose`, `Readable.from`, `Duplex.from` and the methods that work on
// every chunk.
const stream = require("node:stream");
const promises = require("node:stream/promises");
const consumers = require("node:stream/consumers");
const util = require("node:util");
const { Readable, Writable, Duplex, Transform, PassThrough, pipeline, finished, compose } = stream;

const show = (value) => value instanceof Error ? `${value.name} ${value.code}: ${value.message}` : value;
const log = (...parts) => console.log(...parts.map(show));
const attempt = async (name, run) => { try { log(name, await run()); } catch (error) { log(name, error); } };
const rest = async () => { for (let i = 0; i < 50; i++) await new Promise((resolve) => setImmediate(resolve)); };
const upper = () => new Transform({ transform(chunk, encoding, done) { done(null, String(chunk).toUpperCase()); } });
const sink = (name) => new Writable({ objectMode: true, write(chunk, encoding, done) { log(name, String(chunk)); done(); } });
const failing = () => new Transform({ transform(chunk, encoding, done) { done(new Error("bad chunk")); } });

async function main() {
  log(promises === stream.promises, util.promisify(pipeline) === promises.pipeline, util.promisify(finished) === promises.finished);

  log("--- pipeline");
  await new Promise((resolve) => {
    const last = sink("sink");
    log(pipeline(Readable.from(["a", "b"]), upper(), last, (error, value) => { log("callback", error, value); resolve(); }) === last);
  });
  const list = [Readable.from(["a", "b"]), failing(), sink("sink")];
  await attempt("failed", () => promises.pipeline(...list));
  log(list.map((one) => one.destroyed));
  await attempt("functions", () => promises.pipeline(
    async function* ({ signal }) { log(signal.aborted); yield "x"; yield "y"; },
    async function* (source) { for await (const chunk of source) yield chunk + chunk; },
    async (source) => { let all = ""; for await (const chunk of source) all += chunk; return all; },
  ));
  await attempt("iterable", () => promises.pipeline(["1", "2"], upper(), sink("sink")));
  await attempt("array", () => promises.pipeline([Readable.from(["in", "array"]), sink("sink")]));
  const open = sink("open");
  await attempt("end: false", () => promises.pipeline(Readable.from(["a"]), open, { end: false }));
  log(open.writableEnded, open.write("more"));
  const controller = new AbortController();
  const forever = new Readable({ read() {} });
  const waiting = attempt("signal", () => promises.pipeline(forever, sink("sink"), { signal: controller.signal }));
  controller.abort(new Error("enough"));
  await waiting;
  log(forever.destroyed);
  await attempt("signal", () => promises.pipeline(["a"], sink("sink"), { signal: AbortSignal.abort() }));
  await attempt("early", () => { const closes = new Readable({ read() {} }); setImmediate(() => closes.destroy()); return promises.pipeline(closes, sink("sink")); });
  await attempt("one", () => promises.pipeline(Readable.from([])));
  await attempt("no callback", () => pipeline(Readable.from([]), sink("sink")));
  await attempt("source", () => promises.pipeline(() => 1, sink("sink")));
  await attempt("transform", () => promises.pipeline(["a"], () => 1, sink("sink")));
  await attempt("destination", () => promises.pipeline(["a"], () => 1));
  await attempt("throws", () => promises.pipeline(["a"], async function* () { throw new Error("generator"); }, sink("sink")));

  log("--- finished");
  const done = new PassThrough();
  const off = finished(done, (error) => log("both", error));
  finished(done, { readable: false }, (error) => log("written", error));
  finished(done, { writable: false }, (error) => log("read", error));
  log(typeof off, done.listenerCount("end"));
  done.end("a");
  await rest();
  done.resume();
  await rest();
  log(done.listenerCount("end"));
  finished(done, (error) => log("late", error));
  await rest();
  const cut = new PassThrough();
  finished(cut, (error) => log("cut", error));
  cut.destroy();
  await rest();
  const hurt = new PassThrough();
  const cleaned = finished(hurt, () => log("never"));
  cleaned();
  finished(hurt, (error) => log("hurt", error));
  hurt.destroy(new Error("hurt"));
  await rest();
  await attempt("promise", async () => { const one = Readable.from([1]).resume(); await promises.finished(one, { cleanup: true }); return one.listenerCount("end"); });
  await attempt("signal", () => promises.finished(new PassThrough(), { signal: AbortSignal.abort() }));
  await attempt("wrong", () => finished({}, () => {}));
  await attempt("wrong", () => finished(new PassThrough(), 1));
  await attempt("cleanup", () => promises.finished(new PassThrough(), { cleanup: 1 }));

  log("--- addAbortSignal, destroy, duplexPair");
  const stopper = new AbortController();
  const stoppable = stream.addAbortSignal(stopper.signal, new PassThrough());
  stoppable.on("error", (error) => log(error, error.cause));
  stopper.abort("why");
  await rest();
  await attempt("signal", () => stream.addAbortSignal({}, new PassThrough()));
  await attempt("stream", () => stream.addAbortSignal(stopper.signal, {}));
  const ended = new PassThrough().on("error", (error) => log("destroy", error));
  stream.destroy(ended);
  const [near, far] = stream.duplexPair();
  far.on("data", (chunk) => log("far", String(chunk))).on("end", () => log("far end"));
  near.on("data", (chunk) => log("near", String(chunk)));
  near.write("hello", () => log("taken"));
  far.write("hi");
  near.end();
  await rest();

  log("--- from");
  await attempt("string", () => Readable.from("whole").toArray());
  await attempt("buffer", () => Readable.from(Buffer.from("whole")).toArray());
  await attempt("promises", () => Readable.from([Promise.resolve(1), 2]).toArray());
  await attempt("null", () => Readable.from([1, null]).toArray());
  await attempt("number", () => Readable.from(5));
  await attempt("generator", async () => {
    const readable = Readable.from((function* () { try { yield 1; yield 2; } finally { log("closed"); } })());
    for await (const value of readable) { log(value); break; }
    await rest();
    return readable.destroyed;
  });
  log(Readable.from([]).readableObjectMode, Readable.from([], { objectMode: false }).readableObjectMode, Readable.from([]).readableHighWaterMark);

  log("--- Duplex.from");
  await attempt("iterable", () => Duplex.from(["a", "b"]).toArray());
  await attempt("promise", () => Duplex.from(Promise.resolve("p")).toArray());
  await attempt("rejected", () => Duplex.from(Promise.reject(new Error("rejected"))).toArray());
  await attempt("generator", () => Readable.from(["a", "b"]).pipe(Duplex.from(async function* (source) { for await (const chunk of source) yield `<${chunk}>`; })).toArray());
  await attempt("async function", () => promises.pipeline(["a"], Duplex.from(async (source) => { for await (const chunk of source) log("in", String(chunk)); })));
  await attempt("pair", async () => {
    const both = Duplex.from({ readable: Readable.from(["r"]), writable: sink("w") });
    both.end("written");
    return both.toArray();
  });
  const same = new PassThrough();
  log(Duplex.from(same) === same, Duplex.from(sink("s")).readable, Duplex.from(Readable.from([])).writable);
  await attempt("wrong", () => Duplex.from(1));
  await attempt("wrong", () => Duplex.from(() => 1));

  log("--- compose");
  await attempt("compose", async () => {
    const both = compose(upper(), async function* (source) { for await (const chunk of source) yield `${chunk}!`; });
    both.end("abc");
    return (await both.toArray()).map(String);
  });
  await attempt("method", async () => (await Readable.from(["a"]).compose(upper()).toArray()).map(String));
  await attempt("nothing", () => compose());
  await attempt("order", () => compose(sink("s"), upper()));
  await attempt("order", () => compose(upper(), Readable.from([])));
  await attempt("fails", () => { const one = compose(upper(), failing()); one.end("a"); return one.toArray(); });

  log("--- every chunk");
  const numbers = (count = 5) => Readable.from(Array.from({ length: count }, (_, i) => i + 1));
  await attempt("map", () => numbers().map((x) => x * 2).toArray());
  await attempt("map", () => numbers().map(async (x) => { await rest(); return -x; }, { concurrency: 3 }).toArray());
  await attempt("filter", () => numbers().filter(async (x) => x % 2).toArray());
  await attempt("flatMap", () => numbers(3).flatMap((x) => Array(x).fill(x)).toArray());
  await attempt("take", () => numbers().take(2).toArray());
  await attempt("drop", () => numbers().drop(3).toArray());
  await attempt("chain", () => numbers(100).filter((x) => x % 7 === 0).map((x) => x + 0.5).drop(1).take(3).toArray());
  await attempt("some", () => numbers().some((x) => x > 4));
  await attempt("every", () => numbers().every((x) => x > 4));
  await attempt("find", () => numbers().find((x) => x > 3));
  await attempt("find", () => numbers().find((x) => x > 9));
  await attempt("forEach", () => numbers(2).forEach((x) => log(x)));
  await attempt("reduce", () => numbers().reduce((a, b) => a + b));
  await attempt("reduce", () => numbers().reduce((a, b) => a + b, "0"));
  await attempt("reduce", () => Readable.from([]).reduce((a, b) => a + b));
  await attempt("throws", () => numbers().map(() => { throw new Error("mapper"); }).toArray());
  await attempt("wrong", () => numbers().map(1));
  await attempt("wrong", () => numbers().map((x) => x, 1));
  await attempt("wrong", () => numbers().map((x) => x, { concurrency: 0 }));
  await attempt("wrong", () => numbers().take(-1));
  await attempt("wrong", () => numbers().reduce());
  await attempt("signal", () => numbers().toArray({ signal: AbortSignal.abort() }));
  await attempt("signal", () => numbers().map((x) => x, { signal: AbortSignal.abort() }).toArray());

  log("--- consumers");
  const euro = Buffer.from("a€b");
  const parts = () => Readable.from([euro.subarray(0, 2), euro.subarray(2)], { objectMode: false });
  await attempt("text", () => consumers.text(parts()));
  await attempt("buffer", () => consumers.buffer(parts()));
  await attempt("arrayBuffer", () => consumers.arrayBuffer(parts()));
  await attempt("json", () => consumers.json(Readable.from(['{"a":', "[1]}"])));
  await attempt("json", () => consumers.json(Readable.from(["{"])).catch((error) => error.name));
  await attempt("iterable", () => consumers.text(["a", "b"]));
}
main().then(() => log("done"), (error) => log("failed", error));
