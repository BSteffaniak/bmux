const { executionAsyncId, triggerAsyncId, AsyncResource } = require("async_hooks");
const now = () => [executionAsyncId(), triggerAsyncId()];
console.log("main", now());
const known = new Set([0, 1]);
// Numbers of their own, and whether `by` is what set it.
const told = (what, by) => {
  const [own, trigger] = now();
  console.log(what, !known.has(own), trigger === by);
  known.add(own);
  return own;
};
process.nextTick(() => {
  const own = told("tick", 1);
  process.nextTick(() => told("tick in a tick", own));
  Promise.resolve().then(() => console.log("job in a tick", now()));
});
Promise.resolve().then(() => console.log("job", now()));
queueMicrotask(() => console.log("microtask", now()));
(async () => {
  console.log("async", now());
  await 1;
  console.log("after await", now());
})();

const first = new AsyncResource("FIRST"), second = new AsyncResource("SECOND", { triggerAsyncId: first.asyncId() });
console.log(first.asyncId() > 1, first.triggerAsyncId(), second.triggerAsyncId() === first.asyncId(), second.asyncId() > first.asyncId());
second.runInAsyncScope(() => {
  console.log("in", executionAsyncId() === second.asyncId(), triggerAsyncId() === first.asyncId());
  first.runInAsyncScope(() => console.log("deeper", executionAsyncId() === first.asyncId(), triggerAsyncId()));
  console.log("out", executionAsyncId() === second.asyncId());
  console.log("made in it", new AsyncResource("THIRD").triggerAsyncId() === second.asyncId());
  setTimeout(told, 1, "timer set in it", second.asyncId());
});
try { first.runInAsyncScope(() => { throw 1; }); } catch { console.log("thrown", now()); }
first.bind(() => console.log("bound", executionAsyncId() === first.asyncId()))();

setTimeout(() => {
  const own = told("timer", 1);
  setImmediate(() => {
    told("immediate", own);
    require("fs").stat(__filename, () => {
      const [own, trigger] = now();
      console.log("file", own > 1, trigger > 1, own !== trigger);
    });
  });
}, 20);
process.on("exit", () => console.log("exit", now()));

console.log(Event.NONE, Event.CAPTURING_PHASE, Event.AT_TARGET, Event.BUBBLING_PHASE, Object.keys(Event).length, "NONE" in Event.prototype);
console.log(DOMException.ABORT_ERR, DOMException.prototype.DATA_CLONE_ERR, new DOMException("", "AbortError").ABORT_ERR, Object.entries(DOMException).join(" "));
console.log(Object.getOwnPropertyDescriptor(DOMException, "ABORT_ERR"), Object.getOwnPropertyDescriptor(Event, "AT_TARGET"));
