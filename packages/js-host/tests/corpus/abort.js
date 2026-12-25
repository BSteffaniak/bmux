// AbortController, AbortSignal and the events they need.
const controller = new AbortController();
const { signal } = controller;
console.log(signal.aborted, signal.reason, signal instanceof EventTarget, controller, [signal]);
const seen = [];
const once = () => seen.push('once');
signal.addEventListener('abort', once, { once: true });
signal.addEventListener('abort', once);
signal.addEventListener('abort', { handleEvent(event) { seen.push(event.type, this !== signal, event.target === signal); } });
signal.onabort = () => seen.push('replaced');
signal.onabort = function (event) { seen.push('property', this === signal, event instanceof Event); };
const removed = () => seen.push('removed');
signal.addEventListener('abort', removed);
signal.removeEventListener('abort', removed);
const both = AbortSignal.any([new AbortController().signal, signal]);
both.addEventListener('abort', () => seen.push('any'));
controller.abort();
controller.abort('again');
console.log(seen, signal.aborted, signal.reason.name, signal.reason.message, signal.reason.code, both.reason === signal.reason);
try { signal.throwIfAborted(); } catch (error) { console.log(error === signal.reason); }
console.log(AbortSignal.abort('why').reason, AbortSignal.any([AbortSignal.abort(1), AbortSignal.abort(2)]).reason, AbortSignal.any([]).aborted);
for (const bad of [() => new AbortSignal(), () => AbortSignal.any([1]), () => new EventTarget().dispatchEvent({}), () => new Event()]) {
  try { bad(); console.log('no error'); } catch (error) { console.log(error.name); }
}
const target = new EventTarget();
const order = [];
target.addEventListener('x', (event) => { order.push(1); event.preventDefault(); });
target.addEventListener('x', (event) => { order.push(2); event.stopImmediatePropagation(); });
target.addEventListener('x', () => order.push(3));
console.log(target.dispatchEvent(new Event('x', { cancelable: true })), target.dispatchEvent(new Event('x')), target.dispatchEvent(new Event('y')), order);
const stop = new AbortController();
target.addEventListener('z', () => order.push('z'), { signal: stop.signal });
target.dispatchEvent(new Event('z'));
stop.abort();
target.dispatchEvent(new Event('z'));
console.log(order);
const event = new Event('shown');
console.log(event.type, event.target, event.defaultPrevented, event.composedPath(), String(event), Object.prototype.toString.call(signal));
const timeout = AbortSignal.timeout(5);
timeout.addEventListener('abort', () => console.log(timeout.reason.name, timeout.reason.message));
// Does not keep the program running.
AbortSignal.timeout(100000).onabort = () => console.log('never');
setTimeout(() => console.log('end'), 30);
