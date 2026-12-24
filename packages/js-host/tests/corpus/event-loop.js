// The order of microtasks, timers and immediates.
const log = (...args) => console.log(...args);
setTimeout(() => log('timeout 1'), 1);
setTimeout(() => { log('timeout 0'); Promise.resolve().then(() => log('microtask of timeout 0')); }, 0);
setTimeout(log, 40, 'with', 'arguments');
setTimeout(() => {
  log('immediate or timer');
  setTimeout(() => log('later timer'), 0);
  setImmediate(() => { log('immediate first'); setTimeout(ticking, 5); });
}, 80);
queueMicrotask(() => { log('micro 1'); queueMicrotask(() => log('nested micro')); });
Promise.resolve().then(() => log('then 1')).then(() => log('then 2'));
(async () => { log('async start'); await null; log('after await'); await new Promise((r) => setTimeout(r, 20)); log('waited'); })();
function ticking() {
  let ticks = 0;
  const interval = setInterval(() => { log('tick', ++ticks); if (ticks === 3) { clearInterval(interval); sorted(); } }, 3);
}
clearTimeout(setTimeout(() => log('never'), 0));
clearImmediate(setImmediate(() => log('never')));
clearTimeout(undefined); clearTimeout(12345); clearTimeout(null); clearTimeout({});
const late = Promise.reject(new Error('handled in time'));
queueMicrotask(() => late.catch((e) => log('caught', e.message)));
function sorted() {
  const order = [];
  for (const ms of [3, 1, 2, 2]) setTimeout(() => { order.push(ms); if (order.length === 4) log(order); }, ms * 10);
}
try { setTimeout('code'); } catch (e) { log(e.name); }
try { queueMicrotask(); } catch (e) { log(e.name); }
log('sync end', typeof performance.now(), performance.now() >= 0);
