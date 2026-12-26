// Node's `events`.
const EventEmitter = require('node:events');
const { once, on, errorMonitor, captureRejectionSymbol, getEventListeners } = EventEmitter;
const attempt = (f) => { try { console.log(f()); } catch (e) { console.log(e.name, e.code, e.message); } };

console.log(EventEmitter === EventEmitter.EventEmitter, require('events') === EventEmitter, new EventEmitter());
console.log(Object.keys(EventEmitter.prototype).join(), EventEmitter.prototype.on.name, EventEmitter.name, EventEmitter.length);

// Order, arguments and `this`.
const e = new EventEmitter();
const seen = [];
const a = function (...args) { seen.push(['a', this === e, ...args]); };
console.log(e.on('x', a) === e, e.once('x', (...args) => seen.push(['once', ...args])) === e);
e.prependListener('x', () => seen.push('first'));
e.prependOnceListener('x', () => seen.push('very first'));
console.log(e.emit('x', 1, 2), e.emit('x', 3), e.emit('none'), seen);
console.log(e.listenerCount('x'), e.listenerCount('x', a), e.listenerCount('none'), e.eventNames(), e.listeners('x').length);
e.once('y', a);
console.log(e.listeners('y')[0] === a, e.rawListeners('y')[0] === a, e.rawListeners('y')[0].listener === a);
e.off('y', a).off('nothing', a);
console.log(e.eventNames(), e._eventsCount);

// Changing listeners while they run.
const m = new EventEmitter();
const later = () => console.log('later');
m.on('go', () => { m.off('go', later); m.on('go', () => console.log('new')); });
m.on('go', later);
m.emit('go'); m.emit('go');

// newListener and removeListener.
const w = new EventEmitter();
const named = () => {};
w.on('newListener', (name, f) => console.log('new', name, f === named, w.listenerCount(name)));
w.on('removeListener', (name, f) => console.log('removed', name, f === named, w.listenerCount(name)));
w.on('p', named); w.once('p', named); w.once('q', named); w.emit('q');
w.removeAllListeners('p'); w.on(Symbol('s'), named); w.removeAllListeners();
console.log(w.eventNames());

// Errors.
attempt(() => new EventEmitter().emit('error', new RangeError('mine')));
attempt(() => new EventEmitter().emit('error', 'text'));
attempt(() => new EventEmitter().emit('error', { a: 1 }));
attempt(() => new EventEmitter().emit('error'));
attempt(() => e.on('x', 5));
attempt(() => e.once('x', null));
attempt(() => e.setMaxListeners(-1));
attempt(() => e.setMaxListeners('a'));
attempt(() => { EventEmitter.defaultMaxListeners = NaN; });
attempt(() => getEventListeners({}, 'x'));
const monitored = new EventEmitter();
monitored.on(errorMonitor, (error) => console.log('monitor', error.message));
attempt(() => monitored.emit('error', new Error('seen')));

// Bounds.
console.log(e.getMaxListeners(), e.setMaxListeners(3).getMaxListeners(), EventEmitter.defaultMaxListeners, EventEmitter.getMaxListeners(e));
EventEmitter.setMaxListeners(5, e);
console.log(e.getMaxListeners());

// Old ways to inherit.
function Old() { EventEmitter.call(this); this.own = 1; }
Object.setPrototypeOf(Old.prototype, EventEmitter.prototype);
const old = new Old();
old.on('x', () => console.log('old', old.own));
old.emit('x');
class Sub extends EventEmitter { constructor() { super({ captureRejections: true }); } }
const plain = Object.assign({}, EventEmitter.prototype);
plain.on('z', () => console.log('mixed in')); plain.emit('z');
console.log(old, new Sub());

// Event targets.
const target = new EventTarget();
const heard = () => {};
target.addEventListener('t', heard);
console.log(getEventListeners(target, 't')[0] === heard, EventEmitter.listenerCount(target, 't'));

(async () => {
  const s = new Sub();
  s.on('error', (error) => console.log('captured', error.message));
  s.on('x', async () => { throw new Error('async'); });
  s.emit('x');
  await new Promise(setImmediate);
  s[captureRejectionSymbol] = (error, name, ...args) => console.log('own way', error.message, name, args);
  s.emit('x', 1);
  await new Promise(setImmediate);

  const o = new EventEmitter();
  setTimeout(() => o.emit('done', 1, 2), 1);
  console.log(await once(o, 'done'), o.eventNames());
  setTimeout(() => o.emit('error', new Error('bad')), 1);
  await once(o, 'done').catch((error) => console.log(error.message, o.eventNames()));
  const stop = new AbortController();
  setTimeout(() => stop.abort(), 1);
  await once(o, 'done', { signal: stop.signal }).catch((error) => console.log(error.name, error.code, error.message, o.eventNames()));
  await once(o, 'done', { signal: stop.signal }).catch((error) => console.log(error.name));
  setTimeout(() => target.dispatchEvent(new Event('t2')), 1);
  console.log((await once(target, 't2'))[0].type);

  setTimeout(() => { o.emit('i', 1); o.emit('i', 2); o.emit('i', 3); }, 1);
  for await (const [value] of on(o, 'i')) { console.log('got', value); if (value === 3) break; }
  console.log(o.eventNames());
  setTimeout(() => { o.emit('i', 1); o.emit('end'); }, 1);
  for await (const value of on(o, 'i', { close: ['end'] })) console.log('got', value);
  setTimeout(() => { o.emit('i', 1); o.emit('error', new Error('broke')); }, 1);
  try { for await (const value of on(o, 'i')) console.log('got', value); } catch (error) { console.log(error.message, o.eventNames()); }
})();
