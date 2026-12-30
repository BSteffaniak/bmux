// The channel between a script and a program that one of them started, at either end: `send`,
// `disconnect` and the rest that `fork` gives a ChildProcess, and the other end its `process`.
//
// A message is a line of JSON or, if the program was started so, a value as `v8.serialize` writes
// it, after its length. What came is read on only while little of it waits for a listener, and what
// is sent waits here, in the script's memory, until there is room in the socket.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType } = require("internal/errors");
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
  // What a socket that waits for a listener counts, so that not many are open for nobody.
  const SOCKET = 64 * 1024;
  // How often a socket is sent again that did not arrive, as in Node.
  const TRIES = 3;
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

  // As Node has it for a socket that is not connected yet.
  function notConnected() {
    const { errors } = require("internal/system");
    return systemError([...errors.keys()].find((number) => errors.get(number)[0] === "EBADF"), "write");
  }
  const tooLong = () => new RangeError("A message of the channel is longer than 512 MB");

  // The two ways to write messages. `take` calls `hear` with the bytes of each message that `piece`
  // completes, until that returns false, and keeps the rest.
  class Lines {
    #pieces = [];
    #size = 0;
    // Whether there is a part of a message.
    get isWithin() { return this.#size > 0; }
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
    get isWithin() { return this.#size > 0; }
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
  // (`peer` is the process there if it is `bmux js`.)
  function connect(target, [reader, writer, isAdvanced, peer], keeps, closed) {
    const messages = isAdvanced ? new Values() : new Lines();
    let isOpen = true;
    // The number of the work that reads.
    let reading = null;
    let isEnding = false;
    // Who waits for the end.
    let ending = null;
    // The messages that were read and not told yet, from `first` on: `{ message, weight, socket }`,
    // and how much that is. `socket` is `{ kind, native, bytes }` if one came along.
    let unheard = [], first = 0, kept = 0;
    // What waits to be written, from `next` on: `{ bytes, callback }`.
    let queue = [], next = 0, waiting = 0;
    // A socket that goes to the other end, until that says that it has it, and what was sent after
    // it, which waits: `{ message, callback, guest, kind }`, the last for a socket.
    let going = null, behind = null;
    // Whether the channel ends once nothing waits any more.
    let isLeaving = false;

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
          // Sockets that came with no message that says so.
          if (!messages.isWithin) host.forgetArrived(reader);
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
        hearOwn(message, bytes.length);
        return true;
      }
      keep(message, bytes.length);
      return true;
    }
    function keep(message, length, socket) {
      const weight = length + EACH + (socket ? SOCKET : 0);
      kept += weight;
      unheard.push({ message, weight, socket });
      nextTick(tell);
    }
    // (Now, since sockets come in the order of their messages.)
    const arrived = (about) => host.arrived(reader, typeof about === "string" ? about : "");
    function hearOwn(message, length) {
      switch (message.cmd) {
        case "NODE_HANDLE": {
          const native = arrived(message.about);
          // Node wraps it once more when it sends it again.
          const { type: kind, msg, read: bytes } = message.type === "net.Native" && message.msg?.cmd === "NODE_HANDLE" ? message.msg : message;
          if (native === undefined || (kind !== "net.Socket" && kind !== "net.Server")) {
            if (native !== undefined) forget(native);
            write({ cmd: "NODE_HANDLE_NACK" });
            return;
          }
          write({ cmd: "NODE_HANDLE_ACK" });
          keep(msg, length, { kind, native, bytes: Buffer.from(typeof bytes === "string" ? bytes : "", "base64") });
          return;
        }
        case "NODE_HANDLE_ACK": return answered(true);
        case "NODE_HANDLE_NACK": return answered(false);
      }
      const native = message.brings === true ? arrived(message.text) : undefined;
      nextTick(() => {
        try {
          own.hear?.(message, native);
        } finally {
          if (native !== undefined) forget(native);
        }
        target.emit("internalMessage", message, undefined);
      });
    }
    // (Only if nobody has it by now.)
    const forget = (native) => natives.sockets().closeShared(native);
    // The socket or server that came with a message; `undefined` if it is over or not allowed.
    function open({ kind, native, bytes }) {
      try {
        return require("internal/sockets").takeIn(kind, native, bytes);
      } catch (error) {
        process.emitWarning(`A ${kind} that came with a message was closed: ${error.message}`);
        return undefined;
      } finally {
        forget(native);
      }
    }
    // Tells the next message, if somebody listens. Each has a turn, since a listener may throw.
    function tell() {
      if (first === unheard.length || target.listenerCount("message") === 0) return;
      const { message, weight, socket } = unheard[first];
      unheard[first++] = undefined;
      if (first === unheard.length) {
        unheard = [];
        first = 0;
      }
      kept -= weight;
      read();
      target.emit("message", message, socket && open(socket));
    }
    target.on("newListener", (name) => {
      if (name === "message" && isOpen) for (let i = first; i < unheard.length; i++) nextTick(tell);
    });

    // ---------- writing ----------
    const failed = (error, callback) => {
      if (callback) callback(error);
      else target.emit("error", error);
    };
    // Sends what a script sent, or `cluster`, after all that was sent before. Whether there is
    // room for more.
    function pass(item) {
      if (behind) {
        behind.push(item);
        // (So does Node.)
        return behind.length === 1;
      }
      if (!item.kind) return write(item.message, item.callback, item.guest);
      go(item);
      return true;
    }
    // Sends a socket, once it has no more to do here.
    function go(item) {
      behind ??= [];
      going = item;
      // The program goes on until it is there.
      own.hold(true);
      if (item.isReady) handOver();
    }
    function handOver() {
      const { message, kind, native, bytes, error, callback } = going;
      if (error) {
        nextTick(failed, error, callback);
        goOn();
        return;
      }
      const about = peer === undefined ? undefined : natives.sockets().described(native, peer);
      if (typeof about === "number") {
        nextTick(failed, systemError(about, "write"), callback);
        forget(native);
        goOn();
        return;
      }
      const whole = { cmd: "NODE_HANDLE", type: kind, msg: message };
      if (about !== undefined) whole.about = about;
      if (bytes.length > 0) whole.read = Buffer.concat(bytes).toString("base64");
      going.callback = undefined;
      write(whole, callback, native);
    }
    function answered(isThere) {
      if (!going?.native) return;
      if (!isThere) {
        going.tries = (going.tries ?? 0) + 1;
        if (going.tries <= TRIES) return void handOver();
        process.emitWarning("Handle did not reach the receiving process correctly", "SentHandleNotReceivedWarning");
      }
      forget(going.native);
      goOn();
    }
    function goOn() {
      own.hold(false);
      going = null;
      while (behind.length > 0) {
        const item = behind.shift();
        if (item.kind) return void go(item);
        write(item.message, item.callback, item.guest);
      }
      behind = null;
      if (isLeaving) close();
    }

    // Whether there is room for more. (`guest` is a socket that goes along.)
    function write(message, callback, guest) {
      let bytes = messages.write(message), isWaiting = true;
      if (next === queue.length) {
        const written = host.writeNow(writer, bytes, guest);
        if (written === bytes.length) {
          if (callback) nextTick(callback, null);
          return true;
        }
        if (written > 0) {
          bytes = bytes.subarray(written);
          guest = undefined;
        } else isWaiting = false;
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
      const unsent = [...queue.slice(next), ...(going ? [going] : []), ...(behind ?? [])];
      for (const { kind, native } of unsent) if (kind && native) forget(native);
      queue = [];
      next = 0;
      going = behind = null;
      target.connected = false;
      target.channel = null;
      nextTick(() => {
        // Nobody hears of these any more.
        for (let i = first; i < unheard.length; i++) if (unheard[i].socket) forget(unheard[i].socket.native);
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
      post: (message, callback, guest) => pass({ message, callback, guest }),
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
      if (!isOpen || isLeaving) {
        const error = fail(Error, "ERR_IPC_CHANNEL_CLOSED", "Channel closed");
        nextTick(failed, error, callback);
        return false;
      }
      if (message === undefined) throw fail(TypeError, "ERR_MISSING_ARGS", 'The "message" argument must be specified');
      if (!["string", "object", "number", "boolean"].includes(typeof message)) {
        throw invalidType("message", ["string", "object", "number", "boolean"], message);
      }
      const kind = handle == null ? null : require("internal/sockets").kindOf(handle);
      if (kind === null) return pass({ message, callback });
      if (handle.connecting) {
        nextTick(failed, notConnected(), callback);
        return true;
      }
      // (Before the socket goes: this throws if it cannot be written.)
      messages.write(message);
      const item = { message, callback, kind, isReady: false };
      const stays = Boolean(options?.keepOpen);
      require("internal/sockets").move(handle, { stays, takesBytes: peer !== undefined }, (error, native, bytes) => {
        if (!isOpen) {
          if (native !== undefined) forget(native);
          return;
        }
        Object.assign(item, { error, native, bytes, isReady: true });
        if (going === item) handOver();
      });
      return pass(item);
    };
    defineProperty(target.send, "name", { value: "" });
    target.connected = true;
    target.disconnect = function () {
      if (isOpen && !isLeaving) {
        // First all goes that was sent.
        if (behind === null) return void close();
        isLeaving = true;
        target.connected = false;
      } else target.emit("error", fail(Error, "ERR_IPC_DISCONNECTED", "IPC channel is already disconnected"));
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
