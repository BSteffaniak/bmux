// Node's stream classes: what happens, and in which order.
const stream = require("stream");
const util = require("util");
const { Readable, Writable, Duplex, Transform, PassThrough, Stream } = stream;

const show = (value) => value instanceof Error ? `${value.name} ${value.code}: ${value.message}` : value;
const log = (...parts) => console.log(...parts.map(show));
const attempt = (name, run) => { try { log(name, run()); } catch (error) { log(name, error); } };
const events = (name, emitter, names = ["pipe", "unpipe", "pause", "resume", "readable", "drain", "prefinish", "finish", "end", "error", "close"]) => {
  for (const event of names) emitter.on(event, (value) => (value instanceof Error ? log(name, event, value) : log(name, event)));
  return emitter;
};
const quiet = ["drain", "prefinish", "finish", "end", "error", "close"];
const rest = async () => { for (let i = 0; i < 50; i++) await new Promise((resolve) => setImmediate(resolve)); };

async function main() {
  log("--- module");
  log(stream === Stream, Stream.Stream === Stream, Object.keys(stream).join());
  for (const name of ["Readable", "Writable", "Duplex", "Transform", "PassThrough", "pipeline", "finished", "compose", "addAbortSignal", "duplexPair"]) log(name, stream[name].name, stream[name].length);
  for (const Class of [Readable, Writable, Duplex, Transform, PassThrough]) {
    log(Class.name, Object.keys(Class.prototype).join(), Object.keys(new Class()).join());
  }
  for (const name of ["map", "filter", "forEach", "toArray", "some", "every", "find", "flatMap", "drop", "take", "reduce", "compose"]) log(name, Readable.prototype[name].name, Readable.prototype[name].length, Object.prototype.propertyIsEnumerable.call(Readable.prototype, name));
  const all = [new Readable(), new Writable(), new Duplex(), new Transform(), new PassThrough(), new Stream()];
  for (const one of all) log(one.constructor.name, ...[Stream, Readable, Writable, Duplex, Transform].map((Class) => one instanceof Class));
  log(Readable() instanceof Readable, Writable() instanceof Writable, PassThrough() instanceof PassThrough);
  log(stream.getDefaultHighWaterMark(false), stream.getDefaultHighWaterMark(true), new Readable().readableHighWaterMark, new Writable({ objectMode: true }).writableHighWaterMark);
  attempt("mark", () => stream.setDefaultHighWaterMark(false, -1));
  attempt("mark", () => new Readable({ highWaterMark: -1 }));
  attempt("mark", () => new Duplex({ readableHighWaterMark: "a" }));
  attempt("mark", () => new Transform({ highWaterMark: 0 }).writableHighWaterMark);
  attempt("encoding", () => new Readable({ encoding: "none" }));
  attempt("encoding", () => new Writable({ defaultEncoding: "none" }));

  log(Symbol.dispose, Symbol.asyncDispose, Symbol.asyncDispose in Readable.prototype, Symbol.asyncDispose in Writable.prototype);
  log("--- the way old packages extend");
  function Upper(options) {
    if (!(this instanceof Upper)) return new Upper(options);
    Transform.call(this, options);
  }
  util.inherits(Upper, Transform);
  Upper.prototype._transform = function (chunk, encoding, done) { done(null, String(chunk).toUpperCase()); };
  Upper.prototype._flush = function (done) { this.push("!"); done(); };
  const upper = events("upper", Upper(), quiet);
  upper.setEncoding("utf8");
  upper.on("data", (text) => log("data", text));
  log(upper.write("abc"), upper.write(Buffer.from("def")));
  upper.end("g", () => log("ended"));
  await rest();
  log(upper.destroyed, upper.readableEnded, upper.writableFinished, upper.closed);

  log("--- reading");
  const letters = ["ab", "cde", "f", "ghij"];
  const reader = events("reader", new Readable({ read(size) { log("_read", size); this.push(letters.shift() ?? null); }, highWaterMark: 4 }), ["end", "close", "error"]);
  reader.on("readable", () => {
    let chunk;
    while ((chunk = reader.read(3)) !== null) log("read", chunk.toString());
    log("left", reader.readableLength, reader.readableFlowing);
  });
  await rest();
  const paused = events("paused", new Readable({ read() {}, objectMode: true }));
  log(paused.isPaused(), paused.readableFlowing);
  paused.removeAllListeners("readable");
  await rest();
  paused.push(1);
  paused.push({ two: 2 });
  paused.on("data", (value) => { log("data", value); if (value === 1) paused.pause(); });
  await rest();
  log(paused.isPaused(), paused.readableLength);
  paused.unshift("first");
  paused.resume();
  await rest();
  paused.push(null);
  await rest();
  attempt("push", () => paused.push(3));
  attempt("unshift", () => paused.unshift(3));
  const split = new Readable({ read() {}, encoding: "utf8" });
  split.push(Buffer.from([0xe2, 0x82]));
  split.push(Buffer.from([0xac, 0x61]));
  log(split.read(), split.readableEncoding);
  split.push(Buffer.from([0xe2]));
  split.push(null);
  log(split.read(), split.read());
  const encoded = new Readable({ read() {}, encoding: "utf8" });
  encoded.unshift(Buffer.from("back"));
  log(encoded.read());

  log("--- writing");
  const slow = events("slow", new Writable({
    highWaterMark: 4,
    write(chunk, encoding, done) { log("_write", chunk.toString(), encoding); setImmediate(done); },
    writev(chunks, done) { log("_writev", chunks.map(({ chunk, encoding }) => `${chunk}/${encoding}`).join(), chunks.allBuffers); setImmediate(done); },
    final(done) { log("_final"); setImmediate(done); },
  }), quiet);
  log(slow.write("ab"), slow.write("cd", "latin1", () => log("written")), slow.writableNeedDrain, slow.writableLength);
  slow.cork();
  slow.write("e");
  log(slow.writableCorked, slow.writableBuffer.length);
  slow.uncork();
  await rest();
  slow.end("last");
  log(slow.writableEnded, slow.writableFinished, slow.writable);
  attempt("twice", () => slow.end((error) => log("end", error)) === slow);
  attempt("after", () => slow.write("x", (error) => log("callback", error)));
  await rest();
  const kept = new Writable({ decodeStrings: false, write(chunk, encoding, done) { log(typeof chunk, encoding); done(); } });
  kept.write("a");
  kept.setDefaultEncoding("HEX").write("ff");
  attempt("encoding", () => kept.setDefaultEncoding("none"));
  attempt("encoding", () => kept.write("a", "none"));
  attempt("null", () => kept.write(null));
  attempt("number", () => kept.write(1));
  events("pipe from", kept, ["error"]).pipe(process.stdout);
  events("no _write", new Writable(), ["error"]);
  attempt("no _write", () => new Writable().write("a"));
  events("no _read", new Readable(), quiet).read();
  attempt("no _transform", () => new Transform().write("a"));
  await rest();

  log("--- errors and destroy");
  const bad = events("bad", new Writable({ write(chunk, encoding, done) { done(new Error("no room")); } }), quiet);
  bad.write("a", (error) => log("first", error));
  bad.write("b", (error) => log("second", error));
  await rest();
  log(bad.errored, bad.destroyed, bad.writableAborted, stream.isErrored(bad), stream.isWritable(bad));
  const twice = events("twice", new Writable({ write(chunk, encoding, done) { done(); done(); } }), quiet);
  twice.write("a");
  await rest();
  const torn = events("torn", new Duplex({ read() {}, write() {}, destroy(error, done) { log("_destroy", error); done(error); } }), quiet);
  torn.write("a", (error) => log("callback", error));
  torn.write("b", (error) => log("callback", error));
  torn.destroy(new Error("torn"), (error) => log("destroy callback", error));
  torn.destroy(new Error("again"));
  await rest();
  log(torn.write("c"), torn.read(), torn.readableAborted, stream.isDestroyed(torn), stream.isReadable(torn), stream.isDisturbed(torn));
  events("silent", new Readable({ read() {}, emitClose: false }), quiet).destroy();
  const manual = events("manual", new Readable({ read() { this.push(null); }, autoDestroy: false }), quiet).resume();
  await rest();
  log(manual.destroyed);
  const built = events("built", new Writable({
    construct(done) { log("_construct"); setImmediate(done); },
    write(chunk, encoding, done) { log("_write", chunk.toString()); done(); },
  }), quiet);
  built.end("early");
  await rest();
  events("unbuilt", new Readable({ construct(done) { done(new Error("not built")); }, read() {} }), quiet);
  await rest();
  events("throws", new Readable({ read() { throw new Error("read threw"); } }), quiet).resume();
  await rest();

  log("--- half open");
  const half = events("half", new Duplex({ allowHalfOpen: false, read() { this.push(null); }, write(c, e, done) { done(); } }), quiet).resume();
  await rest();
  log(half.writableEnded);
  const only = new Duplex({ readable: false, write(c, e, done) { done(); } });
  log(only.readable, only.writable, stream.isReadable(only));

  log("--- pipe");
  const source = events("source", Readable.from(["one", "two", "three"]), ["pause", "resume", "end", "close"]);
  const target = events("target", new Writable({ objectMode: true, highWaterMark: 1, write(value, encoding, done) { log("got", value); setImmediate(done); } }));
  log(source.pipe(target) === target, source._readableState.pipes.length);
  await rest();
  await rest();
  const open = Readable.from(["x"]);
  const sink = events("sink", new PassThrough(), ["finish", "unpipe"]);
  open.pipe(sink, { end: false });
  await rest();
  log(String(sink.read()), sink.writableEnded);
  const many = new PassThrough();
  const [left, right] = [events("left", new PassThrough(), ["unpipe"]), events("right", new PassThrough(), ["unpipe"])];
  many.pipe(left);
  many.pipe(right);
  many.write("both");
  await rest();
  many.unpipe(left);
  many.write(" one");
  await rest();
  log(String(left.read()), String(right.read()));
  many.unpipe();
  log(many._readableState.pipes.length, many.readableFlowing);
  const failing = new PassThrough();
  failing.pipe(events("failing", new Writable({ write(c, e, done) { done(new Error("pipe broke")); } }), ["unpipe", "error"]));
  failing.write("a");
  await rest();

  log("--- the oldest class");
  const old = events("old", new Stream(), ["pause", "resume"]);
  old.readable = true;
  old.pause = () => log("asked to pause");
  old.resume = () => log("asked to resume");
  const end = events("end", new Writable({ highWaterMark: 1, write(c, e, done) { log("got", c.toString()); setImmediate(done); } }), ["finish", "pipe"]);
  Stream.prototype.pipe.call(old, end);
  old.emit("data", "legacy");
  await rest();
  old.emit("end");
  await rest();
  const wrapped = new Readable({ objectMode: true }).wrap(old);
  wrapped.on("data", (value) => log("wrapped", value));
  old.emit("data", { a: 1 });
  old.emit("end");
  await rest();
  attempt("unheard", () => { const lone = new Stream(); lone.pipe(new PassThrough()); lone.emit("error", new Error("unheard")); });

  log("--- for await");
  for await (const value of Readable.from([1, 2, 3])) log(value);
  const stopped = events("stopped", Readable.from([1, 2, 3]), ["close", "end"]);
  for await (const value of stopped) { log(value); break; }
  log(stopped.destroyed);
  const going = Readable.from([1, 2, 3]);
  for await (const value of going.iterator({ destroyOnReturn: false })) { log(value); break; }
  log(going.destroyed, going.read());
  const breaks = new Readable({ read() { this.destroy(new Error("broke")); } });
  try { for await (const value of breaks) log(value); } catch (error) { log("caught", error); }
  const early = new Readable({ read() {} });
  setImmediate(() => early.destroy());
  try { for await (const value of early) log(value); } catch (error) { log("caught", error); }
  {
    const disposed = events("disposed", new PassThrough(), ["error", "close"]);
    log(await disposed[Symbol.asyncDispose](), disposed.destroyed);
  }
}
main().then(() => log("done"), (error) => log("failed", error));
