// `CustomEvent`, `MessageChannel` and `navigator`.
"use strict";
const { receiveMessageOnPort, MessageChannel: Same } = require("worker_threads");
const say = (...all) => console.log(...all);
const attempt = (what, act) => {
  try { say(what, act()); } catch (error) { say(what, error.name, error.message, error.code); }
};

for (const name of ["CustomEvent", "MessageChannel", "MessagePort", "MessageEvent", "Navigator", "navigator"]) {
  const { enumerable, configurable } = Object.getOwnPropertyDescriptor(globalThis, name);
  say(name, typeof globalThis[name], enumerable, configurable);
}
say(Same === MessageChannel);

const event = new CustomEvent("own", { detail: { a: 1 }, cancelable: true });
say(event.type, event.detail, event.cancelable, event instanceof Event, new CustomEvent("x").detail);
attempt("CustomEvent", () => new CustomEvent());

say(typeof navigator.hardwareConcurrency, navigator.language, navigator.languages, typeof navigator.userAgent, typeof navigator.platform);
attempt("Navigator", () => new Navigator());
attempt("MessagePort", () => new MessagePort());

const message = new MessageEvent("message", { data: [1], origin: "here", lastEventId: "7" });
say(message.data, message.origin, message.lastEventId, message.source, message.ports);

const { port1, port2 } = new MessageChannel();
port1.postMessage({ map: new Map([[1, 2n]]), date: new Date(0) });
port1.postMessage("second");
say(receiveMessageOnPort(port2), receiveMessageOnPort(port2), receiveMessageOnPort(port2));
attempt("nothing", () => port1.postMessage());
attempt("function", () => port1.postMessage(() => {}));
attempt("itself", () => port1.postMessage(1, [port1]));
attempt("structuredClone", () => structuredClone(port1));
attempt("not a port", () => receiveMessageOnPort({}));

const buffer = new ArrayBuffer(8);
port1.postMessage(buffer, [buffer]);
say(buffer.byteLength, receiveMessageOnPort(port2).message.byteLength);

// In turns, after the microtasks.
port2.on("message", (data) => {
  say("port2", data);
  Promise.resolve().then(() => say("between"));
  if (data === "end") port2.close();
});
port2.on("close", () => say("port2 closed"));
port1.postMessage("one");
port1.postMessage("two");
Promise.resolve().then(() => say("microtask"));

// A port goes through another.
const other = new MessageChannel();
const way = new MessageChannel();
way.port2.onmessage = ({ data, ports }) => {
  say(Object.keys(data), ports.length, ports[0] === data.port);
  data.port.onmessage = ({ data }) => {
    say("moved", data);
    data === "bye" && other.port1.close();
    way.port1.close();
    port1.postMessage("end");
  };
};
other.port1.postMessage("before");
way.port1.postMessage({ port: other.port2 }, [other.port2]);
other.port1.postMessage("bye");
process.on("exit", () => say("exit"));
