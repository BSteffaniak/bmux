// The modules that cannot act yet: their constants, their small functions, and what classes made
// from theirs are.
"use strict";
const modules = {};
for (const name of ["async_hooks", "child_process", "dns", "http", "http2", "https", "net", "perf_hooks", "readline", "tls", "v8", "vm", "worker_threads"]) modules[name] = require(name);
const { async_hooks, child_process, dns, http, http2, https, net, perf_hooks, tls, v8, vm, worker_threads } = modules;
const attempt = (name, run) => {
  try { console.log(name, run()); } catch (error) { console.log(name, error.name, error.code, error.message); }
};

console.log("## constants");
for (const [name, values] of Object.entries(modules)) {
  const plain = Object.keys(values).sort().filter((key) => !["WebSocket", "CloseEvent", "MessageEvent"].includes(key) && !["function", "object", "symbol"].includes(typeof values[key]));
  // Systems have other numbers for how names are looked up. The recording has those of Linux.
  const hints = name === "dns" && process.platform !== "linux" ? { ADDRCONFIG: [1024, 32], ALL: [256, 16], V4MAPPED: [2048, 8] } : {};
  const shown = (key) => (hints[key]?.[0] === values[key] ? hints[key][1] : values[key]);
  console.log(name, plain.map((key) => `${key}=${shown(key)}`).join(" "));
}
console.log(JSON.stringify(http.STATUS_CODES), http.METHODS.join());
console.log(JSON.stringify(http2.constants));
console.log(http2.getDefaultSettings(), http2.sensitiveHeaders);
console.log(perf_hooks.constants, vm.constants);
console.log(worker_threads.parentPort, worker_threads.workerData, worker_threads.resourceLimits, worker_threads.SHARE_ENV);
console.log(perf_hooks.performance === performance, require("console") === console, dns.promises === require("dns/promises"));
console.log(Object.keys(dns.promises).filter((key) => typeof dns.promises[key] === "string").sort().join());

console.log("## what extends what");
for (const [Class, Parent] of [
  [net.Socket, require("stream").Duplex], [net.Server, require("events")], [tls.TLSSocket, net.Socket], [tls.Server, net.Server],
  [http.Server, net.Server], [https.Server, tls.Server], [https.Agent, http.Agent], [http.Agent, require("events")],
  [http.IncomingMessage, require("stream").Readable], [http.OutgoingMessage, require("stream").Stream],
  [http.ServerResponse, http.OutgoingMessage], [http.ClientRequest, http.OutgoingMessage],
  [http2.Http2ServerRequest, require("stream").Readable], [http2.Http2ServerResponse, require("stream").Stream],
  [child_process.ChildProcess, require("events")], [worker_threads.Worker, require("events")],
  [worker_threads.BroadcastChannel, EventTarget], [perf_hooks.PerformanceMark, perf_hooks.PerformanceEntry],
  [v8.DefaultSerializer, v8.Serializer], [v8.DefaultDeserializer, v8.Deserializer], [require("readline").promises.Interface, require("readline").Interface],
]) console.log(Class.name, Object.getPrototypeOf(Class.prototype) === Parent.prototype, class extends Class {}.prototype instanceof Parent);
console.log(net.Stream === net.Socket);

console.log("## addresses");
for (const address of [
  "127.0.0.1", "0.0.0.0", "255.255.255.255", "256.1.1.1", "1.2.3", "1.2.3.4.", ".1.2.3.4", "01.2.3.4", "1.2.3.4.5", "1..2.3", " 1.2.3.4", "1.2.3.4\n", "",
  "::", "::1", "1::", ":", ":::", "1:2:3:4:5:6:7:8", "1:2:3:4:5:6:7", "1:2:3:4:5:6:7:8:9", "1:2:3:4:5:6:7::", "::2:3:4:5:6:7:8", "1::2:3:4:5:6:7:8", "1::2::3",
  ":1:2:3:4:5:6:7", "1:2:3:4:5:6:7:", "12345::", "g::", "FE80::abCD", "::ffff:1.2.3.4", "::1.2.3.4", "1:2:3:4:5:6:1.2.3.4", "1:2:3:4:5:6:7:1.2.3.4", "::1.2.3", "::1.2.3.4:5",
  "1.2.3.4::", "::01.2.3.4", "fe80::1%eth0", "fe80::1%", "fe80::1%a%b", "%", "%eth0", "1.2.3.4%eth0", "::ffff:1.2.3.4%x", "a", undefined, null, 5, {}, ["::1"], { toString: () => "10.0.0.1" },
]) console.log(JSON.stringify(address) ?? address, net.isIP(address), net.isIPv4(address), net.isIPv6(address));

console.log("## header names and values");
for (const name of ["a", "X-Y", "!#$%&'*+-.^_`|~09", "", "a b", "a:", "\u00e9", 5, undefined]) attempt("name", () => http.validateHeaderName(name));
attempt("label", () => http.validateHeaderName("a b", "Thing"));
for (const value of ["a", "", "a\tb", "\u00ff", "a\nb", "a\x00", "a\x7f", "\u0100", 5, null, undefined]) attempt("value", () => http.validateHeaderValue("x", value));

console.log("## agents");
const agent = new http.Agent({ keepAlive: true, maxSockets: 5 });
const shown = ({ options, defaultPort, protocol, requests, sockets, freeSockets, keepAliveMsecs, keepAlive, maxSockets, maxFreeSockets, scheduling, maxTotalSockets, totalSocketCount }) =>
  ({ options: { ...options }, defaultPort, protocol, requests, sockets, freeSockets, keepAliveMsecs, keepAlive, maxSockets, maxFreeSockets, scheduling, maxTotalSockets, totalSocketCount });
console.log(shown(agent), shown(http.Agent()), shown(http.globalAgent), shown(https.globalAgent), shown(new https.Agent({ maxCachedSessions: 3 })));
console.log(agent.getName(), agent.getName({ host: "h", port: 8, localAddress: "l", family: 6 }), agent.getName({ socketPath: "/s", family: 5 }));
console.log(agent.destroy(), agent instanceof http.Agent, http.globalAgent === http.globalAgent, http.globalAgent instanceof http.Agent);
attempt("scheduling", () => new http.Agent({ scheduling: "x" }));
attempt("maxTotalSockets", () => new http.Agent({ maxTotalSockets: 0 }));
http.globalAgent = agent;
console.log(http.globalAgent === agent);
class Own extends http.Agent { createConnection() { return "mine"; } }
console.log(new Own().createConnection(), new Own({ keepAlive: true }).keepAlive);

console.log("## what is not connected and does not listen");
const socket = new net.Socket();
console.log(socket.connecting, socket.pending, socket.destroyed, socket.address(), socket.remoteAddress, socket.bytesRead, socket.setNoDelay() === socket, socket.setKeepAlive(true) === socket, socket.ref() === socket, socket.unref() === socket);
console.log(net.Socket() instanceof net.Socket, socket.allowHalfOpen, new net.Socket({ allowHalfOpen: true }).allowHalfOpen);
for (const server of [net.createServer(), new net.Server({ allowHalfOpen: true }, () => {}), http.createServer(() => {}), http.Server({ requestTimeout: 5 }), new tls.Server(), https.createServer({}, () => {})]) {
  console.log(server.listening, server.address(), server.allowHalfOpen, server.timeout, server.requestTimeout, server.headersTimeout, server.keepAliveTimeout, server.maxHeadersCount);
  console.log(["connection", "request"].map((name) => server.listeners(name).filter((f) => f.name === "").length));
}
attempt("options", () => net.createServer(5));
const server = http.createServer();
console.log(server.setTimeout(5) === server, server.timeout, server.closeAllConnections?.(), server.ref() === server);
server.on("close", () => console.log("closed"));
console.log(server.close((error) => console.log(error.code, error.message)) === server);
net.createServer().getConnections((error, count) => console.log(error, count));
const plain = new (require("stream").PassThrough)();
const secure = new tls.TLSSocket(plain);
const wrap = secure._handle._parentWrap;
console.log(wrap.constructor.name, wrap.stream === plain, wrap instanceof net.Socket, secure.encrypted, secure.authorized, secure.authorizationError, secure.alpnProtocol, secure.servername);
console.log(secure.secureConnecting, secure.connecting, secure.pending, secure.readyState, socket.pending, socket.readyState);

const message = new http.IncomingMessage(null);
console.log(message.headers, message.trailers, message.headersDistinct, message.httpVersion, message.url, message.method, message.statusCode, message.complete, message.aborted, message.socket, message.rawHeaders);
message.headers = { a: "b" };
console.log(message.headers, message.readable, message.connection);
const child = new child_process.ChildProcess();
console.log(child.connected, child.exitCode, child.signalCode, child.killed, child.spawnfile, child.pid);

console.log("## settings");
console.log(net.getDefaultAutoSelectFamily(), net.getDefaultAutoSelectFamilyAttemptTimeout(), dns.getDefaultResultOrder());
net.setDefaultAutoSelectFamily(false);
net.setDefaultAutoSelectFamilyAttemptTimeout(3);
dns.setDefaultResultOrder("ipv4first");
console.log(net.getDefaultAutoSelectFamily(), net.getDefaultAutoSelectFamilyAttemptTimeout(), dns.getDefaultResultOrder(), dns.promises.getDefaultResultOrder());
attempt("family", () => net.setDefaultAutoSelectFamily(1));
attempt("attempt", () => net.setDefaultAutoSelectFamilyAttemptTimeout(0));
attempt("order", () => dns.setDefaultResultOrder("x"));
worker_threads.setEnvironmentData("a", 1);
console.log(worker_threads.getEnvironmentData("a"), worker_threads.getEnvironmentData("b"));
const buffer = new ArrayBuffer(1);
worker_threads.markAsUntransferable(buffer);
console.log(worker_threads.isMarkedAsUntransferable(buffer), worker_threads.isMarkedAsUntransferable({}), worker_threads.markAsUncloneable({}));
console.log(vm.isContext({}), Boolean(v8.startupSnapshot.isBuildingSnapshot()));
attempt("isContext", () => vm.isContext(5));
console.profile("x");
console.profileEnd("x");

console.log("## async_hooks");
const { AsyncResource, AsyncLocalStorage, createHook } = async_hooks;
const resource = new AsyncResource("X", { triggerAsyncId: 5 });
console.log(resource.runInAsyncScope(function (a, b) { return [this, a, b]; }, "self", 1, 2), typeof resource.asyncId(), resource.triggerAsyncId(), resource.emitDestroy() === resource);
console.log(new AsyncResource("Y").asyncId() > resource.asyncId());
const bound = resource.bind(function (a) { return [this, a]; });
console.log(bound.length, bound.call(1, 2), resource.bind(function () { return this; }, 7).call(8), AsyncResource.bind((a, b) => a + b)(1, 2));
attempt("type", () => new AsyncResource());
attempt("bind", () => resource.bind(5));
const storage = new AsyncLocalStorage();
console.log(storage.getStore(), storage.name, storage.exit((a) => [storage.getStore(), a], 3), storage.disable());
const named = new AsyncLocalStorage({ name: "n", defaultValue: 4 });
console.log(named.name, named.getStore(), AsyncLocalStorage.bind((a) => a)(5), AsyncLocalStorage.snapshot()((a, b) => a + b, 1, 2));
console.log(new AsyncLocalStorage({ name: 5 }).name);
attempt("hook", () => createHook({ init: 5 }));
console.log(createHook({}).disable() !== undefined);
