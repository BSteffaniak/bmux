// Timer objects, `timers` and `timers/promises`.
import timers from "timers";
import promises, { setTimeout as wait, setInterval as every, setImmediate as soon, scheduler } from "node:timers/promises";
import { promisify } from "util";

const attempt = async (name, run) => {
  try { console.log(name, await run()); } catch (error) { console.log(name, error.name, error.code, error.message, error.cause?.name ?? error.cause); }
};
const until = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

console.log("## the objects");
const timer = setTimeout(function (...args) { console.log("called", this === timer, args, timer.hasRef(), timer._destroyed); }, 60, 1, 2);
console.log(typeof timer, timer.constructor.name, timer.hasRef(), timer.unref() === timer, timer.hasRef(), timer.ref() === timer, timer.hasRef());
console.log(typeof +timer, `${timer}` === String(+timer), timer._idleTimeout, timer._repeat, timer._timerArgs, typeof timer._onTimeout);
const closed = setTimeout(() => console.log("never"), 1);
console.log(closed.close() === closed, closed._destroyed, closed._idleTimeout, closed._onTimeout, closed.refresh() === closed);
const immediate = setImmediate(function (...args) { console.log("immediate", this === immediate, args); }, 3);
console.log(immediate.constructor.name, immediate.hasRef(), immediate.unref().hasRef(), immediate.ref().hasRef(), String(immediate), immediate._destroyed);
const cleared = setImmediate(() => console.log("never"));
clearTimeout(cleared);
console.log(cleared._destroyed);
clearImmediate(cleared);
console.log(cleared._destroyed, cleared.hasRef());
clearTimeout(+setTimeout(() => console.log("never"), 1));
clearTimeout(String(+setTimeout(() => console.log("never"), 1)));
clearInterval(setTimeout(() => console.log("never"), 1));
setTimeout(() => console.log("never"), 1)[Symbol.dispose]();
for (const value of [null, undefined, {}, "x", 1e9]) clearTimeout(value);
console.log([setTimeout, setInterval, setImmediate, clearTimeout].map((f) => [f.name, f.length]), [undefined, "7", 0, 2 ** 40, -1].map((ms) => clearing(setTimeout(() => {}, ms))));
function clearing(one) { const ms = one._idleTimeout; clearTimeout(one); return ms; }
for (const start of [setTimeout, setInterval, setImmediate]) for (const value of [undefined, "x"]) await attempt(start.name, () => start(value));
await until(80);

console.log("## starting over");
let count = 0;
const again = setTimeout(() => { console.log("again", ++count); if (count < 3) again.refresh(); }, 1);
await until(30);
again.refresh();
await until(10);
console.log(count);
const interval = setInterval(function () { count++; interval.refresh(); if (count === 7) clearInterval(this); }, 1);
await until(40);
console.log(count, interval._repeat, interval._idleTimeout);
const stopped = setTimeout(() => { console.log("once"); clearTimeout(stopped); stopped.refresh(); }, 1);
await until(10);
const postponed = setTimeout(() => console.log("postponed"), 25);
setTimeout(() => { console.log("before"); }, 30);
await until(15);
postponed.refresh();
await until(40);

console.log("## promises");
console.log(promises === timers.promises, promisify(setTimeout) === wait, promisify(setImmediate) === soon, timers.setTimeout === setTimeout);
console.log(await wait(1), await wait(1, "value"), await soon("soon"), await soon(), await scheduler.wait(1), await scheduler.yield());
let ticks = 0;
for await (const value of every(1, "tick")) { console.log(value); if (++ticks === 3) break; }
await attempt("aborted", () => wait(1, 0, { signal: AbortSignal.abort("why") }));
const controller = new AbortController();
const late = wait(1000, 0, { signal: controller.signal });
controller.abort();
await attempt("late", () => late);
await attempt("immediate", () => soon(0, { signal: AbortSignal.abort() }));
for (const args of [["x"], [null], [1, 1, 1], [1, 1, null], [1, 1, { signal: 1 }], [1, 1, { ref: 1 }]]) await attempt("wait", () => wait(...args));
await attempt("every", async () => { for await (const _ of every(1, 0, { signal: AbortSignal.abort() })); });
await attempt("every", async () => { const stop = new AbortController(); for await (const _ of every(1, 0, { signal: stop.signal })) stop.abort(); });
await attempt("every", async () => { for await (const _ of every("x")); });
const values = every(1, "q");
console.log(await values.next(), await values.return("z"), await values.next());
await attempt("scheduler", () => scheduler.wait("x"));

console.log("## delays no timer can have");
{
  const told = [];
  process.on("warning", ({ name, message }) => told.push(`${name}: ${message}`));
  for (const delay of [2 ** 31, Infinity, -1, -5, NaN, "x", 0, 0.5, null, undefined, "3", 2 ** 31 - 1]) clearTimeout(setTimeout(() => {}, delay));
  clearInterval(setInterval(() => {}, -2));
  await soon();
  console.log(told);
}

console.log("## what is not waited for");
setImmediate(() => console.log("this round")).unref();
setInterval(() => console.log("never"), 50).unref();
setTimeout(() => {
  console.log("last");
  setImmediate(() => console.log("never")).unref();
  wait(5, 0, { ref: false }).then(() => console.log("never"));
}, 10);
