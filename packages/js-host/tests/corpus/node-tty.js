// `tty` without a terminal, and the standard streams of `process`.
const tty = require("tty");
const { inspect } = require("util");
const { Readable, Writable } = require("stream");

const attempt = (name, act) => {
  try { console.log(name, act()); } catch (error) { console.log(name, error.name, error.code, error.message, inspect(error.info)); }
};
attempt("names", () => Object.keys(tty));
attempt("isatty", () => [-1, 1.5, "1", undefined, 99, 2 ** 40].map((fd) => tty.isatty(fd)));
attempt("lengths", () => [tty.isatty.length, tty.ReadStream.length, tty.WriteStream.length]);
for (const Class of [tty.ReadStream, tty.WriteStream]) {
  for (const fd of [-1, "a", 1.5, undefined]) attempt(Class.name, () => new Class(fd));
}
const none = require("fs").openSync(require("os").devNull);
attempt("no terminal", () => new tty.ReadStream(none));
attempt("no terminal", () => tty.WriteStream(none));

const screen = { write(text, callback) { console.log(JSON.stringify(text), typeof callback); return "written"; } };
const { prototype } = tty.WriteStream;
attempt("prototype", () => [prototype.isTTY, ...["getColorDepth", "hasColors", "_refreshSize", "cursorTo", "moveCursor", "clearLine", "clearScreenDown", "getWindowSize"].map((name) => prototype[name].length)]);
const callback = () => {};
for (const [name, ...args] of [
  ["cursorTo", 1, 2], ["cursorTo", 1], ["cursorTo", 1, callback], ["cursorTo", 1, 2, callback], ["cursorTo", NaN], ["cursorTo", 1, NaN], ["cursorTo", "a"], ["cursorTo", "a", 1], ["cursorTo", 1, 1, 1],
  ["moveCursor", 1, -2], ["moveCursor", 0, 0], ["moveCursor", -1, 2, callback], ["moveCursor", 1, 1, 1],
  ["clearLine", -1], ["clearLine", 0], ["clearLine", 1], ["clearLine", 1, 1], ["clearScreenDown"], ["clearScreenDown", callback], ["clearScreenDown", 1],
]) attempt(name, () => prototype[name].apply(screen, args));
attempt("size", () => prototype.getWindowSize.call({ columns: 1, rows: 2 }));
for (const args of [[300], [256], [1], ["x"], [undefined, {}]]) {
  attempt("hasColors", () => prototype.hasColors.apply({ getColorDepth: () => 8 }, args));
}

const { stdout, stdin } = process;
attempt("stdout", () => [stdout.fd, stdout._isStdio, stdout.isTTY, "isTTY" in stdout, stdout.columns, stdout.writable, stdout instanceof Writable, stdout.writableHighWaterMark, stdout.writableLength]);
attempt("the same", () => [stdout === process.stdout, stdin === process.stdin]);
attempt("stdin", () => [stdin.fd, stdin.isTTY, stdin.readable, stdin.readableFlowing, stdin.isRaw, typeof stdin.setRawMode, stdin.isPaused(), stdin instanceof Readable]);
attempt("write", () => [stdout.write("a\n"), stdout.write("YQ==", "base64"), stdout.write(Buffer.from("b\n"), () => console.log("written")), stdout.write(new Uint8Array([99, 10]))]);
for (const args of [[1], [], [null], ["x", "nope"]]) attempt("write", () => stdout.write(...args));

const steps = {
  async cork() {
    stdout.cork();
    stdout.write("one ");
    stdout.write("two ");
    process.stderr.write("");
    stdout.uncork();
    await new Promise((resolve) => { stdout.write("three\n", "utf8", resolve); });
  },
  async piped() {
    const from = Readable.from(["piped ", "in\n"]);
    from.pipe(stdout);
    await new Promise((resolve) => { from.on("end", resolve); });
  },
  // What a program puts in its place gets what the console prints.
  replaced() {
    const { write } = stdout, seen = [];
    stdout.write = (text) => { seen.push(text); return true; };
    console.log("one", { a: 1 });
    console.group();
    console.info("two");
    console.groupEnd();
    process.stdout.write("three");
    stdout.write = () => { throw new Error("lost"); };
    console.log("four");
    stdout.write = function (...args) { return write.apply(this, [`> ${args[0]}`, ...args.slice(1)]); };
    console.log("five");
    stdout.write = write;
    console.log(seen);
  },
  replacedError() {
    const { write } = process.stderr;
    process.stderr.write = (text) => { console.log("error", text); };
    console.error("a %s", "b");
    process.stderr.write = write;
  },
  // Nobody can close it.
  async ended() {
    const heard = [];
    for (const name of ["finish", "close"]) stdout.on(name, () => { heard.push(name); });
    stdout.end("the end\n");
    await new Promise((resolve) => { setTimeout(resolve, 20); });
    console.log("after", heard, stdout.write("more\n"), stdout.destroyed, stdout.writableEnded);
    stdout.destroy();
    console.log("still there");
  },
};
(async () => { for (const step of Object.values(steps)) await step(); })();

console.log("## process.binding");
const { TTY, isTTY } = process.binding("tty_wrap");
console.log(typeof TTY, TTY.name, isTTY(99), process.binding("tty_wrap") === process.binding("tty_wrap"));
const { fs, os, zlib, crypto } = process.binding("constants");
console.log(fs.O_RDWR === require("fs").constants.O_RDWR, os.signals.SIGINT, zlib.Z_FINISH, typeof crypto.RSA_PKCS1_PADDING);
for (const name of ["nothing", "crypto", undefined, 5]) attempt(name, () => process.binding(name));
