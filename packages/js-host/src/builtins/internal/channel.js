// The channel between a script and a program that one of them started, at either end: `send`,
// `disconnect` and the rest that `fork` gives a ChildProcess, and the other end its `process`.
//
// A message is a line of JSON or, if the program was started so, a value as `v8.serialize` writes
// it, after its length. What came is read on only while little of it waits for a listener, and what
// is sent waits here, in the script's memory, until there is room in the socket.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType } = require("internal/errors");
  const { unavailable } = require("internal/stand-ins");
  const { _errnoException: systemError } = require("util");
  const EventEmitter = require("events");
  const { setTimeout, clearTimeout } = require("timers");
  const { nextTick } = process;
  const { defineProperty } = Object;
  const host = natives.children();
  const { later } = host;

  const LINE = 10;
  // The longest message there is.
  const MOST = 512 * 1024 * 1024;
  // This much may wait for a listener, and a little is counted for each message.
  const KEPT = 16 * 1024 * 1024, EACH = 64;
  // From here on `send` returns false.
  const FULL = 128 * 1024;
  // How long the end of a program waits for that of its channel, in milliseconds.
  const WAIT = 200;
  // What `cluster` needs of a channel is under this.
  const kOwn = Symbol("channel");
  // Messages of Node itself, which scripts do not see.
  const OWN = /^NODE_./;

  // `process.channel`: whether the program goes on for the channel.
  class Control extends EventEmitter {
    #keep;
    #count = 0;
    #isSet = false;
    constructor(keep) {
      super();
      this.#keep = keep;
    }
    ref() {
      this.#isSet = true;
      this.#keep(true);
    }
    unref() {
      this.#isSet = true;
      this.#keep(false);
    }
    // For each listener that wants to hear of it, unless the script decided.
    refCounted() {
      if (++this.#count === 1 && !this.#isSet) this.#keep(true);
    }
    unrefCounted() {
      if (--this.#count === 0 && !this.#isSet) this.#keep(false);
    }
  }

  const tooLong = () => new RangeError("A message of the channel is longer than 512 MB");

  // The two ways to write messages. `take` calls `hear` with the bytes of each message that `piece`
  // completes, until that returns false, and keeps the rest.
  class Lines {
    #pieces = [];
    #size = 0;
    write(message) { return Buffer.from(`${JSON.stringify(message)}\n`); }
    read(line) { return JSON.parse(line.toString()); }
    take(piece, hear) {
      let from = 0;
      for (let at; (at = piece.indexOf(LINE, from)) >= 0; from = at + 1) {
        let line = piece.subarray(from, at);
        if (this.#pieces.length > 0) {
          line = Buffer.concat([...this.#pieces, line]);
          this.#pieces = [];
          this.#size = 0;
        }
        if (!hear(line)) return;
      }
      if (from === piece.length) return;
      this.#pieces.push(piece.subarray(from));
      this.#size += piece.length - from;
      if (this.#size > MOST) throw tooLong();
    }
  }
  // The length of a value has four bytes, the highest first.
  const LENGTH = 4;
  // What Node writes before a view. Before other objects of its own, of which it sends copies, it
  // has another number.
  const VIEW = 0;
  function formatOf() {
    const { DefaultSerializer, DefaultDeserializer } = require("internal/wire");
    return {
      Serializer: class extends DefaultSerializer {
        _writeHostObject(object) {
          this.writeUint32(VIEW);
          super._writeHostObject(object);
        }
      },
      Deserializer: class extends DefaultDeserializer {
        _readHostObject() { return this.readUint32() === VIEW ? super._readHostObject() : this.readValue(); }
      },
    };
  }
  class Values {
    #format = formatOf();
    #pieces = [];
    #size = 0;
    // How much there has to be for the next message, as far as that is known.
    #wanted = LENGTH;
    write(message) {
      const serializer = new this.#format.Serializer();
      serializer.writeHeader();
      serializer.writeValue(message);
      const value = serializer.releaseBuffer();
      const length = Buffer.allocUnsafe(LENGTH);
      length.writeUInt32BE(value.length);
      return Buffer.concat([length, value]);
    }
    read(bytes) {
      const deserializer = new this.#format.Deserializer(bytes);
      deserializer.readHeader();
      return deserializer.readValue();
    }
    take(piece, hear) {
      this.#pieces.push(piece);
      this.#size += piece.length;
      if (this.#size < this.#wanted) return;
      const all = this.#pieces.length > 1 ? Buffer.concat(this.#pieces) : piece;
      let from = 0;
      this.#wanted = LENGTH;
      while (all.length - from >= this.#wanted) {
        const length = LENGTH + all.readUInt32BE(from);
        if (length > MOST) throw tooLong();
        if (length > all.length - from) {
          this.#wanted = length;
          break;
        }
        if (!hear(all.subarray(from + LENGTH, from + length))) return;
        from += length;
      }
      this.#pieces = from < all.length ? [all.subarray(from)] : [];
      this.#size = all.length - from;
    }
  }

  // Connects `target` with the ends `[reader, writer]` of a channel, that the program goes on for if
  // it `keeps` it. `closed` is called after the event `disconnect`.
  function connect(target, [reader, writer, isAdvanced], keeps, closed) {
    const messages = isAdvanced ? new Values() : new Lines();
    let isOpen = true;
    // The number of the work that reads.
    let reading = null;
    let isEnding = false;
    // Who waits for the end.
    let ending = null;
    // The messages that were read and not told yet, from `first` on: `{ message, weight }`, and
    // how much that is.
    let unheard = [], first = 0, kept = 0;
    // What waits to be written, from `next` on: `{ bytes, callback }`.
    let queue = [], next = 0, waiting = 0;

    // ---------- reading ----------
    function read() {
      if (!isOpen || reading !== null || (kept > KEPT && !isEnding)) return;
      reading = later.read((error, piece) => {
        reading = null;
        if (!isOpen) return;
        if (error || piece === null || typeof piece === "number") {
          close();
          return;
        }
        try {
          messages.take(Buffer.from(piece.buffer, piece.byteOffset, piece.length), hear);
        } catch (error) {
          breakOff(error);
        }
        read();
      }, reader);
      if (!keeps) host.keep(reading, false);
    }
    // Whether there may be more.
    function hear(bytes) {
      let message;
      try {
        message = messages.read(bytes);
      } catch (error) {
        breakOff(error);
        return false;
      }
      if (typeof message?.cmd === "string" && OWN.test(message.cmd)) {
        // A socket came along that nobody takes. Else no message would follow.
        if (message.cmd === "NODE_HANDLE") write({ cmd: "NODE_HANDLE_NACK" });
        else {
          nextTick(() => {
            own.hear?.(message);
            target.emit("internalMessage", message, undefined);
          });
        }
        return true;
      }
      const weight = bytes.length + EACH;
      kept += weight;
      unheard.push({ message, weight });
      nextTick(tell);
      return true;
    }
    // Tells the next message, if somebody listens. Each has a turn, since a listener may throw.
    function tell() {
      if (first === unheard.length || target.listenerCount("message") === 0) return;
      const { message, weight } = unheard[first];
      unheard[first++] = undefined;
      if (first === unheard.length) {
        unheard = [];
        first = 0;
      }
      kept -= weight;
      read();
      target.emit("message", message, undefined);
    }
    target.on("newListener", (name) => {
      if (name === "message" && isOpen) for (let i = first; i < unheard.length; i++) nextTick(tell);
    });

    // ---------- writing ----------
    const failed = (error, callback) => {
      if (callback) callback(error);
      else target.emit("error", error);
    };
    // Whether there is room for more. (`guest` is a socket that goes along.)
    function write(message, callback, guest) {
      let bytes = messages.write(message), isWaiting = true;
      if (guest === undefined && next === queue.length) {
        const written = host.writeNow(writer, bytes);
        if (written === bytes.length) {
          if (callback) nextTick(callback, null);
          return true;
        }
        if (written > 0) bytes = bytes.subarray(written);
        else isWaiting = false;
      }
      queue.push({ bytes, callback, isWaiting, guest });
      waiting += bytes.length;
      if (queue.length - next === 1) writeNext();
      return waiting < FULL;
    }
    function writeNext() {
      const { bytes, callback, isWaiting, guest } = queue[next];
      later.write((error, result) => {
        // (What was closed told all of them.)
        if (!isOpen) return;
        queue[next++] = undefined;
        waiting -= bytes.length;
        if (next === queue.length) {
          queue = [];
          next = 0;
        } else writeNext();
        if (typeof result === "number") error = systemError(result, "write");
        // As in Node, what had to wait is not told that the other end is gone by now.
        if (error && !isWaiting) failed(error, callback);
        else callback?.(null);
      }, writer, bytes, guest);
    }

    // ---------- the end ----------
    function close() {
      if (!isOpen) return;
      isOpen = false;
      if (reading !== null) host.keep(reading, false);
      host.close(reader);
      host.close(writer);
      const unsent = queue.slice(next);
      queue = [];
      next = 0;
      target.connected = false;
      target.channel = null;
      nextTick(() => {
        // Nobody hears of these any more.
        unheard = [];
        first = 0;
        target.emit("disconnect");
        ending?.();
        closed?.();
      });
      // As for Node, this is no error.
      for (const { callback } of unsent) if (callback) nextTick(callback, null);
    }
    function breakOff(error) {
      nextTick(() => target.emit("error", error));
      close();
    }

    let isKept = keeps, holds = 0;
    function settle() {
      keeps = isKept || holds > 0;
      if (reading !== null) host.keep(reading, keeps);
    }
    const control = new Control((keep) => {
      isKept = keep;
      settle();
    });
    const own = {
      reader, hear: undefined,
      post: write,
      // The program goes on as long as somebody holds it.
      hold(holds_) {
        holds += holds_ ? 1 : -1;
        settle();
      },
    };
    defineProperty(target, kOwn, { value: own, configurable: true });
    target.channel = control;
    target.send = function (message, handle, options, callback) {
      if (typeof handle === "function") [handle, options, callback] = [undefined, undefined, handle];
      else if (typeof options === "function") [options, callback] = [undefined, options];
      else if (options !== undefined && (options === null || typeof options !== "object")) throw invalidType("options", "object", options);
      if (!isOpen) {
        const error = fail(Error, "ERR_IPC_CHANNEL_CLOSED", "Channel closed");
        nextTick(failed, error, callback);
        return false;
      }
      if (message === undefined) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "message" argument must be specified');
      if (!["string", "object", "number", "boolean"].includes(typeof message)) {
        throw invalidType("message", ["string", "object", "number", "boolean"], message);
      }
      if (handle != null) {
        const { Socket, Server } = require("net");
        if (handle instanceof Socket || handle instanceof Server) throw unavailable("subprocess.send", " with a socket or server");
        throw fail(TypeError, "ERR_INVALID_HANDLE_TYPE", "This handle type cannot be sent");
      }
      return write(message, callback);
    };
    defineProperty(target.send, "name", { value: "" });
    target.connected = true;
    target.disconnect = function () {
      if (isOpen) close();
      else target.emit("error", fail(Error, "ERR_IPC_DISCONNECTED", "IPC channel is already disconnected"));
    };
    defineProperty(target.disconnect, "name", { value: "" });
    read();
    return {
      control,
      close,
      // For when the other program is over: reads what is left of it to the end, then calls
      // `then`. A program that this one started may have the other end, too: it is not waited for.
      finish(then) {
        if (!isOpen) {
          then();
          return;
        }
        isEnding = true;
        read();
        const timer = setTimeout(() => end(), WAIT);
        ending = end;
        function end() {
          clearTimeout(timer);
          ending = null;
          then();
        }
      },
    };
  }

  // Connects the script with what started its program. The program goes on for that only while
  // somebody listens.
  function join(process) {
    const { control } = connect(process, host.parent(), false);
    const isOfIt = (name) => name === "message" || name === "disconnect";
    process.on("newListener", (name) => { if (isOfIt(name)) control.refCounted(); });
    process.on("removeListener", (name) => { if (isOfIt(name)) control.unrefCounted(); });
  }

  return { connect, join, kOwn };
})
