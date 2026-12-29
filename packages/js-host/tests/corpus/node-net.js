// `net` over the loopback, as far as its order is certain.
"use strict";
const net = require("node:net");
const { once } = require("node:events");
const { promisify } = require("node:util");
const print = (...all) => console.log(...all);
const code = (error) => `${error.name} ${error.code}: ${error.message}`.replace(/\d{4,5}\b/g, "PORT");
const caught = (what, act) => {
  try { print(what, act()); } catch (error) { print(what, code(error)); }
};
const listening = async (listener, options = {}) => {
  const server = net.createServer(options, listener);
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return [server, server.address().port];
};
// (`once` rejects when there is an error.)
const close = (emitter) => new Promise((resolve) => { emitter.once("close", resolve); });
const closed = (server) => new Promise((resolve) => { server.close(resolve); });
const all = async (stream) => {
  let text = "";
  for await (const piece of stream) text += piece;
  return text;
};

async function echo() {
  const seen = [];
  const [server, port] = await listening((socket) => {
    seen.push(`server: ${socket.remoteAddress} ${socket.remoteFamily} ${socket.localPort === port} ${socket.readyState} ${socket.server === server}`);
    socket.on("end", () => seen.push("server: end"));
    socket.on("close", (failed) => seen.push(`server: close ${failed} ${socket.bytesRead} ${socket.bytesWritten} ${socket.destroyed}`));
    socket.pipe(socket);
  });
  print("address", { ...server.address(), port: typeof port }, server.listening);
  const socket = net.connect(port, "127.0.0.1");
  print("opening", socket.connecting, socket.pending, socket.readyState, socket.remoteAddress, socket.address());
  for (const name of ["lookup", "connectionAttempt", "connect", "ready", "end", "finish", "close"]) {
    socket.on(name, (...args) => print("event", name, args.map((arg) => (arg === port ? "PORT" : arg))));
  }
  const over = close(socket);
  await once(socket, "connect");
  print("open", socket.connecting, socket.pending, socket.readyState, socket.remoteAddress, socket.remotePort === port, socket.remoteFamily, socket.localAddress);
  print("write", socket.write("häl"), socket.bytesWritten, socket.write(Buffer.from("lo")), socket.write("20", "hex"), socket.bytesWritten);
  socket.end("end");
  print("text", JSON.stringify(await all(socket)), socket.bytesRead, socket.bytesWritten);
  await over;
  print("after", socket.readyState, socket.remoteAddress, socket.address(), socket.pending);
  await closed(server);
  print("closed", server.listening, server.address());
  print(seen.join("\n"));
}

async function big() {
  const size = 5_000_000;
  const [server, port] = await listening((socket) => {
    const bytes = Buffer.alloc(size, "abcdefg");
    print("big write", socket.write(bytes));
    socket.once("drain", () => print("drain", socket.bytesWritten));
    socket.end("x");
  });
  const socket = net.connect({ port, host: "127.0.0.1" });
  let length = 0, sum = 0;
  for await (const piece of socket) {
    length += piece.length;
    sum = (sum + piece[0]) % 7;
  }
  print("read", length, socket.bytesRead);
  await closed(server);
}

async function halfOpen() {
  const [server, port] = await listening((socket) => {
    socket.resume();
    socket.on("end", () => {
      print("half open", socket.writable, socket.readyState);
      setTimeout(() => socket.end("late"), 10);
    });
  }, { allowHalfOpen: true });
  const socket = net.connect({ port, host: "127.0.0.1", allowHalfOpen: true });
  socket.end();
  print("half", await all(socket));
  await closed(server);
}

async function refusals() {
  const [server, port] = await listening();
  await closed(server);
  const socket = net.connect(port, "127.0.0.1");
  socket.on("connectionAttemptFailed", (address, p, family, error) => print("failed", address, p === port, family, error.code));
  socket.on("close", (failed) => print("close", failed));
  const over = close(socket);
  const [error] = await once(socket, "error");
  print(code(error), error.syscall, error.address, error.port === port, typeof error.errno);
  await over;

  const [other, taken] = await listening();
  const second = net.createServer();
  second.listen(taken, "127.0.0.1");
  const [used] = await once(second, "error");
  print(code(used), used.syscall, used.address, used.port === taken, second.listening);
  caught("twice", () => other.listen(0));
  await closed(other);
  await new Promise((resolve) => { other.close((error) => { print("not running", code(error)); resolve(); }); });
}

async function resets() {
  const [server, port] = await listening((socket) => {
    socket.on("error", (error) => print("server error", code(error), error.syscall));
    socket.on("close", (failed) => print("server close", failed));
    socket.write("x");
  });
  const socket = net.connect(port, "127.0.0.1");
  await once(socket, "data");
  print("reset", socket.resetAndDestroy() === socket, socket.destroyed);
  await closed(server);
  const none = new net.Socket();
  none.on("error", (error) => print("unconnected", code(error)));
  none.resetAndDestroy();
  await close(none);
}

async function timeouts() {
  const [server, port] = await listening((socket) => socket.resume());
  const socket = net.connect(port, "127.0.0.1");
  await once(socket, "connect");
  print("timeout", socket.timeout, socket.setTimeout(20, () => print("called")) === socket, socket.timeout);
  await once(socket, "timeout");
  print("still", socket.destroyed);
  socket.setTimeout(0);
  caught("bad timeout", () => socket.setTimeout(-1));
  caught("bad timeout", () => socket.setTimeout("x"));
  socket.end();
  socket.resume();
  await closed(server);
}

async function counts() {
  const sockets = [];
  const [server, port] = await listening((socket) => sockets.push(socket));
  server.maxConnections = 1;
  server.on("drop", (data) => print("drop", Object.keys(data).sort().join(), data.localPort === port));
  const first = net.connect(port, "127.0.0.1");
  await once(server, "connection");
  const second = net.connect(port, "127.0.0.1");
  second.on("error", () => {});
  await close(second);
  print("connections", await promisify(server.getConnections.bind(server))());
  let done = false;
  const closing = closed(server).then(() => { done = true; });
  await new Promise((resolve) => { setTimeout(resolve, 20); });
  print("waits for connections", done);
  first.destroy();
  sockets[0].resume();
  await closing;
  print("done", done);
}

async function reuse() {
  let count = 0;
  const [server, port] = await listening((socket) => socket.end(`${++count}`));
  const socket = new net.Socket();
  print("new", socket.pending, socket.connecting, socket.readyState, socket.address(), socket.bytesRead);
  for (let i = 0; i < 2; i++) {
    let text = "";
    const read = (piece) => { text += piece; };
    socket.on("data", read);
    print("again", socket.connect(port, "127.0.0.1", () => print("connected")) === socket);
    await close(socket);
    socket.off("data", read);
    print("text", text);
  }
  await closed(server);
}

async function early() {
  const [server, port] = await listening((socket) => socket.pipe(socket));
  const socket = net.createConnection({ port, host: "127.0.0.1" }, () => print("early connect"));
  socket.write("before ", () => print("early written"));
  socket.end("connected");
  print("early", await all(socket));
  const gone = net.connect(port, "127.0.0.1");
  gone.write("x", (error) => print("gone", code(error)));
  gone.destroy();
  gone.on("close", (failed) => print("gone close", failed));
  await close(gone);
  await closed(server);
}

async function writesAfterEnd() {
  const [server, port] = await listening((socket) => socket.end("bye"));
  const socket = net.connect(port, "127.0.0.1");
  socket.resume();
  await once(socket, "end");
  socket.on("error", (error) => print("after end", code(error)));
  socket.write("x", (error) => print("callback", code(error)));
  await close(socket);
  await closed(server);
}

async function names() {
  const [server, port] = await listening((socket) => socket.end("named"));
  const lookup = (host, options, callback) => {
    // (Its number differs between systems, and on Windows Node does not ask for it.)
    const isUsual = options.family === undefined && options.hints === (process.platform === "win32" ? 0 : require("dns").ADDRCONFIG);
    print("look up", host, { ...options, hints: isUsual ? "ADDRCONFIG" : options.hints });
    setTimeout(() => (options.all ? callback(null, [{ address: "127.0.0.1", family: 4 }]) : callback(null, "127.0.0.1", 4)), 1);
  };
  for (const more of [{}, { family: 4 }, { autoSelectFamily: false }]) {
    const socket = net.connect({ port, host: "some.name.invalid", lookup, ...more });
    socket.on("lookup", (...args) => print("lookup", args));
    print(await all(socket));
  }
  for (const answer of [[new Error("no")], [null, "nonsense", 4], [null, "127.0.0.1", 5]]) {
    const socket = net.connect({ port, host: "x.invalid", autoSelectFamily: false, lookup: (host, options, callback) => callback(...answer) });
    const [error] = await once(socket, "error");
    print("bad answer", code(error));
  }
  // A Mac has no 127.0.0.2, where nobody answers then. Its 0.0.0.0 is the machine itself, too.
  const other = process.platform === "darwin" ? "0.0.0.0" : "127.0.0.2";
  const two = net.connect({ port: 1, host: "two.invalid", lookup: (host, options, callback) => callback(null, [{ address: "127.0.0.1", family: 4 }, { address: other, family: 4 }]) });
  const [error] = await once(two, "error");
  print("both", error.name, error.code, JSON.stringify(error.message), error.errors.map((e) => e.message.replace(other, "127.0.0.2")), two.autoSelectFamilyAttemptedAddresses.map((one) => one.replace(other, "127.0.0.2")));
  await closed(server);
}

async function signals() {
  const stop = new AbortController();
  const server = net.createServer().listen({ port: 0, host: "127.0.0.1", signal: stop.signal });
  await once(server, "listening");
  stop.abort();
  await close(server);
  print("stopped", server.listening);
  const [other, port] = await listening();
  const calls = new AbortController();
  const socket = net.connect({ port, host: "127.0.0.1", signal: calls.signal });
  await once(socket, "connect");
  calls.abort();
  const [error] = await once(socket, "error");
  print(code(error));
  await other[Symbol.asyncDispose]();
  print("disposed", other.listening);
}

async function paused() {
  const [server, port] = await listening((socket) => {
    print("paused", socket.isPaused(), socket.bytesRead);
    socket.on("data", (piece) => {
      print("resumed", String(piece));
      socket.end();
    });
    setTimeout(() => socket.resume(), 10);
  }, { pauseOnConnect: true });
  const socket = net.connect(port, "127.0.0.1");
  socket.write("wait");
  socket.resume();
  await close(socket);
  await closed(server);
}

function checks() {
  const server = net.createServer();
  caught("port", () => server.listen(65536));
  caught("port", () => server.listen(-1));
  caught("port", () => server.listen({ port: "x" }));
  caught("options", () => server.listen({}));
  caught("options", () => server.listen({ host: "127.0.0.1" }));
  caught("options", () => server.listen(true));
  caught("connect", () => net.connect());
  caught("connect", () => net.connect({}));
  caught("connect", () => net.connect(70000));
  caught("connect", () => net.connect({ port: {} }));
  caught("connect", () => net.connect({ port: 1, family: 4, lookup: 5 }));
  caught("connect", () => net.connect({ port: 1, autoSelectFamily: 1 }));
  caught("socket", () => new net.Socket({ objectMode: true }));
  caught("socket", () => new net.Socket({ keepAliveInitialDelay: "x" }));
  caught("server", () => net.createServer(5));
  print("server", server.listening, server.address(), server.maxConnections, server.close() === server);
  print("normalize", net._normalizeArgs([80, "host", 5, print]).slice(0, 2), net._normalizeArgs(["80"])[0], net._normalizeArgs([])[0]);
}

(async () => {
  for (const part of [checks, echo, big, halfOpen, refusals, resets, timeouts, counts, reuse, early, writesAfterEnd, names, signals, paused]) {
    print(`-- ${part.name}`);
    await part();
  }
})();
