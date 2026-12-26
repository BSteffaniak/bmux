// The streams of `fs`: options, events and their order, places, ends, errors, and files that are
// open already.
const fs = require("fs");
const path = require("path");
const { inspect } = require("util");
const { Readable, Transform, Writable } = require("stream");
const { pipeline, finished } = require("stream/promises");

const d = fs.realpathSync(fs.mkdtempSync(path.join(require("os").tmpdir(), "bmux-js-streams-")));
process.chdir(d);
// It is deleted at the end.
if (process.cwd() !== d || !path.basename(d).startsWith("bmux-js-streams-")) throw new Error(d);
const show = (value) => {
  if (value instanceof Error) value = { name: value.name, code: value.code, message: value.message };
  return inspect(value, { depth: 3 }).replaceAll(d, "/D");
};
const log = (name, ...values) => console.log(name, ...values.map(show));
const EVENTS = ["open", "ready", "data", "end", "finish", "error", "close"];
// Tells what happens to a stream until it is closed.
function watched(name, stream, events = EVENTS) {
  for (const event of events) {
    stream.on(event, (...args) => {
      log(`${name} ${event}`, ...args.map((arg) => (event === "open" ? typeof arg : arg?.length > 40 ? arg.length : arg)));
    });
  }
  return new Promise((resolve) => { stream.on("close", () => setImmediate(resolve)); });
}
const text = (file) => fs.readFileSync(file, "utf8");
const pause = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });

const none = () => {};

const tests = {
  shapes() {
    for (const name of ["ReadStream", "WriteStream"]) {
      const Class = fs[name];
      log(name, Class.name, Class.length, Object.keys(Class.prototype), Object.getOwnPropertyNames(Class.prototype));
      for (const key of Object.getOwnPropertyNames(Class.prototype)) {
        const { enumerable, configurable, writable, get, set, value } = Object.getOwnPropertyDescriptor(Class.prototype, key);
        log(` ${key}`, enumerable, configurable, writable, typeof get, typeof set, value?.length);
      }
      log("alias", fs[`File${name}`] === Class, Object.getPrototypeOf(Class).name, Object.getPrototypeOf(Class.prototype).constructor.name);
      const create = fs[`create${name}`];
      log("create", create.name, create.length, new create("none").on("error", none).destroy() instanceof Class);
    }
    const made = Object.create(fs.ReadStream.prototype);
    log("called", made instanceof Readable, fs.ReadStream.call(made, "a", { fd: 0, autoClose: false }) === made);
  },

  async options() {
    const tries = {
      ReadStream: [
        [], [null], [1], ["a\0"], ["a", 1], ["a", "nope"], ["a", { encoding: "nope" }], ["a", { start: "1" }], ["a", { start: -1 }], ["a", { start: 1.5 }],
        ["a", { end: "1" }], ["a", { end: -1 }], ["a", { start: 5, end: 4 }], ["a", { fd: "x" }], ["a", { fd: -1 }], ["a", { fd: {} }], ["a", { fd: 1.5 }],
        ["a", { fs: {} }], ["a", { fs: { open: none } }], ["a", { fs: { open: none, read: none } }], ["a", { fd: 3, fs: {} }], ["a", { signal: 1 }], ["a", { highWaterMark: -1 }],
      ],
      WriteStream: [
        [], [{}], ["a", 1], ["a", "nope"], ["a", { start: "1" }], ["a", { start: -1 }], ["a", { fd: "x" }], ["a", { fs: {} }], ["a", { fs: { open: none } }],
        ["a", { fs: { open: none, write: 1 } }], ["a", { fs: { open: none, writev: 1 } }], ["a", { fs: { open: none, write: none } }],
        ["a", { flush: 1 }], ["a", { flush: true, fs: { open: none, write: none, close: none } }], ["a", { signal: 1 }],
      ],
    };
    for (const [name, all] of Object.entries(tries)) {
      for (const args of all) {
        try {
          fs[`create${name}`](...args).on("error", none).destroy();
          log(`${name} made`, args);
        } catch (error) {
          log(name, args, error);
        }
      }
    }
    await pause(20);
  },

  async fields() {
    fs.writeFileSync("f", "0123456789");
    const keys = (stream) => Object.fromEntries(Object.entries(stream).filter(([key]) => !key.startsWith("_") && key !== "domain" && key !== "allowHalfOpen"));
    const read = fs.createReadStream("f", { start: 2, highWaterMark: 3, encoding: "latin1" });
    log("read", keys(read), read.pending, read.autoClose, read.readableHighWaterMark, read.readableEncoding);
    const done = watched("read", read);
    await done;
    log("read", keys(read), read.pending, read.destroyed, read.closed);
    const write = fs.createWriteStream(Buffer.from("w"), { mode: 0o600, encoding: "hex" });
    log("write", keys(write), write.pending, write.autoClose, write.writableHighWaterMark);
    const wrote = watched("write", write);
    log("wrote", write.write("6162"), write.write("cd", "utf8"), write.write(new Uint8Array([101])));
    write.end("66");
    await wrote;
    log("write", keys(write), write.pending, text("w"));
    log("default", fs.createReadStream("f").readableHighWaterMark, fs.createWriteStream("w2").writableHighWaterMark);
    log("url", fs.createReadStream(require("url").pathToFileURL(path.join(d, "f"))).path);
    await pause(20);
  },

  async places() {
    for (const options of [{}, { start: 3 }, { end: 3 }, { start: 3, end: 5 }, { start: 9 }, { start: 10 }, { start: 100 }, { start: 0, end: 0 }, { end: 100 }, { start: 4, end: Infinity }]) {
      for (const highWaterMark of [1, 4, undefined]) {
        const parts = [];
        const stream = fs.createReadStream("f", { ...options, highWaterMark, encoding: "utf8" });
        for await (const part of stream) parts.push(part);
        log("part", options, highWaterMark, parts, stream.bytesRead, stream.pos);
      }
    }
    for (const [flags, start] of [["r+", 0], ["r+", 4], ["r+", 12], ["a", undefined], ["w", 2], ["wx", undefined]]) {
      fs.writeFileSync("p", "0123456789");
      const stream = fs.createWriteStream("p", { flags, start });
      const done = watched("place", stream, ["error"]);
      stream.write("ab");
      stream.write("cd");
      stream.end("e");
      await done;
      log("place", flags, start, text("p"), stream.bytesWritten, stream.pos);
    }
  },

  async errors() {
    await watched("missing", fs.createReadStream("absent"));
    await watched("missing kept", fs.createReadStream("absent", { autoClose: false, emitClose: true }).on("error", function () { setImmediate(() => { log("destroyed", this.destroyed); this.destroy(); }); }));
    await watched("directory", fs.createReadStream("."));
    const write = fs.createWriteStream("no/such");
    const done = watched("write", write);
    write.write("a", (error) => log("written", error));
    write.end("b", (error) => log("ended", error));
    await done;
    const readOnly = fs.createWriteStream("f", { flags: "r" });
    const refused = watched("read only", readOnly);
    readOnly.write("a", (error) => log("written", error));
    await refused;
    for (const Class of ["ReadStream", "WriteStream"]) {
      const controller = new AbortController();
      const stream = fs[`create${Class}`]("f2", { flags: "w+", signal: controller.signal });
      const ended = watched(`abort ${Class}`, stream);
      controller.abort();
      await ended;
    }
    await pipeline(fs.createReadStream("absent"), fs.createWriteStream("out")).catch((error) => log("pipeline", error));
    await pipeline(fs.createReadStream("f"), fs.createWriteStream("absent/out")).catch((error) => log("pipeline", error));
    await pipeline(fs.createReadStream("f"), new Transform({ transform(chunk, encoding, callback) { callback(new Error("no")); } }), fs.createWriteStream("out")).catch((error) => log("pipeline", error));
  },

  async closing() {
    for (const when of ["at once", "open", "ready", "data"]) {
      const stream = fs.createReadStream("f", { highWaterMark: 2 });
      const done = watched(`destroy ${when}`, stream);
      const end = () => { log("destroy", stream.destroy() === stream, stream.destroyed, stream.closed); };
      if (when === "at once") end();
      else stream.once(when, end);
      await done;
      log("then", stream.fd, stream.bytesRead <= 4);
    }
    const failing = fs.createReadStream("f");
    const failed = watched("destroy error", failing);
    failing.destroy(new Error("mine"));
    await failed;
    const closed = fs.createReadStream("f");
    const over = watched("close", closed);
    closed.close((error) => { log("closed", error); });
    await over;
    closed.close((error) => { log("closed again", error); });
    await pause(5);

    const write = fs.createWriteStream("c");
    const wrote = watched("write close", write);
    write.write("abc");
    write.close((...args) => { log("closed", ...args); });
    await wrote;
    write.close((...args) => { log("closed again", ...args); });
    await pause(5);
    log("text", text("c"));
    const lost = fs.createWriteStream("c");
    const gone = watched("write destroy", lost);
    lost.on("open", () => {
      lost.write("abc", (error) => { log("written", error); });
      lost.write("def", (error) => { log("written", error); });
      lost.destroy();
    });
    await gone;
    const kept = fs.createWriteStream("c", { autoClose: false });
    kept.end("kept");
    await finished(kept);
    await pause(5);
    log("kept", typeof kept.fd, kept.closed, kept.destroyed, fs.fstatSync(kept.fd).size);
    await new Promise((resolve) => { kept.close(resolve); kept.destroy(); });
    log("then", kept.fd, kept.closed);
    const reader = fs.createReadStream("f", { autoClose: false });
    reader.resume();
    await finished(reader);
    await pause(5);
    log("kept", typeof reader.fd, reader.closed, reader.destroyed);
    reader.destroy();
    await pause(20);
    log("then", reader.fd, reader.closed);
    const flushed = fs.createWriteStream("c", { flush: true });
    const saved = watched("flush", flushed);
    flushed.end("saved");
    await saved;
    log("text", text("c"), flushed.flush);
  },

  async numbers() {
    let fd = fs.openSync("f", "r+");
    const read = fs.createReadStream(null, { fd, autoClose: false, end: 3, encoding: "utf8" });
    log("fields", read.path, read.flags, read.mode, typeof read.fd, read.pending);
    for await (const part of read) log("fd", part);
    // It goes on where the file stands.
    for await (const part of fs.createReadStream(null, { fd, autoClose: false, encoding: "utf8" })) log("rest", part);
    const write = fs.createWriteStream("ignored", { fd, start: 8 });
    const done = watched("fd write", write);
    write.end("XYZ");
    await done;
    log("text", text("f"));
    try { fs.fstatSync(fd); } catch (error) { log("closed", error); }
    fd = fs.openSync("f", "r");
    const both = fs.createReadStream("f", { fd });
    const end = watched("fd read", both);
    await end;
  },

  async handles() {
    fs.writeFileSync("h", "0123456789");
    const { open } = fs.promises;
    let handle = await open("h", "r+");
    handle.on("close", () => log("handle close"));
    const read = handle.createReadStream({ encoding: "utf8", start: 1, end: 4 });
    log("fields", read.path, typeof read.fd, read.fd === handle.fd);
    await watched("handle", read);
    log("closed", handle.fd);
    handle = await open("h", "r+");
    const write = handle.createWriteStream({ autoClose: false, start: 2 });
    write.write("ab");
    write.end("cd");
    await finished(write);
    log("open", handle.fd > 0, await handle.readFile("utf8"));
    // (While that stream is not destroyed, `close` of the handle never ends in Node.)
    write.destroy();
    await pause(20);
    log("destroyed", write.closed, handle.fd);
    handle = await open("h", "r");
    const under = watched("closed under it", handle.createReadStream());
    await handle.close();
    await under;
    handle = await open("h", "r");
    const cut = fs.createReadStream(null, { fd: handle, highWaterMark: 1 });
    const over = watched("handle destroyed", cut);
    cut.once("data", () => { cut.destroy(); });
    await over;
    log("closed", handle.fd);
    handle = await open("h", "w");
    await pipeline(fs.createReadStream("f"), handle.createWriteStream({ flush: true }));
    log("piped", text("h"), handle.fd);
    handle = await open("h", "r");
    try { fs.createReadStream(null, { fd: handle, fs: {} }); } catch (error) { log("with fs", error); }
    await handle.close();
    try { handle.createReadStream(); } catch (error) { log("closed", error); }
  },

  async pressure() {
    const big = Buffer.alloc(300_000, "0123456789abcdef");
    const write = fs.createWriteStream("big", { highWaterMark: 1000 });
    log("room", write.write("a".repeat(999)), write.write("b"), write.writableNeedDrain, write.writableLength);
    await new Promise((resolve) => { write.once("drain", resolve); });
    log("drained", write.writableLength, write.bytesWritten);
    write.end(big);
    await finished(write);
    log("size", fs.statSync("big").size, write.bytesWritten);
    const sizes = [];
    const read = fs.createReadStream("big");
    for await (const chunk of read) {
      sizes.push(chunk.length);
      await null;
    }
    log("sizes", sizes, read.bytesRead);
    let slow = 0;
    const source = fs.createReadStream("big", { highWaterMark: 10_000 });
    await pipeline(source, new Writable({
      highWaterMark: 1,
      write(chunk, encoding, callback) {
        slow++;
        if (source.readableLength > 10_000) log("too much", source.readableLength);
        setImmediate(callback);
      },
    }));
    log("slow", slow, source.bytesRead);
    await pipeline(fs.createReadStream("big"), fs.createWriteStream("copy"));
    log("copy", fs.readFileSync("big").equals(fs.readFileSync("copy")));
    const many = fs.createWriteStream("many");
    for (let i = 0; i < 5000; i++) many.write(`${i}\n`);
    many.end();
    await finished(many);
    log("many", text("many") === Array.from({ length: 5000 }, (_, i) => `${i}\n`).join(""), many.bytesWritten);
    const characters = [];
    fs.writeFileSync("u", "aé€😀".repeat(3));
    for await (const part of fs.createReadStream("u", { encoding: "utf8", highWaterMark: 3 })) characters.push(part);
    log("characters", characters);
  },

  async own() {
    // With functions of the program in the place of those of `fs`.
    const calls = [];
    const files = {
      open(path, flags, mode, callback) { calls.push(["open", path, flags, mode]); setImmediate(callback, null, 77); },
      read(fd, buffer, offset, length, position, callback) {
        calls.push(["read", fd, buffer.length, offset, length, position]);
        const count = calls.length < 4 ? buffer.write("xy") : 0;
        setImmediate(callback, null, count, buffer);
      },
      write(fd, buffer, offset, length, position, callback) {
        calls.push(["write", fd, buffer.toString("latin1", offset, offset + length), position]);
        // Only a part at a time, and sometimes later.
        const full = calls.length % 3 === 0;
        setImmediate(callback, full ? Object.assign(new Error("full"), { code: "EAGAIN" }) : null, full ? 0 : Math.min(2, length), buffer);
      },
      close(fd, callback) { calls.push(["close", fd]); setImmediate(callback, null); },
    };
    await watched("own read", fs.createReadStream("a", { fs: files, highWaterMark: 8 }));
    log("calls", calls.splice(0));
    const write = fs.createWriteStream("b", { fs: { ...files, writev: null }, start: 5 });
    const done = watched("own write", write);
    write.write("hello");
    write.end("you");
    await done;
    log("calls", calls.splice(0), write.bytesWritten);
    const vector = fs.createWriteStream("c", {
      fs: { ...files, write: null, writev(fd, buffers, position, callback) { calls.push(["writev", buffers.map(String), position]); setImmediate(callback, null, buffers.reduce((sum, { length }) => sum + length, 0), buffers); } },
    });
    const wrote = watched("own writev", vector);
    vector.write("one");
    vector.write("two");
    vector.end("three");
    await wrote;
    log("calls", calls.splice(0));
    const failing = fs.createReadStream("a", { fs: { ...files, close(fd, callback) { callback(new Error("unclosed")); } } });
    await watched("own close", failing);

    // `open` and `ReadStream` replaced, as `graceful-fs` does.
    class Mine extends fs.ReadStream {
      open() { fs.open(this.path, this.flags, this.mode, (error, fd) => { if (error) { this.destroy(error); } else { this.fd = fd; this.emit("open", fd); this.emit("ready"); } }); }
    }
    await watched("own open", new Mine("f", { encoding: "utf8" }));
    function Old(...args) { return this instanceof Old ? (Original.apply(this, args), this) : new Old(...args); }
    const Original = fs.ReadStream;
    Old.prototype = Object.create(Original.prototype);
    fs.ReadStream = Old;
    log("replaced", fs.createReadStream("f") instanceof Old, fs.FileReadStream === Original);
    fs.ReadStream = Original;
    await pause(10);
  },
};
(async () => {
  for (const [name, test] of Object.entries(tests)) {
    console.log(`-- ${name}`);
    await test();
  }
})().finally(() => { process.chdir("/"); fs.rmSync(d, { recursive: true, force: true }); });
