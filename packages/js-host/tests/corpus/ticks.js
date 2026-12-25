// process.nextTick next to microtasks and timers; base64; global.
const log = (...args) => console.log(...args);
process.nextTick(log, 'tick', 1);
Promise.resolve().then(() => { log('then 1'); process.nextTick(() => log('tick of then')); }).then(() => log('then 2'));
process.nextTick(() => { log('tick 2'); process.nextTick(() => log('nested tick')); queueMicrotask(() => log('micro of tick')); });
queueMicrotask(() => log('micro'));
setTimeout(() => { process.nextTick(() => log('tick of timer 1')); Promise.resolve().then(() => log('then of timer 1')); }, 1);
setTimeout(() => log('timer 2'), 20);
try { process.nextTick(5); } catch (error) { log(error.name); }
log(global === globalThis, typeof global.setTimeout);
log(btoa('hello'), btoa(''), btoa('\xff\x00'), atob('aGVsbG8='), atob(' aGV sbG8\n'), atob('aGU'), escape(atob('/wA=')));
for (const bad of ['a', 'a===', 'ab=c', '_-__', 'aGVsbG8==']) {
  try { log(atob(bad)); } catch (error) { log(error.name, error.code); }
}
try { btoa('\u20ac'); } catch (error) { log(error.name); }
log('end');
