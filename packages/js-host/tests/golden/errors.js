// Errors as the console shows them.
function inner() { throw new TypeError('inner'); }
function outer() { try { inner(); } catch (cause) { return new Error('outer', { cause }); } }
console.log(outer());
console.log([new RangeError('in an array')], { e: new Error('two\nlines') });
class Custom extends Error { constructor(m) { super(m); this.code = 5; } }
console.log(new Custom('custom'));
class Named extends Error { name = 'Renamed'; }
console.log(new Named('n'));
const bare = new Error('no stack'); Object.defineProperty(bare, 'stack', { value: undefined });
console.log(bare, [bare]);
const text = new Error('replaced'); text.stack = 'just text';
console.log(text);
console.log(new AggregateError([new Error('one'), 2], 'both'));
const nested = new Error('a', { cause: { b: new Error('c', { cause: 'd' }) } });
console.log(nested);
const self = new Error('self'); self.cause = self;
console.log(self);
console.log(Object.setPrototypeOf(new Error('orphan'), null));
console.log(new DOMException('dom', 'AbortError').name);
console.trace('traced', 1);
console.error('%s', new Error('as %s').message);
