// `diagnostics_channel`: channels, and channels that trace a call.
const dc = require("diagnostics_channel");
const { channel, tracingChannel } = dc;
const attempt = (name, run) => { try { console.log(name, run()); } catch (error) { console.log(name, error.name, error.code, error.message); } };
const log = (name) => (message, on) => console.log(name, message, on);
console.log(Object.keys(dc).join(), dc.Channel.name, dc.Channel.length);

const a = channel("a");
console.log(a === channel("a"), a instanceof dc.Channel, a.name, a.hasSubscribers, dc.hasSubscribers("a"), dc.hasSubscribers("none"));
const first = log("first"), second = log("second");
console.log(a.publish({ to: "nobody" }), a.subscribe(first), a.hasSubscribers, a instanceof dc.Channel);
dc.subscribe("a", second);
a.publish({ n: 1 });
console.log(a.unsubscribe(first), a.unsubscribe(first), dc.unsubscribe("a", log("other")));
a.publish("two");
console.log(dc.unsubscribe("a", second), a.hasSubscribers, a.publish(3));
const symbol = Symbol("s");
dc.subscribe(symbol, first);
channel(symbol).publish(1);
// Subscribers may come and go while a message is published.
const b = channel("b");
const once = () => { console.log("once"); b.unsubscribe(once); b.subscribe(first); };
b.subscribe(once);
b.subscribe(second);
b.publish("x");
b.publish("y");
for (const value of [undefined, null, 1, {}]) {
  attempt("channel", () => channel(value));
  attempt("subscribe", () => a.subscribe(value));
  attempt("tracingChannel", () => tracingChannel(value));
}
process.on("uncaughtException", (error) => console.log("uncaught", error.message));
const c = channel("c");
c.subscribe(() => { throw new Error("from a subscriber"); });
c.subscribe(first);
c.publish("after the error");

// Stores.
const store = { run(value, call) { console.log("enter", value); try { return call(); } finally { console.log("leave", value); } } };
const d = channel("d");
console.log(d.bindStore(store, (data) => ({ ...data, more: true })), d.hasSubscribers);
d.subscribe(second);
console.log(d.runStores({ d: 1 }, function (...args) { return [this, args]; }, "this", 1, 2));
console.log(d.unbindStore(store), d.unbindStore(store), d.runStores({ d: 2 }, () => "plain"));

// Tracing.
const names = ["start", "end", "asyncStart", "asyncEnd", "error"];
const t = tracingChannel("work");
console.log(names.map((name) => t[name].name).join(), t.hasSubscribers);
const handlers = Object.fromEntries(names.map((name) => [name, (message) => console.log(" ", name, message.error ? { ...message, error: message.error.message } : message)]));
t.subscribe(handlers);
console.log(t.hasSubscribers, t.start === channel("tracing:work:start"));
console.log(t.traceSync(function (...args) { return [this, args]; }, { id: 1 }, "me", 1, 2));
attempt("traceSync", () => t.traceSync(() => { throw new Error("no"); }, { id: 2 }));
console.log(t.traceCallback((x, done) => { done(null, x); return "returned"; }, 1, { id: 3 }, undefined, "x", (error, value) => console.log("called", error, value)));
t.traceCallback((done, x) => done(new Error("bad")), 0, { id: 4 }, null, (error) => console.log("called", error.message), 2);
attempt("traceCallback", () => t.traceCallback(() => {}, 0, {}, null, 1));
(async () => {
  console.log(await t.tracePromise(async (x) => x * 2, { id: 5 }, null, 21));
  await t.tracePromise(async () => { throw new Error("rejected"); }, { id: 6 }).catch((error) => console.log("caught", error.message));
  console.log(t.unsubscribe(handlers), t.unsubscribe(handlers), t.hasSubscribers);
  console.log(await t.tracePromise(async () => "quiet"));
  const own = tracingChannel(Object.fromEntries(names.map((name) => [name, channel(`own:${name}`)])));
  own.subscribe({ start: first });
  console.log(own.traceSync(() => 1, { own: true }));
  attempt("missing", () => tracingChannel({ start: channel("x") }));
})();
