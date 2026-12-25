// In a module, the microtasks it queues come before process.nextTick.
process.nextTick(() => console.log('tick'));
Promise.resolve().then(() => console.log('then')).then(() => console.log('then 2'));
queueMicrotask(() => console.log('micro'));
await null;
console.log('after await');
