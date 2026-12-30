// Node's `child_process`: programs that scripts start.
(function (natives, require, process) {
  "use strict";
  const { fail, invalidType, invalidValue, outOfRange, wantString, wantFunction, wantBoolean, wantOneOf, wantSignal, aborted } = require("internal/errors");
  const { unavailable, inherit } = require("internal/stand-ins");
  const { errors, os: { signals } } = require("internal/system");
  const { _errnoException: systemError } = require("util");
  const EventEmitter = require("events");
  const net = require("net");
  const { setTimeout, clearTimeout, setImmediate } = require("timers");
  const { nextTick } = process;
  const { isArray } = Array;
  const { defineProperty } = Object;
  const isWindows = process.platform === "win32";
  const { connect } = require("internal/channel");
  const host = natives.children();
  const { later } = host;

  if (process.permission?.has("child")) {
    process.emitWarning("Programs that a restricted run may start are not restricted themselves, except for bmux js and Node: --allow-child-process opens everything to them.", "SecurityWarning");
  }

  const MAX_BUFFER = 1024 * 1024;
  // What the host takes for a stream that leads to the script, or nowhere.
  const HERE = -1, NOWHERE = -2;
  // What it does not take: it makes the channel by itself.
  const CHANNEL = "ipc";
  const numberOf = (code) => [...errors.keys()].find((number) => errors.get(number)[0] === code);
  const codeOf = (number) => errors.get(number)?.[0];
  const nameOf = (signal) => Object.keys(signals).find((name) => signals[name] === signal) ?? null;

  // ---------- arguments ----------
  function wantClean(value, name) {
    if (typeof value === "string" && value.includes("\0")) throw invalidValue(name, value, "must be a string without null bytes");
  }

  function signalOf(signal) {
    if (typeof signal === "number" && nameOf(signal) !== null) return signal;
    const number = typeof signal === "string" ? signals[signal.toUpperCase()] : undefined;
    if (number === undefined) throw fail(TypeError, "ERR_UNKNOWN_SIGNAL", `Unknown signal: ${signal}`);
    return number;
  }

  function wantTime(timeout) {
    if (timeout != null && !(Number.isInteger(timeout) && timeout >= 0)) throw outOfRange("timeout", "an unsigned integer", timeout);
  }
  function wantSize(maxBuffer) {
    if (maxBuffer != null && !(typeof maxBuffer === "number" && maxBuffer >= 0)) throw outOfRange("options.maxBuffer", "a positive number", maxBuffer);
  }

  function pathOf(value, name) {
    if (value instanceof URL) return require("url").fileURLToPath(value);
    if (ArrayBuffer.isView(value)) return Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString();
    if (typeof value !== "string") throw invalidType(name, ["string", "Buffer", "URL"], value);
    wantClean(value, name);
    return value;
  }

  // The variables as `NAME=value`.
  function pairsOf(env) {
    const names = [];
    // As for Node, those of prototypes, too.
    for (const name in env) names.push(name); // eslint-disable-line guard-for-in
    const seen = new Set();
    const pairs = [];
    for (const name of isWindows ? names.sort() : names) {
      if (isWindows) {
        const key = name.toUpperCase();
        if (seen.has(key)) continue;
        seen.add(key);
      }
      const value = env[name];
      if (value === undefined) continue;
      wantClean(name, `options.env['${name}']`);
      wantClean(`${value}`, `options.env['${name}']`);
      pairs.push(`${name}=${value}`);
    }
    return pairs;
  }

  // As in Node, scripts that a restricted run starts are restricted, too, unless the caller says how.
  // (Node 24 ends when it finds options there that it does not know. So those have a variable of
  // their own.)
  const OPTIONS = "NODE_OPTIONS", MORE = "BMUX_JS_OPTIONS";
  function restricted(env, args) {
    const restrictions = natives.restrictions();
    if (restrictions === undefined || args.includes("--permission") || `${env[OPTIONS] ?? ""}`.includes("--permission")) return env;
    const all = { __proto__: env };
    all[OPTIONS] = env[OPTIONS] ? `${env[OPTIONS]} ${restrictions[0]}` : restrictions[0];
    all[MORE] = restrictions[1];
    return all;
  }

  let isWarned = false;
  // What `spawn(file, args, options)` starts.
  function normalize(file, args, options) {
    wantString(file, "file");
    wantClean(file, "file");
    if (file.length === 0) throw invalidValue("file", file, "cannot be empty");
    if (isArray(args)) args = args.slice();
    else if (args == null) args = [];
    else if (typeof args !== "object") throw invalidType("args", "object", args);
    else [args, options] = [[], args];
    args.forEach((arg, i) => wantClean(arg, `args[${i}]`));
    if (options === undefined) options = {};
    else if (options === null || typeof options !== "object" || isArray(options)) throw invalidType("options", "object", options);
    let { cwd, windowsVerbatimArguments } = options;
    const { shell } = options;
    if (cwd != null) cwd = pathOf(cwd, "options.cwd");
    if (options.detached != null) wantBoolean(options.detached, "options.detached");
    for (const name of ["uid", "gid"]) {
      const id = options[name];
      if (id != null && id !== (id | 0)) throw invalidType(`options.${name}`, "int32", id);
    }
    if (shell != null && typeof shell !== "boolean" && typeof shell !== "string") throw invalidType("options.shell", ["boolean", "string"], shell);
    if (options.argv0 != null) {
      wantString(options.argv0, "options.argv0");
      wantClean(options.argv0, "options.argv0");
    }
    for (const name of ["windowsHide", "windowsVerbatimArguments"]) {
      if (options[name] != null) wantBoolean(options[name], `options.${name}`);
    }
    if (shell) {
      wantClean(shell, "options.shell");
      if (args.length > 0 && !isWarned) {
        isWarned = true;
        process.emitWarning("Passing args to a child process with shell option true can lead to security vulnerabilities, as the arguments are not escaped, only concatenated.", "DeprecationWarning", "DEP0190");
      }
      const command = [file, ...args].join(" ");
      if (isWindows) {
        file = typeof shell === "string" ? shell : process.env.comspec || "cmd.exe";
        const isUsual = /^(?:.*\\)?cmd(?:\.exe)?$/i.test(file);
        args = isUsual ? ["/d", "/s", "/c", `"${command}"`] : ["-c", command];
        windowsVerbatimArguments = isUsual || windowsVerbatimArguments;
      } else {
        file = typeof shell === "string" ? shell : process.platform === "android" ? "/system/bin/sh" : "/bin/sh";
        args = ["-c", command];
      }
    }
    args.unshift(typeof options.argv0 === "string" ? options.argv0 : file);
    return {
      __proto__: null, ...options, args, cwd, detached: Boolean(options.detached), envPairs: pairsOf(restricted(options.env || process.env, args)),
      file, windowsHide: Boolean(options.windowsHide), windowsVerbatimArguments: Boolean(windowsVerbatimArguments),
    };
  }

  // Where the streams of a program lead, a number for each.
  function streamsOf(stdio, sync) {
    if (typeof stdio === "string") {
      if (!["pipe", "overlapped", "ignore", "inherit"].includes(stdio)) throw invalidValue("stdio", stdio);
      stdio = stdio === "inherit" ? [0, 1, 2] : [stdio, stdio, stdio];
    } else if (!isArray(stdio)) throw invalidValue("stdio", stdio);
    stdio = stdio.slice();
    while (stdio.length < 3) stdio.push(undefined);
    let hasChannel = false;
    return stdio.map((one, i) => {
      one ??= i < 3 ? "pipe" : "ignore";
      let to;
      if (one === "pipe" || one === "overlapped" || (typeof one === "number" && one < 0)) to = HERE;
      else if (one === "ignore") to = NOWHERE;
      else if (one === "ipc") {
        if (sync) throw fail(Error, "ERR_IPC_SYNC_FORK", "IPC cannot be used with synchronous forks");
        if (hasChannel) throw fail(Error, "ERR_IPC_ONE_PIPE", "Child process can have only one IPC pipe");
        hasChannel = true;
        return CHANNEL;
      } else if (one === "inherit") to = i;
      else if (typeof one === "number") to = one;
      else if (typeof one?.fd === "number" && one.fd >= 0) to = one.fd;
      else if (one instanceof net.Socket) throw unavailable("child_process.spawn", " with a socket as stdio");
      else if ((typeof one === "string" || ArrayBuffer.isView(one)) && !sync) {
        throw fail(TypeError, "ERR_INVALID_SYNC_FORK_INPUT", `Asynchronous forks do not support Buffer, TypedArray, DataView or string input: ${natives.inspect(one)}`);
      } else throw invalidValue("stdio", one);
      if (i > 2 && to !== NOWHERE) throw unavailable("child_process.spawn", " with more than three streams");
      return to;
    });
  }

  // The arguments of the host for what to start.
  const joined = (texts) => texts.map((text) => `${text}\0`).join("");
  function planOf({ file, args, envPairs, cwd, detached, windowsHide, windowsVerbatimArguments, uid, gid, serialization }, streams) {
    if (isWindows) {
      if (uid != null || gid != null) throw systemError(numberOf("ENOTSUP"), "spawn");
      // Those are for `cmd.exe`, which reads arguments its own way.
      if (/\.(?:bat|cmd)[ .]*$/i.test(file)) throw systemError(numberOf("EINVAL"), "spawn");
    }
    const [name = file, ...rest] = args;
    const command = natives.commandOf(file);
    if (command) rest.unshift(command);
    const how = (detached ? 1 : 0) | (windowsHide ? 2 : 0) | (windowsVerbatimArguments ? 4 : 0);
    return [file, `${name}`, joined(rest), joined(isArray(envPairs) ? envPairs : pairsOf(process.env)), cwd ?? "", how, uid ?? undefined, gid ?? undefined, joined(streams.slice(0, 3).map((to) => (to === CHANNEL ? NOWHERE : to))), streams.includes(CHANNEL) ? serialization || "json" : ""];
  }

  // The restriction of the run does not know what was to be started.
  function asked(name, file, ...args) {
    try {
      return host[name](...args);
    } catch (error) {
      if (error?.code === "ERR_ACCESS_DENIED") error.resource = file;
      throw error;
    }
  }

  // Why a program could not be started.
  function startError(number, syscall, file, args) {
    const error = systemError(number, file ? `${syscall} ${file}` : syscall);
    if (file === "node" && codeOf(number) === "ENOENT") {
      error.message += ": Node is not in PATH, and bmux js does not stand in for it";
    }
    if (file) error.path = file;
    error.spawnargs = args;
    return error;
  }

  // ---------- pipes ----------
  // The script's end of a pipe, which is a socket for Node.
  const Pipe = class Socket extends net.Socket {
    #work = new Set();
    #keeps = true;
    #read = 0;
    #written = 0;
    #isReading = false;

    constructor(native, readable) {
      super({ readable, writable: !readable });
      this._handle = { native };
      if (readable && native) this.read(0);
    }
    // Calls `then` with what came of it, unless this was closed meanwhile.
    #begin(name, then, ...rest) {
      const handle = this._handle;
      const work = later[name]((error, result) => {
        this.#work.delete(work);
        if (this._handle !== handle) return;
        this._unrefTimer();
        then(typeof result === "number" ? systemError(result, name) : error, result);
      }, handle.native, ...rest);
      this.#work.add(work);
      if (!this.#keeps) host.keep(work, false);
    }
    #keep(keeps) {
      this.#keeps = keeps;
      for (const work of this.#work) host.keep(work, keeps);
      return this;
    }
    _read() {
      if (!this._handle?.native || this.#isReading) return;
      this.#isReading = true;
      this.#begin("read", (error, piece) => {
        this.#isReading = false;
        if (error) this.destroy(error);
        else if (piece === null) {
          this.push(null);
          this.read(0);
        } else {
          this.#read += piece.length;
          this.push(Buffer.from(piece.buffer, piece.byteOffset, piece.length));
        }
      });
    }
    _write(chunk, encoding, callback) {
      if (!this._handle?.native) {
        callback(fail(Error, "ERR_SOCKET_CLOSED", "Socket is closed"));
        return;
      }
      this._unrefTimer();
      const written = host.writeNow(this._handle.native, chunk);
      if (written === chunk.length) {
        this.#written += written;
        callback();
        return;
      }
      this.#begin("write", (error) => {
        if (!error) this.#written += chunk.length;
        callback(error);
      }, written ? chunk.subarray(written) : chunk);
    }
    _final(callback) { callback(); }
    _destroy(error, callback) {
      if (this._handle) {
        this._hadError = Boolean(error);
        host.close(this._handle.native);
        this._handle = null;
        for (const work of this.#work) host.keep(work, false);
      }
      setImmediate(() => { this.emit("close", Boolean(error)); });
      callback(error);
    }
    ref() { return this.#keep(true); }
    unref() { return this.#keep(false); }
    setNoDelay() { return this; }
    setKeepAlive() { return this; }
    address() { return {}; }
    connect() { throw unavailable("net.Socket.connect", " of a pipe to a program"); }
    resetAndDestroy() { return this.destroy(); }
    get pending() { return !this._handle; }
    get bufferSize() { return this._handle ? this.writableLength : undefined; }
    get bytesRead() { return this.#read; }
    get bytesWritten() { return this.#written + this.writableLength; }
    get _bytesDispatched() { return this.#written; }
    get localAddress() { return undefined; }
    get localPort() { return undefined; }
    get localFamily() { return undefined; }
    get remoteAddress() { return undefined; }
    get remotePort() { return undefined; }
    get remoteFamily() { return undefined; }
    _onTimeout() { if (!this.destroyed) super._onTimeout(); }
  };

  // The end of a pipe to what did not start.
  function lost(readable) {
    const pipe = new Pipe(null, readable);
    nextTick(() => pipe.destroy());
    return pipe;
  }

  // ---------- ChildProcess ----------
  // Programs that run: of one that nobody holds is heard, too.
  const running = new Set();
  // For these, starting fails later and not at once.
  const LATE = ["EACCES", "EAGAIN", "EMFILE", "ENFILE", "ENOENT"];

  function ChildProcess() {
    EventEmitter.call(this);
    this._closesNeeded = 1;
    this._closesGot = 0;
    this.connected = false;
    this.signalCode = null;
    this.exitCode = null;
    this.killed = false;
    this.spawnfile = null;
    this._handle = null;
  }
  inherit(ChildProcess, EventEmitter);

  function closed(child) {
    child._closesGot++;
    if (child._closesGot === child._closesNeeded) child.emit("close", child.exitCode, child.signalCode);
  }

  function ended(child, code, signal, channel) {
    if (signal) child.signalCode = signal;
    else child.exitCode = code;
    child.stdin?.destroy();
    child._handle = null;
    running.delete(child);
    if (code < 0) child.emit("error", startError(code, "spawn", child.spawnfile, child.spawnargs.slice(1)));
    else child.emit("exit", child.exitCode, child.signalCode);
    // What nobody reads is thrown away, so that there is an end.
    nextTick(() => {
      for (const stream of child.stdio ?? []) if (stream?.readable) stream.resume();
    });
    channel?.close();
    closed(child);
  }

  Object.assign(ChildProcess.prototype, {
    spawn(options) {
      if (options === null || typeof options !== "object") throw invalidType("options", "object", options);
      wantOneOf(options.serialization, "options.serialization", [undefined, "json", "advanced"]);
      const streams = streamsOf(options.stdio || "pipe", false);
      const hasChannel = streams.includes(CHANNEL);
      wantString(options.file, "options.file");
      // Node's channels are something else there.
      if (hasChannel && isWindows && !natives.isOwn(options.file)) throw unavailable("child_process.fork", " of other programs than bmux js on Windows");
      const { args } = options;
      if (args != null && !isArray(args)) throw invalidType("options.args", "Array", args);
      this.spawnfile = options.file;
      this.spawnargs = args ?? [];
      let channel = null;
      const started = asked("spawn", options.file, (error, end) => {
        // That nobody knows how it ended has no other name.
        const [code, signal] = error || typeof end === "number" ? [null, null] : end;
        const tell = () => ended(this, code, signal === null ? null : nameOf(signal));
        // First, what it said before.
        if (channel) channel.finish(tell);
        else tell();
      }, ...planOf({ ...options, args: this.spawnargs }, streams));
      const failed = typeof started === "number" ? started : 0;
      if (failed && !LATE.includes(codeOf(failed))) throw systemError(failed, "spawn");
      const [native, pid, work, in_, out, err, ends] = failed ? [null] : started;
      const pipes = [in_, out, err];
      if (failed) nextTick(() => ended(this, failed, null, channel));
      else {
        this._handle = { native, work };
        running.add(this);
        nextTick(() => { this.emit("spawn"); });
      }
      this.pid = pid;
      this.stdio = streams.map((to, i) => {
        if (to !== HERE) return null;
        if (failed) return lost(i > 0);
        const pipe = new Pipe(pipes[i], i > 0);
        if (i > 0) {
          this._closesNeeded++;
          pipe.on("close", () => closed(this));
        }
        return pipe;
      });
      [this.stdin, this.stdout, this.stderr] = this.stdio;
      if (hasChannel) {
        if (failed) channel = connect(this, [], true);
        else {
          this._closesNeeded++;
          const peer = natives.isOwn(options.file) ? pid : undefined;
          channel = connect(this, [...ends.slice(0, 3), peer], true, () => closed(this));
        }
      }
      return failed;
    },
    kill(signal) {
      const number = signal === 0 ? 0 : signalOf(signal === undefined ? "SIGTERM" : signal);
      if (!this._handle) return false;
      const failed = host.kill(this._handle.native, number);
      if (failed === 0) {
        this.killed = true;
        return true;
      }
      const code = codeOf(failed);
      if (code === "EINVAL" || code === "ENOSYS") throw systemError(failed, "kill");
      if (code !== "ESRCH") this.emit("error", systemError(failed, "kill"));
      return false;
    },
    ref() { if (this._handle) host.keep(this._handle.work, true); },
    unref() { if (this._handle) host.keep(this._handle.work, false); },
  });
  defineProperty(ChildProcess.prototype, Symbol.dispose, { value() { if (!this.killed) this.kill(); }, writable: true, configurable: true });

  // ---------- spawn, exec, execFile ----------
  function stop(child, signal) {
    if (!child._handle) return;
    try {
      child.kill(signal);
    } catch (error) {
      child.emit("error", error);
    }
  }

  function spawn(file, args, options) {
    options = normalize(file, args, options);
    const { timeout, signal } = options;
    wantTime(timeout);
    if (signal !== undefined) wantSignal(signal, "options.signal");
    const killSignal = options.killSignal == null ? undefined : signalOf(options.killSignal);
    const child = new ChildProcess();
    child.spawn(options);
    if (timeout > 0) {
      const timer = setTimeout(() => stop(child, killSignal), timeout);
      child.once("exit", () => clearTimeout(timer));
    }
    if (signal) {
      const onAbort = () => {
        if (!child._handle) return;
        stop(child, killSignal);
        child.emit("error", aborted(signal));
      };
      if (signal.aborted) nextTick(onAbort);
      else {
        const { [Symbol.dispose]: remove } = EventEmitter.addAbortListener(signal, onAbort);
        child.once("exit", () => remove());
      }
    }
    return child;
  }

  function execFile(file, args, options, callback) {
    if (typeof args === "function") [args, options, callback] = [null, null, args];
    else if (args != null && typeof args !== "object") throw invalidType("args", "object", args);
    else if (args != null && !isArray(args)) [args, options, callback] = [null, args, options];
    if (typeof options === "function") [options, callback] = [null, options];
    else if (options != null && (typeof options !== "object" || isArray(options))) throw invalidType("options", "object", options);
    if (callback != null) wantFunction(callback, "callback");
    args ??= [];
    options = { encoding: "utf8", timeout: 0, maxBuffer: MAX_BUFFER, killSignal: "SIGTERM", ...options };
    wantTime(options.timeout);
    wantSize(options.maxBuffer);
    const killSignal = options.killSignal == null ? undefined : signalOf(options.killSignal);
    const { cwd, env, gid, shell, signal, uid, windowsHide, windowsVerbatimArguments, encoding, maxBuffer, timeout } = options;
    const child = spawn(file, args, { cwd, env, gid, shell, signal, uid, windowsHide: Boolean(windowsHide), windowsVerbatimArguments: Boolean(windowsVerbatimArguments) });

    const isText = Boolean(encoding) && encoding !== "buffer" && Buffer.isEncoding(encoding);
    const command = [file, ...args].join(" ");
    const kept = [[], []];
    let problem = null, isStopped = false, isOver = false, timer = null;

    function finish(code, signalCode) {
      if (isOver) return;
      isOver = true;
      clearTimeout(timer);
      if (!callback) return;
      const outputs = kept.map((pieces, i) => (isText || child.stdio?.[i + 1]?.readableEncoding ? pieces.join("") : Buffer.concat(pieces)));
      if (!problem && code === 0 && signalCode === null) {
        callback(null, ...outputs);
        return;
      }
      problem ??= Object.assign(new Error(`Command failed: ${command}\n${outputs[1]}`), {
        code: code < 0 ? codeOf(code) : code, killed: child.killed || isStopped, signal: signalCode,
      });
      problem.cmd = command;
      callback(problem, ...outputs);
    }
    function closePipes() {
      child.stdout?.destroy();
      child.stderr?.destroy();
    }
    function end() {
      closePipes();
      isStopped = true;
      try {
        child.kill(killSignal);
      } catch (error) {
        problem ??= error;
        finish();
      }
    }
    if (timeout > 0) timer = setTimeout(end, timeout);
    ["stdout", "stderr"].forEach((name, at) => {
      const stream = child[name];
      if (!stream) return;
      if (isText) stream.setEncoding(encoding);
      let size = 0;
      stream.on("data", (piece) => {
        const length = typeof piece === "string" ? Buffer.byteLength(piece, stream.readableEncoding) : piece.length;
        const left = maxBuffer - size;
        size += length;
        if (size <= maxBuffer) {
          kept[at].push(piece);
          return;
        }
        kept[at].push(piece.slice(0, left));
        problem = fail(RangeError, "ERR_CHILD_PROCESS_STDIO_MAXBUFFER", `${name} maxBuffer length exceeded`);
        end();
      });
    });
    child.addListener("close", finish);
    child.addListener("error", (error) => {
      problem = error;
      closePipes();
      finish();
    });
    return child;
  }

  // `[command, options, callback]`
  function forShell(command, options, callback) {
    wantString(command, "command");
    wantClean(command, "command");
    if (typeof options === "function") [options, callback] = [undefined, options];
    options = { ...options };
    if (typeof options.shell !== "string") options.shell = true;
    return [command, options, callback];
  }
  function exec(command, options, callback) {
    return execFile(...forShell(command, options, callback));
  }

  // For `util.promisify`.
  for (const start of [exec, execFile]) {
    const promised = (...args) => {
      const { promise, resolve, reject } = Promise.withResolvers();
      promise.child = start(...args, (error, stdout, stderr) => {
        if (error === null) resolve({ stdout, stderr });
        else reject(Object.assign(error, { stdout, stderr }));
      });
      return promise;
    };
    defineProperty(promised, "name", { value: start.name });
    defineProperty(start, Symbol.for("nodejs.util.promisify.custom"), { value: promised });
  }

  // ---------- spawnSync, execSync, execFileSync ----------
  function spawnSync(file, args, options) {
    options = { maxBuffer: MAX_BUFFER, ...normalize(file, args, options) };
    wantTime(options.timeout);
    wantSize(options.maxBuffer);
    const killSignal = options.killSignal == null ? 0 : signalOf(options.killSignal);
    const streams = streamsOf(options.stdio || "pipe", true);
    const { encoding } = options;
    let { input } = options;
    if (input) {
      if (typeof input === "string") input = Buffer.from(input, Buffer.isEncoding(encoding) ? encoding : "utf8");
      else if (!ArrayBuffer.isView(input)) throw invalidType("options.stdio[0]", ["string", "Buffer", "TypedArray", "DataView"], input);
      // (As for Node, it goes nowhere if `stdio` leads elsewhere.)
      input = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    }
    const result = asked("finish", options.file, ...planOf(options, streams), input || undefined, options.timeout ?? 0, options.maxBuffer ?? Infinity, killSignal || signals.SIGTERM);
    const failure = (number) => startError(number, "spawnSync", options.file, options.args.slice(1));
    if (typeof result === "number") return { error: failure(result), status: null, signal: null, output: null, pid: 0, stdout: undefined, stderr: undefined };
    const [pid, [status, signal], out, err, broken] = result;
    const shown = (all) => {
      if (all === null) return null;
      const buffer = Buffer.from(all.buffer, all.byteOffset, all.byteLength);
      return encoding && encoding !== "buffer" ? buffer.toString(encoding) : buffer;
    };
    const output = [null, shown(out), shown(err), ...streams.slice(3).map(() => null)];
    const all = { status, signal: signal === null ? null : nameOf(signal), output, pid, stdout: output[1], stderr: output[2] };
    return broken ? { error: failure(numberOf(broken)), ...all } : all;
  }

  // What the other two make of a result.
  function outputOf(result, options, command) {
    // What the program says goes on to the user, unless the script says where.
    if (!options?.stdio && result.stderr) process.stderr.write(result.stderr);
    let { error } = result;
    if (!error) {
      if (result.status === 0) return result.stdout;
      error = new Error(`Command failed: ${command}${result.stderr?.length > 0 ? `\n${result.stderr}` : ""}`);
    }
    throw Object.assign(error, result);
  }
  function execFileSync(file, args, options) {
    if (args != null && typeof args === "object" && !isArray(args)) [args, options] = [undefined, args];
    return outputOf(spawnSync(file, args, options), options, [options?.argv0 ?? file, ...(args ?? [])].join(" "));
  }
  function execSync(command, options) {
    [command, options] = forShell(command, options);
    return outputOf(spawnSync(command, options), options, command);
  }

  // ---------- fork ----------
  // The options of this program for one that it starts. Code from the command line is none.
  function ownOptions() {
    const { execArgv, _eval: code } = process;
    if (code == null || !isArray(execArgv)) return execArgv;
    const at = execArgv.findLastIndex((one) => `${one}`.endsWith(code));
    if (at < 0) return execArgv;
    // It is with the option (`--eval=1`) or after it.
    return execArgv.toSpliced(...(at > 0 && execArgv[at] === code ? [at - 1, 2] : [at, 1]));
  }
  function fork(modulePath, args = [], options) {
    modulePath = pathOf(modulePath, "modulePath");
    if (args != null && typeof args === "object" && !isArray(args)) [args, options] = [undefined, args];
    if (args != null && !isArray(args)) throw invalidType("args", "Array", args);
    if (options != null && (typeof options !== "object" || isArray(options))) throw invalidType("options", "object", options);
    options = { __proto__: null, ...options, shell: false };
    options.execPath ||= process.execPath;
    // Another program has other options.
    const execArgv = options.execArgv || (options.execPath === process.execPath ? ownOptions() : []);
    if (!isArray(execArgv)) throw invalidType("options.execArgv", "Array", execArgv);
    const { stdio, silent } = options;
    if (!isArray(stdio)) {
      const one = typeof stdio === "string" ? stdio : silent ? "pipe" : "inherit";
      if (!["pipe", "overlapped", "ignore", "inherit"].includes(one)) throw invalidValue("stdio", one);
      options.stdio = [...(one === "inherit" ? [0, 1, 2] : [one, one, one]), "ipc"];
    } else if (!stdio.includes("ipc")) {
      throw fail(Error, "ERR_CHILD_PROCESS_IPC_REQUIRED", "Forked processes must have an IPC channel, missing value 'ipc' in options.stdio");
    }
    return spawn(options.execPath, [...execArgv, modulePath, ...(args ?? [])], options);
  }

  return { ChildProcess, exec, execFile, execFileSync, execSync, fork, spawn, spawnSync };
})
