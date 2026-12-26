// The standard streams of `process`.
(function (natives, require, process) {
  "use strict";
  const { Writable } = require("internal/streams");
  const { hasOwn, setPrototypeOf } = Object;

  // What writes to a file or another program: at once.
  function SyncWriteStream(fd) {
    this.fd = fd;
    Writable.call(this, { decodeStrings: false });
  }
  setPrototypeOf(SyncWriteStream.prototype, Writable.prototype);
  setPrototypeOf(SyncWriteStream, Writable);
  SyncWriteStream.prototype._write = function (chunk, encoding, callback) {
    if (typeof chunk === "string" && encoding !== "utf8" && encoding !== "utf-8") chunk = require("buffer").Buffer.from(chunk, encoding);
    natives.print(this.fd, chunk);
    callback();
  };

  // Nobody can close them: `end` and `destroy` leave them as they are.
  function stay(error, callback) {
    if (typeof callback === "function") callback(error);
    this._undestroy();
    if (!this._writableState.emitClose) process.nextTick(() => { this.emit("close"); });
    return this;
  }

  // Makes `process.stdout` or `process.stderr` a stream. Until now it is an object that has
  // `write`. Returns the function that is its `write` then.
  function complete(output, fd, write) {
    const Class = natives.isTerminal(fd) ? require("internal/terminal").WriteStream : SyncWriteStream;
    // First, as until then whatever it does not have leads here.
    setPrototypeOf(output, Class.prototype);
    if (output.write === write) delete output.write;
    for (const name of ["isTTY", "columns", "rows"]) if (hasOwn(output, name) && (output[name] === undefined || output[name] === true)) delete output[name];
    Class.call(output, fd);
    output._type = Class === SyncWriteStream ? "fs" : "tty";
    output._isStdio = true;
    output.destroySoon = output.destroy;
    output._destroy = stay;
    return Class.prototype.write;
  }

  // `process.stdin`.
  function input() {
    const { Input, ReadStream } = require("internal/terminal");
    const stream = natives.isTerminal(0) ? new ReadStream(0) : new Input(0);
    stream.on("pause", () => { process.nextTick(() => { stream._rest(); }); });
    return stream;
  }
  return { complete, input };
})
