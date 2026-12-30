// The class and what a connection does; `class.out` is what Node 24 prints.
import http from "node:http";
import * as module from "node:http";
import { inspect } from "node:util";
import { asked, port, server, url } from "./server.mjs";
const shown = (value) => inspect(value).replaceAll(port, "PORT").replaceAll(/timeStamp: [\d.]+/g, "timeStamp");
const attempt = (name, run) => {
  try {
    console.log(name, "=>", shown(run()));
  } catch (error) {
    console.log(name, "!!", error.constructor.name, error.name, error.code, error.message);
  }
};
const properties = (object) => console.log(Object.entries(Object.getOwnPropertyDescriptors(object)).map(([key, one]) => [key, one.enumerable, one.writable, one.configurable, !!one.get, !!one.set].join()).sort().join("\n"));

console.log(WebSocket.length, WebSocket.name, WebSocket.prototype[Symbol.toStringTag], typeof CloseEvent, typeof ErrorEvent, typeof EventSource);
for (const name of ["WebSocket", "CloseEvent"]) {
  const { enumerable, writable, configurable } = Object.getOwnPropertyDescriptor(globalThis, name);
  console.log(name, enumerable, writable, configurable);
}
for (const name of ["WebSocket", "CloseEvent", "MessageEvent"]) {
  const { enumerable, configurable, get, set } = Object.getOwnPropertyDescriptor(http, name);
  console.log(name, enumerable, configurable, typeof get, typeof set, http[name] === globalThis[name], module[name] === http[name]);
}
properties(WebSocket);
properties(WebSocket.prototype);
attempt("none", () => new WebSocket());
for (const wrong of ["x", "ftp://x", "ws://x/#a", "ws://x/#"]) attempt(wrong, () => new WebSocket(wrong));
for (const protocols of ["", "a b", ["a", "a"], ["a", "A"], [1], "a,b", null, 5]) {
  attempt(`protocols ${inspect(protocols)}`, () => {
    const socket = new WebSocket(`${url}/echo`, protocols);
    socket.onerror = () => {};
    socket.close();
    return socket.readyState;
  });
}
await new Promise((done) => {
  const socket = new WebSocket(`${url}/options`, { protocols: ["x", "y"], headers: { "x-a": "1", "sec-fetch-mode": "own" } });
  socket.onopen = () => { console.log(socket.protocol); socket.close(); };
  socket.onclose = done;
});
await new Promise((done) => {
  const socket = new WebSocket(`${url.replace("ws", "http")}/a?b c`);
  attempt("new", () => [socket.url, socket.extensions, socket.protocol, socket.bufferedAmount, socket.binaryType, socket.readyState, socket.onopen, socket.onclose]);
  socket.onopen = () => socket.close();
  socket.onclose = done;
});

const socket = new WebSocket(`${url}/echo`);
attempt("send early", () => socket.send("a"));
attempt("send nothing", () => socket.send());
attempt("send a symbol", () => socket.send(Symbol("a")));
for (const args of [[999], [1001], [3000.5, "x".repeat(124)], [3000, "é".repeat(62)], ["x"], [1000, Symbol("a")], [5000], [NaN], [null]]) attempt(`close ${shown(args[0])}`, () => socket.close(...args));
for (const type of ["x", "arraybuffer", "Blob"]) attempt(type, () => { socket.binaryType = type; return socket.binaryType; });
attempt("handlers", () => {
  socket.onopen = 5;
  const before = socket.onopen;
  socket.onopen = {};
  return [before, socket.onopen];
});
attempt("shown", () => socket);
await new Promise((done) => socket.addEventListener("open", (event) => { console.log(shown(event), event.isTrusted); done(); }));

socket.binaryType = "arraybuffer";
const next = () => new Promise((done) => socket.addEventListener("message", done, { once: true }));
const bytes = new Uint8Array([9, 1, 2, 9]);
const values = ["héé\ud800", bytes, bytes.subarray(1, 3), bytes.buffer, new DataView(new ArrayBuffer(2)), new Blob(["blob"]), 5, null, undefined, {}, "", new Uint8Array(0), "x".repeat(70_000), "x".repeat(200)];
for (const value of values) {
  const got = next();
  socket.send(value);
  const waits = socket.bufferedAmount;
  const event = await got;
  const { data } = event;
  console.log(waits, typeof data === "string" ? `${data.slice(0, 20)} ${data.length}` : data, shown(event.origin), event.lastEventId, event.source, event.ports, event.isTrusted, socket.bufferedAmount);
}
socket.binaryType = "blob";
const got = next();
socket.send(bytes);
// What is sent is what it was.
bytes.fill(0);
const { data } = await got;
console.log(data, new Uint8Array(await data.arrayBuffer()));

const over = new Promise((done) => socket.addEventListener("close", (event) => {
  console.log(shown(event), event.code, event.reason, event.wasClean, event instanceof CloseEvent, socket.readyState);
  attempt("send late", () => socket.send("abc"));
  attempt("close late", () => socket.close());
  console.log(socket.bufferedAmount);
  done();
}));
socket.close(3001, "bye");
attempt("closing", () => [socket.readyState, socket.send("abc"), socket.bufferedAmount]);
await over;

console.log(new CloseEvent("a").code, Object.prototype.toString.call(new CloseEvent("a")));
const { code, reason, wasClean, bubbles } = new CloseEvent("close", { code: 5, reason: "r", wasClean: 1, bubbles: true });
console.log(code, reason, wasClean, bubbles);
attempt("no type", () => new CloseEvent());
const ours = ["sec-websocket-version", "sec-websocket-protocol", "accept", "accept-language", "sec-fetch-mode", "pragma", "cache-control", "origin", "x-a", "connection", "upgrade"];
for (const [path, headers] of asked.filter(([path]) => path !== "/echo")) console.log(path, ours.map((name) => `${name}: ${headers[name]}`.toLowerCase()).join("\n"));
server.close();
server.closeAllConnections();
